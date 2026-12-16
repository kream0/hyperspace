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
//!
//! The server loop never waits for Windows. Every question about the sound
//! devices and the recording defaults goes to one thread ([`com`]), which
//! answers them in the order they were asked: a put-back never overtakes
//! the switch it undoes. The playback opens on a thread of its own.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, OnceLock, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hyperspace_proto::log;
use hyperspace_proto::mic::SAMPLE_RATE;
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_DeviceInterface_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, EDataFlow, ERole, IAudioClient, IAudioRenderClient,
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATE_DISABLED,
    DEVICE_STATE_UNPLUGGED, WAVEFORMATEX, WAVE_FORMAT_PCM,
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
use crate::mic::{
    self, put_back_text, Answer, Asked, Device, Options, Outcome, Play, Setting, Switched, Worker, DEFAULTS_FILE, ROLES,
};

/// How long the host's start waits for Windows (a leftover put back, the
/// first look at the sound devices) before it goes on without the answer;
/// and how long its end waits for the last put-back.
const LIMIT: Duration = Duration::from_secs(5);
/// The same when the host is ending on a panic: it must end soon.
const PANIC_LIMIT: Duration = Duration::from_millis(900);
/// Playback threads alive at once at most: one playing, and one that was
/// told to stop and has not yet (a sound service that hangs holds them).
const PLAYBACKS: usize = 2;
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

static COM: OnceLock<Worker> = OnceLock::new();

/// The thread that asks Windows about the sound devices and the recording
/// defaults, one question at a time, in the order asked. A sound service
/// that hangs holds this one thread, never the session, and starts no
/// other.
fn com() -> &'static Worker {
    COM.get_or_init(|| Worker::start("mic-com", Com::new))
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

/// The side of the device named `name` (any case) that flows `flow`.
/// Devices Windows only remembers (no longer present) are not looked at.
/// Several of that name is an error: playing into, or enabling, the wrong
/// one is worse than no microphone.
fn side(en: &IMMDeviceEnumerator, flow: EDataFlow, name: &str) -> Result<Option<Side>, String> {
    let want = name.to_lowercase();
    let present = DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_DISABLED.0 | DEVICE_STATE_UNPLUGGED.0);
    let all = unsafe { en.EnumAudioEndpoints(flow, present) }
        .map_err(|e| format!("the sound devices cannot be listed ({})", hr_str(&e)))?;
    let count = unsafe { all.GetCount() }.map_err(|e| format!("the sound devices cannot be listed ({})", hr_str(&e)))?;
    let mut found = None;
    let mut matches = 0;
    for i in 0..count {
        let Ok(dev) = (unsafe { all.Item(i) }) else { continue };
        if adapter_name(&dev).is_none_or(|n| n.to_lowercase() != want) {
            continue;
        }
        let (Ok(state), Ok(id)) = (unsafe { dev.GetState() }, device_id(&dev)) else { continue };
        matches += 1;
        found = Some(Side { id, state });
    }
    if matches > 1 {
        let which = if flow == eRender { "playback" } else { "recording" };
        return Err(format!(
            "{matches} {which} sides are named '{name}': which one is meant cannot be told, so none is used"
        ));
    }
    Ok(found)
}

/// The volume control of the device `id`.
fn endpoint_volume(en: &IMMDeviceEnumerator, id: &str) -> Result<IAudioEndpointVolume, String> {
    let wid = wide(id);
    unsafe { en.GetDevice(PCWSTR(wid.as_ptr())).and_then(|d| d.Activate(CLSCTX_ALL, None)) }
        .map_err(|e| format!("its volume cannot be reached ({})", hr_str(&e)))
}

fn read_volume(v: &IAudioEndpointVolume) -> Result<mic::Volume, String> {
    let scalar = unsafe { v.GetMasterVolumeLevelScalar() }.map_err(|e| hr_str(&e))?;
    let db = unsafe { v.GetMasterVolumeLevel() }.map_err(|e| hr_str(&e))?;
    Ok(mic::Volume { scalar, db })
}

