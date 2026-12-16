//! macOS front end: a winit window whose content is a Metal layer fed by
//! VideoToolbox, plus input capture.
//!
//! Threads: the main thread owns the window and forwards input straight to the
//! socket; the network thread receives, decodes and presents. A frame never
//! crosses a thread boundary between arriving and being shown.

mod clip;
mod mic;
mod overlay;
mod render;
mod video;

// The pasteboard as the sessions' clipboard, once `run` has set it up.
pub(crate) use clip::installed as clipboard;

use crate::keymap::{mac_modifier, scancode, Held, SC_CAPS};
use crate::menu::{Action, Menu, MenuKey, MicNote};
use crate::session::{self, Control, Exit, Handler, InputTx, Stats};
use crate::settings::{Key as Pref, Pinned, Store, Unconfirmed};
use crate::Args;
use hyperspace_proto::cursor::CursorShape;
use hyperspace_proto::frag::Frame;
use hyperspace_proto::input::InputEvent;
use hyperspace_proto::log;
use hyperspace_proto::wire::Welcome;
use objc2::rc::{autoreleasepool, Retained};
use objc2_core_graphics::{CGEventFlags, CGEventSource, CGEventSourceStateID};
use objc2_quartz_core::CAMetalLayer;
use render::{letterbox, Renderer};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use video::Decoder;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorIcon, CustomCursor, Fullscreen, Window, WindowId};

