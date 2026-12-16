//! Listens to the recording side of the virtual microphone, as any program
//! that records would, to check what the host plays into it. Prints the
//! PC's three recording defaults (device ids), then each second what was
//! heard: the level of each channel, how much of the second had sound, and
//! how many samples hit full scale. The sound itself stays in memory: only
//! levels and counts are printed.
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

    /// A tenth of a second at 48 kHz, in frames.
    const TENTH: usize = SAMPLE_RATE as usize / 10;

    /// Records for `seconds`, printing each second: the level of each of
    /// the two channels, in how many tenths of the second there was sound,
    /// the level while there was, and how many samples hit full scale.
    /// Two channels, so that Windows mixing them into one cannot change
    /// the level read.
    fn listen(dev: &IMMDevice, seconds: u32) -> Result<(), String> {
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
        let started = Instant::now();
        let mut sec = Second::default();
        let mut tenth: Vec<[i16; 2]> = Vec::with_capacity(TENTH);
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
                println!("{second:>3} s: {sec}");
                sec = Second::default();
                second += 1;
            }
        }
        let _ = unsafe { client.Stop() };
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
