//! Listens to the recording side of the virtual microphone, as any program
//! that records would, to check what the host plays into it. Prints the
//! PC's three recording defaults (device ids), then the level heard each
//! second. The sound itself stays in memory: only levels are printed.
//!
//!     cargo run --example mic-probe -- [--device NAME] [--seconds N] [--ids-only]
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
    use std::time::{Duration, Instant};

    use hyperspace_proto::mic::{Level, SAMPLE_RATE};
    use windows::core::IUnknown;
    use windows::Win32::Devices::FunctionDiscovery::PKEY_DeviceInterface_FriendlyName;
    use windows::Win32::Media::Audio::{
        eCapture, eCommunications, eConsole, eMultimedia, IAudioCaptureClient, IAudioClient, IMMDevice,
        IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE,
        WAVEFORMATEX, WAVE_FORMAT_PCM,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;

    const NOT_FOUND: windows::core::HRESULT = windows::core::HRESULT(0x8007_0490_u32 as i32);

    pub fn run() -> Result<(), String> {
        let mut device = "Steam Streaming Microphone".to_string();
        let mut seconds = 10u32;
        let mut ids_only = false;
        let mut args = std::env::args().skip(1);
        while let Some(a) = args.next() {
            match a.as_str() {
                "--device" => device = args.next().ok_or("--device needs a name")?,
                "--seconds" => {
                    seconds = args.next().and_then(|s| s.parse().ok()).ok_or("--seconds needs a number")?;
                }
                "--ids-only" => ids_only = true,
                other => return Err(format!("unknown option '{other}'")),
            }
        }
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().map_err(|e| e.to_string())?;
        let en: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None::<&IUnknown>, CLSCTX_ALL) }.map_err(|e| e.to_string())?;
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
        listen(&dev, seconds)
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

    /// Records for `seconds`, printing each second's level.
    fn listen(dev: &IMMDevice, seconds: u32) -> Result<(), String> {
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * 2,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let (client, capture) = unsafe {
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(|e| e.to_string())?;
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
        let started = Instant::now();
        let mut level = Level::default();
        let mut second = 1;
        while second <= seconds {
            std::thread::sleep(Duration::from_millis(10));
            loop {
                let next = unsafe { capture.GetNextPacketSize() }.map_err(|e| e.to_string())?;
                if next == 0 {
                    break;
                }
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }.map_err(|e| e.to_string())?;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    (0..frames).for_each(|_| level.add(0));
                } else {
                    let samples = unsafe { std::slice::from_raw_parts(data.cast::<i16>(), frames as usize) };
                    samples.iter().for_each(|&s| level.add(s));
                }
                unsafe { capture.ReleaseBuffer(frames) }.map_err(|e| e.to_string())?;
            }
            if started.elapsed() >= Duration::from_secs(u64::from(second)) {
                println!("{second:>3} s: {level} ({} samples)", level.samples());
                level = Level::default();
                second += 1;
            }
        }
        let _ = unsafe { client.Stop() };
        Ok(())
    }
}