/// `v`'s range in dB: lowest, highest.
fn volume_range(v: &IAudioEndpointVolume) -> Result<(f32, f32), String> {
    let (mut min, mut max, mut step) = (0f32, 0f32, 0f32);
    unsafe { v.GetVolumeRange(&mut min, &mut max, &mut step) }.map_err(|e| hr_str(&e))?;
    Ok((min, max))
}

/// Sets `v` to 0 dB ([`volume_range`] says whether it can), or back to a
/// slider's place.
fn set_volume(v: &IAudioEndpointVolume, level: mic::VolumeTo) -> Result<(), String> {
    match level {
        mic::VolumeTo::ZeroDb => unsafe { v.SetMasterVolumeLevel(0.0, std::ptr::null()) },
        mic::VolumeTo::Scalar(s) => unsafe { v.SetMasterVolumeLevelScalar(s, std::ptr::null()) },
    }
    .map_err(|e| {
        if e.code() == E_ACCESSDENIED {
            "Windows refused (it may take an administrator)".to_string()
        } else {
            hr_str(&e)
        }
    })
}

/// The line about the virtual microphone's volumes ([`mic::gain_line`]),
/// read only: None when together they leave the sound about as it is sent,
/// or cannot be read.
fn volume_line(render: &str, capture: &str) -> Option<String> {
    let en = enumerator().ok()?;
    let read = |id: &str| endpoint_volume(&en, id).and_then(|v| read_volume(&v)).ok();
    mic::gain_line(read(render)?, read(capture)?)
}

/// A switch whose defaults are not back yet.
struct Pending {
    file: PathBuf,
    rec: Switched,
}

/// The switch in force, if any: one at a time, as there is one session at
/// a time. Only the [`com`] thread changes it (and a panic, on its way out).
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
/// back on the way out all the same, after what the panic has to say: on a
/// thread of its own (the [`com`] thread may be the one that panicked, or
/// busy), waited for at most [`PANIC_LIMIT`].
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
            let Some(p) = p else { return };
            let (reply, mut answer) = Answer::pending();
            let spawned = std::thread::Builder::new().name("mic-restore".into()).spawn(move || {
                let _com = Com::new();
                let _ = reply.give(restore_now(p));
            });
            let said = match spawned.map(|_| answer.wait(PANIC_LIMIT)) {
                Ok(Asked::Answered(said)) => said,
                _ => "recording default not put back: no answer from Windows in time (the next start puts it back)"
                    .into(),
            };
            log!("mic: {said}");
        }));
    });
}

/// What the last look at the sound devices found.
#[derive(Clone)]
struct Looked {
    /// The ids of the playback side and the recording side, or why they
    /// cannot be used.
    ids: Result<(String, String), String>,
    /// What their volumes do to the sound, when it is worth a line (read
    /// only: the host never changes a volume).
    volumes: Option<String>,
}

/// The sound devices as last looked at, for the grant to read at once.
struct Devices {
    looked: Mutex<Option<Looked>>,
    /// A look is asked and not done: no other is asked meanwhile.
    looking: AtomicBool,
}

