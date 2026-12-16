//! Windowless client: receives and validates the stream. Used for automated
//! tests and for measuring the transport on machines without the GUI backend.

use crate::session::{self, Exit, Handler, InputTx, Stats};
use crate::Args;
use hyperspace_proto::cursor::CursorShape;
use hyperspace_proto::frag::Frame;
use hyperspace_proto::input::InputEvent;
use hyperspace_proto::mic::{sample_from_f32, Cutter, SAMPLE_RATE};
use hyperspace_proto::secure::DATA_OVERHEAD;
use hyperspace_proto::wire::{feature, Welcome, FRAG_HEADER_LEN};
use hyperspace_proto::{annexb, log, Codec};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Ends the session: the client says goodbye to the host, then exits. Set
/// by Ctrl+C (or a stop signal, a hangup, closing the console window, a
/// logoff or a shutdown) and once the frames asked for have arrived. The Mac
/// window client stops on it too.
pub(crate) static STOP: AtomicBool = AtomicBool::new(false);

/// Asked to stop before the session started: a calm line, not an error, and
/// the exit code of a stop mid-session with no frame received (1 only when
/// frames were asked for).
pub(crate) fn stopped_before_session(frames: Option<u64>) -> i32 {
    log!("disconnected before the session started");
    i32::from(frames.is_some_and(|m| m > 0))
}

/// A line on stdout. A closed terminal or a pipe with no reader loses it and
/// nothing else, as log! does on stderr: println! would panic there, and a
/// release build aborts on a panic.
pub(crate) fn out_line(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// The same on stderr, for the lines that have no timestamp.
pub(crate) fn err_line(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{line}");
}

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
        Err(e) if e == session::STOPPED => return stopped_before_session(args.frames),
        Err(e) => {
            err_line(&format!("error: {e}"));
            return 1;
        }
    };
    args.remember(&conn);
    log_connected(&conn);
    let mut tone = args.mic_tone.and_then(|hz| Tone::start(hz, &conn));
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
        if let Some(hz) = args.mic_tone {
            // Each session has its own link, and the host its own stream.
            if let Some(t) = tone.take() {
                t.finish();
            }
            tone = Tone::start(hz, c);
        }
    };
    let keyframes = args.test_keyframes.then_some(150_000);
    let exit = session::run_sessions(&opts, conn, &input, stop, &mut h, keyframes, relay.as_mut(), &mut on_connect);
    if let Some(t) = tone.take() {
        t.finish();
    }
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
        out_line("CLIENT OK");
        0
    } else {
        1
    }
}

/// Testing (--mic-tone): a tone sent as the microphone, in bursts of 0.6 s
/// once a second, as someone pressing record and letting go would. At half
/// scale, the host's burst lines read "level -9.0 dBFS, peak -6.0 dBFS".
struct Tone {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<(u64, u64)>>,
}

/// The tone's pace: one packet's worth of samples (10 ms) at a time.
const TONE_TICK: Duration = Duration::from_millis(10);
const TONE_TICK_SAMPLES: usize = 480;
/// Ticks of a burst (0.6 s: 600 whole periods at 1000 Hz), and of a burst
/// and the pause after it.
const TONE_ON: u64 = 60;
const TONE_CYCLE: u64 = 100;

impl Tone {
    /// Start sending in this session, if the host took the microphone.
    fn start(hz: u32, conn: &session::Connection) -> Option<Tone> {
        if !conn.welcome.features.is_some_and(|f| f & feature::MIC != 0) {
            log!("mic: not taken by the host");
            return None;
        }
        let datagram = usize::from(conn.welcome.chunk) + DATA_OVERHEAD + FRAG_HEADER_LEN;
        let link = conn.link.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new().name("mic-tone".into()).spawn(move || {
            let stopped = || flag.load(Ordering::Relaxed) || STOP.load(Ordering::Relaxed);
            tone(hz, datagram, &stopped, &mut |p| link.send(p))
        });
        match thread {
            Ok(thread) => {
                log!("mic: on, sending a {hz} Hz test tone in bursts");
                Some(Tone { stop, thread: Some(thread) })
            }
            Err(e) => {
                log!("mic: cannot start the test tone: {e}");
                None
            }
        }
    }

    fn finish(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some((bursts, packets)) = self.thread.take().and_then(|t| t.join().ok()) {
            log!("mic: sent {bursts} bursts of the test tone, {packets} packets");
        }
    }
}

