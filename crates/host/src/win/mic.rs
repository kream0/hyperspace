//! The client's microphone on Windows: played into the playback side of a
//! virtual microphone (by default Steam Streaming Microphone, whose
//! recording side then hears it), and, while it plays, that recording side
//! made the PC's recording default.
//!
//! Devices are found by the adapter's name (the same in every language),
//! never by the label Windows shows. The recording defaults that were
//! replaced are written down in the config folder (see
//! [`mic::DEFAULTS_FILE`]: device ids only) for as long as they are, so a
//! host that did not end cleanly puts them back at its next start. Putting
//! back only touches a role that is still the virtual microphone: a device
//! chosen since is left alone.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, Once, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hyperspace_proto::log;
use hyperspace_proto::mic::SAMPLE_RATE;
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_DeviceInterface_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, EDataFlow, ERole, IAudioClient, IAudioRenderClient,
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE, DEVICE_STATEMASK_ALL, DEVICE_STATE_ACTIVE,
    DEVICE_STATE_DISABLED, DEVICE_STATE_NOTPRESENT, DEVICE_STATE_UNPLUGGED, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, SetThreadPriority, WaitForSingleObject, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::System::Variant::VT_LPWSTR;

use super::hr_str;
use crate::mic::{self, put_back_text, Device, Options, Outcome, Play, Setting, Switched, DEFAULTS_FILE, ROLES};

/// How long a question to Windows about its sound devices may take before
/// the host goes on without the answer.
const LIMIT: Duration = Duration::from_secs(5);
/// The same when the host is ending on a panic: it must end soon.
const PANIC_LIMIT: Duration = Duration::from_millis(900);
/// How long the playback may take to open.
const OPEN_WAIT: Duration = Duration::from_secs(2);
/// The playback buffer asked of Windows, in 100 ns units (30 ms).
const BUFFER_HNS: i64 = 300_000;
/// Samples handed over at a time: 10 ms.
const CHUNK: usize = (SAMPLE_RATE / 100) as usize;
/// How far ahead of the sound card the playback stays: 30 ms.
const AHEAD: u32 = 3 * CHUNK as u32;
/// "Element not found": a role with no recording default.
const NOT_FOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);
/// The three roles, in the order of [`ROLES`].
const ROLE: [ERole; 3] = [eConsole, eMultimedia, eCommunications];

/// Windows' own interface for the default devices. It has no public
/// declaration; this layout is the one Windows has kept since Windows 7.
#[repr(transparent)]
#[derive(Clone)]
struct IPolicyConfig(IUnknown);

#[repr(C)]
struct IPolicyConfigVtbl {
    base: IUnknown_Vtbl,
    /// GetMixFormat to SetPropertyValue: not used here.
    unused: [usize; 10],
    set_default_endpoint: unsafe extern "system" fn(*mut std::ffi::c_void, PCWSTR, ERole) -> HRESULT,
    set_endpoint_visibility: unsafe extern "system" fn(*mut std::ffi::c_void, PCWSTR, i32) -> HRESULT,
}

unsafe impl Interface for IPolicyConfig {
    type Vtable = IPolicyConfigVtbl;
    const IID: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
}

const POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// COM for the current thread, for as long as it lives.
struct Com(bool);

impl Com {
    fn new() -> Com {
        Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Runs `f` on a thread of its own with COM, and waits for it at most
/// `limit`: a sound service that does not answer never holds the session.
/// None if it did not finish in time (it finishes on its own).
fn run_com<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("mic-default".into())
        .spawn(move || {
            let _com = Com::new();
            let _ = tx.send(f());
        })
        .ok()?;
    rx.recv_timeout(limit).ok()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn enumerator() -> Result<IMMDeviceEnumerator, String> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None::<&IUnknown>, CLSCTX_ALL) }
        .map_err(|e| format!("the sound devices cannot be reached ({})", hr_str(&e)))
}

fn policy_config() -> windows::core::Result<IPolicyConfig> {
    unsafe { CoCreateInstance(&POLICY_CONFIG, None::<&IUnknown>, CLSCTX_ALL) }
}

fn set_default(policy: &IPolicyConfig, id: &str, role: ERole) -> windows::core::Result<()> {
    let id = wide(id);
    unsafe { (policy.vtable().set_default_endpoint)(policy.as_raw(), PCWSTR(id.as_ptr()), role) }.ok()
}

