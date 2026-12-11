//! A run: from `start` to ENDED. A thread of its own connects with the saved
//! pairing and runs the sessions with the desktop client's code, telling the
//! listener what happens. The runs are kept by handle until they end.

use crate::common::{self, connected_detail, Gate, KeyframeLimiter, Registry, State};
use crate::logcat;
use crate::relay::{self, Relay, RelayArg};
use crate::session::{self, Connection, Exit, Handler, InputTx, Options, Stats};
use hyperspace_bridge::clause;
use hyperspace_proto::clip::Setting;
use hyperspace_proto::cursor::CursorShape;
use hyperspace_proto::frag::Frame;
use hyperspace_proto::log;
use hyperspace_proto::pairing::Pairing;
use hyperspace_proto::wire::{self, Welcome};
use jni::objects::{GlobalRef, JObject, JValue};
use jni::{JNIEnv, JavaVM};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

static VM: OnceLock<JavaVM> = OnceLock::new();
static RUNS: Mutex<Registry<Arc<Run>>> = Mutex::new(Registry::new());
/// The latest run: the one whose listener hears the log.
static ACTIVE: Mutex<Option<Arc<Run>>> = Mutex::new(None);

/// How often the watchdog looks at the network thread.
const WATCH_EVERY: Duration = Duration::from_millis(100);
/// Silence of the network thread that means it lost its session and waits to
/// connect again: it runs at least every 20 ms in a session, and waits at
/// least 375 ms before connecting again.
const STALL_MS: u64 = 300;
/// The clipboard is not shared in this first version of the app.
const NO_CLIPBOARD: &str = "not in the Android app yet";
/// As long as the desktop client waits for an answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

pub fn set_vm(env: &JNIEnv) {
    if VM.get().is_none() {
        if let Ok(vm) = env.get_java_vm() {
            let _ = VM.set(vm);
        }
    }
}

pub fn vm() -> Option<&'static JavaVM> {
    VM.get()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Run {
    listener: GlobalRef,
    gate: Mutex<Gate>,
    stop: AtomicBool,
    /// Set once the first session is up.
    input: OnceLock<Arc<InputTx>>,
    started: Instant,
    /// When the network thread last ran the session loop, in ms since `started`.
    beat: AtomicU64,
    /// The network thread is inside a call to the listener (which may take its time).
    busy: AtomicBool,
}

impl Run {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn beat(&self) {
        self.beat.store(self.now_ms(), SeqCst);
    }
}

/// Asks a run to end. Unknown and ended handles are ignored.
pub fn stop(handle: i64) {
    if let Some(run) = lock(&RUNS).get(handle) {
        run.stop.store(true, SeqCst);
    }
}

/// Where a run's input goes, once its first session is up.
pub fn input(handle: i64) -> Option<Arc<InputTx>> {
    lock(&RUNS)
        .get(handle)
        .and_then(|run| run.input.get().cloned())
}

/// One log line for the latest run's listener (logcat has it already).
pub fn log_line(env: &mut JNIEnv, line: &str) {
    let Some(run) = lock(&ACTIVE).clone() else {
        return;
    };
    call(env, &run, |env, l| {
        let line = env.new_string(line)?;
        env.call_method(
            l,
            "onLog",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&line)],
        )
        .map(drop)
    });
}

/// Starts a run and returns its handle (never 0).
pub fn start(
    env: &mut JNIEnv,
    dir: Option<PathBuf>,
    fps: u16,
    bitrate_kbps: u32,
    listener: &JObject,
) -> i64 {
    let global = match env.new_global_ref(listener) {
        Ok(g) if vm().is_some() => g,
        _ => {
            clear_exception(env);
            // No thread can call this listener later: say it here, on the
            // caller's thread, the only one there is.
            let why = "the connection could not be started on this device";
            invoke(env, listener, |env, l| {
                state(env, l, State::Connecting, "connecting")
            });
            invoke(env, listener, |env, l| state(env, l, State::Ended, why));
            return lock(&RUNS).reserve();
        }
    };
    let run = Arc::new(Run {
        listener: global,
        gate: Mutex::new(Gate::new()),
        stop: AtomicBool::new(false),
        input: OnceLock::new(),
        started: Instant::now(),
        beat: AtomicU64::new(0),
        busy: AtomicBool::new(false),
    });
    let handle = lock(&RUNS).insert(run.clone());
    *lock(&ACTIVE) = Some(run.clone());
    let net = {
        let run = run.clone();
        std::thread::Builder::new()
            .name("hyperspace-net".into())
            .spawn(move || network(run, handle, dir, fps, bitrate_kbps))
    };
    if net.is_err() {
        tell(
            env,
            &run,
            |g| {
                g.connecting()
                    .then(|| (State::Connecting, "connecting".into()))
            },
            None,
        );
        finish(
            env,
            &run,
            handle,
            "the connection could not be started on this device".into(),
        );
    }
    handle
}