/// `out.len()` samples of a `hz` tone at half scale, from sample `at` of
/// the burst.
fn tone_samples(hz: u32, at: u64, out: &mut [i16]) {
    let rate = u64::from(SAMPLE_RATE);
    for (n, s) in (at..).zip(out.iter_mut()) {
        // Exact phase however long the burst: the fraction of a period.
        let phase = (n * u64::from(hz) % rate) as f64 / rate as f64;
        *s = sample_from_f32((0.5 * (std::f64::consts::TAU * phase).sin()) as f32);
    }
}

/// Send the tone until `stopped`: every second a burst of 0.6 s, packet by
/// packet at the pace of a microphone, ended by its LAST packet. A stop
/// mid-burst sends no LAST: the session is ending. Returns the bursts begun
/// and the packets sent.
fn tone(hz: u32, datagram: usize, stopped: &dyn Fn() -> bool, send: &mut dyn FnMut(&[u8])) -> (u64, u64) {
    let mut cutter = Cutter::new(datagram);
    let mut samples = [0i16; TONE_TICK_SAMPLES];
    let (mut bursts, mut packets) = (0, 0);
    let mut count = |p: &[u8]| {
        packets += 1;
        send(p);
    };
    let mut next = Instant::now();
    let mut tick = 0u64;
    while !stopped() {
        let at = tick % TONE_CYCLE;
        if at < TONE_ON {
            if at == 0 {
                bursts += 1;
            }
            tone_samples(hz, at * TONE_TICK_SAMPLES as u64, &mut samples);
            cutter.push(&samples, &mut count);
            if at == TONE_ON - 1 {
                cutter.end(&mut count);
            }
        }
        tick += 1;
        next += TONE_TICK;
        let now = Instant::now();
        match next.checked_duration_since(now) {
            Some(wait) => std::thread::sleep(wait),
            // Far behind (the machine stalled): go on from now, as a
            // microphone that skipped would.
            None if now.duration_since(next) > 10 * TONE_TICK => next = now,
            None => {}
        }
    }
    (bursts, packets)
}

/// Ctrl+C and the like set STOP instead of killing the process, so the host
/// hears a goodbye and ends the session at once rather than after its timeout.
#[cfg(unix)]
pub(crate) mod stop_on_signal {
    use super::STOP;
    use std::os::raw::{c_int, c_long};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    // The same numbers on Linux and macOS.
    const SIGHUP: c_int = 1;
    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;
    /// The "ignore" disposition, as signal() takes and returns it.
    const SIG_IGN: usize = 1;
    /// A repeat this soon after the first signal is the same Ctrl+C passed on
    /// twice: `timeout`, for one, sends it to its child and then to its whole
    /// process group. Only a later one ends the client at once.
    const REPEAT_WINDOW_NS: u64 = 500_000_000;
    /// FIRST_SIGNAL before any signal.
    const NONE: u64 = u64::MAX;

    // <linux/time.h>: the same on every architecture.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const CLOCK_MONOTONIC: c_int = 1;
    // <_time.h> in Apple's Libc: an int-sized enum.
    #[cfg(target_vendor = "apple")]
    const CLOCK_MONOTONIC: c_int = 6;

    /// struct timespec on 64-bit Linux and on macOS: two longs.
    #[repr(C)]
    struct Timespec {
        tv_sec: c_long,
        tv_nsec: c_long,
    }

    extern "C" {
        fn signal(signum: c_int, handler: usize) -> usize;
        fn _exit(status: c_int) -> !;
        fn clock_gettime(clock: c_int, ts: *mut Timespec) -> c_int;
    }

    /// When the first stop signal came, on the monotonic clock (NONE before).
    static FIRST_SIGNAL: AtomicU64 = AtomicU64::new(NONE);

    /// Set by a stop signal only, just before STOP. The Mac window waits on
    /// it to close as a closed window does, deadline included. The frames
    /// asked for set STOP alone: that run ends when the session reports its
    /// end, with no deadline.
    pub static SIGNALLED: AtomicBool = AtomicBool::new(false);

    /// The monotonic clock in nanoseconds, or None if it cannot be read.
    /// clock_gettime is async-signal-safe.
    fn monotonic_ns() -> Option<u64> {
        let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
        let rc = unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
        if rc != 0 || ts.tv_sec < 0 || !(0..1_000_000_000).contains(&ts.tv_nsec) {
            return None;
        }
        Some((ts.tv_sec as u64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec as u64))
    }