impl Devices {
    fn looked(&self) -> MutexGuard<'_, Option<Looked>> {
        self.looked.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Asks the [`com`] thread to look at the sound devices again, unless a
/// look is on its way already. The answer says when it is done.
fn look(devices: &Arc<Devices>, name: &str) -> Option<Answer<()>> {
    if devices.looking.swap(true, Ordering::SeqCst) {
        return None;
    }
    let (d, name) = (devices.clone(), name.to_string());
    let asked = com().query(
        move || {
            let ids = find(&name).and_then(|f| usable(&name, f));
            let volumes = ids.as_ref().ok().and_then(|(render, ours)| volume_line(render, ours));
            *d.looked() = Some(Looked { ids, volumes });
            d.looking.store(false, Ordering::SeqCst);
        },
        |()| {},
    );
    if asked.is_none() {
        devices.looking.store(false, Ordering::SeqCst);
    }
    asked
}

/// The microphone for `--mic auto` on Windows. The sound devices are
/// looked at once here, at the host's start, and looked at again (off the
/// server loop) each time a client is granted the microphone, for the next
/// one: the grant itself reads what was found, at once. A device gone since
/// the last look means a burst that cannot play, and one line that says so.
/// Volumes that make the sound louder or quieter than it is sent are said
/// once per start, at a grant.
pub fn setting(opts: &Options, config_dir: &Path) -> Setting {
    put_back_on_panic();
    let name = opts.device.clone();
    let switch = opts.switch_default;
    let file = config_dir.join(DEFAULTS_FILE);
    let devices = Arc::new(Devices { looked: Mutex::new(None), looking: AtomicBool::new(false) });
    let first = look(&devices, &name).map(|mut a| a.wait(LIMIT));
    if !matches!(first, Some(Asked::Answered(()))) {
        log!(
            "mic: no answer from Windows about its sound devices within {} s; asked again at each session",
            LIMIT.as_secs()
        );
    }
    let volumes_said = AtomicBool::new(false);
    Setting::On(Box::new(move || {
        let looked = devices.looked().clone();
        drop(look(&devices, &name));
        let looked = looked.ok_or_else(|| "Windows has not said yet what sound devices this PC has".to_string())?;
        let (render, ours) = looked.ids?;
        if let Some(line) = looked.volumes {
            if !volumes_said.swap(true, Ordering::SeqCst) {
                log!("{line}");
            }
        }
        Ok(Box::new(WinMic { name: name.clone(), render, ours, switch, file: file.clone() }) as Box<dyn Device>)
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

/// A playback asked to open has not answered yet: no other is started.
static OPENING: AtomicBool = AtomicBool::new(false);
/// Playback threads alive (see [`PLAYBACKS`]).
static PLAYING: AtomicUsize = AtomicUsize::new(0);

/// Clears its flag when dropped.
struct Clears(&'static AtomicBool);

impl Drop for Clears {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Counts one less when dropped.
struct CountsDown(&'static AtomicUsize);

impl Drop for CountsDown {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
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

    fn open(
        &mut self,
        play: Arc<Mutex<Play>>,
        stop: Arc<AtomicBool>,
    ) -> Result<(JoinHandle<()>, Answer<Result<(), String>>), String> {
        if OPENING.swap(true, Ordering::SeqCst) {
            return Err("the previous playback has not opened yet (Windows is slow to answer)".into());
        }
        let opening = Clears(&OPENING);
        if PLAYING.fetch_add(1, Ordering::SeqCst) >= PLAYBACKS {
            PLAYING.fetch_sub(1, Ordering::SeqCst);
            return Err(format!("{PLAYBACKS} earlier playbacks have not stopped yet (Windows is slow to answer)"));
        }
        let alive = CountsDown(&PLAYING);
        let id = self.render.clone();
        let (reply, answer) = Answer::pending();
        // Not started: the closure, with both marks, is dropped, and they
        // are cleared.
        let thread = std::thread::Builder::new()
            .name("mic-play".into())
            .spawn(move || {
                let _alive = alive;
                let _com = Com::new();
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                let opened = Render::open(&id);
                drop(opening);
                let render = match opened {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = reply.give(Err(open_error(&e)));
                        return;
                    }
                };
                if reply.give(Ok(())).is_err() {
                    // The session gave up on it meanwhile, and said so.
                    return;
                }
                match render.run(&play, &stop) {
                    Ok(()) => {}
                    Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => log!("mic: the virtual microphone went away"),
                    Err(e) => log!("mic: playback stopped: {}", hr_str(&e)),
                }
            })
            .map_err(|e| format!("the playback cannot start ({e})"))?;
        Ok((thread, answer))
    }

    fn switch_default(&mut self) -> Answer<Result<Option<String>, String>> {
        if !self.switch {
            return Answer::ready(Ok(None));
        }
        let (ours, file) = (self.ours.clone(), self.file.clone());
        let asked = Instant::now();
        com()
            .query(
                move || switch_now(&ours, &file, asked).map(Some),
                |late: Result<Option<String>, String>| match late {
                    Ok(Some(said)) | Err(said) => log!("mic: {said}"),
                    Ok(None) => {}
                },
            )
            .unwrap_or_else(|| {
                Answer::ready(Err(
                    "the recording default was not switched: Windows is still busy with earlier requests".into()
                ))
            })
    }

    fn restore_default(&mut self) -> Option<Answer<Option<String>>> {
        ask_restore()
    }
}

/// Asks the [`com`] thread to put back the switch in force, after whatever
/// was asked before. None: it is busy with earlier requests.
fn ask_restore() -> Option<Answer<Option<String>>> {
    com().query(
        || {
            let p = switched().take();
            p.map(restore_now)
        },
        |late: Option<String>| {
            if let Some(said) = late {
                log!("mic: {said}");
            }
        },
    )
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
            while free > 0 && !stop.load(Ordering::Relaxed) {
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
/// writing down what each was (in `file`, and in [`SWITCHED`]). On the
/// [`com`] thread; `asked` is when the session asked it.
fn switch_now(ours: &str, file: &Path, asked: Instant) -> Result<String, String> {
    let en = enumerator()?;
    let policy = policy_config()
        .map_err(|e| format!("the recording default cannot be switched on this Windows ({})", hr_str(&e)))?;
    let now = all_read(&read_defaults(&en)).map_err(|e| format!("the recording default could not be read ({e})"))?;
    let is_ours = |id: &Option<String>| id.as_deref() == Some(ours);
    // A switch kept from earlier (a put-back that failed, a leftover of an
    // earlier run) knows what came before the virtual microphone: never
    // write the virtual microphone down as what to go back to. One kept for
    // another device (another --mic-device) is put back first: there is
    // one file for both.
    let kept = switched().take();
    let earlier = match kept {
        Some(other) if other.rec.ours != ours => {
            let out = put_back_now(&other.rec);
            if out.contains(&Outcome::Failed) {
                keep(other);
                return Err(format!(
                    "the recording default was not switched: an earlier switch to another device is not back yet ({})",
                    put_back_text(&out)
                ));
            }
            let _ = std::fs::remove_file(&other.file);
            None
        }
        same => same,
    };
    let was = std::array::from_fn(|i| match &earlier {
        Some(p) if is_ours(&now[i]) => p.rec.was[i].clone(),
        _ => now[i].clone(),
    });
    let tries = earlier.as_ref().map_or(0, |p| p.rec.tries);
    let rec = Switched { ours: ours.to_string(), was, tries };
    if rec.was.iter().all(is_ours) {
        if let Some(p) = earlier {
            let _ = std::fs::remove_file(&p.file);
        }
        return Ok("the virtual microphone already is the recording default".into());
    }
    if let Err(e) = mic::write_down(file, &rec) {
        if let Some(p) = earlier {
            keep(p);
        }
        return Err(format!("the recording default was not switched: {DEFAULTS_FILE} cannot be written ({e})"));
    }
    *switched() = Some(Pending { file: file.to_path_buf(), rec: rec.clone() });
    for (i, cur) in now.iter().enumerate() {
        if is_ours(cur) {
            continue;
        }
        if let Err(e) = set_default(&policy, ours, ROLE[i]) {
            let mut why = format!("the recording default could not be switched ({}: {})", ROLES[i], hr_str(&e));
            let p = switched().take();
            if let Some(p) = p {
                why.push_str(&format!("; {}", restore_now(p)));
            }
            return Err(why);
        }
    }
    Ok(mic::switched_text(&rec, asked.elapsed().as_millis()))
}

/// Puts back what `rec` switched, where it is still the virtual microphone.
fn put_back_now(rec: &Switched) -> [Outcome; 3] {
    let (Ok(en), Ok(policy)) = (enumerator(), policy_config()) else {
        return [Outcome::Failed; 3];
    };
    let now = read_defaults(&en);
    mic::put_back(rec, &now, |i, id| set_default(&policy, id, ROLE[i]).is_ok())
}

/// Puts back `p`; the text that says how it went. What could not be put
/// back is kept, and its file left, for the next try.
fn restore_now(p: Pending) -> String {
    let out = put_back_now(&p.rec);
    let mut said = put_back_text(&out);
    if out.contains(&Outcome::Failed) {
        keep(p);
        said.push_str(" (tried again when the host exits, and at its next start)");
    } else {
        let _ = std::fs::remove_file(&p.file);
    }
    said
}

/// Called before the process ends: a recording default still switched (a
/// put-back that failed) gets one more try.
pub fn finish_restores() {
    finish_restores_within(LIMIT);
}

/// The same, within `limit` (closing the console leaves only seconds). It
/// is asked of the [`com`] thread after everything asked before it, so its
/// answer also says that a put-back the session's end asked is done.
pub fn finish_restores_within(limit: Duration) {
    // Never started: nothing was ever switched.
    let Some(worker) = COM.get() else { return };
    let asked = worker.query(
        || {
            let p = switched().take();
            p.map(restore_now)
        },
        |late: Option<String>| {
            if let Some(said) = late {
                log!("mic: {said}");
            }
        },
    );
    match asked.map(|mut a| a.wait(limit)) {
        Some(Asked::Answered(Some(said))) => log!("mic: {said}"),
        Some(Asked::Answered(None)) => {}
        _ => log!(
            "mic: no answer from Windows before the end; a recording default still switched, if any, \
             is put back at the next start"
        ),
    }
}

/// At the host's start: the defaults written down by an earlier run that
/// did not end cleanly are put back where they are still the virtual
/// microphone (see [`mic::put_back_leftover_in`]); what could not be is
/// kept, in its file and for this run's next put-back. One line says it;
/// nothing at all when there is no such file.
pub fn put_back_leftover(config_dir: &Path) {
    put_back_on_panic();
    let there = config_dir.join(DEFAULTS_FILE).exists();
    let dir = config_dir.to_path_buf();
    let asked = com().query(
        move || {
            let (line, rec) = mic::put_back_leftover_in(&dir, put_back_now)?;
            if let Some(rec) = rec {
                keep(Pending { file: dir.join(DEFAULTS_FILE), rec });
            }
            Some(line)
        },
        |late: Option<String>| {
            if let Some(line) = late {
                log!("{line}");
            }
        },
    );
    match asked.map(|mut a| a.wait(LIMIT)) {
        Some(Asked::Answered(Some(line))) => log!("{line}"),
        Some(Asked::Answered(None)) => {}
        _ if there => log!(
            "mic: {DEFAULTS_FILE} left by an earlier run: no answer from Windows within {} s; \
             put back when Windows answers",
            LIMIT.as_secs()
        ),
        _ => {}
    }
}

/// `--mic-setup`: shows both sides of the virtual microphone, enables its
/// recording side if it is disabled, and sets its two volumes to 0 dB so
/// apps hear the client's microphone as it is sent. The volumes found and
/// set are shown, with how to put them back; no other device is touched.
/// Starts no session, opens no socket, reads no key.
pub fn setup(name: &str) -> Result<(), String> {
    let _com = Com::new();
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
        println!("The recording side is enabled.");
    } else {
        enable(name, &capture)?;
    }
    let render = match found.render {
        Some(render) if render.state == DEVICE_STATE_ACTIVE => render,
        render => {
            println!("The volumes are left alone: the playback side is {}.", said(&render));
            return Ok(());
        }
    };
    let en = enumerator()?;
    let volumes = [&render.id, &capture.id].map(|id| endpoint_volume(&en, id));
    let (lines, done) = mic::volumes_to_zero(
        name,
        |i| volumes[i].as_ref().map_err(String::clone).and_then(read_volume),
        |i| volumes[i].as_ref().map_err(String::clone).and_then(volume_range),
        |i, level| volumes[i].as_ref().map_err(String::clone).and_then(|v| set_volume(v, level)),
    );
    for line in lines {
        println!("{line}");
    }
    done
}

/// Enables the recording side `capture` of `name`, which is not enabled.
/// The recording defaults are shown before and after, and put back if
/// enabling moved one.
fn enable(name: &str, capture: &Side) -> Result<(), String> {
    let by_hand = |why: String| {
        format!("{why}; enable it by hand: Sound settings > Recording > show disabled devices > right-click '{name}' > Enable")
    };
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
        let rec = Switched { ours: capture.id.clone(), was: before, tries: 0 };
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
