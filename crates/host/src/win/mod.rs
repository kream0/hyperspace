//! Windows pipeline: Desktop Duplication -> (GPU colour convert) -> Media
//! Foundation encoder -> sink.

mod capture;
pub mod clipboard;
mod convert;
mod encoder;
pub mod input;
pub mod mic;
mod vdisplay;

use crate::pipeline::{choose_bitrate, Config, Control, EncoderPref, Sink, StreamInfo, StreamRequest};
use capture::{Acquired, Capture};
use convert::GpuConverter;
use encoder::{Encoder, EncoderParams};
use hyperspace_proto::clock::now_us;
use hyperspace_proto::{log, Codec};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::Media::timeBeginPeriod;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_CLOSE_EVENT};
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, SetPriorityClass, SetThreadPriority, HIGH_PRIORITY_CLASS, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};

pub(crate) fn hr_str(e: &windows::core::Error) -> String {
    let msg = e.message();
    if msg.is_empty() {
        format!("0x{:08X}", e.code().0 as u32)
    } else {
        format!("{} (0x{:08X})", msg.trim(), e.code().0 as u32)
    }
}

pub(crate) fn wide_to_string(w: &[u16]) -> String {
    let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..len])
}

/// One-time process configuration.
pub fn process_setup() {
    unsafe {
        // Physical pixels everywhere: capture size and input coordinates must agree.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // Stay responsive when a game is eating the CPU.
        let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
        // 1 ms scheduler granularity for accurate short waits.
        timeBeginPeriod(1);
        // Ctrl+C / closing the console: disconnect the client cleanly first.
        let _ = SetConsoleCtrlHandler(Some(console_handler), true);
    }
}

/// How long closing the console waits for serve()'s goodbyes. Windows ends
/// the process 5 s after a close event in any case.
const CLOSE_WAIT: Duration = Duration::from_secs(3);

unsafe extern "system" fn console_handler(ctrl_type: u32) -> windows::core::BOOL {
    crate::server::SHUTDOWN.store(true, Ordering::Relaxed);
    match ctrl_type {
        // The process dies as soon as this returns: wait until serve() has
        // sent BYE, released held keys, closed the relay link and withdrawn
        // the router's mappings.
        // A display mode still being put back (see vdisplay), then a
        // recording default the session's end could not put back (see mic),
        // get what is left of the same time.
        CTRL_CLOSE_EVENT => {
            let started = Instant::now();
            crate::wait_while(&crate::SERVING, CLOSE_WAIT);
            vdisplay::finish_restores_within(CLOSE_WAIT.saturating_sub(started.elapsed()));
            mic::finish_restores_within(CLOSE_WAIT.saturating_sub(started.elapsed()));
        }
        // Ctrl+C and Ctrl+Break: the process lives on and serve() returns
        // by itself. Logoff and shutdown are not waited for: Windows calls
        // this handler for them only in a console program that has not
        // loaded user32, and this one has (SetProcessDpiAwarenessContext
        // above comes from it). Should they come, they get this pause, as
        // every event did before.
        _ => std::thread::sleep(Duration::from_millis(400)),
    }
    true.into()
}

/// Called before the process ends: a display mode still being put back after
/// a virtual display was removed gets the time to finish, and a recording
/// default not put back yet gets one more try.
pub fn finish_restores() {
    vdisplay::finish_restores();
    mic::finish_restores();
}

/// COM (multithreaded apartment) + Media Foundation for the current thread.
struct MediaRuntime {
    mf: bool,
}

impl MediaRuntime {
    fn new(mf: bool) -> Result<MediaRuntime, String> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_err() {
                return Err(format!("CoInitializeEx: 0x{:08X}", hr.0 as u32));
            }
            if mf {
                MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| {
                    CoUninitialize();
                    format!("MFStartup: {} (is the Media Feature Pack installed?)", hr_str(&e))
                })?;
            }
        }
        Ok(MediaRuntime { mf })
    }
}

