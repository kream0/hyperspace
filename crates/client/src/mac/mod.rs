//! macOS front end: a winit window whose content is a Metal layer fed by
//! VideoToolbox, plus input capture.
//!
//! Threads: the main thread owns the window and forwards input straight to the
//! socket; the network thread receives, decodes and presents. A frame never
//! crosses a thread boundary between arriving and being shown.

mod clip;
mod render;
mod video;

// The pasteboard as the sessions' clipboard, once `run` has set it up.
pub(crate) use clip::installed as clipboard;

use crate::keymap::{scancode, EXT, SC_CAPS, SC_RCTRL};
use crate::session::{self, Exit, Handler, InputTx, Stats};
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
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use video::Decoder;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, PhysicalKey};
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CustomCursor, Fullscreen, Window, WindowId};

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
    /// A new session replaced the last (after a reconnect).
    Session { relayed: bool },
    Ended { exit: Exit, decoded: u64, presented: u64 },
    /// A stop signal came (Ctrl+C, a stop signal or a hangup): stop as a
    /// closed window does. The frames asked for arriving does not send it:
    /// that session ends on its own.
    Stop,
    /// The clipboard asks the main thread to read or write the pasteboard.
    Clip(clip::Ask),
}

/// Ends the window title while the PC refuses the remote mouse and keyboard.
/// Not seen in full screen, where the title bar is mostly out of view: the
/// client log says it there.
const INPUT_BLOCKED_NOTICE: &str = " - the PC is refusing the mouse and keyboard (a window there runs as administrator)";

/// The window title, before any statistics: they follow it, so a notice
/// stays in view when the title is cut short.
fn window_title(host: &str, relayed: bool, input_blocked: bool) -> String {
    format!(
        "hyperspace - {host}{}{}",
        if relayed { " (relay)" } else { "" },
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
            // TEMPORARY (F1 measurement): running totals; removed in the cleanup commit.
            log!("{}  decoded {}  presented {}", stats.summary(), self.decoded, self.renderer.presented);
        }
        let _ = self.proxy.send_event(UserEvent::Stats(*stats));
    }

    fn new_session(&mut self, w: &Welcome, relayed: bool) {
        // The new stream starts over with its own parameter sets.
        self.decoder = Decoder::new(w.codec);
        let _ = self.proxy.send_event(UserEvent::Session { relayed });
    }

    fn idle(&mut self) {
        let want = (self.shared.surface_w.load(Ordering::Relaxed), self.shared.surface_h.load(Ordering::Relaxed));
        if self.shared.redraw.load(Ordering::Relaxed) || want != self.last_surface {
            self.last_surface = want;
            autoreleasepool(|_| self.renderer.refresh(&self.shared));
        }
    }
}

