//! Windowless client: receives and validates the stream. Used for automated
//! tests and for measuring the transport on machines without the GUI backend.

use crate::session::{self, Exit, Handler, InputTx, Stats};
use crate::Args;
use hyperspace_proto::cursor::CursorShape;
use hyperspace_proto::frag::Frame;
use hyperspace_proto::input::InputEvent;
use hyperspace_proto::wire::Welcome;
use hyperspace_proto::{annexb, log, Codec};
use std::sync::atomic::{AtomicBool, Ordering};

/// Ends the session: the client says goodbye to the host, then exits. Set
/// by Ctrl+C (or a stop signal, or closing the console window) and once the
/// frames asked for have arrived.
static STOP: AtomicBool = AtomicBool::new(false);

struct Headless {
    codec: Codec,
    frames: u64,
    bad: u64,
    cursors: u64,
    max_frames: Option<u64>,
    scratch: Vec<u8>,
    have_params: bool,
    last_id: Option<u32>,
    print_stats: bool,
    last: Stats,
}

impl Handler for Headless {
    fn video_frame(&mut self, frame: &Frame) -> bool {
        let info = annexb::inspect(self.codec, &frame.data);
        if info.keyframe && info.has_param_sets {
            self.have_params = annexb::param_sets(self.codec, &frame.data).complete(self.codec);
        }
        annexb::to_length_prefixed(self.codec, &frame.data, &mut self.scratch);
        // What a real decoder needs: parameter sets first, slices in every
        // frame, keyframe flag matching the bitstream, ids strictly increasing.
        let ordered = self.last_id.is_none_or(|l| (frame.id.wrapping_sub(l) as i32) > 0);
        let ok = self.have_params && info.slices > 0 && info.keyframe == frame.is_keyframe() && !self.scratch.is_empty() && ordered;
        if !ok {
            self.bad += 1;
            log!("frame {}: invalid ({info:?}, flagged key {}, params {})", frame.id, frame.is_keyframe(), self.have_params);
        }
        self.last_id = Some(frame.id);
        self.frames += 1;
        if self.max_frames.is_some_and(|m| self.frames >= m) {
            STOP.store(true, Ordering::Relaxed);
        }
        true
    }

    fn cursor_shape(&mut self, shape: CursorShape) {
        self.cursors += 1;
        log!("cursor shape {}x{} hotspot ({}, {})", shape.width, shape.height, shape.hot_x, shape.hot_y);
    }

    fn cursor_visible(&mut self, visible: bool) {
        log!("cursor visible: {visible}");
    }

    fn input_blocked(&mut self, blocked: bool) {
        log!("{}", session::input_blocked_line(blocked));
    }

    // No notice to take down, and nothing to log: input is not known to be
    // accepted again.
    fn input_blocked_reset(&mut self) {}

    fn stats(&mut self, s: &Stats) {
        self.last = *s;
        if self.print_stats {
            log!("{}", s.summary());
        }
    }

    fn new_session(&mut self, w: &Welcome, _relayed: bool) {
        // The new stream starts with a keyframe and numbers its frames anew.
        self.codec = w.codec;
        self.have_params = false;
        self.last_id = None;
    }
}

fn log_connected(conn: &session::Connection) {
    let w = conn.welcome;
    log!(
        "connected {}: {}x{} @ {} fps, {}, {:.1} Mbit/s (headless)",
        conn.path(),
        w.width,
        w.height,
        w.fps,
        w.codec.name(),
        w.bitrate_kbps as f64 / 1000.0
    );
}

pub fn run(args: &Args) -> i32 {
    stop_on_signal::install();
    let code = run_client(args);
    // Goodbye said and the relay link closed: a closing console may end the
    // process now.
    #[cfg(windows)]
    stop_on_signal::FINISHED.store(true, Ordering::Relaxed);
    code
}

