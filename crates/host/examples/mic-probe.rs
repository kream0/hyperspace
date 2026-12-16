//! Listens to the recording side of the virtual microphone, as any program
//! that records would, to check what the host plays into it. Prints the
//! PC's three recording defaults (device ids), then each second what was
//! heard: the level of each channel, how much of the second had sound, and
//! how many samples hit full scale. The sound itself stays in memory: only
//! levels and counts are printed.
//!
//! `--settings` only reads, and changes nothing. For both sides of the
//! device it prints the volume, mute, formats, the sound-effect entries and
//! the driver's own level controls. It prints no device ids.
//!
//! `--tone LIST` plays a steady 1 kHz test tone into the playback side of
//! the device, in the host's own format (one channel, 16-bit, 48 kHz), at
//! each peak level of LIST in turn (dBFS, for example `-30,-20,-12,-6`),
//! while listening to the recording side, and prints each second the gain
//! from one side to the other. `--left-only` plays it in two channels, on
//! the left one only. No tone is played when the recording side is set to
//! be heard on a playback device ("listen to this device").
//!
//!     cargo run --example mic-probe -- [--device NAME] [--seconds N] [--ids-only]
//!     cargo run --example mic-probe -- [--device NAME] --settings
//!     cargo run --example mic-probe -- [--device NAME] --tone LIST [--left-only]
//!
//! Windows only.