impl Drop for MediaRuntime {
    fn drop(&mut self) {
        unsafe {
            if self.mf {
                let _ = MFShutdown();
            }
            CoUninitialize();
        }
    }
}

pub fn list() -> Result<(), String> {
    process_setup();
    let _rt = MediaRuntime::new(true)?;
    println!("Displays:");
    for o in capture::enumerate_outputs()? {
        println!(
            "  {}: {} {}x{} @ {} Hz at ({}, {}){} on {}",
            o.index,
            o.name,
            o.rect.2,
            o.rect.3,
            o.refresh_hz,
            o.rect.0,
            o.rect.1,
            if o.primary { " [primary]" } else { "" },
            o.adapter_name
        );
    }
    println!("Encoders:");
    let encs = encoder::describe_encoders();
    if encs.is_empty() {
        println!("  none found");
    }
    for e in encs {
        println!("  {e}");
    }
    let (monitor, driver) = vdisplay::describe();
    println!("Monitor connected: {}", if monitor { "yes" } else { "no" });
    println!("Virtual display driver: {driver}");
    Ok(())
}

enum Outcome {
    Stopped,
    /// Display mode changed: rebuild the pipeline at the new size.
    ModeChanged,
    /// The hardware encoder path failed; retry in software.
    HardwareFailed(String),
    /// Rebuild the encoder (it cannot emit a keyframe on demand).
    Restart,
    /// The monitor went away or came back: capture another display.
    SwitchDisplay,
}

/// Software path: read the frame back and convert on the CPU.
struct CpuPath {
    staging: ID3D11Texture2D,
    nv12: Vec<u8>,
    valid: bool,
}

impl CpuPath {
    fn new(cap: &Capture) -> Result<CpuPath, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: cap.width,
            Height: cap.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex = None;
        unsafe { cap.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(|e| format!("staging texture: {}", hr_str(&e)))?;
        Ok(CpuPath { staging: tex.ok_or("no staging texture")?, nv12: Vec::new(), valid: false })
    }

    fn update(&mut self, cap: &Capture, target: &ID3D11Texture2D, w: u32, h: u32) -> Result<(), String> {
        unsafe {
            cap.context.CopyResource(&self.staging, target);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            cap.context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).map_err(|e| format!("Map: {}", hr_str(&e)))?;
            let pitch = map.RowPitch as usize;
            let src = std::slice::from_raw_parts(map.pData as *const u8, pitch * (cap.height as usize - 1) + cap.width as usize * 4);
            crate::yuv::bgra_to_nv12(src, pitch, w as usize, h as usize, &mut self.nv12);
            cap.context.Unmap(&self.staging, 0);
        }
        self.valid = true;
        Ok(())
    }
}

fn round_refresh(hz: u32) -> u32 {
    // 59.94 Hz and friends are reported truncated.
    if hz % 10 == 9 || hz % 24 == 23 {
        hz + 1
    } else {
        hz
    }
}