fn run_client(args: &Args) -> i32 {
    let opts = args.session_options(if args.fps == 0 { 60 } else { args.fps });
    let mut relay = args.relay_link();
    let stop = &STOP;
    let conn = match session::connect(&opts, relay.as_mut(), stop) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    args.remember(&conn);
    log_connected(&conn);
    let w = conn.welcome;
    let input = InputTx::new(conn.link.clone());
    if args.test_input {
        // Harmless on a real host: nudge the pointer, tap and release Shift.
        input.send_all(&[
            InputEvent::MouseAbs { x: 32768, y: 32768 },
            InputEvent::MouseRel { dx: 4, dy: 4 },
            InputEvent::Key { scancode: 0x2a, down: true },
            InputEvent::Key { scancode: 0x2a, down: false },
            InputEvent::Wheel { dx: 0, dy: 0 },
        ]);
    }
    let mut h = Headless {
        codec: w.codec,
        frames: 0,
        bad: 0,
        cursors: 0,
        max_frames: args.frames,
        scratch: Vec::new(),
        have_params: false,
        last_id: None,
        print_stats: args.stats,
        last: Stats::default(),
    };
    let mut on_connect = |c: &session::Connection| {
        args.remember(c);
        log_connected(c);
    };
    let keyframes = args.test_keyframes.then_some(150_000);
    let exit = session::run_sessions(&opts, conn, &input, stop, &mut h, keyframes, relay.as_mut(), &mut on_connect);
    log!(
        "{}: {} frames ({} invalid), {} dropped, {} nacks, {} keyframe requests, {} cursor shapes, input acked: {}",
        hyperspace_bridge::clause(&exit.describe()),
        h.frames,
        h.bad,
        h.last.frames_dropped,
        h.last.nacks,
        h.last.keyframe_requests,
        h.cursors,
        !input.has_unacked()
    );
    let reached = args.frames.is_none_or(|m| h.frames >= m);
    let clean = matches!(exit, Exit::Local) || (args.frames.is_none() && matches!(exit, Exit::Host(_)));
    if clean && reached && h.bad == 0 && (!args.test_input || !input.has_unacked()) {
        println!("CLIENT OK");
        0
    } else {
        1
    }
}

/// Ctrl+C and the like set STOP instead of killing the process, so the host
/// hears a goodbye and ends the session at once rather than after its timeout.
#[cfg(unix)]
mod stop_on_signal {
    use super::STOP;
    use std::sync::atomic::Ordering;

    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;

    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
        fn _exit(status: i32) -> !;
    }

    /// Only async-signal-safe work here: one atomic swap, or _exit.
    extern "C" fn on_signal(sig: i32) {
        // A second Ctrl+C ends the client at once, goodbye or not.
        if STOP.swap(true, Ordering::Relaxed) {
            unsafe { _exit(128 + sig) }
        }
    }

    /// signal() also replaces an inherited "ignore" (a background job's SIGINT).
    pub fn install() {
        let handler = on_signal as extern "C" fn(i32) as usize;
        unsafe {
            signal(SIGINT, handler);
            signal(SIGTERM, handler);
        }
    }
}

/// Ctrl+C, Ctrl+Break and closing the console window set STOP instead of
/// ending the process at once, so the host hears a goodbye.
#[cfg(windows)]
mod stop_on_signal {
    use super::STOP;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    /// How long closing the console waits for the goodbye: the relay link's
    /// goodbye pause and close fit in it. Windows ends the process 5 s after
    /// a close event in any case.
    const CLOSE_WAIT: Duration = Duration::from_millis(1500);

    /// The client has said goodbye and closed its links (or never connected).
    pub static FINISHED: AtomicBool = AtomicBool::new(false);

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }

    unsafe extern "system" fn on_console_event(ctrl_type: u32) -> i32 {
        match ctrl_type {
            // A second Ctrl+C ends the client at once: Windows' own handler
            // runs when this one declines.
            CTRL_C_EVENT | CTRL_BREAK_EVENT => (!STOP.swap(true, Ordering::Relaxed)) as i32,
            // The process ends as soon as this returns: wait (a little) for
            // the goodbye.
            CTRL_CLOSE_EVENT => {
                STOP.store(true, Ordering::Relaxed);
                let until = Instant::now() + CLOSE_WAIT;
                while !FINISHED.load(Ordering::Relaxed) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
                1
            }
            _ => 0,
        }
    }

    pub fn install() {
        unsafe {
            SetConsoleCtrlHandler(Some(on_console_event), 1);
        }
    }
}