#[cfg(not(windows))]
fn main() {
    eprintln!("mic-probe: Windows only");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    if let Err(e) = probe::run() {
        eprintln!("mic-probe: {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod probe {
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    use hyperspace_proto::mic::{Level, SAMPLE_RATE};
    use windows::core::{IUnknown, Interface, BOOL, GUID, PWSTR};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_DeviceInterface_FriendlyName;
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        eCapture, eCommunications, eConsole, eMultimedia, eRender, Connector, EDataFlow, IAudioAutoGainControl,
        IAudioCaptureClient, IAudioClient, IAudioLoudness, IAudioMute, IAudioRenderClient, IAudioVolumeLevel,
        IDeviceTopology, IMMDevice, IMMDeviceEnumerator, IPart, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
        DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATE_DISABLED, DEVICE_STATE_NOTPRESENT, DEVICE_STATE_UNPLUGGED,
        WAVEFORMATEX, WAVE_FORMAT_PCM,
    };
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::System::Variant::{VT_BLOB, VT_BOOL, VT_CLSID, VT_EMPTY, VT_I4, VT_LPWSTR, VT_UI4};
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

    const NOT_FOUND: windows::core::HRESULT = windows::core::HRESULT(0x8007_0490_u32 as i32);

    /// The sound-effect entries of an endpoint (the FX keys).
    const FX: GUID = GUID::from_u128(0xd04e05a6_594b_4fb6_a80d_01af5eed7d1d);
    /// "Disable all enhancements" of an endpoint: 1 means its sound effects
    /// are off.
    const DISABLE_SYSFX: PROPERTYKEY =
        PROPERTYKEY { fmtid: GUID::from_u128(0x1da5d803_d492_4edd_8c23_e0c0ffee7f0e), pid: 5 };
    /// The format the audio engine runs the device at.
    const DEVICE_FORMAT: PROPERTYKEY =
        PROPERTYKEY { fmtid: GUID::from_u128(0xf19f064d_082c_4e27_bc73_6882a1bb8e4c), pid: 0 };
    /// "Listen to this device": entry 1 is whether a recording device is
    /// played on a playback device. Entry 0 says which one; it is never
    /// printed.
    const LISTEN: PROPERTYKEY =
        PROPERTYKEY { fmtid: GUID::from_u128(0x24dbb0fc_9311_4b3d_9cf0_18ff155639d4), pid: 1 };

    pub fn run() -> Result<(), String> {
        let mut device = "Steam Streaming Microphone".to_string();
        let mut seconds = 10u32;
        let mut ids_only = false;
        let mut settings_only = false;
        let mut levels: Option<Vec<f64>> = None;
        let mut left_only = false;
        let mut args = std::env::args().skip(1);
        while let Some(a) = args.next() {
            match a.as_str() {
                "--device" => device = args.next().ok_or("--device needs a name")?,
                "--seconds" => {
                    seconds = args.next().and_then(|s| s.parse().ok()).ok_or("--seconds needs a number")?;
                }
                "--ids-only" => ids_only = true,
                "--settings" => settings_only = true,
                "--tone" => levels = Some(parse_levels(&args.next().ok_or("--tone needs a list of levels")?)?),
                "--left-only" => left_only = true,
                other => return Err(format!("unknown option '{other}'")),
            }
        }
        if left_only && levels.is_none() {
            return Err("--left-only goes with --tone".into());
        }
        if settings_only && levels.is_some() {
            return Err("--settings and --tone are run one at a time".into());
        }
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().map_err(|e| e.to_string())?;
        let en: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None::<&IUnknown>, CLSCTX_ALL) }.map_err(|e| e.to_string())?;
        if settings_only {
            return settings(&en, &device);
        }
        if let Some(levels) = levels {
            let out = only_one(&en, eRender, &device, "playback side")?;
            let mic = only_one(&en, eCapture, &device, "recording side")?;
            if listened(&mic)? {
                return Err("the recording side is set to be heard on a playback device: no tone played".into());
            }
            let plan = Plan { levels, left_only };
            let layout = if left_only { "two channels, left only" } else { "one channel" };
            println!("tone: 1 kHz, {layout}, 16-bit, 48000 Hz; {} s", plan.seconds());
            return listen(&mic, plan.seconds(), Some((&out, plan)));
        }
        let mic = find(&en, &device)?;
        let ours = mic.as_ref().map(|(_, id)| id.clone());
        println!("recording defaults:");
        for (role, r) in [("console", eConsole), ("multimedia", eMultimedia), ("communications", eCommunications)] {
            let id = match unsafe { en.GetDefaultAudioEndpoint(eCapture, r) } {
                Ok(d) => id_of(&d)?,
                Err(e) if e.code() == NOT_FOUND => "none".into(),
                Err(e) => format!("cannot be read ({e})"),
            };
            let mark = if ours.as_deref() == Some(id.as_str()) { " (the virtual microphone)" } else { "" };
            println!("  {role}: {id}{mark}");
        }
        if ids_only {
            return Ok(());
        }
        let (dev, _) = mic.ok_or_else(|| format!("no enabled recording device named '{device}'"))?;
        listen(&dev, seconds, None)
    }

    fn parse_levels(list: &str) -> Result<Vec<f64>, String> {
        let levels = list
            .split(',')
            .map(|s| s.trim().parse::<f64>().ok().filter(|l| (-60.0..=0.0).contains(l)))
            .collect::<Option<Vec<f64>>>()
            .ok_or("--tone takes peak levels in dBFS from -60 to 0, separated by commas")?;
        if levels.is_empty() || levels.len() > 8 {
            return Err("--tone takes one to eight levels".into());
        }
        Ok(levels)
    }

    fn hr<T>(r: windows::core::Result<T>) -> Result<T, String> {
        r.map_err(|e| e.to_string())
    }

    /// The enabled recording side of the device named `name`, and its id.
    fn find(en: &IMMDeviceEnumerator, name: &str) -> Result<Option<(IMMDevice, String)>, String> {
        let all = unsafe { en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) }.map_err(|e| e.to_string())?;
        for i in 0..unsafe { all.GetCount() }.map_err(|e| e.to_string())? {
            let dev = unsafe { all.Item(i) }.map_err(|e| e.to_string())?;
            if adapter_name(&dev).is_some_and(|n| n.eq_ignore_ascii_case(name)) {
                let id = id_of(&dev)?;
                return Ok(Some((dev, id)));
            }
        }
        Ok(None)
    }

    /// Every side of the device named `name` going one way, enabled or
    /// not, as the host looks for it.
    fn sides(en: &IMMDeviceEnumerator, flow: EDataFlow, name: &str) -> Result<Vec<IMMDevice>, String> {
        let mask = DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_DISABLED.0 | DEVICE_STATE_UNPLUGGED.0);
        let all = hr(unsafe { en.EnumAudioEndpoints(flow, mask) })?;
        let mut found = Vec::new();
        for i in 0..hr(unsafe { all.GetCount() })? {
            let dev = hr(unsafe { all.Item(i) })?;
            if adapter_name(&dev).is_some_and(|n| n.eq_ignore_ascii_case(name)) {
                found.push(dev);
            }
        }
        Ok(found)
    }

    /// The one enabled side going `flow`; more than one is refused rather
    /// than guessed.
    fn only_one(en: &IMMDeviceEnumerator, flow: EDataFlow, name: &str, side: &str) -> Result<IMMDevice, String> {
        let mut found = sides(en, flow, name)?;
        if found.len() != 1 {
            return Err(format!("{} {side}s named '{name}', one expected", found.len()));
        }
        let dev = found.remove(0);
        if hr(unsafe { dev.GetState() })? != DEVICE_STATE_ACTIVE {
            return Err(format!("the {side} is {}", state_text(&dev)));
        }
        Ok(dev)
    }

    fn id_of(dev: &IMMDevice) -> Result<String, String> {
        unsafe {
            let p = dev.GetId().map_err(|e| e.to_string())?;
            let id = p.to_string().map_err(|e| e.to_string());
            CoTaskMemFree(Some(p.0 as *const _));
            id
        }
    }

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

    fn state_text(dev: &IMMDevice) -> String {
        match unsafe { dev.GetState() } {
            Ok(s) if s == DEVICE_STATE_ACTIVE => "enabled".into(),
            Ok(s) if s == DEVICE_STATE_DISABLED => "disabled".into(),
            Ok(s) if s == DEVICE_STATE_NOTPRESENT => "not present".into(),
            Ok(s) if s == DEVICE_STATE_UNPLUGGED => "unplugged".into(),
            Ok(s) => format!("in state {}", s.0),
            Err(e) => format!("in a state that cannot be read ({e})"),
        }
    }

    /// Prints what can be read of both sides of the device, changing
    /// nothing. A value that cannot be read says so; the rest still prints.
    fn settings(en: &IMMDeviceEnumerator, name: &str) -> Result<(), String> {
        for (flow, side) in [(eRender, "playback side"), (eCapture, "recording side")] {
            let found = sides(en, flow, name)?;
            if found.len() != 1 {
                println!("{side}: {} named '{name}', one expected; not read", found.len());
                continue;
            }
            let dev = &found[0];
            println!("{side}: {}", state_text(dev));
            volume(dev);
            formats(dev);
            effects(dev, flow == eCapture);
            controls(dev);
        }
        Ok(())
    }

    fn shown<T>(r: windows::core::Result<T>, f: impl FnOnce(T) -> String) -> String {
        match r {
            Ok(v) => f(v),
            Err(e) => format!("cannot be read ({e})"),
        }
    }

    fn on_off(b: BOOL) -> String {
        if b.as_bool() { "on" } else { "off" }.into()
    }

    fn volume(dev: &IMMDevice) {
        let v: IAudioEndpointVolume = match unsafe { dev.Activate(CLSCTX_ALL, None) } {
            Ok(v) => v,
            Err(e) => {
                println!("  volume: cannot be read ({e})");
                return;
            }
        };
        unsafe {
            let scalar = shown(v.GetMasterVolumeLevelScalar(), |s| format!("{:.1} %", s * 100.0));
            let db = shown(v.GetMasterVolumeLevel(), |d| format!("{d:+.2} dB"));
            let (mut min, mut max, mut step) = (0f32, 0f32, 0f32);
            let range = shown(v.GetVolumeRange(&mut min, &mut max, &mut step), |()| {
                format!("{min:+.2} to {max:+.2} dB in steps of {step:.2} dB")
            });
            println!("  volume: {scalar} = {db} (range {range}); mute {}", shown(v.GetMute(), on_off));
            let driver = shown(v.QueryHardwareSupport(), |bits| {
                let parts: Vec<&str> = [(1, "volume"), (2, "mute"), (4, "meter")]
                    .into_iter()
                    .filter(|(bit, _)| bits & bit != 0)
                    .map(|(_, name)| name)
                    .collect();
                if parts.is_empty() {
                    "nothing (Windows applies volume and mute itself)".into()
                } else {
                    parts.join(", ")
                }
            });
            println!("  done by the driver: {driver}");
            match v.GetChannelCount() {
                Ok(n) => {
                    for i in 0..n {
                        let s = shown(v.GetChannelVolumeLevelScalar(i), |s| format!("{:.1} %", s * 100.0));
                        let d = shown(v.GetChannelVolumeLevel(i), |d| format!("{d:+.2} dB"));
                        println!("  channel {}: {s} = {d}", i + 1);
                    }
                }
                Err(e) => println!("  channels: cannot be read ({e})"),
            }
        }
    }

    /// A wave format, from its bytes (a WAVEFORMATEX, maybe extensible).
    fn describe(b: &[u8]) -> String {
        if b.len() < 16 {
            return format!("{} bytes, too short to read", b.len());
        }
        let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let (tag, channels, rate, bits) = (u16_at(0), u16_at(2), u32_at(4), u16_at(14));
        let mut kind = match tag {
            1 => "integer".to_string(),
            3 => "float".to_string(),
            t => format!("format tag 0x{t:04X}"),
        };
        let mut extra = String::new();
        if tag == 0xFFFE && b.len() >= 40 {
            kind = match u32_at(24) {
                1 => "integer".into(),
                3 => "float".into(),
                d => format!("sub-format {d}"),
            };
            extra = format!(", {} valid bits, channel mask 0x{:X}", u16_at(18), u32_at(20));
        }
        format!("{channels} channels, {bits}-bit {kind}, {rate} Hz{extra}")
    }

    fn formats(dev: &IMMDevice) {
        let device = match unsafe { dev.OpenPropertyStore(STGM_READ) } {
            Ok(store) => with_prop(&store, &DEVICE_FORMAT, |v| unsafe {
                let u = &v.Anonymous.Anonymous;
                if u.vt == VT_BLOB && !u.Anonymous.blob.pBlobData.is_null() {
                    let blob = &u.Anonymous.blob;
                    describe(std::slice::from_raw_parts(blob.pBlobData, blob.cbSize as usize))
                } else {
                    value_text(v)
                }
            })
            .unwrap_or_else(|e| format!("cannot be read ({e})")),
            Err(e) => format!("cannot be read ({e})"),
        };
        println!("  device format: {device}");
        let mix = match unsafe { dev.Activate::<IAudioClient>(CLSCTX_ALL, None) } {
            Ok(client) => match unsafe { client.GetMixFormat() } {
                Ok(p) => unsafe {
                    // A packed struct: its fields are copied out, not borrowed.
                    let extra = p.read_unaligned().cbSize as usize;
                    let text = describe(std::slice::from_raw_parts(p.cast::<u8>(), 18 + extra));
                    CoTaskMemFree(Some(p as *const _));
                    text
                },
                Err(e) => format!("cannot be read ({e})"),
            },
            Err(e) => format!("cannot be read ({e})"),
        };
        println!("  mix format: {mix}");
    }

    fn with_prop<R>(store: &IPropertyStore, key: &PROPERTYKEY, f: impl FnOnce(&PROPVARIANT) -> R) -> Result<R, String> {
        unsafe {
            let mut v = hr(store.GetValue(key))?;
            let r = f(&v);
            let _ = PropVariantClear(&mut v);
            Ok(r)
        }
    }

    /// A property value in words.
    unsafe fn value_text(v: &PROPVARIANT) -> String {
        let vt = v.Anonymous.Anonymous.vt;
        let u = &v.Anonymous.Anonymous.Anonymous;
        match vt {
            VT_EMPTY => "not set".into(),
            VT_UI4 => u.ulVal.to_string(),
            VT_I4 => u.lVal.to_string(),
            VT_BOOL => if u.boolVal.0 != 0 { "on" } else { "off" }.into(),
            VT_CLSID if !u.puuid.is_null() => format!("{{{:?}}}", *u.puuid),
            VT_LPWSTR => u.pwszVal.to_string().unwrap_or_else(|_| "unreadable text".into()),
            VT_BLOB => format!("{} bytes", u.blob.cbSize),
            other => format!("a value of type {}", other.0),
        }
    }

    fn fx_name(pid: u32) -> &'static str {
        match pid {
            0 => "association",
            1 => "pre-mix effect",
            2 => "post-mix effect",
            3 => "settings page",
            4 => "name",
            5 => "stream effect",
            6 => "mode effect",
            7 => "endpoint effect",
            8..=10 => "keyword effect",
            11 | 12 => "offload effect",
            21..=33 => "effect pack detail",
            _ => "other",
        }
    }

    /// "Disable all enhancements", the sound-effect entries, and for the
    /// recording side whether it is played on a playback device.
    fn effects(dev: &IMMDevice, recording: bool) {
        let store = match unsafe { dev.OpenPropertyStore(STGM_READ) } {
            Ok(s) => s,
            Err(e) => {
                println!("  sound effects: cannot be read ({e})");
                return;
            }
        };
        let sysfx = with_prop(&store, &DISABLE_SYSFX, |v| unsafe { value_text(v) })
            .unwrap_or_else(|e| format!("cannot be read ({e})"));
        println!("  disable all enhancements (1 = effects off): {sysfx}");
        let count = unsafe { store.GetCount() }.unwrap_or(0);
        let mut fx = 0;
        for i in 0..count {
            let mut key = PROPERTYKEY::default();
            if unsafe { store.GetAt(i, &mut key) }.is_err() {
                continue;
            }
            if key.fmtid == FX {
                fx += 1;
                let text = with_prop(&store, &key, |v| unsafe { value_text(v) })
                    .unwrap_or_else(|e| format!("cannot be read ({e})"));
                println!("  sound-effect entry {} ({}): {text}", key.pid, fx_name(key.pid));
            } else if key.fmtid == LISTEN.fmtid {
                // Entry 0 names a device: only switches and numbers print.
                let text = with_prop(&store, &key, |v| unsafe {
                    match v.Anonymous.Anonymous.vt {
                        VT_EMPTY | VT_BOOL | VT_UI4 | VT_I4 => value_text(v),
                        _ => "a value (not printed)".into(),
                    }
                })
                .unwrap_or_else(|e| format!("cannot be read ({e})"));
                println!("  listen entry {}: {text}", key.pid);
            }
        }
        println!("  {count} entries in the device's own store, {fx} of them sound-effect entries");
        if recording {
            let listen = match listened(dev) {
                Ok(true) => "on".into(),
                Ok(false) => "off".into(),
                Err(e) => format!("cannot be read ({e})"),
            };
            println!("  listen to this device: {listen}");
        }
    }

    /// Whether the recording side `dev` is played on a playback device:
    /// the "listen" switch, or any other switch of that group, on.
    fn listened(dev: &IMMDevice) -> Result<bool, String> {
        let store = hr(unsafe { dev.OpenPropertyStore(STGM_READ) })?;
        let on = |v: &PROPVARIANT| unsafe {
            v.Anonymous.Anonymous.vt == VT_BOOL && v.Anonymous.Anonymous.Anonymous.boolVal.0 != 0
        };
        if with_prop(&store, &LISTEN, on)? {
            return Ok(true);
        }
        for i in 0..hr(unsafe { store.GetCount() })? {
            let mut key = PROPERTYKEY::default();
            hr(unsafe { store.GetAt(i, &mut key) })?;
            if key.fmtid == LISTEN.fmtid && with_prop(&store, &key, on)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn text_of(r: windows::core::Result<PWSTR>) -> Option<String> {
        let p = r.ok()?;
        let s = unsafe { p.to_string() }.ok();
        unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
        s
    }

    fn control<T: Interface>(part: &IPart) -> Option<T> {
        let mut p = std::ptr::null_mut();
        unsafe { part.Activate(CLSCTX_ALL.0, &T::IID, Some(&mut p)) }.ok()?;
        (!p.is_null()).then(|| unsafe { T::from_raw(p) })
    }

    /// The driver's own controls on the way to and from the endpoint, both
    /// directions walked: automatic gain, levels, mute, loudness. Part names
    /// only.
    fn controls(dev: &IMMDevice) {
        let topology: IDeviceTopology = match unsafe { dev.Activate(CLSCTX_ALL, None) } {
            Ok(t) => t,
            Err(e) => {
                println!("  driver controls: cannot be read ({e})");
                return;
            }
        };
        let start = unsafe { topology.GetConnector(0).and_then(|c| c.GetConnectedTo()).and_then(|c| c.cast::<IPart>()) };
        let start = match start {
            Ok(p) => p,
            Err(e) => {
                println!("  driver controls: none reachable ({e})");
                return;
            }
        };
        let mut seen = HashSet::new();
        let mut todo = vec![start];
        let mut parts = 0;
        while let Some(part) = todo.pop() {
            let Some(id) = text_of(unsafe { part.GetGlobalId() }) else { continue };
            if !seen.insert(id) {
                continue;
            }
            parts += 1;
            if parts > 64 {
                println!("  driver controls: stopped after 64 parts");
                break;
            }
            let name = text_of(unsafe { part.GetName() }).unwrap_or_default();
            let kind = match unsafe { part.GetPartType() } {
                Ok(t) if t == Connector => "connector",
                Ok(_) => "unit",
                Err(_) => "part",
            };
            let mut found = Vec::new();
            if let Some(c) = control::<IAudioAutoGainControl>(&part) {
                found.push(format!("automatic gain {}", shown(unsafe { c.GetEnabled() }, on_off)));
            }
            if let Some(c) = control::<IAudioVolumeLevel>(&part) {
                let n = unsafe { c.GetChannelCount() }.unwrap_or(0);
                for i in 0..n {
                    let (mut min, mut max, mut step) = (0f32, 0f32, 0f32);
                    let range = shown(unsafe { c.GetLevelRange(i, &mut min, &mut max, &mut step) }, |()| {
                        format!("{min:+.2} to {max:+.2} dB in steps of {step:.2} dB")
                    });
                    let level = shown(unsafe { c.GetLevel(i) }, |d| format!("{d:+.2} dB"));
                    found.push(format!("level channel {}: {level} (range {range})", i + 1));
                }
            }
            if let Some(c) = control::<IAudioMute>(&part) {
                found.push(format!("mute {}", shown(unsafe { c.GetMute() }, on_off)));
            }
            if let Some(c) = control::<IAudioLoudness>(&part) {
                found.push(format!("loudness {}", shown(unsafe { c.GetEnabled() }, on_off)));
            }
            let what = if found.is_empty() { "no level control".to_string() } else { found.join("; ") };
            println!("  driver {kind} '{name}': {what}");
            for next in unsafe { [part.EnumPartsIncoming(), part.EnumPartsOutgoing()] }.into_iter().flatten() {
                for i in 0..unsafe { next.GetCount() }.unwrap_or(0) {
                    if let Ok(p) = unsafe { next.GetPart(i) } {
                        todo.push(p);
                    }
                }
            }
        }
    }

    /// Seconds of silence before the first level, of each level, and of
    /// silence after the last: long enough to see whether sound lingers.
    const LEAD: u32 = 2;
    const STEP: u32 = 4;
    const TAIL: u32 = 10;
    /// The test tone, 1 kHz: exactly 48 samples a cycle at 48 kHz.
    const CYCLE: u64 = 48;

    /// What the test tone plays, and when.
    struct Plan {
        /// Peak levels in dBFS, each played for STEP seconds.
        levels: Vec<f64>,
        /// Two channels, sound on the left only.
        left_only: bool,
    }

    impl Plan {
        fn seconds(&self) -> u32 {
            LEAD + STEP * self.levels.len() as u32 + TAIL
        }

        /// The level playing from `t` seconds after the start, if any.
        fn level_at(&self, t: u32) -> Option<f64> {
            let i = t.checked_sub(LEAD)? / STEP;
            self.levels.get(i as usize).copied()
        }

        /// One sample of the tone, `frame` frames after the start.
        fn sample(&self, frame: u64) -> i16 {
            let Some(level) = self.level_at((frame / u64::from(SAMPLE_RATE)) as u32) else { return 0 };
            let amplitude = f64::from(i16::MAX) * 10f64.powf(level / 20.0);
            let phase = (frame % CYCLE) as f64 / CYCLE as f64 * std::f64::consts::TAU;
            (amplitude * phase.sin()).round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
        }

        /// What played in second `s` (the one ending `s` seconds after the
        /// start), and whether the sound was still changing in it: the
        /// first second of each part, where the change and the way through
        /// Windows fall.
        fn second(&self, s: u32) -> (Option<f64>, bool) {
            let t = s - 1;
            let level = self.level_at(t);
            let changing = t == 0 || t == LEAD || (t > LEAD && (t - LEAD).is_multiple_of(STEP));
            (level, changing)
        }
    }

    /// The test tone, playing into the playback side; stopped when dropped.
    struct Tone {
        client: IAudioClient,
        render: IAudioRenderClient,
        size: u32,
        channels: usize,
        written: u64,
        plan: Plan,
    }

    impl Tone {
        /// Opens the playback side in the host's format (or two channels
        /// for `left_only`), fills it and starts it.
        fn start(dev: &IMMDevice, plan: Plan) -> Result<Tone, String> {
            let channels: u16 = if plan.left_only { 2 } else { 1 };
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: channels,
                nSamplesPerSec: SAMPLE_RATE,
                nAvgBytesPerSec: SAMPLE_RATE * 2 * u32::from(channels),
                nBlockAlign: 2 * channels,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            unsafe {
                let client: IAudioClient = hr(dev.Activate(CLSCTX_ALL, None))?;
                hr(client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    2_000_000,
                    0,
                    &format,
                    None,
                ))?;
                let size = hr(client.GetBufferSize())?;
                let render: IAudioRenderClient = hr(client.GetService())?;
                let mut tone = Tone { client, render, size, channels: usize::from(channels), written: 0, plan };
                tone.top_up()?;
                hr(tone.client.Start())?;
                Ok(tone)
            }
        }

        /// Fills what the playback buffer has room for.
        fn top_up(&mut self) -> Result<(), String> {
            let padding = hr(unsafe { self.client.GetCurrentPadding() })?;
            let free = self.size.saturating_sub(padding);
            if free == 0 {
                return Ok(());
            }
            let data = hr(unsafe { self.render.GetBuffer(free) })?;
            let out = unsafe { std::slice::from_raw_parts_mut(data.cast::<i16>(), free as usize * self.channels) };
            for (k, frame) in out.chunks_exact_mut(self.channels).enumerate() {
                frame.fill(0);
                frame[0] = self.plan.sample(self.written + k as u64);
            }
            hr(unsafe { self.render.ReleaseBuffer(free, 0) })?;
            self.written += u64::from(free);
            Ok(())
        }
    }

    impl Drop for Tone {
        fn drop(&mut self) {
            let _ = unsafe { self.client.Stop() };
        }
    }

    /// A tenth of a second at 48 kHz, in frames.
    const TENTH: usize = SAMPLE_RATE as usize / 10;

    /// Records for `seconds`, printing each second: the level of each of
    /// the two channels, in how many tenths of the second there was sound,
    /// the level while there was, and how many samples hit full scale.
    /// Two channels, so that Windows mixing them into one cannot change
    /// the level read. With `play`, the test tone plays into the playback
    /// side meanwhile, and each steady second also prints the gain.
    fn listen(dev: &IMMDevice, seconds: u32, play: Option<(&IMMDevice, Plan)>) -> Result<(), String> {
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let (client, capture) = unsafe {
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(|e| e.to_string())?;
            if let Ok(mix) = client.GetMixFormat() {
                // A packed struct: its fields are copied out, not borrowed.
                let m = mix.read_unaligned();
                let (channels, bits, rate) = (m.nChannels, m.wBitsPerSample, m.nSamplesPerSec);
                println!("the device's own format: {channels} channels, {bits}-bit, {rate} Hz");
                CoTaskMemFree(Some(mix as *const _));
            }
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    10_000_000,
                    0,
                    &format,
                    None,
                )
                .map_err(|e| e.to_string())?;
            let capture: IAudioCaptureClient = client.GetService().map_err(|e| e.to_string())?;
            client.Start().map_err(|e| e.to_string())?;
            (client, capture)
        };
        let mut tone = match play {
            Some((out, plan)) => match Tone::start(out, plan) {
                Ok(t) => Some(t),
                Err(e) => {
                    let _ = unsafe { client.Stop() };
                    return Err(format!("the tone cannot play: {e}"));
                }
            },
            None => None,
        };
        let mut gains: Vec<(f64, Vec<f64>)> = Vec::new();
        let started = Instant::now();
        let mut sec = Second::default();
        let mut tenth: Vec<[i16; 2]> = Vec::with_capacity(TENTH);
        let mut second = 1;
        while second <= seconds {
            std::thread::sleep(Duration::from_millis(10));
            if let Some(t) = tone.as_mut() {
                t.top_up()?;
            }
            loop {
                let next = unsafe { capture.GetNextPacketSize() }.map_err(|e| e.to_string())?;
                if next == 0 {
                    break;
                }
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }.map_err(|e| e.to_string())?;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                let samples: &[i16] = if silent {
                    &[]
                } else {
                    unsafe { std::slice::from_raw_parts(data.cast::<i16>(), frames as usize * 2) }
                };
                for i in 0..frames as usize {
                    let frame = if silent { [0, 0] } else { [samples[2 * i], samples[2 * i + 1]] };
                    sec.add(frame);
                    tenth.push(frame);
                    if tenth.len() == TENTH {
                        sec.end_tenth(&tenth);
                        tenth.clear();
                    }
                }
                unsafe { capture.ReleaseBuffer(frames) }.map_err(|e| e.to_string())?;
            }
            if started.elapsed() >= Duration::from_secs(u64::from(second)) {
                match &tone {
                    None => println!("{second:>3} s: {sec}"),
                    Some(t) => {
                        let (level, changing) = t.plan.second(second);
                        let what = match level {
                            Some(l) => format!("tone {l:.0} dBFS"),
                            None => "silence".into(),
                        };
                        let mark = if changing { " (changing)" } else { "" };
                        let mut line = format!("{second:>3} s, {what}{mark}: {sec}");
                        if let (Some(l), false) = (level, changing) {
                            // A sine's RMS is 3.01 dB under its peak.
                            let gain = |c: &Level| c.rms_dbfs().map(|db| db - (l - 3.0103));
                            let [left, right] = &sec.channel;
                            if let (Some(gl), Some(gr)) = (gain(left), gain(right)) {
                                line += &format!("; gain {gl:+.2} dB left, {gr:+.2} dB right");
                                match gains.iter_mut().find(|(x, _)| *x == l) {
                                    Some((_, g)) => g.push(gl),
                                    None => gains.push((l, vec![gl])),
                                }
                            }
                        }
                        println!("{line}");
                    }
                }
                sec = Second::default();
                second += 1;
            }
        }
        drop(tone);
        let _ = unsafe { client.Stop() };
        for (level, g) in &gains {
            let (lo, hi) = g.iter().fold((f64::MAX, f64::MIN), |(lo, hi), &x| (lo.min(x), hi.max(x)));
            println!("gain at {level:.0} dBFS: {lo:+.2} to {hi:+.2} dB over {} steady seconds", g.len());
        }
        Ok(())
    }

    /// What one second of recording adds up to.
    #[derive(Default)]
    struct Second {
        channel: [Level; 2],
        /// Both channels, only the tenths that had sound in them.
        sound: Level,
        tenths: u32,
        sounding: u32,
        full_scale: u64,
    }

    impl Second {
        fn add(&mut self, frame: [i16; 2]) {
            for (level, s) in self.channel.iter_mut().zip(frame) {
                level.add(s);
                if s == i16::MAX || s == i16::MIN {
                    self.full_scale += 1;
                }
            }
        }

        /// A tenth with sound in it: louder than -50 dBFS.
        fn end_tenth(&mut self, tenth: &[[i16; 2]]) {
            let mut level = Level::default();
            tenth.iter().flatten().for_each(|&s| level.add(s));
            self.tenths += 1;
            if level.rms_dbfs().is_some_and(|db| db > -50.0) {
                self.sounding += 1;
                tenth.iter().flatten().for_each(|&s| self.sound.add(s));
            }
        }
    }

    impl std::fmt::Display for Second {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let [left, right] = &self.channel;
            write!(f, "left {left}; right {right}; sound in {} of {} tenths", self.sounding, self.tenths)?;
            if self.sounding > 0 {
                write!(f, " ({} while sound)", self.sound)?;
            }
            write!(f, "; {} samples at full scale ({} frames)", self.full_scale, left.samples())
        }
    }
}