extern "C" {
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
/// After a quit, how long the window waits for the network thread to say
/// goodbye to the host and report back.
const STOP_WAIT: Duration = Duration::from_millis(600);
/// The same through the relay: the goodbye's 300 ms on the relay link
/// (`hyperspace_bridge::GOODBYE_PAUSE`), then the link's close, which waits
/// a second at most for the relay's answer.
const STOP_WAIT_RELAYED: Duration = Duration::from_millis(1500);

/// State shared between the UI thread and the render thread.
#[derive(Default)]
pub struct UiShared {
    /// Window content size in physical pixels.
    pub surface_w: AtomicU32,
    pub surface_h: AtomicU32,
    /// Decoded picture size.
    pub video_w: AtomicU32,
    pub video_h: AtomicU32,
    pub occluded: AtomicBool,
    /// Ask the render thread to draw the last frame again.
    pub redraw: AtomicBool,
}

enum UserEvent {
    Cursor(CursorShape),
    CursorVisible(bool),
    /// A window on the PC refuses the remote mouse and keyboard, or no
    /// longer does.
    InputBlocked(bool),
    Stats(Stats),
    /// A new session replaced the last (after a reconnect). `fixed_bitrate`:
    /// its host takes no bitrate changes. `mic`: its host takes the
    /// microphone.
    Session { relayed: bool, fixed_bitrate: bool, mic: bool },
    Ended { exit: Exit, decoded: u64, presented: u64 },
    /// A stop signal came (Ctrl+C, a stop signal or a hangup): stop as a
    /// closed window does. The frames asked for arriving does not send it:
    /// that session ends on its own.
    Stop,
    /// The clipboard asks the main thread to read or write the pasteboard.
    Clip(clip::Ask),
    /// The microphone's level changed: a step of the menu's bar, or None
    /// once nothing is captured.
    MicLevel(Option<u8>),
    /// macOS's answer to its microphone dialog.
    MicAccess(bool),
    /// A setting from the menu needs a new session: one is on its way.
    Retuning,
    /// The session took this many of the settings the menu sent, the
    /// oldest first.
    Applied(usize),
    /// This many of them did not take, the oldest first: the session went
    /// back to the settings it had before them. With true the PC refused
    /// them; with false it never answered.
    Refused(usize, bool),
    /// The Mac's input changed: AVAudioEngine stopped this capture.
    MicChanged(u64),
}

/// Ends the window title while the PC refuses the remote mouse and keyboard.
/// Not seen in full screen, where the title bar is mostly out of view: the
/// client log says it there.
const INPUT_BLOCKED_NOTICE: &str = " - the PC is refusing the mouse and keyboard (a window there runs as administrator)";

/// Follows the PC's name in the window title while the microphone is
/// captured, first of the notices: it is never live without a sign.
const MIC_NOTICE: &str = " - microphone on";

/// The window title, before any statistics: they follow it, so a notice
/// stays in view when the title is cut short.
fn window_title(host: &str, relayed: bool, mic: bool, input_blocked: bool) -> String {
    format!(
        "hyperspace - {host}{}{}{}",
        if relayed { " (relay)" } else { "" },
        if mic { MIC_NOTICE } else { "" },
        if input_blocked { INPUT_BLOCKED_NOTICE } else { "" }
    )
}

fn log_connected(conn: &session::Connection) {
    let w = conn.welcome;
    log!(
        "connected {}: {}x{} @ {} fps, {}, {:.1} Mbit/s",
        conn.path(),
        w.width,
        w.height,
        w.fps,
        w.codec.name(),
        w.bitrate_kbps as f64 / 1000.0
    );
}

struct NetHandler {
    decoder: Decoder,
    renderer: Renderer,
    shared: Arc<UiShared>,
    proxy: EventLoopProxy<UserEvent>,
    stop: &'static AtomicBool,
    max_frames: Option<u64>,
    decoded: u64,
    print_stats: bool,
    last_surface: (u32, u32),
    /// Settings changed in the menu.
    controls: mpsc::Receiver<Control>,
}

impl Handler for NetHandler {
    fn video_frame(&mut self, frame: &Frame) -> bool {
        // Metal and CoreVideo hand out autoreleased objects; drain them per frame.
        autoreleasepool(|_| match self.decoder.decode(&frame.data, frame.is_keyframe()) {
            Ok(Some(image)) => {
                self.decoded += 1;
                self.renderer.present(&image, &self.shared);
                if self.max_frames.is_some_and(|m| self.decoded >= m) {
                    self.stop.store(true, Ordering::Relaxed);
                }
                true
            }
            Ok(None) => true,
            Err(e) => {
                log!("{e}; requesting a keyframe");
                false
            }
        })
    }

    fn cursor_shape(&mut self, shape: CursorShape) {
        let _ = self.proxy.send_event(UserEvent::Cursor(shape));
    }

    fn cursor_visible(&mut self, visible: bool) {
        let _ = self.proxy.send_event(UserEvent::CursorVisible(visible));
    }

    fn input_blocked(&mut self, blocked: bool) {
        log!("{}", session::input_blocked_line(blocked));
        let _ = self.proxy.send_event(UserEvent::InputBlocked(blocked));
    }

    fn input_blocked_reset(&mut self) {
        // The plain title again, but no line: input is not known to be
        // accepted, only no longer known to be refused.
        let _ = self.proxy.send_event(UserEvent::InputBlocked(false));
    }

    fn stats(&mut self, stats: &Stats) {
        if self.print_stats {
            log!("{}", stats.summary());
        }
        let _ = self.proxy.send_event(UserEvent::Stats(*stats));
    }

    fn new_session(&mut self, w: &Welcome, relayed: bool) {
        // The new stream starts over with its own parameter sets.
        self.decoder = Decoder::new(w.codec);
        let mic = crate::mic::granted(w);
        let _ = self.proxy.send_event(UserEvent::Session { relayed, fixed_bitrate: w.max_bitrate_kbps == 0, mic });
    }

    fn control(&mut self) -> Option<Control> {
        self.controls.try_recv().ok()
    }

    fn retuning(&mut self) {
        let _ = self.proxy.send_event(UserEvent::Retuning);
    }

    fn changes_applied(&mut self, n: usize) {
        let _ = self.proxy.send_event(UserEvent::Applied(n));
    }

    fn changes_refused(&mut self, n: usize, refused: bool) {
        let _ = self.proxy.send_event(UserEvent::Refused(n, refused));
    }

    fn idle(&mut self) {
        let want = (self.shared.surface_w.load(Ordering::Relaxed), self.shared.surface_h.load(Ordering::Relaxed));
        if self.shared.redraw.load(Ordering::Relaxed) || want != self.last_surface {
            self.last_surface = want;
            autoreleasepool(|_| self.renderer.refresh(&self.shared));
        }
    }
}

/// A key as the menu sees it.
fn menu_key(code: KeyCode) -> MenuKey {
    match code {
        KeyCode::Escape => MenuKey::Escape,
        KeyCode::ArrowUp => MenuKey::Up,
        KeyCode::ArrowDown => MenuKey::Down,
        KeyCode::ArrowLeft => MenuKey::Left,
        KeyCode::ArrowRight => MenuKey::Right,
        KeyCode::Enter | KeyCode::NumpadEnter => MenuKey::Enter,
        KeyCode::Space => MenuKey::Space,
        KeyCode::CapsLock | KeyCode::Fn => MenuKey::Modifier,
        c if mac_modifier(c).is_some() => MenuKey::Modifier,
        _ => MenuKey::Other,
    }
}

fn caps_lock_on() -> bool {
    CGEventSource::flags_state(CGEventSourceStateID::CombinedSessionState).contains(CGEventFlags::MaskAlphaShift)
}

struct Running {
    window: Window,
    input: Arc<InputTx>,
    /// The headless client's STOP, which Ctrl+C and the like set too.
    stop: &'static AtomicBool,
    shared: Arc<UiShared>,
    net: Option<JoinHandle<()>>,
    mods: ModifiersState,
    /// The keys held down on the PC.
    held: Held,
    buttons: u8,
    wheel: (f64, f64),
    /// The PC's name, at the head of the title.
    host: String,
    title: String,
    show_stats: bool,
    cursor_shape: Option<CursorShape>,
    cursor_scale: f64,
    stopping_since: Option<Instant>,
    /// The session goes through the relay.
    relayed: bool,
    /// The PC refuses the remote mouse and keyboard: the title says so.
    input_blocked: bool,
    fallback_video: (u32, u32),
    caps: bool,
    /// A copy was just read from the pasteboard: the next input waits until
    /// it is on its way, so a paste that follows finds it on the PC.
    clip_wait: bool,
    menu: Menu,
    overlay: overlay::Overlay,
    /// Where the menu's settings are saved.
    store: Store,
    /// The settings an option gave for this run: not saved.
    pinned: Pinned,
    /// Settings for the network thread to apply to the session.
    controls: mpsc::Sender<Control>,
    /// The settings the session uses, and those sent to it it has not taken
    /// yet: a session setting is saved only once the session takes it.
    unconfirmed: Unconfirmed,
    /// This display's refresh rate, the frame rate the "Display" setting asks.
    display_hz: u16,
    /// The frame rate the session asks for now.
    fps_sent: u16,
    /// The PC shows its cursor.
    host_cursor_visible: bool,
    /// The host's cursor image, when it sent one.
    custom_cursor: Option<CustomCursor>,
    /// The pointer is the menu's: the plain arrow shows instead of the PC's cursor.
    menu_cursor: bool,
    /// Where the microphone's sender finds the session.
    mic_sessions: Arc<crate::mic::Sessions>,
    /// The menu's settings are open: the sender sends the level only then.
    mic_watched: Arc<AtomicBool>,
    /// To the microphone's sender thread, started with the first capture.
    mic_tx: Option<mpsc::SyncSender<crate::mic::Msg>>,
    /// The microphone, while it is captured.
    mic_capture: Option<mic::Capture>,
    /// The last capture's number.
    mic_next_id: u64,
    /// The capture's restarts after input changes, since the switch went on.
    mic_restarts: crate::mic::Restarts,
    /// The session's host takes the microphone: its welcome says so.
    mic_granted: bool,
    /// macOS's microphone dialog is open.
    mic_asking: bool,
    proxy: EventLoopProxy<UserEvent>,
}

struct App {
    args: Args,
    proxy: EventLoopProxy<UserEvent>,
    running: Option<Running>,
    exit_code: i32,
}

pub fn run(args: &Args) -> i32 {
    // Ctrl+C, a stop signal or a hangup in the terminal that started the
    // window: the network thread says goodbye to the host, then reports the
    // end as it does after a quit. The handler only stores atomics (and may
    // _exit on a late repeat): it never touches the window or AppKit.
    crate::headless::stop_on_signal::install();
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    // No default menu: its Cmd+Q / Cmd+H / Cmd+W shortcuts belong to the remote machine.
    builder.with_default_menu(false);
    builder.with_activation_policy(ActivationPolicy::Regular);
    builder.with_activate_ignoring_other_apps(true);
    let event_loop = match builder.build() {
        Ok(l) => l,
        Err(e) => {
            crate::headless::err_line(&format!("error: cannot start the UI: {e}"));
            return 1;
        }
    };
    // The pasteboard, for the sessions' clipboard: set up here, on the main
    // thread, before any session starts.
    clip::install(event_loop.create_proxy());
    // A signal then stops the window as closing it does: the same deadline
    // closes it even if the network thread never reports back. It waits for
    // SIGNALLED, not STOP: the frames asked for set STOP too, and that run
    // ends when the session reports its end, with no deadline. Not joined:
    // main ends the process with exit() once the event loop returns.
    let proxy = event_loop.create_proxy();
    let _ = std::thread::Builder::new().name("stop-watch".into()).spawn(move || {
        while !crate::headless::stop_on_signal::SIGNALLED.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = proxy.send_event(UserEvent::Stop);
    });
    let mut app = App { args: args.clone(), proxy: event_loop.create_proxy(), running: None, exit_code: 0 };
    if let Err(e) = event_loop.run_app(&mut app) {
        crate::headless::err_line(&format!("error: {e}"));
        return 1;
    }
    app.exit_code
}

impl App {
    fn start(&mut self, el: &ActiveEventLoop) -> Result<Running, String> {
        // The menu's saved settings, except those an option gave for this run.
        let store = Store::new(self.args.settings_path.clone());
        let saved = store.load();
        // This run without the saved settings: the options and the defaults.
        let given = self.args.clone();
        self.args.apply(&saved);
        let mut prefs = self.args.in_use(&saved);
        let monitor = el.primary_monitor().or_else(|| el.available_monitors().next());
        // Match this display: more would be wasted, less would add latency.
        let hz = monitor.as_ref().and_then(|m| m.refresh_rate_millihertz()).map(|m| (m + 500) / 1000).unwrap_or(60);
        let display_hz = hz.clamp(30, 240) as u16;
        let fps_of = |a: &Args| if a.fps != 0 { a.fps } else { display_hz };
        let opts = self.args.session_options(fps_of(&self.args));
        // A PC that cannot start a stream with the saved settings must not
        // keep the window shut: the connect goes once more without them.
        let plain = given.session_options(fps_of(&given));
        let fallback = (session::hello_of(&opts) != session::hello_of(&plain)).then_some(&plain);
        let mut relay = self.args.relay_link();
        let stop: &'static AtomicBool = &crate::headless::STOP;
        let (conn, fell_back) = session::connect_at_launch(&opts, fallback, relay.as_mut(), stop)?;
        // Its reconnects too, and the menu shows that. The file keeps the
        // saved settings: the next launch tries them again.
        let opts = if fell_back {
            prefs = prefs.with_session_of(&given.in_use(&saved));
            plain
        } else {
            opts
        };
        let fps = opts.fps;
        self.args.remember(&conn);
        log_connected(&conn);
        let w = conn.welcome;

        // Pixel-exact when it fits, otherwise the largest size that does.
        let (vw, vh) = (w.width as f64, w.height as f64);
        let mut scale = 1.0f64;
        if let Some(m) = &monitor {
            let s = m.size();
            if s.width > 0 && s.height > 0 {
                scale = scale.min(s.width as f64 * 0.92 / vw).min(s.height as f64 * 0.82 / vh);
            }
        }
        let title = window_title(&self.args.host_name, conn.relayed, false, false);
        let relayed = conn.relayed;
        let mut attrs = Window::default_attributes()
            .with_title(title.clone())
            .with_inner_size(PhysicalSize::new((vw * scale).round().max(320.0) as u32, (vh * scale).round().max(200.0) as u32));
        if self.args.fullscreen {
            attrs = attrs.with_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        let window = el.create_window(attrs).map_err(|e| format!("cannot create window: {e}"))?;

        let (layer, overlay) = match window.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::AppKit(h)) => unsafe {
                let layer = raw_window_metal::Layer::from_ns_view(h.ns_view);
                let layer: Retained<CAMetalLayer> =
                    Retained::from_raw(layer.into_raw().as_ptr().cast()).ok_or("no Metal layer")?;
                // The menu's layers go on the same view, over the video.
                let overlay = overlay::Overlay::new(h.ns_view.as_ptr().cast()).ok_or("no layer for the menu")?;
                (layer, overlay)
            },
            _ => return Err("window has no AppKit handle".into()),
        };
        let renderer = Renderer::new(layer)?;

        let shared = Arc::new(UiShared::default());
        let size = window.inner_size();
        shared.surface_w.store(size.width, Ordering::Relaxed);
        shared.surface_h.store(size.height, Ordering::Relaxed);
        let mut menu = Menu::new(prefs, self.args.pinned.clone(), Instant::now());
        let sf = window.scale_factor();
        menu.resize(size.width as f64 / sf, size.height as f64 / sf);
        menu.session(w.max_bitrate_kbps == 0);
        if fell_back {
            menu.refused_at_launch();
        }
        let (controls, control_rx) = mpsc::channel::<Control>();

        let input = Arc::new(InputTx::new(conn.link.clone()));
        // Nothing goes to the microphone's session before it is switched on.
        let mic_sessions = Arc::new(crate::mic::Sessions::default());
        let mic_granted = mic_sessions.connected(&conn);
        let net = {
            let (input, shared, proxy) = (input.clone(), shared.clone(), self.proxy.clone());
            let sessions = mic_sessions.clone();
            let args = self.args.clone();
            let (max_frames, print_stats, codec) = (self.args.frames, self.args.stats, w.codec);
            std::thread::Builder::new()
                .name("net-decode-present".into())
                .spawn(move || {
                    // Highest scheduling class: keeps this thread on the
                    // performance cores and ahead of background work.
                    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
                    let mut h = NetHandler {
                        decoder: Decoder::new(codec),
                        renderer,
                        shared,
                        proxy: proxy.clone(),
                        stop,
                        max_frames,
                        decoded: 0,
                        print_stats,
                        last_surface: (0, 0),
                        controls: control_rx,
                    };
                    let mut on_connect = |c: &session::Connection| {
                        args.remember(c);
                        log_connected(c);
                        sessions.connected(c);
                    };
                    let exit = session::run_sessions(&opts, conn, &input, stop, &mut h, None, relay.as_mut(), &mut on_connect);
                    // The relay link's last counters go to the log before the window closes.
                    drop(relay);
                    let _ = proxy.send_event(UserEvent::Ended { exit, decoded: h.decoded, presented: h.renderer.presented });
                })
                .map_err(|e| format!("cannot start network thread: {e}"))?
        };
        window.focus_window();
        Ok(Running {
            window,
            input,
            stop,
            shared,
            net: Some(net),
            mods: ModifiersState::empty(),
            held: Held::new(self.args.key_mode),
            buttons: 0,
            wheel: (0.0, 0.0),
            host: self.args.host_name.clone(),
            title,
            show_stats: prefs.title_stats,
            cursor_shape: None,
            cursor_scale: 0.0,
            stopping_since: None,
            relayed,
            input_blocked: false,
            fallback_video: (w.width as u32, w.height as u32),
            caps: caps_lock_on(),
            clip_wait: false,
            menu,
            overlay,
            store,
            pinned: self.args.pinned.clone(),
            controls,
            unconfirmed: Unconfirmed::new(prefs),
            display_hz,
            fps_sent: fps,
            host_cursor_visible: true,
            custom_cursor: None,
            menu_cursor: false,
            mic_sessions,
            mic_watched: Arc::new(AtomicBool::new(false)),
            mic_tx: None,
            mic_capture: None,
            mic_next_id: 0,
            mic_restarts: Default::default(),
            mic_granted,
            mic_asking: false,
            proxy: self.proxy.clone(),
        })
    }
}