const SC_LWIN: u16 = EXT | 0x5b;
const SC_RWIN: u16 = EXT | 0x5c;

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
    pressed: Vec<u16>,
    buttons: u8,
    wheel: (f64, f64),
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
    /// A local shortcut was used while Command was held.
    mask_win: bool,
    /// A copy was just read from the pasteboard: the next input waits until
    /// it is on its way, so a paste that follows finds it on the PC.
    clip_wait: bool,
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
        let monitor = el.primary_monitor().or_else(|| el.available_monitors().next());
        let fps = if self.args.fps != 0 {
            self.args.fps
        } else {
            // Match this display: more would be wasted, less would add latency.
            let hz = monitor.as_ref().and_then(|m| m.refresh_rate_millihertz()).map(|m| (m + 500) / 1000).unwrap_or(60);
            hz.clamp(30, 240) as u16
        };
        let opts = self.args.session_options(fps);
        let mut relay = self.args.relay_link();
        let stop: &'static AtomicBool = &crate::headless::STOP;
        let conn = session::connect(&opts, relay.as_mut(), stop)?;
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
        let title = window_title(&self.args.host_name, conn.relayed, false);
        let relayed = conn.relayed;
        let mut attrs = Window::default_attributes()
            .with_title(title.clone())
            .with_inner_size(PhysicalSize::new((vw * scale).round().max(320.0) as u32, (vh * scale).round().max(200.0) as u32));
        if self.args.fullscreen {
            attrs = attrs.with_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        let window = el.create_window(attrs).map_err(|e| format!("cannot create window: {e}"))?;

        let layer: Retained<CAMetalLayer> = match window.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::AppKit(h)) => unsafe {
                let layer = raw_window_metal::Layer::from_ns_view(h.ns_view);
                Retained::from_raw(layer.into_raw().as_ptr().cast()).ok_or("no Metal layer")?
            },
            _ => return Err("window has no AppKit handle".into()),
        };
        let renderer = Renderer::new(layer)?;

        let shared = Arc::new(UiShared::default());
        let size = window.inner_size();
        shared.surface_w.store(size.width, Ordering::Relaxed);
        shared.surface_h.store(size.height, Ordering::Relaxed);

        let input = Arc::new(InputTx::new(conn.link.clone()));
        let net = {
            let (input, shared, proxy) = (input.clone(), shared.clone(), self.proxy.clone());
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
                    };
                    let mut on_connect = |c: &session::Connection| {
                        args.remember(c);
                        log_connected(c);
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
            pressed: Vec::new(),
            buttons: 0,
            wheel: (0.0, 0.0),
            title,
            show_stats: true,
            cursor_shape: None,
            cursor_scale: 0.0,
            stopping_since: None,
            relayed,
            input_blocked: false,
            fallback_video: (w.width as u32, w.height as u32),
            caps: caps_lock_on(),
            mask_win: false,
            clip_wait: false,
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

    /// A Windows key that goes down and up with nothing in between opens the
    /// Start menu. When that "tap" is an artefact (Cmd+Tab away from the
    /// window, a local shortcut), slip a harmless key in before the release.
    fn win_mask() -> [InputEvent; 2] {
        [InputEvent::Key { scancode: SC_RCTRL, down: true }, InputEvent::Key { scancode: SC_RCTRL, down: false }]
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
        let mut evs: Vec<InputEvent> = Vec::new();
        if self.pressed.iter().any(|&k| k == SC_LWIN || k == SC_RWIN) {
            evs.extend(Self::win_mask());
        }
        self.mask_win = false;
        evs.extend(self.pressed.drain(..).rev().map(|scancode| InputEvent::Key { scancode, down: false }));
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
            self.window.set_cursor(el.create_custom_cursor(src));
            self.cursor_scale = scale;
        }
    }

    fn on_window_event(&mut self, el: &ActiveEventLoop, event: WindowEvent, cmd_as_ctrl: bool) {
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
            }
            WindowEvent::Focused(true) => {
                self.clip_wait = clip::focus_gained();
                self.sync_caps();
            }
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::CursorMoved { position, .. } => {
                let (x, y, w, h) = self.video_rect();
                if w > 0.0 && h > 0.0 {
                    let nx = ((position.x - x) / w).clamp(0.0, 1.0);
                    let ny = ((position.y - y) / h).clamp(0.0, 1.0);
                    self.input.send(InputEvent::MouseAbs { x: (nx * 65535.0).round() as u16, y: (ny * 65535.0).round() as u16 });
                }
            }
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
                if down {
                    self.buttons |= 1 << b;
                } else {
                    self.buttons &= !(1 << b);
                }
                self.input.send(InputEvent::Button { button: b, down });
            }
            WindowEvent::MouseWheel { delta, .. } => {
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
                // Local shortcuts: Ctrl+Option+Cmd + letter (by the letter the
                // layout prints, so they work on any keyboard layout).
                if down && self.mods.control_key() && self.mods.alt_key() && self.mods.super_key() {
                    if let Key::Character(c) = event.key_without_modifiers() {
                        let c = c.to_lowercase();
                        if matches!(c.as_str(), "f" | "s") {
                            self.mask_win = true;
                        }
                        match c.as_str() {
                            "q" => return self.begin_stop(el),
                            "f" => {
                                if !event.repeat {
                                    let fs = self.window.fullscreen().is_some();
                                    self.window.set_fullscreen((!fs).then_some(Fullscreen::Borderless(None)));
                                }
                                return;
                            }
                            "s" => {
                                if !event.repeat {
                                    self.show_stats = !self.show_stats;
                                    if !self.show_stats {
                                        self.window.set_title(&self.title);
                                    }
                                }
                                return;
                            }
                            _ => {}
                        }
                    }
                }
                let PhysicalKey::Code(code) = event.physical_key else { return };
                let Some(sc) = scancode(code, cmd_as_ctrl) else { return };
                if sc == SC_CAPS {
                    return self.sync_caps();
                }
                if down {
                    self.sync_caps();
                } else if (sc == SC_LWIN || sc == SC_RWIN) && std::mem::take(&mut self.mask_win) && self.pressed.contains(&sc) {
                    self.input.send_all(&Self::win_mask());
                }
                if down {
                    if !self.pressed.contains(&sc) {
                        self.pressed.push(sc);
                    }
                } else if let Some(i) = self.pressed.iter().position(|&k| k == sc) {
                    self.pressed.swap_remove(i);
                } else {
                    return; // release of a key we never forwarded (local shortcut)
                }
                self.input.send(InputEvent::Key { scancode: sc, down });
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
        let cmd_as_ctrl = self.args.cmd_as_ctrl;
        if let Some(r) = self.running.as_mut() {
            r.on_window_event(el, event, cmd_as_ctrl);
        }
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: UserEvent) {
        let Some(r) = self.running.as_mut() else { return };
        match event {
            UserEvent::Cursor(shape) => {
                r.cursor_shape = Some(shape);
                r.apply_cursor(el);
            }
            UserEvent::CursorVisible(v) => r.window.set_cursor_visible(v),
            UserEvent::Session { relayed } => {
                r.relayed = relayed;
                r.title = window_title(&self.args.host_name, relayed, r.input_blocked);
                r.window.set_title(&r.title);
            }
            UserEvent::InputBlocked(blocked) => {
                r.input_blocked = blocked;
                r.title = window_title(&self.args.host_name, r.relayed, blocked);
                r.window.set_title(&r.title);
            }
            UserEvent::Stats(s) => {
                if r.show_stats {
                    r.window.set_title(&format!("{} - {}", r.title, s.summary()));
                }
            }
            UserEvent::Ended { exit, decoded, presented } => {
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
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        if let Some(r) = &self.running {
            if r.stopping_since.is_some_and(|t| t.elapsed() > r.stop_wait()) {
                el.exit();
            }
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
        assert_eq!(window_title("studio", false, false), "hyperspace - studio");
        assert_eq!(window_title("studio", true, false), "hyperspace - studio (relay)");
        assert_eq!(
            window_title("studio", false, true),
            "hyperspace - studio - the PC is refusing the mouse and keyboard (a window there runs as administrator)"
        );
        assert_eq!(
            window_title("studio", true, true),
            "hyperspace - studio (relay) - the PC is refusing the mouse and keyboard (a window there runs as \
             administrator)"
        );
        // Cleared: back to the plain title.
        assert_eq!(
            window_title("studio", true, true).replace(INPUT_BLOCKED_NOTICE, ""),
            window_title("studio", true, false)
        );
    }
}