/// The run's thread, attached to the VM for its whole life.
fn network(run: Arc<Run>, handle: i64, dir: Option<PathBuf>, fps: u16, bitrate_kbps: u32) {
    let mut env = match vm().map(JavaVM::attach_current_thread) {
        Some(Ok(env)) => env,
        failed => {
            // No listener can be called from a thread outside the VM: not
            // even ENDED. The contract says this case is silent; logcat has why.
            let why = match failed {
                Some(Err(e)) => e.to_string(),
                _ => "no Java VM".into(),
            };
            logcat::warn(&format!(
                "the connection thread could not attach to the Java VM ({why}): \
                 the run ends without telling the listener"
            ));
            forget(&run, handle);
            return;
        }
    };
    tell(
        &mut env,
        &run,
        |g| {
            g.connecting()
                .then(|| (State::Connecting, "connecting".into()))
        },
        None,
    );
    let why = connect_and_run(&mut env, &run, dir, fps, bitrate_kbps);
    finish(&mut env, &run, handle, why);
    // The last reference to the listener goes while the thread is attached.
    drop(run);
}

/// Connects with the saved pairing and runs the sessions until they end for
/// good. Returns why, for ENDED.
fn connect_and_run(
    env: &mut JNIEnv,
    run: &Arc<Run>,
    dir: Option<PathBuf>,
    fps: u16,
    bitrate_kbps: u32,
) -> String {
    let Some(dir) = dir else {
        return "the app's settings folder could not be read".into();
    };
    let host_path = common::host_path(&dir);
    let pairing = match Pairing::load(&host_path) {
        Ok(p) => p,
        Err(e) if e.kind() == ErrorKind::NotFound => return "no PC is paired yet".into(),
        Err(_) => return "the saved pairing could not be read: pair again".into(),
    };
    let pairing_relay = relay::from_pairing(&pairing);
    let relay_url = relay::setting(
        &RelayArg::Unset,
        &common::relay_path(&dir),
        pairing_relay.as_deref(),
    );
    let opts = Options {
        key: pairing.key.clone(),
        candidates: common::candidates(&pairing),
        lookup: true,
        timeout: CONNECT_TIMEOUT,
        fps,
        bitrate_kbps,
        codecs: wire::CODEC_MASK_ALL,
        max_datagram: 0,
        cut_first_session: None,
        clipboard: Setting::Off(NO_CLIPBOARD),
        test_paste: false,
    };
    let mut relay = relay_url.map(|url| Relay::new(url, pairing.key.clone()));
    let conn = match session::connect(&opts, relay.as_mut(), &run.stop) {
        Ok(c) => c,
        Err(e) if e == session::STOPPED => return Exit::Local.describe(),
        Err(e) => {
            // The error names the addresses tried and the relay: the log
            // has it, the screen a fixed sentence.
            log!("error: {e}");
            return common::CONNECT_FAILED.into();
        }
    };
    // Addresses a lookup found are saved, so that the next connect is direct.
    // Not once the run is stopping, nor over a pairing forgotten meanwhile.
    let remember = |c: &Connection| {
        if c.learned.is_empty() || run.stop.load(SeqCst) {
            return;
        }
        let p = common::remembered(&pairing.key, &c.learned, pairing_relay.as_deref());
        if let Err(e) = common::save_remembered(&dir, &p) {
            log!("could not update the saved pairing: {e}");
        }
    };
    remember(&conn);
    log_connected(&conn);
    let input = Arc::new(InputTx::new(conn.link.clone()));
    let _ = run.input.set(input.clone());
    let mut phone = Phone {
        env,
        run,
        keyframes: KeyframeLimiter::new(),
    };
    phone.session(&conn.welcome, conn.relayed);
    // Only a run with a relay connects again after a lost session.
    let watchdog = relay.as_ref().and_then(|_| watch(run));
    let mut on_connect = |c: &Connection| {
        remember(c);
        log_connected(c);
    };
    let exit = session::run_sessions(
        &opts,
        conn,
        &input,
        &run.stop,
        &mut phone,
        None,
        relay.as_mut(),
        &mut on_connect,
    );
    if let Some((quit, thread)) = watchdog {
        drop(quit);
        let _ = thread.join();
    }
    log!("session ended: {}", clause(&exit.describe()));
    let why = ended_detail(&exit, relay.is_some());
    // Closes the relay link the clean way before ENDED is told.
    drop(relay);
    why
}