fn set_visibility(policy: &IPolicyConfig, id: &str, visible: bool) -> windows::core::Result<()> {
    let id = wide(id);
    unsafe { (policy.vtable().set_endpoint_visibility)(policy.as_raw(), PCWSTR(id.as_ptr()), i32::from(visible)) }.ok()
}

fn device_id(dev: &IMMDevice) -> Result<String, String> {
    unsafe {
        let p = dev.GetId().map_err(|e| hr_str(&e))?;
        let id = p.to_string().map_err(|_| "a device id that is not text".to_string());
        CoTaskMemFree(Some(p.0 as *const _));
        id
    }
}

/// The adapter's name: the same on both sides and in every language.
fn adapter_name(dev: &IMMDevice) -> Option<String> {
    unsafe {
        let store = dev.OpenPropertyStore(STGM_READ).ok()?;
        let mut value = store.GetValue(&PKEY_DeviceInterface_FriendlyName).ok()?;
        let name = if value.Anonymous.Anonymous.vt == VT_LPWSTR {
            value.Anonymous.Anonymous.Anonymous.pwszVal.to_string().ok()
        } else {
            None
        };
        let _ = PropVariantClear(&mut value);
        name
    }
}

/// Each role's recording default (None: there is none).
fn read_defaults(en: &IMMDeviceEnumerator) -> [Result<Option<String>, String>; 3] {
    std::array::from_fn(|i| match unsafe { en.GetDefaultAudioEndpoint(eCapture, ROLE[i]) } {
        Ok(dev) => device_id(&dev).map(Some),
        Err(e) if e.code() == NOT_FOUND => Ok(None),
        Err(e) => Err(hr_str(&e)),
    })
}

/// The defaults, if all three could be read; else the first that could not.
fn all_read(now: &[Result<Option<String>, String>; 3]) -> Result<[Option<String>; 3], String> {
    let [a, b, c] = now.clone();
    let role = |i: usize| move |e: String| format!("{}: {e}", ROLES[i]);
    Ok([a.map_err(role(0))?, b.map_err(role(1))?, c.map_err(role(2))?])
}

fn state_name(state: DEVICE_STATE) -> &'static str {
    match state {
        DEVICE_STATE_ACTIVE => "enabled",
        DEVICE_STATE_DISABLED => "disabled",
        DEVICE_STATE_NOTPRESENT => "not present",
        DEVICE_STATE_UNPLUGGED => "unplugged",
        _ => "in an unknown state",
    }
}

/// One side of the virtual microphone.
struct Side {
    id: String,
    state: DEVICE_STATE,
}

/// Both sides of the device named `name`.
struct Found {
    render: Option<Side>,
    capture: Option<Side>,
}

fn find(name: &str) -> Result<Found, String> {
    let en = enumerator()?;
    Ok(Found { render: side(&en, eRender, name)?, capture: side(&en, eCapture, name)? })
}

/// The side of the device named `name` (any case) that flows `flow`; the
/// most usable one if there are several.
fn side(en: &IMMDeviceEnumerator, flow: EDataFlow, name: &str) -> Result<Option<Side>, String> {
    let rank = |s: DEVICE_STATE| match s {
        DEVICE_STATE_ACTIVE => 0,
        DEVICE_STATE_DISABLED => 1,
        DEVICE_STATE_UNPLUGGED => 2,
        _ => 3,
    };
    let want = name.to_lowercase();
    let all = unsafe { en.EnumAudioEndpoints(flow, DEVICE_STATE(DEVICE_STATEMASK_ALL)) }
        .map_err(|e| format!("the sound devices cannot be listed ({})", hr_str(&e)))?;
    let count = unsafe { all.GetCount() }.map_err(|e| format!("the sound devices cannot be listed ({})", hr_str(&e)))?;
    let mut best: Option<Side> = None;
    for i in 0..count {
        let Ok(dev) = (unsafe { all.Item(i) }) else { continue };
        if adapter_name(&dev).is_none_or(|n| n.to_lowercase() != want) {
            continue;
        }
        let (Ok(state), Ok(id)) = (unsafe { dev.GetState() }, device_id(&dev)) else { continue };
        if best.as_ref().is_none_or(|b| rank(state) < rank(b.state)) {
            best = Some(Side { id, state });
        }
    }
    Ok(best)
}