impl Running {
    fn stop_wait(&self) -> Duration {
        if self.relayed {
            STOP_WAIT_RELAYED
        } else {
            STOP_WAIT
        }
    }

    fn video_size(&self) -> (f64, f64) {
        let (w, h) = (self.shared.video_w.load(Ordering::Relaxed), self.shared.video_h.load(Ordering::Relaxed));
        if w == 0 || h == 0 {
            (self.fallback_video.0 as f64, self.fallback_video.1 as f64)
        } else {
            (w as f64, h as f64)
        }
    }

    /// Video rectangle inside the window, physical pixels.
    fn video_rect(&self) -> (f64, f64, f64, f64) {
        let s = self.window.inner_size();
        let (vw, vh) = self.video_size();
        letterbox(s.width as f64, s.height as f64, vw, vh)
    }

    /// macOS reports Caps Lock as a state, not a key: mirror changes as taps.
    fn sync_caps(&mut self) {
        let caps = caps_lock_on();
        if caps != self.caps {
            self.caps = caps;
            self.input.send_all(&[
                InputEvent::Key { scancode: SC_CAPS, down: true },
                InputEvent::Key { scancode: SC_CAPS, down: false },
            ]);
        }
    }

    fn release_all(&mut self) {
        let mut evs: Vec<InputEvent> = self.held.release_all();
        for button in 0..8u8 {
            if self.buttons & (1 << button) != 0 {
                evs.push(InputEvent::Button { button, down: false });
            }
        }
        self.buttons = 0;
        self.input.send_all(&evs);
    }