/// ENDED's detail for how the sessions ended. `Exit::describe` is a fixed
/// sentence for every exit but `Error`, whose text can name the addresses
/// tried and the relay's URL: the log has that text, the screen a fixed
/// sentence. With a relay, an error is followed by a new connect, so the
/// error that ends the run is a connect that kept failing (unless the run
/// was stopping); without one, it is the network failing during the session.
fn ended_detail(exit: &Exit, with_relay: bool) -> String {
    match exit {
        Exit::Error(_) if with_relay => common::CONNECT_FAILED.into(),
        Exit::Error(_) => common::NETWORK_FAILED.into(),
        _ => exit.describe(),
    }
}

fn log_connected(conn: &Connection) {
    let w = conn.welcome;
    log!(
        "connected {}: {}x{} @ {} fps, {}, {:.1} Mbit/s",
        conn.path(),
        w.width,
        w.height,
        w.fps,
        w.codec.name(),
        f64::from(w.bitrate_kbps) / 1000.0
    );
}

type Watchdog = (mpsc::Sender<()>, std::thread::JoinHandle<()>);

/// Tells RECONNECTING when the network thread goes quiet between sessions.
/// It stops when the sender it returns is dropped.
fn watch(run: &Arc<Run>) -> Option<Watchdog> {
    let (quit, quitting) = mpsc::channel::<()>();
    let run = run.clone();
    let spawned = std::thread::Builder::new()
        .name("hyperspace-watch".into())
        .spawn(move || {
            let Some(Ok(mut env)) = vm().map(JavaVM::attach_current_thread) else {
                return;
            };
            while let Err(RecvTimeoutError::Timeout) = quitting.recv_timeout(WATCH_EVERY) {
                let quiet = !run.stop.load(SeqCst)
                    && !run.busy.load(SeqCst)
                    && common::stalled(run.now_ms(), run.beat.load(SeqCst), STALL_MS);
                if quiet {
                    tell(
                        &mut env,
                        &run,
                        |g| {
                            g.reconnecting()
                                .then(|| (State::Reconnecting, "connecting again".into()))
                        },
                        None,
                    );
                }
            }
            drop(run);
        });
    match spawned {
        Ok(thread) => Some((quit, thread)),
        Err(e) => {
            log!("RECONNECTING will not be shown: {e}");
            None
        }
    }
}

/// ENDED, then the run is forgotten.
fn finish(env: &mut JNIEnv, run: &Arc<Run>, handle: i64, why: String) {
    tell(env, run, |g| g.ended().then_some((State::Ended, why)), None);
    forget(run, handle);
}

fn forget(run: &Arc<Run>, handle: i64) {
    lock(&RUNS).remove(handle);
    let mut active = lock(&ACTIVE);
    if active.as_ref().is_some_and(|a| Arc::ptr_eq(a, run)) {
        *active = None;
    }
}

fn clear_exception(env: &mut JNIEnv) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
}

/// Calls the listener in a local frame, then describes (in logcat) and
/// clears any exception it threw. None if the call failed.
fn invoke<R>(
    env: &mut JNIEnv,
    listener: &JObject,
    f: impl FnOnce(&mut JNIEnv, &JObject) -> jni::errors::Result<R>,
) -> Option<R> {
    let out = env.with_local_frame(8, |env| f(env, listener));
    clear_exception(env);
    out.ok()
}

/// Calls the run's listener unless the run ended.
fn call<R>(
    env: &mut JNIEnv,
    run: &Run,
    f: impl FnOnce(&mut JNIEnv, &JObject) -> jni::errors::Result<R>,
) -> Option<R> {
    let gate = lock(&run.gate);
    if !gate.open() {
        return None;
    }
    let out = invoke(env, &run.listener, f);
    drop(gate);
    out
}

fn state(env: &mut JNIEnv, l: &JObject, state: State, detail: &str) -> jni::errors::Result<()> {
    let detail = env.new_string(detail)?;
    env.call_method(
        l,
        "onState",
        "(ILjava/lang/String;)V",
        &[JValue::Int(state as i32), JValue::Object(&detail)],
    )
    .map(drop)
}

/// Moves the gate and, if it moved, tells the listener the new state, then
/// for a new session `onSession`, under one lock so that nothing comes between.
fn tell(
    env: &mut JNIEnv,
    run: &Run,
    change: impl FnOnce(&mut Gate) -> Option<(State, String)>,
    session: Option<(&Welcome, bool)>,
) {
    let mut gate = lock(&run.gate);
    let Some((new, detail)) = change(&mut gate) else {
        return;
    };
    invoke(env, &run.listener, |env, l| state(env, l, new, &detail));
    if let Some((w, relayed)) = session {
        let args = [
            JValue::Int(i32::from(w.width)),
            JValue::Int(i32::from(w.height)),
            JValue::Int(w.codec as i32),
            JValue::Int(i32::from(w.fps)),
            JValue::Bool(relayed.into()),
        ];
        invoke(env, &run.listener, |env, l| {
            env.call_method(l, "onSession", "(IIIIZ)V", &args).map(drop)
        });
    }
    drop(gate);
}