/// A switch whose defaults are not back yet.
struct Pending {
    file: PathBuf,
    rec: Switched,
}

/// The switch in force, if any: one at a time, as there is one session at
/// a time.
static SWITCHED: Mutex<Option<Pending>> = Mutex::new(None);

fn switched() -> MutexGuard<'static, Option<Pending>> {
    SWITCHED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps a switch that could not be put back, for the next try (a later
/// switch, the host's end): unless another is already kept.
fn keep(p: Pending) {
    let mut kept = switched();
    if kept.is_none() {
        *kept = Some(p);
    }
}

static PANIC_HOOK: Once = Once::new();

/// A panic ends the whole process in the release build (`panic =
/// "abort"`: nothing unwinds, nothing is dropped). The defaults are put
/// back on the way out all the same, after what the panic has to say.
fn put_back_on_panic() {
    PANIC_HOOK.call_once(|| {
        let earlier = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            earlier(info);
            // Never wait for the lock here: the panic may have come from
            // a thread that holds it.
            let p = match SWITCHED.try_lock() {
                Ok(mut g) => g.take(),
                Err(TryLockError::Poisoned(e)) => e.into_inner().take(),
                Err(TryLockError::WouldBlock) => None,
            };
            if let Some(p) = p {
                log!("{}", restore_within(p, PANIC_LIMIT));
            }
        }));
    });
}

/// The microphone for `--mic auto` on Windows: granted to a client that
/// offers it if the virtual microphone is there and usable, which is
/// looked at once, when the client asks.
pub fn setting(opts: &Options, config_dir: &Path) -> Setting {
    put_back_on_panic();
    let name = opts.device.clone();
    let switch = opts.switch_default;
    let file = config_dir.join(DEFAULTS_FILE);
    Setting::On(Box::new(move || {
        let looked = name.clone();
        let found = run_com(LIMIT, move || find(&looked))
            .ok_or_else(|| format!("no answer from Windows about its sound devices within {} s", LIMIT.as_secs()))??;
        let mic = usable(&name, found)?;
        Ok(Box::new(WinMic { name: name.clone(), render: mic.0, ours: mic.1, switch, file: file.clone() })
            as Box<dyn Device>)
    }))
}

/// The ids of the playback side and the recording side, if both can be
/// used; else why not.
fn usable(name: &str, found: Found) -> Result<(String, String), String> {
    let render = match (found.render, &found.capture) {
        (Some(r), _) => r,
        (None, None) => return Err(format!("no sound device named '{name}' on this PC")),
        (None, Some(_)) => return Err(format!("'{name}' has no playback side to play into")),
    };
    if render.state != DEVICE_STATE_ACTIVE {
        return Err(format!("the playback side of '{name}' is {}", state_name(render.state)));
    }
    let capture = found.capture.ok_or_else(|| format!("'{name}' has no recording side"))?;
    match capture.state {
        DEVICE_STATE_ACTIVE => Ok((render.id, capture.id)),
        DEVICE_STATE_DISABLED => Err(format!(
            "the recording side of '{name}' is disabled: run --mic-setup or enable it in Sound settings"
        )),
        other => Err(format!("the recording side of '{name}' is {}", state_name(other))),
    }
}

struct WinMic {
    name: String,
    /// The playback side, played into.
    render: String,
    /// The recording side, made the recording default.
    ours: String,
    switch: bool,
    file: PathBuf,
}

impl Device for WinMic {
    fn describe(&self) -> String {
        if self.switch {
            format!(
                "into the virtual microphone ({}); it becomes the recording default while the client's microphone is on",
                self.name
            )
        } else {
            format!(
                "into the virtual microphone ({}); the recording default is left alone (--mic-default keep)",
                self.name
            )
        }
    }