    fn begin_stop(&mut self, el: &ActiveEventLoop) {
        if self.stopping_since.is_none() {
            self.release_all();
            self.mic_stop();
            self.stop.store(true, Ordering::Relaxed);
            self.stopping_since = Some(Instant::now());
            // The network thread says goodbye to the host (and closes the
            // relay link) and reports back; don't wait forever if it cannot.
            el.set_control_flow(ControlFlow::WaitUntil(Instant::now() + self.stop_wait() + Duration::from_millis(100)));
        }
    }

    /// Show the host's cursor image, sized to match the video's on-screen scale.
    fn apply_cursor(&mut self, el: &ActiveEventLoop) {
        let Some(shape) = &self.cursor_shape else { return };
        let (_, _, w, _) = self.video_rect();
        let (vw, _) = self.video_size();
        // Cursor images are sized in points; the video is scaled in pixels.
        let scale = (w / vw / self.window.scale_factor()).clamp(0.1, 4.0);
        let mut scaled = shape.scaled(scale);
        // AppKit expects premultiplied alpha; the wire format is straight alpha.
        for px in scaled.rgba.chunks_exact_mut(4) {
            let a = px[3] as u32;
            for c in &mut px[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
        if let Ok(src) = CustomCursor::from_rgba(scaled.rgba, scaled.width, scaled.height, scaled.hot_x, scaled.hot_y) {
            let cursor = el.create_custom_cursor(src);
            if !self.menu_cursor {
                self.window.set_cursor(cursor.clone());
            }
            self.custom_cursor = Some(cursor);
            self.cursor_scale = scale;
        }
    }

    /// Does what the menu asked, then shows it as it is now. After every
    /// window event, and when the menu's time is up.
    fn menu_update(&mut self, el: &ActiveEventLoop) {
        for action in self.menu.take_actions() {
            match action {
                Action::Release => self.release_all(),
                // Saved once the session takes it.
                Action::Changed(key) if key.in_session() => self.apply_pref(key),
                Action::Changed(key) => {
                    self.save(key);
                    self.apply_pref(key);
                }
                Action::Moved => self.save(Pref::MenuPosition),
                Action::Mic(on) => self.mic_switch(on),
                Action::Disconnect => self.begin_stop(el),
            }
        }
        // Over the menu, the plain arrow, even where the PC hides its cursor.
        let menu_cursor = self.menu.holds_pointer();
        if menu_cursor != self.menu_cursor {
            self.menu_cursor = menu_cursor;
            if menu_cursor {
                self.window.set_cursor(CursorIcon::Default);
                self.window.set_cursor_visible(true);
            } else {
                match &self.custom_cursor {
                    Some(c) => self.window.set_cursor(c.clone()),
                    None => self.window.set_cursor(CursorIcon::Default),
                }
                self.window.set_cursor_visible(self.host_cursor_visible);
            }
        }
        self.mic_watched.store(self.menu.shows_level(), Ordering::Relaxed);
        self.overlay.draw(&self.menu.scene(), self.window.scale_factor());
    }

    /// The menu's microphone switch. On, it needs the host to take it, then
    /// macOS's permission, before anything is captured.
    fn mic_switch(&mut self, on: bool) {
        if !on {
            return self.mic_stop();
        }
        self.mic_restarts.clear();
        if !self.mic_granted {
            return self.mic_not_taken();
        }
        match mic::access() {
            mic::Access::Granted => self.mic_want(),
            mic::Access::Undecided => {
                self.menu.set_mic_note(Some(MicNote::Asking));
                // Asked once: switching off and on meanwhile waits for the same answer.
                if !self.mic_asking {
                    self.mic_asking = true;
                    mic::ask(self.proxy.clone());
                }
            }
            mic::Access::Refused => {
                log!("macOS refuses the microphone to this terminal");
                self.menu.set_mic(false);
                self.menu.set_mic_note(Some(MicNote::Refused));
            }
            mic::Access::Restricted => {
                log!("this Mac does not allow the microphone: its administrator forbids it");
                self.menu.set_mic(false);
                self.menu.set_mic_note(Some(MicNote::Restricted));
            }
            mic::Access::Unavailable => {
                log!("the microphone cannot be used: no AVFoundation");
                self.menu.set_mic(false);
                self.menu.set_mic_note(Some(MicNote::Failed));
            }
        }
    }

    /// macOS answered its dialog.
    fn mic_access(&mut self, granted: bool) {
        self.mic_asking = false;
        if !self.menu.mic() {
            return;
        }
        if granted {
            self.menu.set_mic_note(None);
            self.mic_want();
        } else {
            log!("macOS refuses the microphone to this terminal");
            self.menu.set_mic(false);
            self.menu.set_mic_note(Some(MicNote::Refused));
        }
    }

    /// macOS allows the microphone: capture it if the session's host takes it.
    fn mic_want(&mut self) {
        if self.mic_granted {
            self.mic_start();
        } else {
            self.mic_not_taken();
        }
    }

    /// The switch goes back off: the host does not take the microphone.
    fn mic_not_taken(&mut self) {
        log!("the host does not take the microphone");
        self.menu.set_mic(false);
        self.menu.set_mic_note(Some(MicNote::NotTaken));
    }

    /// A new session (after a reconnect): `granted` says whether its host
    /// takes the microphone.
    fn mic_session(&mut self, granted: bool) {
        self.mic_granted = granted;
        // Off, or still waiting for macOS: the switch decides later.
        if !self.menu.mic() || self.mic_asking {
            return;
        }
        if granted {
            self.mic_start();
        } else {
            self.mic_stop();
            self.mic_not_taken();
        }
    }

    /// The microphone's sender thread, started the first time it is needed.
    fn mic_sender(&mut self) -> Option<mpsc::SyncSender<crate::mic::Msg>> {
        if self.mic_tx.is_none() {
            let (tx, rx) = crate::mic::channel();
            let (sessions, watched, proxy) = (self.mic_sessions.clone(), self.mic_watched.clone(), self.proxy.clone());
            // Not joined: it ends with the window, or with the process.
            let spawned = std::thread::Builder::new().name("mic-send".into()).spawn(move || {
                // Sound sent late is heard late: ahead of background work.
                unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
                let show = &mut |level| proxy.send_event(UserEvent::MicLevel(level)).is_ok();
                crate::mic::run(rx, &sessions, &watched, show);
            });
            if let Err(e) = spawned {
                log!("cannot start the microphone's sender: {e}");
                return None;
            }
            self.mic_tx = Some(tx);
        }
        self.mic_tx.clone()
    }

    /// Captures the microphone, unless it already is.
    fn mic_start(&mut self) {
        if self.mic_capture.is_some() {
            return;
        }
        let started = match self.mic_sender() {
            Some(tx) => {
                self.mic_next_id += 1;
                mic::Capture::start(tx, self.mic_next_id, self.proxy.clone())
            }
            None => Err("no sender".into()),
        };
        match started {
            Ok(c) => {
                self.mic_capture = Some(c);
                self.menu.set_mic_note(None);
                log!("microphone on");
            }
            Err(e) => {
                log!("the microphone could not start: {e}");
                self.mic_off();
                self.menu.set_mic(false);
                self.menu.set_mic_note(Some(MicNote::Failed));
            }
        }
        self.mic_shown();
    }

    /// The switch goes off, or the session ends: the capture stops and the
    /// burst ends with its LAST packet. Only here: each end makes the host
    /// put the PC's recording default back.
    fn mic_stop(&mut self) {
        if self.mic_capture.take().is_some() {
            log!("microphone off");
            self.mic_shown();
        }
        self.mic_off();
    }

    /// The microphone's signs, the menu's red dot and the title, follow the
    /// capture: never captured without them.
    fn mic_shown(&mut self) {
        self.menu.set_mic_live(self.mic_capture.is_some());
        self.retitle();
    }

    /// The title as things are now. Statistics follow it again at their
    /// next second.
    fn retitle(&mut self) {
        let title = window_title(&self.host, self.relayed, self.mic_capture.is_some(), self.input_blocked);
        if title != self.title {
            self.title = title;
            self.window.set_title(&self.title);
        }
    }

    fn mic_off(&self) {
        if let Some(tx) = &self.mic_tx {
            let _ = tx.send(crate::mic::Msg::Off);
        }
    }

    /// AVAudioEngine stopped the capture (the Mac's input changed): start
    /// again on the new default input. The burst goes on through the new
    /// capture, so the PC keeps its default; an input that keeps going away
    /// switches the microphone off.
    fn mic_restart(&mut self, why: &str) {
        if self.mic_capture.take().is_none() {
            return;
        }
        if self.mic_restarts.allow(Instant::now()) {
            log!("{why}: starting the microphone again");
            self.mic_start();
        } else {
            log!("{why}, too often: switching the microphone off");
            self.mic_off();
            self.menu.set_mic(false);
            self.menu.set_mic_note(Some(MicNote::Failed));
            self.mic_shown();
        }
    }

    /// About once a second, in case AVAudioEngine stopped without a word.
    fn mic_check(&mut self) {
        if self.mic_capture.as_ref().is_some_and(|c| !c.running()) {
            self.mic_restart("the microphone stopped by itself");
        }
    }

    /// Saves a setting the menu changed, unless an option set it for this run.
    /// One the session uses is saved as the session took it.
    fn save(&self, key: Pref) {
        if self.pinned.by(key).is_some() {
            return;
        }
        let prefs = if key.in_session() { self.unconfirmed.confirmed() } else { self.menu.prefs() };
        if let Err(e) = self.store.save(prefs, &[key]) {
            log!("{e}");
        }
    }

    /// Sends a setting to the session, which reports in order whether it
    /// took it.
    fn send(&mut self, key: Pref, control: Control) {
        if self.controls.send(control).is_ok() {
            self.unconfirmed.sent(key, self.menu.prefs());
        }
    }

    /// Settings sent to the session did not take (`refused` by the PC, or
    /// never answered): the menu shows them as they were, and none of them
    /// is saved.
    fn refused(&mut self, n: usize, refused: bool) {
        let keys = self.unconfirmed.refused(n);
        let before = *self.unconfirmed.confirmed();
        if refused {
            self.menu.refused(&keys, &before);
        } else {
            self.menu.unanswered(&keys, &before);
        }
        if keys.contains(&Pref::Fps) {
            self.fps_sent = if before.fps == 0 { self.display_hz } else { before.fps };
        }
    }

    /// Puts a setting the menu changed to use.
    fn apply_pref(&mut self, key: Pref) {
        let p = *self.menu.prefs();
        match key {
            Pref::Bitrate => self.send(key, Control::Bitrate(p.bitrate_kbps)),
            Pref::Fps => {
                let fps = if p.fps == 0 { self.display_hz } else { p.fps };
                if fps != self.fps_sent {
                    self.send(key, Control::Fps(fps));
                    self.fps_sent = fps;
                } else if self.unconfirmed.unsent(key, &p) {
                    // "Display" at the rate the session already has.
                    self.save(key);
                }
            }
            Pref::Codec => self.send(key, Control::Codecs(p.codecs)),
            Pref::Clipboard => self.send(key, Control::Clipboard(crate::clipboard::chosen(false, p.clipboard))),
            Pref::Keys => {
                // Nothing stays held on the PC under the old mapping.
                self.release_all();
                self.held = Held::new(p.key_mode);
            }
            Pref::Fullscreen => self.window.set_fullscreen(p.fullscreen.then_some(Fullscreen::Borderless(None))),
            Pref::TitleStats => {
                self.show_stats = p.title_stats;
                if !self.show_stats {
                    self.window.set_title(&self.title);
                }
            }
            Pref::MenuShortcut | Pref::MenuPosition => {}
        }
    }

    fn on_window_event(&mut self, el: &ActiveEventLoop, event: WindowEvent) {
        if self.clip_wait
            && matches!(
                event,
                WindowEvent::KeyboardInput { .. }
                    | WindowEvent::MouseInput { .. }
                    | WindowEvent::MouseWheel { .. }
                    | WindowEvent::CursorMoved { .. }
            )
        {
            self.clip_wait = false;
            clip::wait_sent();
        }
        match event {
            WindowEvent::CloseRequested => self.begin_stop(el),
            WindowEvent::Resized(size) => {
                self.shared.surface_w.store(size.width, Ordering::Relaxed);
                self.shared.surface_h.store(size.height, Ordering::Relaxed);
                let (_, _, w, _) = self.video_rect();
                let scale = w / self.video_size().0 / self.window.scale_factor();
                if self.cursor_shape.is_some() && (scale / self.cursor_scale.max(1e-6) - 1.0).abs() > 0.08 {
                    self.apply_cursor(el);
                }
                let sf = self.window.scale_factor();
                self.menu.resize(size.width as f64 / sf, size.height as f64 / sf);
                // Full screen may have changed by the window's own button.
                self.menu.set_fullscreen(self.window.fullscreen().is_some());
            }
            WindowEvent::Occluded(o) => {
                self.shared.occluded.store(o, Ordering::Relaxed);
                if !o {
                    self.shared.redraw.store(true, Ordering::Relaxed);
                }
            }
            WindowEvent::Focused(false) => {
                self.clip_wait = false;
                self.release_all();
                self.menu.focus_lost();
            }
            WindowEvent::Focused(true) => {
                self.clip_wait = clip::focus_gained();
                self.sync_caps();
            }
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::CursorMoved { position, .. } => {
                let sf = self.window.scale_factor();
                self.menu.pointer_moved((position.x / sf, position.y / sf));
                if self.menu.holds_pointer() {
                    return;
                }
                let (x, y, w, h) = self.video_rect();
                if w > 0.0 && h > 0.0 {
                    let nx = ((position.x - x) / w).clamp(0.0, 1.0);
                    let ny = ((position.y - y) / h).clamp(0.0, 1.0);
                    self.input.send(InputEvent::MouseAbs { x: (nx * 65535.0).round() as u16, y: (ny * 65535.0).round() as u16 });
                }
            }
            WindowEvent::CursorLeft { .. } => self.menu.pointer_left(),
            WindowEvent::MouseInput { state, button, .. } => {
                let b = match button {
                    MouseButton::Left => 0u8,
                    MouseButton::Right => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Back => 3,
                    MouseButton::Forward => 4,
                    MouseButton::Other(_) => return,
                };
                let down = state == ElementState::Pressed;
                // Never a release the PC got no press for.
                if !self.menu.button(b, down) || (!down && self.buttons & (1 << b) == 0) {
                    return;
                }
                if down {
                    self.buttons |= 1 << b;
                } else {
                    self.buttons &= !(1 << b);
                }
                self.input.send(InputEvent::Button { button: b, down });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if !self.menu.wheel() {
                    return;
                }
                // Host units: 120 per wheel detent, positive = up / right.
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (-(x as f64) * 120.0, y as f64 * 120.0),
                    MouseScrollDelta::PixelDelta(p) => {
                        let k = 1.5 / self.window.scale_factor();
                        (-p.x * k, p.y * k)
                    }
                };
                self.wheel.0 += dx;
                self.wheel.1 += dy;
                let (ix, iy) = (self.wheel.0.trunc(), self.wheel.1.trunc());
                if ix != 0.0 || iy != 0.0 {
                    self.wheel.0 -= ix;
                    self.wheel.1 -= iy;
                    self.input.send(InputEvent::Wheel {
                        dx: ix.clamp(-32000.0, 32000.0) as i16,
                        dy: iy.clamp(-32000.0, 32000.0) as i16,
                    });
                }
            }
            WindowEvent::KeyboardInput { event, is_synthetic, .. } => {
                if is_synthetic {
                    return;
                }
                let down = event.state == ElementState::Pressed;
                // The Mac's code for the key: how the menu knows its release.
                let id = event.physical_key.to_scancode().unwrap_or(u32::MAX);
                // Local shortcuts: Ctrl+Option+Cmd + letter (by the letter the
                // layout prints, so they work on any keyboard layout).
                if down && self.mods.control_key() && self.mods.alt_key() && self.mods.super_key() {
                    if let Key::Character(c) = event.key_without_modifiers() {
                        let c = c.to_lowercase();
                        if matches!(c.as_str(), "f" | "s" | "m") {
                            self.held.shortcut_used();
                        }
                        match c.as_str() {
                            "q" => return self.begin_stop(el),
                            "f" => {
                                if !event.repeat {
                                    let fs = self.window.fullscreen().is_some();
                                    self.window.set_fullscreen((!fs).then_some(Fullscreen::Borderless(None)));
                                    self.menu.set_fullscreen(!fs);
                                }
                                return;
                            }
                            "s" => {
                                if !event.repeat {
                                    self.show_stats = !self.show_stats;
                                    if !self.show_stats {
                                        self.window.set_title(&self.title);
                                    }
                                    self.menu.set_title_stats(self.show_stats);
                                }
                                return;
                            }
                            "m" => {
                                if !event.repeat {
                                    self.menu.toggle(id);
                                }
                                return;
                            }
                            _ => {}
                        }
                    }
                }
                let PhysicalKey::Code(code) = event.physical_key else { return };
                // The menu takes the keys while the pointer is over it; a
                // double Escape calls it up. A key goes where its press went
                // until it comes up.
                let to_pc = if down {
                    self.menu.key_down(id, menu_key(code), event.repeat, Instant::now())
                } else {
                    self.menu.key_up(id)
                };
                if !to_pc {
                    return;
                }
                let Some(sc) = scancode(code, self.held.mode()) else { return };
                if sc == SC_CAPS {
                    return self.sync_caps();
                }
                if down {
                    self.sync_caps();
                }
                // Modifier keys go by position: with --cmd-as-alt both
                // Command keys send the left Alt.
                let sent = match mac_modifier(code) {
                    Some(m) => self.held.modifier_key(m, down),
                    None if down && event.repeat => self.held.repeat(sc),
                    None => self.held.key(sc, down),
                };
                let Some((guard, key)) = sent else {
                    // Nothing to send: the release of a key we never
                    // forwarded (local shortcut), a Command key while the
                    // other holds the left Alt, or the repeat of a key
                    // released for the menu.
                    return;
                };
                if let Some(tap) = guard {
                    self.input.send_all(&tap);
                }
                self.input.send(key);
            }
            _ => {}
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.running.is_some() {
            return;
        }
        match self.start(el) {
            Ok(r) => self.running = Some(r),
            // Ctrl+C (or the like) while connecting.
            Err(e) if e == session::STOPPED => {
                self.exit_code = crate::headless::stopped_before_session(self.args.frames);
                el.exit();
            }
            Err(e) => {
                crate::headless::err_line(&format!("error: {e}"));
                self.exit_code = 1;
                el.exit();
            }
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if let Some(r) = self.running.as_mut() {
            r.on_window_event(el, event);
            r.menu_update(el);
        }
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: UserEvent) {
        let Some(r) = self.running.as_mut() else { return };
        match event {
            UserEvent::Cursor(shape) => {
                r.cursor_shape = Some(shape);
                r.apply_cursor(el);
            }
            UserEvent::CursorVisible(v) => {
                r.host_cursor_visible = v;
                if !r.menu_cursor {
                    r.window.set_cursor_visible(v);
                }
            }
            UserEvent::Session { relayed, fixed_bitrate, mic } => {
                r.menu.session(fixed_bitrate);
                r.mic_session(mic);
                r.relayed = relayed;
                r.retitle();
            }
            UserEvent::Retuning => r.menu.applying(),
            UserEvent::Applied(n) => {
                for key in r.unconfirmed.applied(n) {
                    r.save(key);
                }
            }
            UserEvent::Refused(n, refused) => r.refused(n, refused),
            UserEvent::InputBlocked(blocked) => {
                r.input_blocked = blocked;
                r.retitle();
            }
            UserEvent::Stats(s) => {
                // About once a second: time to see whether the capture still runs.
                r.mic_check();
                r.menu.stats(&s);
                if r.show_stats {
                    r.window.set_title(&format!("{} - {}", r.title, s.summary()));
                }
            }
            UserEvent::Ended { exit, decoded, presented } => {
                r.mic_stop();
                if let Some(t) = r.net.take() {
                    let _ = t.join();
                }
                log!("{} ({decoded} frames decoded, {presented} presented)", hyperspace_bridge::clause(&exit.describe()));
                let wanted = self.args.frames;
                self.exit_code = match (&exit, wanted) {
                    (Exit::Local, Some(n)) if decoded < n => 1,
                    (Exit::Local, _) => 0,
                    (Exit::Host(hyperspace_proto::wire::bye::QUIT), None) => 0,
                    _ => 1,
                };
                if self.exit_code == 0 && wanted.is_some() {
                    crate::headless::out_line(&format!("CLIENT OK decoded={decoded} presented={presented}"));
                }
                el.exit();
            }
            // Runs in full even though STOP is already set: begin_stop
            // checks only whether a stop is under way.
            UserEvent::Stop => r.begin_stop(el),
            UserEvent::Clip(ask) => {
                if clip::on_ask(ask, r.window.has_focus()) {
                    r.clip_wait = true;
                }
            }
            UserEvent::MicLevel(level) => {
                if r.mic_capture.is_some() {
                    r.menu.set_mic_level(level);
                }
            }
            UserEvent::MicAccess(granted) => r.mic_access(granted),
            UserEvent::MicChanged(id) => {
                // An older capture's word comes late: only the running one's.
                if r.mic_capture.as_ref().is_some_and(|c| c.id() == id) {
                    r.mic_restart("the Mac's input changed");
                }
            }
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let Some(r) = self.running.as_mut() else { return };
        if r.stopping_since.is_some_and(|t| t.elapsed() > r.stop_wait()) {
            el.exit();
        }
        // A pill the pointer never reached hides by itself; stats and
        // sessions change what the panel shows.
        r.menu.tick(Instant::now());
        r.menu_update(el);
        // While stopping, begin_stop's deadline stands.
        if r.stopping_since.is_none() {
            el.set_control_flow(match r.menu.deadline() {
                Some(t) => ControlFlow::WaitUntil(t),
                None => ControlFlow::Wait,
            });
        }
    }

    /// The Dock's Quit: AppKit's terminate: calls applicationWillTerminate:,
    /// where winit closes the windows (no CloseRequested), ends the event
    /// loop and calls this; AppKit calls exit() once it returns. So say
    /// goodbye to the host here, as a closed window does, waiting no longer
    /// than a closed window would. Every other way out gets here too, after
    /// the network thread has ended or after that wait: nothing to do then.
    fn exiting(&mut self, _el: &ActiveEventLoop) {
        let Some(r) = self.running.as_mut() else { return };
        r.mic_stop();
        if r.net.as_ref().is_none_or(|t| t.is_finished()) {
            return;
        }
        // As begin_stop does, unless a goodbye is already under way.
        let since = match r.stopping_since {
            Some(since) => since,
            None => {
                r.release_all();
                r.stop.store(true, Ordering::Relaxed);
                *r.stopping_since.insert(Instant::now())
            }
        };
        let until = since + r.stop_wait();
        while r.net.as_ref().is_some_and(|t| !t.is_finished()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_title_says_while_the_pc_refuses_the_mouse_and_keyboard() {
        assert_eq!(window_title("studio", false, false, false), "hyperspace - studio");
        assert_eq!(window_title("studio", true, false, false), "hyperspace - studio (relay)");
        assert_eq!(
            window_title("studio", false, false, true),
            "hyperspace - studio - the PC is refusing the mouse and keyboard (a window there runs as administrator)"
        );
        assert_eq!(
            window_title("studio", true, false, true),
            "hyperspace - studio (relay) - the PC is refusing the mouse and keyboard (a window there runs as \
             administrator)"
        );
        // Cleared: back to the plain title.
        assert_eq!(
            window_title("studio", true, false, true).replace(INPUT_BLOCKED_NOTICE, ""),
            window_title("studio", true, false, false)
        );
    }

    #[test]
    fn the_title_says_while_the_microphone_is_captured() {
        assert_eq!(window_title("studio", false, true, false), "hyperspace - studio - microphone on");
        // First of the notices, so the last cut when the title is too long.
        assert!(window_title("studio", true, true, true).starts_with("hyperspace - studio (relay) - microphone on - "));
        assert_eq!(
            window_title("studio", true, true, true).replace(MIC_NOTICE, ""),
            window_title("studio", true, false, true)
        );
    }
}