/// The session handler: passes the stream to the listener, on the network thread.
struct Phone<'a, 'e> {
    env: &'a mut JNIEnv<'e>,
    run: &'a Run,
    keyframes: KeyframeLimiter,
}

impl Phone<'_, '_> {
    fn call<R>(
        &mut self,
        f: impl FnOnce(&mut JNIEnv, &JObject) -> jni::errors::Result<R>,
    ) -> Option<R> {
        self.run.busy.store(true, SeqCst);
        let out = call(self.env, self.run, f);
        self.run.beat();
        self.run.busy.store(false, SeqCst);
        out
    }

    /// CONNECTED and `onSession`, for the first session and each one after.
    fn session(&mut self, w: &Welcome, relayed: bool) {
        self.run.busy.store(true, SeqCst);
        let detail = connected_detail(relayed);
        tell(
            self.env,
            self.run,
            |g| {
                g.connected(relayed)
                    .then(|| (State::Connected, detail.into()))
            },
            Some((w, relayed)),
        );
        self.run.beat();
        self.run.busy.store(false, SeqCst);
    }
}

impl Handler for Phone<'_, '_> {
    fn video_frame(&mut self, frame: &Frame) -> bool {
        let size = i32::try_from(frame.data.len()).unwrap_or(i32::MAX);
        let ts = i64::try_from(frame.ts_us).unwrap_or(i64::MAX);
        let key = frame.is_keyframe();
        let decoded = self.call(|env, l| {
            // SAFETY: the buffer points into `frame.data`, which outlives this
            // call; the listener may use it only during the call (the
            // contract), and only reads it.
            let data = unsafe {
                env.new_direct_byte_buffer(frame.data.as_ptr().cast_mut(), frame.data.len())?
            };
            env.call_method(
                l,
                "onVideoFrame",
                "(Ljava/nio/ByteBuffer;IZJ)Z",
                &[
                    JValue::Object(&data),
                    JValue::Int(size),
                    JValue::Bool(key.into()),
                    JValue::Long(ts),
                ],
            )?
            .z()
        });
        // No answer (the listener threw, or the buffer could not be made)
        // counts as a frame not decoded. A keyframe is asked for at most
        // every KEYFRAME_EVERY_MS: a failing decoder answers false on every frame.
        self.keyframes
            .answer(decoded.unwrap_or(false), self.run.now_ms())
    }

    fn cursor_shape(&mut self, mut shape: CursorShape) {
        let args = [shape.width, shape.height, shape.hot_x, shape.hot_y]
            .map(|v| JValue::Int(i32::from(v)));
        self.call(|env, l| {
            // SAFETY: the buffer points into `shape.rgba`, which outlives this
            // call; the listener may use it only during the call.
            let rgba =
                unsafe { env.new_direct_byte_buffer(shape.rgba.as_mut_ptr(), shape.rgba.len())? };
            env.call_method(
                l,
                "onCursorShape",
                "(IIIILjava/nio/ByteBuffer;)V",
                &[args[0], args[1], args[2], args[3], JValue::Object(&rgba)],
            )
            .map(drop)
        });
    }

    fn cursor_visible(&mut self, visible: bool) {
        self.call(|env, l| {
            env.call_method(
                l,
                "onCursorVisible",
                "(Z)V",
                &[JValue::Bool(visible.into())],
            )
            .map(drop)
        });
    }

    fn input_blocked(&mut self, blocked: bool) {
        log!("{}", session::input_blocked_line(blocked));
        self.call(|env, l| {
            env.call_method(l, "onInputBlocked", "(Z)V", &[JValue::Bool(blocked.into())])
                .map(drop)
        });
    }

    fn input_blocked_reset(&mut self) {
        self.call(|env, l| {
            env.call_method(l, "onInputBlocked", "(Z)V", &[JValue::Bool(false.into())])
                .map(drop)
        });
    }

    fn stats(&mut self, stats: &Stats) {
        let line = stats.summary();
        self.call(|env, l| {
            let line = env.new_string(line)?;
            env.call_method(
                l,
                "onStats",
                "(Ljava/lang/String;)V",
                &[JValue::Object(&line)],
            )
            .map(drop)
        });
    }

    fn idle(&mut self) {
        self.run.beat();
        // The session is running: if the watchdog took a long pause for a
        // lost session, it was not one.
        tell(
            self.env,
            self.run,
            |g| {
                g.heal()
                    .map(|relayed| (State::Connected, connected_detail(relayed).into()))
            },
            None,
        );
    }

    fn new_session(&mut self, w: &Welcome, relayed: bool) {
        self.session(w, relayed);
    }
}