    fn open(&mut self, play: Arc<Mutex<Play>>, stop: Arc<AtomicBool>) -> Result<JoinHandle<()>, String> {
        let id = self.render.clone();
        let (tx, rx) = mpsc::channel();
        let stopped = stop.clone();
        let thread = std::thread::Builder::new()
            .name("mic-play".into())
            .spawn(move || {
                let _com = Com::new();
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                let render = match Render::open(&id) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = tx.send(Err(open_error(&e)));
                        return;
                    }
                };
                let _ = tx.send(Ok(()));
                match render.run(&play, &stopped) {
                    Ok(()) => {}
                    Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => log!("mic: the virtual microphone went away"),
                    Err(e) => log!("mic: playback stopped: {}", hr_str(&e)),
                }
            })
            .map_err(|e| format!("the playback cannot start ({e})"))?;
        match rx.recv_timeout(OPEN_WAIT) {
            Ok(Ok(())) => Ok(thread),
            Ok(Err(why)) => {
                let _ = thread.join();
                Err(why)
            }
            Err(_) => {
                // It stops by itself as soon as it opens.
                stop.store(true, Ordering::Relaxed);
                Err(format!("the playback did not open within {} s", OPEN_WAIT.as_secs()))
            }
        }
    }

    fn switch_default(&mut self) -> Result<Option<String>, String> {
        if !self.switch {
            return Ok(None);
        }
        let (ours, file) = (self.ours.clone(), self.file.clone());
        let asked = Instant::now();
        match run_com(LIMIT, move || switch_now(ours, file)) {
            // How long it held up the burst's start.
            Some(done) => done.map(|said| Some(format!("{said} in {} ms", asked.elapsed().as_millis()))),
            // It may still happen: what it switches is written down first,
            // and put back like any other.
            None => Ok(Some(format!(
                "recording default: no answer from Windows within {} s; whatever it switches is put back all the same",
                LIMIT.as_secs()
            ))),
        }
    }

    fn restore_default(&mut self) -> Option<String> {
        let p = switched().take()?;
        Some(restore_within(p, LIMIT))
    }
}

fn open_error(e: &windows::core::Error) -> String {
    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
        "the virtual microphone is gone".into()
    } else {
        format!("the virtual microphone cannot be opened ({})", hr_str(e))
    }
}

/// An event handle, closed when dropped.
struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The playback stream: 48 kHz mono 16-bit, converted by Windows to what
/// the device takes.
struct Render {
    client: IAudioClient,
    out: IAudioRenderClient,
    event: Event,
    /// Frames kept queued ahead of the device.
    ahead: u32,
}

impl Render {
    fn open(id: &str) -> windows::core::Result<Render> {
        let id = wide(id);
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None::<&IUnknown>, CLSCTX_ALL)?;
            let dev = en.GetDevice(PCWSTR(id.as_ptr()))?;
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 1,
                nSamplesPerSec: SAMPLE_RATE,
                nAvgBytesPerSec: SAMPLE_RATE * 2,
                nBlockAlign: 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER_HNS,
                0,
                &format,
                None,
            )?;
            let event = Event(CreateEventW(None, false, false, PCWSTR::null())?);
            client.SetEventHandle(event.0)?;
            let ahead = client.GetBufferSize()?.min(AHEAD);
            let out: IAudioRenderClient = client.GetService()?;
            let render = Render { client, out, event, ahead };
            // Silence first, so the device never starts on an empty buffer.
            render.out.GetBuffer(ahead)?;
            render.out.ReleaseBuffer(ahead, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            render.client.Start()?;
            Ok(render)
        }
    }

    /// Hands the device the samples it is ready for, until `stop`.
    fn run(&self, play: &Mutex<Play>, stop: &AtomicBool) -> windows::core::Result<()> {
        let mut buf = [0i16; CHUNK];
        while !stop.load(Ordering::Relaxed) {
            unsafe { WaitForSingleObject(self.event.0, 20) };
            let queued = unsafe { self.client.GetCurrentPadding()? };
            let mut free = self.ahead.saturating_sub(queued);
            while free > 0 {
                let n = free.min(CHUNK as u32);
                mic::lock(play).pull(&mut buf[..n as usize]);
                unsafe {
                    let p = self.out.GetBuffer(n)?;
                    std::ptr::copy_nonoverlapping(buf.as_ptr().cast::<u8>(), p, n as usize * 2);
                    self.out.ReleaseBuffer(n, 0)?;
                }
                free -= n;
            }
        }
        Ok(())
    }
}