pub fn run(cfg: &Config, req: StreamRequest, ctl: Arc<Control>, sink: Arc<dyn Sink>) -> Result<(), String> {
    let _rt = MediaRuntime::new(true)?;
    unsafe {
        // Keep the display on while someone is watching it remotely.
        SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let result = (|| {
        // Declared before the capture so it is dropped after it: dropping it
        // removes the virtual display, on every way out of here.
        let mut displays = vdisplay::Displays::new(cfg.virtual_display);
        let Some(mut cap) = displays.open(cfg, &ctl.stop)? else {
            // Stopped before it had a display (a new client replaced it, or
            // it ended): nothing to say.
            return Ok(());
        };
        log_capture(&cap, &displays);
        let mut force_software = cfg.encoder == EncoderPref::Software;
        // Bitrate the client last asked for; survives encoder restarts.
        let mut bitrate_override = None;
        loop {
            match run_mode(cfg, req, &ctl, &sink, &mut cap, &mut displays, force_software, &mut bitrate_override)? {
                Outcome::Stopped => return Ok(()),
                Outcome::ModeChanged => log!("display mode changed to {}x{}: restarting encoder", cap.width, cap.height),
                Outcome::HardwareFailed(e) => {
                    if cfg.encoder == EncoderPref::Hardware || force_software {
                        return Err(e);
                    }
                    log!("hardware encoding failed ({e}); falling back to the software encoder");
                    force_software = true;
                    // Desktop Duplication only reports changes: start over so
                    // the new pipeline gets a full image even on a still desktop.
                    let _ = cap.reopen();
                }
                Outcome::Restart => {
                    let _ = cap.reopen();
                }
                Outcome::SwitchDisplay => {
                    let before = (cap.width, cap.height);
                    cap = match displays.switch(cfg, &ctl.stop, cap) {
                        Some(cap) => cap,
                        None => return Ok(()),
                    };
                    log_capture(&cap, &displays);
                    if (cap.width, cap.height) != before {
                        // Handled like a display mode change: the client gets a
                        // new keyframe at the new size.
                        log!("the picture changes size: {}x{} -> {}x{}", before.0, before.1, cap.width, cap.height);
                    }
                }
            }
        }
    })();
    unsafe {
        SetThreadExecutionState(ES_CONTINUOUS);
    }
    result
}

fn log_capture(cap: &Capture, displays: &vdisplay::Displays) {
    log!(
        "capturing {} ({}x{} @ {} Hz) on {}{}{}",
        cap.output_name,
        cap.width,
        cap.height,
        cap.refresh_hz,
        cap.adapter_name,
        if displays.is_virtual() { " [virtual display]" } else { "" },
        if cap.software_adapter { " [software adapter]" } else { "" }
    );
}

#[allow(clippy::too_many_arguments)]
fn run_mode(
    cfg: &Config,
    req: StreamRequest,
    ctl: &Arc<Control>,
    sink: &Arc<dyn Sink>,
    cap: &mut Capture,
    displays: &mut vdisplay::Displays,
    force_software: bool,
    bitrate_override: &mut Option<u32>,
) -> Result<Outcome, String> {
    let (cap_w, cap_h) = (cap.width, cap.height);
    let (w, h) = (cap_w & !1, cap_h & !1);
    if w < 64 || h < 64 {
        return Err(format!("display is too small to encode ({cap_w}x{cap_h})"));
    }
    let mut fps = if req.fps == 0 { 60 } else { req.fps };
    fps = fps.min(round_refresh(cap.refresh_hz).max(24));
    if cfg.max_fps != 0 {
        fps = fps.min(cfg.max_fps);
    }
    let fps = fps.max(1);
    let (start_kbps, max_bitrate_kbps) = choose_bitrate(cfg, &req, w, h, fps);
    let bitrate_kbps = bitrate_override.unwrap_or(start_kbps).min(max_bitrate_kbps);
    let codecs: Vec<Codec> = match cfg.codec {
        Some(c) => vec![c],
        None => vec![Codec::Hevc, Codec::H264],
    }
    .into_iter()
    .filter(|c| req.codecs & c.mask() != 0)
    .collect();
    if codecs.is_empty() {
        return Err("the client cannot decode any codec this host is allowed to use".into());
    }

    let target = cap.create_target()?;
    let params = EncoderParams { width: w, height: h, fps, bitrate_kbps };
    let hw_possible = !cap.software_adapter && !force_software;
    let pref = if force_software || cap.software_adapter {
        if cfg.encoder == EncoderPref::Hardware {
            return Err("hardware encoding was requested but this display adapter has no GPU".into());
        }
        EncoderPref::Software
    } else {
        cfg.encoder
    };
    let enc = Arc::new(Encoder::open(hw_possible.then_some(&cap.device), pref, &codecs, &params)?);

    let mut gpu = None;
    let mut cpu = None;
    if enc.uses_d3d {
        // Four NV12 surfaces: one being written, up to two inside the encoder, one spare.
        match GpuConverter::new(&cap.device, &cap.context, &target, (cap_w, cap_h), (w, h), fps, 4) {
            Ok(g) => gpu = Some(g),
            Err(e) => return Ok(Outcome::HardwareFailed(format!("GPU colour conversion unavailable: {e}"))),
        }
    } else {
        cpu = Some(CpuPath::new(cap)?);
    }

    sink.started(&StreamInfo {
        codec: enc.codec,
        width: w,
        height: h,
        fps,
        bitrate_kbps,
        max_bitrate_kbps,
        desktop_rect: Some(cap.rect),
    });

    let event_thread = enc.is_async.then(|| {
        let (enc, sink) = (enc.clone(), sink.clone());
        std::thread::Builder::new()
            .name("encoder-events".into())
            .spawn(move || {
                let _rt = MediaRuntime::new(false);
                // Declared after the runtime so they are released before COM is torn down.
                let (enc, sink) = (enc, sink);
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                enc.event_loop(&*sink);
            })
            .expect("spawn encoder event thread")
    });

    let outcome =
        frame_loop(cap, displays, ctl, sink, &enc, &target, gpu.as_mut(), cpu.as_mut(), fps, (w, h), bitrate_kbps, bitrate_override);

    // Wind the encoder down; never let a misbehaving driver hang the session teardown.
    enc.begin_shutdown();
    if let Some(t) = event_thread {
        let wait = |ms: u64| {
            let end = Instant::now() + Duration::from_millis(ms);
            while !t.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            t.is_finished()
        };
        if !wait(400) {
            enc.force_shutdown();
            if !wait(600) {
                log!("warning: encoder event thread did not exit; abandoning it");
            }
        }
        if t.is_finished() {
            let _ = t.join();
        }
    }

    match outcome {
        Err(e) if enc.hardware => Ok(Outcome::HardwareFailed(e)),
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
fn frame_loop(
    cap: &mut Capture,
    displays: &mut vdisplay::Displays,
    ctl: &Control,
    sink: &Arc<dyn Sink>,
    enc: &Encoder,
    target: &ID3D11Texture2D,
    mut gpu: Option<&mut GpuConverter>,
    mut cpu: Option<&mut CpuPath>,
    fps: u32,
    (w, h): (u32, u32),
    mut bitrate_kbps: u32,
    bitrate_override: &mut Option<u32>,
) -> Result<Outcome, String> {
    let (cap_w, cap_h) = (cap.width, cap.height);
    let started = Instant::now();
    let interval = Duration::from_secs_f64(1.0 / fps as f64);
    // Frames are due on a fixed cadence (so the average rate is exactly `fps`,
    // which is what the rate control was configured for), with a little slack
    // so a source running at exactly `fps` is never held back by jitter.
    let slack = interval / 10;
    let mut next_due = Instant::now();
    let mut last_submit = Instant::now();
    let mut have_image = false;
    let mut pending_image = false;
    let mut pending_ts = 0u64;
    let mut converted = false;
    let mut force_key = true;
    let mut submitted = 0u64;
    let mut first_submit: Option<Instant> = None;
    let mut starved_since: Option<Instant> = None;
    // When the desktop image last changed: a picture that stops for a while
    // may mean the monitor was turned off.
    let mut last_image = Instant::now();
    let sink_ref: &dyn Sink = &**sink;

    loop {
        if ctl.stop.load(Ordering::Relaxed) {
            return Ok(Outcome::Stopped);
        }
        if let Some(e) = enc.failure() {
            return Err(e);
        }
        if let Some(t0) = first_submit {
            if enc.frames_out.load(Ordering::Relaxed) == 0 && t0.elapsed() > Duration::from_secs(3) {
                return Err("encoder accepted frames but produced no output".into());
            }
        }

        // An encoder that keeps a frame back would leave the newest image
        // unsent when the desktop goes still: nudge it by repeating that frame.
        let stuck = have_image && enc.in_flight.load(Ordering::Relaxed) > 0 && last_submit.elapsed() > Duration::from_millis(100);
        // While a frame waits for its slot, only wait that long; a newer
        // frame arriving meanwhile simply replaces it.
        let ready = have_image && (pending_image || force_key || stuck);
        let until_due = next_due.saturating_duration_since(Instant::now() + slack);
        let wait_ms = if ready { until_due.as_millis().min(4) as u32 } else { 4 };
        match cap.acquire(wait_ms, target, &mut |shape, visible| sink_ref.cursor(shape, visible))? {
            Acquired::Frame { image: true } => {
                pending_ts = now_us();
                pending_image = true;
                have_image = true;
                converted = false;
                last_image = Instant::now();
            }
            Acquired::Frame { image: false } | Acquired::Timeout => {}
            Acquired::Lost => {
                log!("desktop duplication lost; reacquiring");
                loop {
                    if ctl.stop.load(Ordering::Relaxed) {
                        return Ok(Outcome::Stopped);
                    }
                    match cap.reopen() {
                        Ok(()) => break,
                        // The display may be gone for good.
                        Err(_) if displays.poll(last_image.elapsed()) => return Ok(Outcome::SwitchDisplay),
                        Err(_) => std::thread::sleep(Duration::from_millis(100)),
                    }
                }
                if cap.width != cap_w || cap.height != cap_h {
                    return Ok(Outcome::ModeChanged);
                }
                force_key = true;
                continue;
            }
        }
        if displays.poll(last_image.elapsed()) {
            return Ok(Outcome::SwitchDisplay);
        }
        if ctl.keyframe.swap(false, Ordering::Relaxed) {
            force_key = true;
        }
        // The client's view of the network changed.
        let wanted = ctl.bitrate_kbps.swap(0, Ordering::Relaxed);
        if wanted != 0 && wanted != bitrate_kbps {
            if enc.set_bitrate(wanted) {
                log!("bitrate {:.1} -> {:.1} Mbit/s", bitrate_kbps as f64 / 1000.0, wanted as f64 / 1000.0);
                bitrate_kbps = wanted;
                *bitrate_override = Some(wanted);
            } else if started.elapsed() > Duration::from_secs(3) {
                // This encoder cannot change rate on the fly: restart it with
                // the new rate (not more often than every few seconds).
                *bitrate_override = Some(wanted);
                return Ok(Outcome::Restart);
            } else {
                ctl.bitrate_kbps.store(wanted, Ordering::Relaxed);
            }
        }
        if force_key && submitted > 0 && enc.keyframe_unsupported.load(Ordering::Relaxed) {
            // This encoder cannot produce a keyframe on demand; a fresh one starts with one.
            return Ok(Outcome::Restart);
        }
        let now = Instant::now();
        if !have_image || !(pending_image || force_key || stuck) || now + slack < next_due {
            continue;
        }

        // Without a new image (forced keyframe, nudge) the previous frame is re-encoded.
        let ts = if pending_image { pending_ts } else { now_us() };
        let accepted = if let Some(g) = gpu.as_deref_mut() {
            let tex = if !converted || g.last().is_none() {
                converted = true;
                g.convert()?
            } else {
                g.last().unwrap()
            };
            let ok = enc.submit_texture(tex, ts, force_key, interval, sink_ref)?;
            if ok {
                g.accepted();
            }
            ok
        } else {
            let c = cpu.as_deref_mut().expect("either gpu or cpu path exists");
            if !converted || !c.valid {
                c.update(cap, target, w, h)?;
                converted = true;
            }
            enc.submit_nv12(&c.nv12, ts, force_key, interval, sink_ref)?
        };
        if accepted {
            pending_image = false;
            force_key = false;
            last_submit = Instant::now();
            // Keep the cadence, but never bank more than one interval of credit.
            next_due = (next_due + interval).max(last_submit);
            submitted += 1;
            first_submit.get_or_insert(last_submit);
            starved_since = None;
        } else if starved_since.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(2) {
            return Err("encoder stopped accepting frames".into());
        }
    }
}