    /// Whether a stop signal that came at `now` ends the process at once.
    /// The first one records its time and does not; a repeat does from
    /// REPEAT_WINDOW_NS after the first one on. A clock that cannot be read
    /// counts as long ago, so a repeat then ends it, as before.
    fn ends_now(first: &AtomicU64, now: Option<u64>) -> bool {
        match first.compare_exchange(NONE, now.unwrap_or(0), Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => false,
            Err(at) => now.is_none_or(|now| now.saturating_sub(at) >= REPEAT_WINDOW_NS),
        }
    }

    /// Only async-signal-safe work here: atomics, the clock, or _exit.
    extern "C" fn on_signal(sig: c_int) {
        SIGNALLED.store(true, Ordering::Relaxed);
        STOP.store(true, Ordering::Relaxed);
        // A second Ctrl+C, at least REPEAT_WINDOW_NS after the first, ends
        // the client at once, goodbye or not.
        if ends_now(&FIRST_SIGNAL, monotonic_ns()) {
            unsafe { _exit(128 + sig) }
        }
    }

    /// A hangup ignored on the way in stays ignored: nohup asked for that.
    /// SIGINT and SIGTERM are handled whatever came in, a background job's
    /// ignored SIGINT included. A closing terminal can send SIGHUP twice,
    /// from the kernel and from the shell: the repeat window covers that.
    pub fn install() {
        let handler = on_signal as extern "C" fn(c_int) as usize;
        unsafe {
            // Ignore first, then look at what was there: a hangup in that
            // instant is lost, but one that nohup ignores is never handled.
            if signal(SIGHUP, SIG_IGN) != SIG_IGN {
                signal(SIGHUP, handler);
            }
            signal(SIGINT, handler);
            signal(SIGTERM, handler);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::{Duration, Instant};

        /// The clock id and the timespec layout are right for this OS: the
        /// call succeeds and moves as Instant does.
        #[test]
        fn the_monotonic_clock_reads_and_moves_with_instant() {
            let start = Instant::now();
            let a = monotonic_ns().expect("the monotonic clock cannot be read");
            std::thread::sleep(Duration::from_millis(50));
            let b = monotonic_ns().expect("the monotonic clock cannot be read");
            let outer = start.elapsed().as_nanos() as u64;
            let moved = b.saturating_sub(a);
            assert!(
                (40_000_000..=outer + 50_000_000).contains(&moved),
                "{moved} ns on the clock, {outer} ns by Instant"
            );
        }

        #[test]
        fn a_repeat_within_half_a_second_of_the_first_signal_is_ignored() {
            const T: u64 = 7_000_000_000;
            let first = AtomicU64::new(NONE);
            // The first: stop and say goodbye.
            assert!(!ends_now(&first, Some(T)));
            assert_eq!(first.load(Ordering::Relaxed), T);
            // timeout's second copy, microseconds later, and anything up to 500 ms.
            assert!(!ends_now(&first, Some(T + 20_000)));
            assert!(!ends_now(&first, Some(T + 499_999_999)));
            // A clock that went back.
            assert!(!ends_now(&first, Some(T - 1)));
            // A second Ctrl+C, counted from the first signal, not the last.
            assert!(ends_now(&first, Some(T + 500_000_000)));
            assert!(ends_now(&first, Some(T + 3_000_000_000)));
            assert_eq!(first.load(Ordering::Relaxed), T);
            // A repeat with no clock ends the client, as before.
            assert!(ends_now(&first, None));
        }

        #[test]
        fn without_a_clock_at_the_first_signal_a_repeat_ends_the_client() {
            let first = AtomicU64::new(NONE);
            assert!(!ends_now(&first, None));
            assert!(ends_now(&first, Some(7_000_000_000)));
        }

        extern "C" {
            /// Sends the signal to the calling thread: the handler has run
            /// when it returns, whatever the harness's other threads do.
            fn raise(sig: c_int) -> c_int;
        }

        /// Set in the copies of this test binary that the tests below start.
        const SIGNAL_CHILD: &str = "HYPERSPACE_SIGNAL_TEST_CHILD";
        /// The default disposition, as signal() takes it.
        const SIG_DFL: usize = 0;

        /// Runs one test of this binary in a child copy of it, with
        /// SIGNAL_CHILD set to `mode` and SIGHUP's disposition set to `hangup`
        /// before exec, as a shell or nohup leaves it. Returns the exit code
        /// and everything the child wrote. The handler is installed in the
        /// child only: it never replaces Ctrl+C in the test process itself.
        fn run_as_child(test: &str, mode: &str, hangup: usize) -> (Option<i32>, String) {
            use std::os::unix::process::CommandExt;
            // The harness names a test by its path without the crate.
            let module = module_path!().split_once("::").map_or(module_path!(), |(_, rest)| rest);
            let name = format!("{module}::{test}");
            let exe = std::env::current_exe().expect("this test binary's path cannot be read");
            let mut cmd = std::process::Command::new(exe);
            cmd.args(["--exact", &name, "--nocapture"]).env(SIGNAL_CHILD, mode);
            // signal() is async-signal-safe, as pre_exec asks.
            unsafe {
                cmd.pre_exec(move || {
                    signal(SIGHUP, hangup);
                    Ok(())
                });
            }
            let out = cmd.output().expect("the child test could not be started");
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            (out.status.code(), text)
        }

        /// The installed handler with real signals, in a child copy of this
        /// test binary that runs only this test.
        #[test]
        fn real_signals_stop_the_client_and_only_a_late_repeat_ends_it() {
            if std::env::var_os(SIGNAL_CHILD).is_none() {
                let test = "real_signals_stop_the_client_and_only_a_late_repeat_ends_it";
                let (code, text) = run_as_child(test, "1", SIG_DFL);
                assert!(
                    text.contains("the repeat was ignored"),
                    "the child did not get past the first two signals:\n{text}"
                );
                assert!(!text.contains("STILL ALIVE"), "the late repeat did not end the child:\n{text}");
                assert_eq!(code, Some(130), "the child's exit:\n{text}");
                return;
            }
            install();
            // The first: STOP is set and the process goes on.
            assert_eq!(unsafe { raise(SIGINT) }, 0);
            assert!(STOP.load(Ordering::Relaxed), "SIGINT did not set STOP");
            // A repeat at once, as a wrapper passes it on: ignored.
            assert_eq!(unsafe { raise(SIGTERM) }, 0);
            eprintln!("the repeat was ignored");
            // A repeat after the window: _exit(128 + SIGINT), raise never returns.
            std::thread::sleep(Duration::from_millis(700));
            unsafe { raise(SIGINT) };
            println!("STILL ALIVE");
        }

        /// A hangup stops the client as Ctrl+C does, unless it came in
        /// ignored (nohup): then it stays ignored, and Ctrl+C still works.
        #[test]
        fn a_hangup_stops_the_client_unless_nohup_ignored_it() {
            const NAME: &str = "a_hangup_stops_the_client_unless_nohup_ignored_it";
            match std::env::var(SIGNAL_CHILD).as_deref() {
                Err(_) => {
                    let (code, text) = run_as_child(NAME, "default", SIG_DFL);
                    assert!(text.contains("the hangup set STOP"), "a default SIGHUP:\n{text}");
                    assert_eq!(code, Some(0), "a default SIGHUP:\n{text}");
                    let (code, text) = run_as_child(NAME, "ignored", SIG_IGN);
                    assert!(text.contains("the hangup stayed ignored"), "an ignored SIGHUP:\n{text}");
                    assert_eq!(code, Some(0), "an ignored SIGHUP:\n{text}");
                }
                Ok("default") => {
                    install();
                    assert_eq!(unsafe { raise(SIGHUP) }, 0);
                    assert!(STOP.load(Ordering::Relaxed), "SIGHUP did not set STOP");
                    assert!(SIGNALLED.load(Ordering::Relaxed), "SIGHUP did not set SIGNALLED");
                    eprintln!("the hangup set STOP");
                }
                Ok("ignored") => {
                    install();
                    assert_eq!(unsafe { raise(SIGHUP) }, 0);
                    assert!(!STOP.load(Ordering::Relaxed), "an ignored SIGHUP set STOP");
                    assert!(!SIGNALLED.load(Ordering::Relaxed), "an ignored SIGHUP set SIGNALLED");
                    assert_eq!(unsafe { raise(SIGINT) }, 0);
                    assert!(STOP.load(Ordering::Relaxed), "SIGINT did not set STOP");
                    assert!(SIGNALLED.load(Ordering::Relaxed), "SIGINT did not set SIGNALLED");
                    eprintln!("the hangup stayed ignored");
                }
                Ok(other) => panic!("unknown child mode {other}"),
            }
        }

        /// The frames asked for set STOP alone, so the Mac window lets that
        /// session end on its own; a signal sets SIGNALLED as well, so the
        /// window closes as a closed window does.
        #[test]
        fn only_a_signal_marks_the_stop_as_signalled() {
            const NAME: &str = "only_a_signal_marks_the_stop_as_signalled";
            if std::env::var_os(SIGNAL_CHILD).is_none() {
                let (code, text) = run_as_child(NAME, "1", SIG_DFL);
                assert!(text.contains("only the signal set SIGNALLED"), "the child:\n{text}");
                assert_eq!(code, Some(0), "the child's exit:\n{text}");
                return;
            }
            install();
            assert!(!SIGNALLED.load(Ordering::Relaxed), "SIGNALLED set before any signal");
            // As the client does once the frames asked for are in.
            STOP.store(true, Ordering::Relaxed);
            assert!(!SIGNALLED.load(Ordering::Relaxed), "STOP alone set SIGNALLED");
            assert_eq!(unsafe { raise(SIGINT) }, 0);
            assert!(SIGNALLED.load(Ordering::Relaxed), "SIGINT did not set SIGNALLED");
            eprintln!("only the signal set SIGNALLED");
        }
    }
}

/// Ctrl+C, Ctrl+Break, closing the console window, a logoff and a shutdown
/// set STOP instead of ending the process at once, so the host hears a
/// goodbye.
#[cfg(windows)]
pub(crate) mod stop_on_signal {
    use super::STOP;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    // <wincon.h>
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;
    /// How long a closing console, a logoff or a shutdown waits for the
    /// goodbye: the relay link's goodbye pause (300 ms) and its close (a
    /// second at most) fit in it. Windows ends the process 5 s after a close
    /// event in any case.
    const CLOSE_WAIT: Duration = Duration::from_millis(3000);