impl Drop for Render {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

/// Makes the recording side `ours` each role's recording default, after
/// writing down what each was (in `file`, and in [`SWITCHED`]).
fn switch_now(ours: String, file: PathBuf) -> Result<String, String> {
    let en = enumerator()?;
    let policy = policy_config()
        .map_err(|e| format!("the recording default cannot be switched on this Windows ({})", hr_str(&e)))?;
    let now = all_read(&read_defaults(&en)).map_err(|e| format!("the recording default could not be read ({e})"))?;
    let is_ours = |id: &Option<String>| id.as_deref() == Some(ours.as_str());
    // A switch that could not be put back earlier knows what came before
    // the virtual microphone: never write the virtual microphone down as
    // what to go back to.
    let earlier = switched().take().filter(|p| p.rec.ours == ours);
    let was = std::array::from_fn(|i| match &earlier {
        Some(p) if is_ours(&now[i]) => p.rec.was[i].clone(),
        _ => now[i].clone(),
    });
    let rec = Switched { ours: ours.clone(), was };
    if rec.was.iter().all(is_ours) {
        if earlier.is_some() {
            let _ = std::fs::remove_file(&file);
        }
        return Ok("the virtual microphone already is the recording default".into());
    }
    if let Err(e) = write_down(&file, &rec) {
        if let Some(p) = earlier {
            keep(p);
        }
        return Err(format!("the recording default was not switched: {DEFAULTS_FILE} cannot be written ({e})"));
    }
    *switched() = Some(Pending { file: file.clone(), rec: rec.clone() });
    for i in 0..3 {
        if is_ours(&now[i]) {
            continue;
        }
        if let Err(e) = set_default(&policy, &ours, ROLE[i]) {
            let mut why = format!("the recording default could not be switched ({}: {})", ROLES[i], hr_str(&e));
            let p = switched().take();
            let out = put_back_now(&rec);
            if out.contains(&Outcome::Failed) {
                if let Some(p) = p {
                    keep(p);
                }
                why.push_str(&format!("; {} (the next start tries again)", put_back_text(&out)));
            } else {
                let _ = std::fs::remove_file(&file);
            }
            return Err(why);
        }
    }
    Ok("recording default switched to the virtual microphone".into())
}

/// Writes `rec` to `file` whole or not at all.
fn write_down(file: &Path, rec: &Switched) -> std::io::Result<()> {
    let tmp = file.with_file_name(format!("{DEFAULTS_FILE}.tmp"));
    std::fs::write(&tmp, rec.to_text())?;
    std::fs::rename(&tmp, file)
}

/// Puts back what `rec` switched, where it is still the virtual microphone.
fn put_back_now(rec: &Switched) -> [Outcome; 3] {
    let (Ok(en), Ok(policy)) = (enumerator(), policy_config()) else {
        return [Outcome::Failed; 3];
    };
    let now = read_defaults(&en);
    mic::put_back(rec, &now, |i, id| set_default(&policy, id, ROLE[i]).is_ok())
}

/// Puts back `p` within `limit`; the line that says how it went. What could
/// not be put back is kept (and its file left) for the next try.
fn restore_within(p: Pending, limit: Duration) -> String {
    let rec = p.rec.clone();
    match run_com(limit, move || put_back_now(&rec)) {
        Some(out) => {
            let mut line = format!("mic: {}", put_back_text(&out));
            if out.contains(&Outcome::Failed) {
                keep(p);
                line.push_str(" (the next start tries again)");
            } else {
                let _ = std::fs::remove_file(&p.file);
            }
            line
        }
        None => {
            keep(p);
            "mic: recording default not put back: no answer from Windows in time (the next start puts it back)".into()
        }
    }
}

/// Called before the process ends: a recording default still switched (a
/// put-back that failed) gets one more try.
pub fn finish_restores() {
    finish_restores_within(LIMIT);
}

/// The same, within `limit` (closing the console leaves only seconds).
pub fn finish_restores_within(limit: Duration) {
    let p = switched().take();
    if let Some(p) = p {
        log!("{}", restore_within(p, limit));
    }
}

/// At the host's start: the defaults written down by an earlier run that
/// did not end cleanly are put back where they are still the virtual
/// microphone, and the file is removed. One line says it; nothing at all
/// when there is no such file.
pub fn put_back_leftover(config_dir: &Path) {
    let file = config_dir.join(DEFAULTS_FILE);
    let text = match std::fs::read_to_string(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        read => read.ok(),
    };
    let Some(rec) = text.as_deref().and_then(Switched::parse) else {
        let _ = std::fs::remove_file(&file);
        log!("mic: {DEFAULTS_FILE} left by an earlier run is unreadable; removed, nothing put back");
        return;
    };
    let said = match run_com(LIMIT, move || put_back_now(&rec)) {
        Some(out) => put_back_text(&out),
        None => format!("no answer from Windows within {} s, nothing put back", LIMIT.as_secs()),
    };
    let _ = std::fs::remove_file(&file);
    log!("mic: {DEFAULTS_FILE} left by an earlier run: {said}; the file is removed");
}

/// `--mic-setup`: shows both sides of the virtual microphone and, if its
/// recording side is disabled, enables it. The recording defaults are
/// shown before and after, and put back if enabling moved one. Starts no
/// session, opens no socket, reads no key.
pub fn setup(name: &str) -> Result<(), String> {
    let _com = Com::new();
    let by_hand = |why: String| {
        format!("{why}; enable it by hand: Sound settings > Recording > show disabled devices > right-click '{name}' > Enable")
    };
    let found = find(name)?;
    if found.render.is_none() && found.capture.is_none() {
        return Err(format!("no sound device named '{name}' on this PC"));
    }
    let said = |s: &Option<Side>| s.as_ref().map_or("none", |s| state_name(s.state));
    println!("{name}:");
    println!("  playback side: {}", said(&found.render));
    println!("  recording side: {}", said(&found.capture));
    let capture = found.capture.ok_or_else(|| format!("'{name}' has no recording side"))?;
    if capture.state == DEVICE_STATE_ACTIVE {
        println!("The recording side is enabled: nothing to do.");
        return Ok(());
    }
    if capture.state != DEVICE_STATE_DISABLED {
        return Err(format!("the recording side of '{name}' is {}: enabling it cannot help", state_name(capture.state)));
    }
    let en = enumerator()?;
    let before = read_defaults(&en);
    print_defaults("Recording defaults before", &before);
    let before = all_read(&before).map_err(|e| format!("the recording defaults cannot be read ({e}), so nothing is changed"))?;
    let policy = policy_config().map_err(|e| by_hand(format!("Windows' sound settings cannot be reached ({})", hr_str(&e))))?;
    if let Err(e) = set_visibility(&policy, &capture.id, true) {
        return Err(by_hand(if e.code() == E_ACCESSDENIED {
            "Windows refused to enable it (it may take an administrator)".into()
        } else {
            format!("enabling it failed ({})", hr_str(&e))
        }));
    }
    let state = state_within(&en, &capture.id, DEVICE_STATE_ACTIVE, Duration::from_secs(2));
    println!("  recording side now: {}", state_name(state));
    let after = read_defaults(&en);
    print_defaults("Recording defaults after", &after);
    if after.iter().zip(&before).all(|(a, b)| a.as_ref() == Ok(b)) {
        println!("The recording defaults are unchanged.");
    } else {
        let rec = Switched { ours: capture.id.clone(), was: before };
        let out = mic::put_back(&rec, &after, |i, id| set_default(&policy, id, ROLE[i]).is_ok());
        println!("Enabling it moved the recording defaults: {}.", put_back_text(&out));
        print_defaults("Recording defaults now", &read_defaults(&en));
    }
    if state != DEVICE_STATE_ACTIVE {
        return Err(by_hand(format!("the recording side is still {}", state_name(state))));
    }
    Ok(())
}

/// Waits at most `limit` for the device `id` to be in `want`; its state.
fn state_within(en: &IMMDeviceEnumerator, id: &str, want: DEVICE_STATE, limit: Duration) -> DEVICE_STATE {
    let wid = wide(id);
    let deadline = Instant::now() + limit;
    loop {
        let state = unsafe { en.GetDevice(PCWSTR(wid.as_ptr())).and_then(|d| d.GetState()) }.unwrap_or(DEVICE_STATE(0));
        if state == want || Instant::now() >= deadline {
            return state;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn print_defaults(title: &str, ids: &[Result<Option<String>, String>; 3]) {
    println!("{title}:");
    for (role, id) in ROLES.iter().zip(ids) {
        match id {
            Ok(Some(id)) => println!("  {role}: {id}"),
            Ok(None) => println!("  {role}: none"),
            Err(e) => println!("  {role}: cannot be read ({e})"),
        }
    }
}