    #[derive(Debug, PartialEq, Eq)]
    enum Action {
        /// Stop and say goodbye. A second one is declined, so that Windows'
        /// own handler ends the process at once.
        Stop,
        /// The process ends as soon as the handler returns: stop, and wait
        /// (a little) for the goodbye.
        StopAndWait,
        /// Not ours: left to the next handler.
        Ignore,
    }

    fn action(ctrl_type: u32) -> Action {
        match ctrl_type {
            CTRL_C_EVENT | CTRL_BREAK_EVENT => Action::Stop,
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => Action::StopAndWait,
            _ => Action::Ignore,
        }
    }

    /// The client has said goodbye and closed its links (or never connected).
    pub static FINISHED: AtomicBool = AtomicBool::new(false);

    /// A Ctrl+C or Ctrl+Break has already come. Kept apart from STOP, which
    /// the client also sets itself once the frames asked for have arrived:
    /// a first press then must still wait for the goodbye.
    static PRESSED: AtomicBool = AtomicBool::new(false);

    /// A Ctrl+C or Ctrl+Break: the first one stops the client and is handled
    /// (1); a later one is declined (0), so that Windows' own handler ends
    /// the process at once. No repeat window as on Unix: a console sends
    /// each event to a process once.
    fn on_key(stop: &AtomicBool, pressed: &AtomicBool) -> i32 {
        stop.store(true, Ordering::Relaxed);
        (!pressed.swap(true, Ordering::Relaxed)) as i32
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }

    unsafe extern "system" fn on_console_event(ctrl_type: u32) -> i32 {
        match action(ctrl_type) {
            Action::Stop => on_key(&STOP, &PRESSED),
            Action::StopAndWait => {
                STOP.store(true, Ordering::Relaxed);
                let until = Instant::now() + CLOSE_WAIT;
                while !FINISHED.load(Ordering::Relaxed) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
                1
            }
            Action::Ignore => 0,
        }
    }

    pub fn install() {
        unsafe {
            SetConsoleCtrlHandler(Some(on_console_event), 1);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The numbers are <wincon.h>'s; no console is needed to check them.
        #[test]
        fn each_console_event_gets_its_action() {
            assert_eq!(action(0), Action::Stop, "Ctrl+C");
            assert_eq!(action(1), Action::Stop, "Ctrl+Break");
            assert_eq!(action(2), Action::StopAndWait, "console closed");
            assert_eq!(action(5), Action::StopAndWait, "logoff");
            assert_eq!(action(6), Action::StopAndWait, "shutdown");
            for other in [3, 4, 7, 8, u32::MAX] {
                assert_eq!(action(other), Action::Ignore, "event {other}");
            }
        }

        /// The wait ends before Windows ends the process after a close.
        #[test]
        fn the_goodbye_wait_ends_before_windows_ends_the_process() {
            assert!(CLOSE_WAIT >= Duration::from_millis(1300) && CLOSE_WAIT < Duration::from_secs(5));
        }

        /// The frames asked for have arrived and set STOP: the first Ctrl+C
        /// is still handled, so the goodbye goes out. Only a second one is
        /// declined.
        #[test]
        fn a_first_ctrl_c_is_handled_even_once_the_client_has_set_stop() {
            let stop = AtomicBool::new(true);
            let pressed = AtomicBool::new(false);
            assert_eq!(on_key(&stop, &pressed), 1, "first press, STOP already set");
            assert_eq!(on_key(&stop, &pressed), 0, "second press");
            assert_eq!(on_key(&stop, &pressed), 0, "third press");
            assert!(stop.load(Ordering::Relaxed));

            let stop = AtomicBool::new(false);
            let pressed = AtomicBool::new(false);
            assert_eq!(on_key(&stop, &pressed), 1, "first press");
            assert!(stop.load(Ordering::Relaxed), "the first press sets STOP");
            assert_eq!(on_key(&stop, &pressed), 0, "second press");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As a stop mid-session with no frame received: fine unless frames were
    /// asked for.
    #[test]
    fn a_stop_before_the_session_exits_as_one_mid_session_would() {
        assert_eq!(stopped_before_session(None), 0);
        assert_eq!(stopped_before_session(Some(0)), 0);
        assert_eq!(stopped_before_session(Some(1)), 1);
        assert_eq!(stopped_before_session(Some(180)), 1);
    }

    #[test]
    fn the_test_tone_is_half_scale() {
        use hyperspace_proto::mic::Level;
        // Whole periods of 1000 Hz (48 samples): a quarter in is the peak,
        // exactly.
        let mut out = vec![0i16; 4800];
        tone_samples(1000, 0, &mut out);
        assert_eq!(out[12], 16384);
        assert_eq!(out[36], -16384);
        assert_eq!(out.iter().map(|s| s.unsigned_abs()).max(), Some(16384));
        let mut level = Level::default();
        out.iter().for_each(|&s| level.add(s));
        assert_eq!(level.to_string(), "level -9.0 dBFS, peak -6.0 dBFS");
        // Far into a burst the phase is still exact.
        let mut far = vec![0i16; 48];
        tone_samples(1000, 48 * 1_000_000, &mut far);
        assert_eq!(far, out[..48]);
    }

    /// A MIC packet as sent: its start, its samples, whether it is the LAST.
    type Sent = (u32, usize, bool);

    /// Sends the tone into a list until `until` says stop, as the session's
    /// link would.
    fn record(until: fn(&[Sent]) -> bool) -> (Vec<Sent>, (u64, u64), Duration) {
        use hyperspace_proto::wire::{self, Packet};
        let sent = std::cell::RefCell::new(Vec::new());
        let t = Instant::now();
        let stopped = || until(&sent.borrow());
        let counts = tone(1000, 1200, &stopped, &mut |p| match wire::parse(p) {
            Some(Packet::Mic(m)) => sent.borrow_mut().push((m.start, m.pcm16_len(), m.last)),
            _ => panic!("not a MIC packet"),
        });
        (sent.into_inner(), counts, t.elapsed())
    }

    #[test]
    fn a_burst_of_the_test_tone_is_0_6_s_in_packets_of_10_ms_then_its_end() {
        let (sent, counts, took) = record(|s| s.last().is_some_and(|p| p.2));
        // 60 full packets, then the end with nothing held: an empty LAST.
        assert_eq!(sent.len(), 61, "{sent:?}");
        for (i, p) in sent[..60].iter().enumerate() {
            assert_eq!(*p, (480 * i as u32, 480, false));
        }
        assert_eq!(sent[60], (28_800, 0, true));
        assert_eq!(counts, (1, 61));
        // At the pace of a microphone, not all at once.
        assert!(took >= Duration::from_millis(590), "{took:?}");
    }

    #[test]
    fn a_stop_mid_burst_sends_no_end() {
        let (sent, counts, _) = record(|s| s.len() == 10);
        assert_eq!(sent.len(), 10);
        assert!(sent.iter().all(|p| !p.2));
        assert_eq!(counts, (1, 10));
    }
}
