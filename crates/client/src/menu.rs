//! The window client's menu, apart from AppKit: when it shows, where it
//! sits, what each row says and does, and which input it keeps from the PC.
//! Positions are in points from the window's top-left corner. The mac side
//! passes it the window's events and draws the scene it builds.
//!
//! Escape twice in quick succession shows a faint "Menu" pill; the pointer
//! over it makes it opaque, a click opens the settings. While the pointer is
//! over the menu, the mouse and keyboard stay off the PC. A click elsewhere,
//! or a key while the pointer is elsewhere, hides it, and control goes on.
//!
//! The microphone row is the one setting never saved: it is off at every
//! start, and only the app switches it on (see `crate::mic`).

use crate::keymap::Mode;
use crate::mic::LEVEL_STEPS;
use crate::session::Stats;
use crate::settings::{mbit_text, Key, Pinned, Prefs, Shortcut};
use hyperspace_proto::{wire, Codec};
use std::time::{Duration, Instant};

/// The most time between the two presses of a double Escape.
pub const DOUBLE_ESCAPE: Duration = Duration::from_millis(350);
/// A pill the pointer never reached hides after this long.
const PILL_TIMEOUT: Duration = Duration::from_secs(5);
/// How far a press moves before it drags, in points.
const DRAG_START: f64 = 3.0;
/// The room kept between the menu and the window's edges.
const MARGIN: f64 = 8.0;
const PILL: (f64, f64) = (64.0, 22.0);
const PANEL_W: f64 = 320.0;
const HEADER_H: f64 = 28.0;
const STATS_H: f64 = 20.0;
const ROW_H: f64 = 26.0;
/// Three lines of help.
const HINT_H: f64 = 52.0;
const PAD: f64 = 12.0;
const CLOSE_W: f64 = 32.0;
/// The value column of a row, and its arrows at each end.
const VALUE_W: f64 = 140.0;
const ARROW_W: f64 = 26.0;
/// The microphone's level bar, left in its value column: one segment per step.
const LEVEL_SEG_W: f64 = 5.0;
const LEVEL_GAP: f64 = 2.0;
const LEVEL_H: f64 = 8.0;
/// The microphone's sign while the menu is hidden: a red dot on a dark disc,
/// in the middle of where the pill sits.
const DOT: f64 = 14.0;
const DOT_CORE: f64 = 8.0;
/// How opaque the menu is while the pointer is not over it.
const PILL_ALPHA: f64 = 0.4;
const PANEL_ALPHA: f64 = 0.9;

/// Two presses of a key in quick succession.
pub struct DoubleTap {
    window: Duration,
    last: Option<Instant>,
}

impl DoubleTap {
    pub fn new(window: Duration) -> DoubleTap {
        DoubleTap { window, last: None }
    }

    /// A press of the key (not a repeat): true when it ends a pair. The
    /// next press starts a new one.
    pub fn press(&mut self, now: Instant) -> bool {
        match self.last.take() {
            Some(t) if now.saturating_duration_since(t) <= self.window => true,
            _ => {
                self.last = Some(now);
                false
            }
        }
    }

    /// Another key went down: no pair.
    pub fn other(&mut self) {
        self.last = None;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn contains(&self, (x, y): (f64, f64)) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// Red, green, blue and alpha, from 0 to 1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba(pub f64, pub f64, pub f64, pub f64);

const BACKGROUND: Rgba = Rgba(0.11, 0.11, 0.12, 1.0);
const LINE: Rgba = Rgba(1.0, 1.0, 1.0, 0.12);
const SELECTED: Rgba = Rgba(1.0, 1.0, 1.0, 0.1);
const TEXT: Rgba = Rgba(0.95, 0.95, 0.96, 1.0);
const DIM: Rgba = Rgba(0.6, 0.6, 0.63, 1.0);
const ON: Rgba = Rgba(0.45, 0.85, 0.5, 1.0);
const DANGER: Rgba = Rgba(1.0, 0.45, 0.42, 1.0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// What the menu draws, back to front.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Fill { rect: Rect, color: Rgba, radius: f64 },
    /// Text centred down its rectangle: one line cut short with an ellipsis,
    /// or, when `wrap`, lines from the top.
    Text { rect: Rect, text: String, size: f64, color: Rgba, align: Align, wrap: bool },
}

/// The menu as it looks now; no items when it is hidden.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    pub items: Vec<Item>,
    pub opacity: f64,
}

fn text(rect: Rect, s: impl Into<String>, size: f64, color: Rgba, align: Align) -> Item {
    Item::Text { rect, text: s.into(), size, color, align, wrap: false }
}

/// Where a box of this size sits for the position `pos`: fractions of the
/// room the view leaves it, across and down.
fn place(view: (f64, f64), size: (f64, f64), pos: (f32, f32)) -> Rect {
    let at = |v: f64, s: f64, f: f32| MARGIN + f as f64 * (v - 2.0 * MARGIN - s).max(0.0);
    Rect { x: at(view.0, size.0, pos.0), y: at(view.1, size.1, pos.1), w: size.0, h: size.1 }
}

/// The position that puts a box of this size with its top-left corner at
/// `corner`. Across a view too small for the box, the position stays.
fn position(view: (f64, f64), size: (f64, f64), corner: (f64, f64), was: (f32, f32)) -> (f32, f32) {
    let f = |v: f64, s: f64, c: f64, was: f32| {
        let room = v - 2.0 * MARGIN - s;
        if room <= 0.0 {
            was
        } else {
            ((c - MARGIN) / room).clamp(0.0, 1.0) as f32
        }
    };
    (f(view.0, size.0, corner.0, was.0), f(view.1, size.1, corner.1, was.1))
}

/// The rows of the settings panel, top to bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Microphone,
    Bitrate,
    Fps,
    Codec,
    Keys,
    Clipboard,
    Fullscreen,
    TitleStats,
    Shortcut,
    Disconnect,
}

pub const ROWS: [Row; 10] = [
    Row::Microphone,
    Row::Bitrate,
    Row::Fps,
    Row::Codec,
    Row::Keys,
    Row::Clipboard,
    Row::Fullscreen,
    Row::TitleStats,
    Row::Shortcut,
    Row::Disconnect,
];

const BITRATES: [u32; 6] = [0, 5_000, 10_000, 20_000, 40_000, 80_000];
const FRAME_RATES: [u32; 3] = [0, 30, 60];
const MODES: [Mode; 3] = [Mode::CmdAsWin, Mode::CmdAsCtrl, Mode::CmdAsAlt];

fn codecs() -> [u8; 3] {
    [wire::CODEC_MASK_ALL, Codec::Hevc.mask(), Codec::H264.mask()]
}

impl Row {
    /// The saved setting the row changes; None for the microphone and
    /// Disconnect.
    pub fn key(self) -> Option<Key> {
        Some(match self {
            Row::Microphone => return None,
            Row::Bitrate => Key::Bitrate,
            Row::Fps => Key::Fps,
            Row::Codec => Key::Codec,
            Row::Keys => Key::Keys,
            Row::Clipboard => Key::Clipboard,
            Row::Fullscreen => Key::Fullscreen,
            Row::TitleStats => Key::TitleStats,
            Row::Shortcut => Key::MenuShortcut,
            Row::Disconnect => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            Row::Microphone => "Microphone",
            Row::Bitrate => "Video bitrate",
            Row::Fps => "Frame rate",
            Row::Codec => "Codec",
            Row::Keys => "Command key sends",
            Row::Clipboard => "Shared clipboard",
            Row::Fullscreen => "Full screen",
            Row::TitleStats => "Stats in the title",
            Row::Shortcut => "Menu shortcut",
            Row::Disconnect => "Disconnect",
        }
    }

    fn help(self) -> &'static str {
        match self {
            Row::Microphone => {
                "Sends this Mac's microphone to the PC while on. Turn it on before you press record on the PC. \
                 Off at every start."
            }
            Row::Bitrate => "How much video the PC sends. Auto lets the PC choose. Applies at once, or by reconnecting.",
            Row::Fps => "Display follows this screen's refresh rate. Applies by reconnecting.",
            Row::Codec => {
                "Auto takes the best one the PC offers. Applies by reconnecting; if the PC refuses it, \
                 the one before comes back."
            }
            Row::Keys => "What the Command keys send to the PC. Applies at once.",
            Row::Clipboard => "Copy on one side, paste on the other. Applies by reconnecting.",
            Row::Fullscreen => "Also Ctrl+Option+Cmd+F.",
            Row::TitleStats => "Frame rate, bitrate and latency in the title bar. Also Ctrl+Option+Cmd+S.",
            Row::Shortcut => "What opens this menu. Ctrl+Option+Cmd+M always does.",
            Row::Disconnect => "Click to end the session and close the window. Also Ctrl+Option+Cmd+Q.",
        }
    }

    /// A row of choices, stepped both ways; the others are switches, or Disconnect.
    fn steps(self) -> bool {
        matches!(self, Row::Bitrate | Row::Fps | Row::Codec | Row::Keys | Row::Shortcut)
    }
}

/// The next value in a list sorted from low to high, round past the end
/// (or the one before). From a value not in the list: the nearest that way.
fn step(list: &[u32], cur: u32, forward: bool) -> u32 {
    let n = list.len();
    match list.iter().position(|&v| v == cur) {
        Some(i) if forward => list[(i + 1) % n],
        Some(i) => list[(i + n - 1) % n],
        None if forward => list.iter().copied().find(|&v| v > cur).unwrap_or(list[0]),
        None => list.iter().rev().copied().find(|&v| v < cur).unwrap_or(list[n - 1]),
    }
}

/// The next choice in a list, round past the end; the first from one not in it.
fn cycle<T: Copy + PartialEq>(list: &[T], cur: T, forward: bool) -> T {
    let n = list.len();
    match list.iter().position(|&v| v == cur) {
        Some(i) if forward => list[(i + 1) % n],
        Some(i) => list[(i + n - 1) % n],
        None => list[0],
    }
}

fn on_off(b: bool) -> &'static str {
    if b {
        "On"
    } else {
        "Off"
    }
}

/// What the menu shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown {
    Hidden,
    /// The small "Menu" pill.
    Pill,
    /// The settings panel.
    Open,
}

/// Why the microphone is not going to the PC, shown under the rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicNote {
    /// macOS is asking whether the microphone may be used.
    Asking,
    /// macOS said no, now or before.
    Refused,
    /// The Mac's administrator forbids the microphone.
    Restricted,
    /// The session's host did not take it: no virtual microphone ready,
    /// `--mic off` or `--view-only`, or a host older than 0.6.0, which
    /// answers the same way.
    NotTaken,
    /// The Mac's microphone could not start.
    Failed,
}

impl MicNote {
    fn text(self) -> &'static str {
        match self {
            MicNote::Asking => "Answer the macOS dialog to let the microphone be used.",
            MicNote::Refused => {
                "macOS refused microphone access: allow your terminal in System Settings > Privacy & Security > Microphone."
            }
            MicNote::Restricted => "This Mac does not allow the microphone: its administrator forbids it.",
            MicNote::NotTaken => {
                "The PC did not take the microphone: run hyperspace-host --mic-setup on the PC, or update its hyperspace."
            }
            MicNote::Failed => "This Mac's microphone could not start.",
        }
    }
}

/// What the panel's top line says in place of the stats, for a while.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Notice {
    /// A change is on its way: the client is reconnecting with it.
    Applying,
    /// The PC refused a change: the panel shows the settings from before it.
    Refused,
    /// The PC never answered a connect with a change (the link was down for
    /// all its tries): the panel shows the settings from before it.
    NoAnswer,
}

impl Notice {
    fn text(self) -> &'static str {
        match self {
            Notice::Applying => "Applying the new settings\u{2026}",
            Notice::Refused => "The PC refused the change: settings put back.",
            Notice::NoAnswer => "No answer from the PC: settings put back.",
        }
    }

    /// A change went back: the line stays until the next change, or until
    /// the panel is closed.
    fn put_back(self) -> bool {
        matches!(self, Notice::Refused | Notice::NoAnswer)
    }
}

/// What the app does after an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Let go of every key and button held on the PC: the menu takes the input.
    Release,
    /// A setting changed: apply it, and save it unless an option set it for the run.
    Changed(Key),
    /// The menu was moved: save where it is.
    Moved,
    /// The microphone was switched on or off.
    Mic(bool),
    Disconnect,
}

/// A key going down, as the menu sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKey {
    Escape,
    Up,
    Down,
    Left,
    Right,
    Enter,
    Space,
    /// Shift, Control, Option, Command, Caps Lock, Fn.
    Modifier,
    Other,
}

/// Where a point falls on the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Pill,
    /// The microphone's dot: a click on it opens the settings.
    Dot,
    Header,
    Close,
    /// A row, and whether the point is on its step-back arrow.
    Row(usize, bool),
    /// The panel, off its controls.
    Panel,
    Outside,
}

/// The left button went down on the menu and is not up yet.
#[derive(Clone, Copy, Debug)]
struct Press {
    at: (f64, f64),
    /// The box when it went down.
    origin: Rect,
    target: Target,
    dragging: bool,
}

pub struct Menu {
    prefs: Prefs,
    pinned: Pinned,
    view: (f64, f64),
    shown: Shown,
    pointer: Option<(f64, f64)>,
    /// The pointer is over the menu.
    hover: bool,
    shown_at: Instant,
    /// The pointer reached the pill: it no longer hides by itself.
    touched: bool,
    press: Option<Press>,
    /// The mouse buttons (bits by wire number) that went down on the menu:
    /// their release is the menu's too.
    captured: u8,
    /// The mouse buttons whose press went to the PC: while one is held the
    /// menu takes nothing, so a drag stays the PC's until it ends.
    pc_buttons: u8,
    selected: Option<usize>,
    /// The keys (by the Mac's key code) whose press was the menu's: their
    /// repeats and their release are the menu's too.
    taken: Vec<u32>,
    tap: DoubleTap,
    /// The host does not take bitrate changes (a stream from a file).
    fixed_bitrate: bool,
    stats: String,
    dropped: Option<u64>,
    notice: Option<Notice>,
    /// The microphone switch: on while the microphone goes to the PC, or is
    /// on its way there.
    mic: bool,
    mic_note: Option<MicNote>,
    /// The microphone's level, in steps up to [`LEVEL_STEPS`], while it is
    /// captured.
    mic_level: Option<u8>,
    /// The microphone is captured: while the menu is hidden, its dot shows.
    mic_live: bool,
    actions: Vec<Action>,
}

impl Menu {
    pub fn new(prefs: Prefs, pinned: Pinned, now: Instant) -> Menu {
        Menu {
            prefs,
            pinned,
            view: (0.0, 0.0),
            shown: Shown::Hidden,
            pointer: None,
            hover: false,
            shown_at: now,
            touched: false,
            press: None,
            captured: 0,
            pc_buttons: 0,
            selected: None,
            taken: Vec::new(),
            tap: DoubleTap::new(DOUBLE_ESCAPE),
            fixed_bitrate: false,
            stats: String::new(),
            dropped: None,
            notice: None,
            mic: false,
            mic_note: None,
            mic_level: None,
            mic_live: false,
            actions: Vec::new(),
        }
    }

    /// The settings in use, as the menu shows them.
    pub fn prefs(&self) -> &Prefs {
        &self.prefs
    }

    /// Full screen, or the stats in the title, changed by a shortcut: shown
    /// here, not saved.
    pub fn set_fullscreen(&mut self, on: bool) {
        self.prefs.fullscreen = on;
    }

    pub fn set_title_stats(&mut self, on: bool) {
        self.prefs.title_stats = on;
    }

    #[cfg(test)]
    fn shown(&self) -> Shown {
        self.shown
    }

    /// The microphone switch: on while the microphone goes, or is on its way.
    pub fn mic(&self) -> bool {
        self.mic
    }

    /// The microphone switch as the app sets it: off when it could not go.
    pub fn set_mic(&mut self, on: bool) {
        self.mic = on;
        if !on {
            self.mic_level = None;
        }
    }

    /// Why the microphone is not going, or None once it goes.
    pub fn set_mic_note(&mut self, note: Option<MicNote>) {
        self.mic_note = note;
    }

    /// The microphone's level while it is captured, or None.
    pub fn set_mic_level(&mut self, level: Option<u8>) {
        self.mic_level = level.map(|l| l.min(LEVEL_STEPS));
    }

    /// The settings are open: only then is the microphone's level wanted.
    pub fn shows_level(&self) -> bool {
        self.shown == Shown::Open
    }

    /// Whether the microphone is captured. While it is and the menu is
    /// hidden, a red dot shows where the pill sits, and takes the mouse as
    /// the pill does: never a click to the PC by accident.
    pub fn set_mic_live(&mut self, live: bool) {
        self.mic_live = live;
        self.rehover();
    }

    /// The mouse is the menu's: nothing of it goes to the PC.
    pub fn holds_pointer(&self) -> bool {
        self.box_rect().is_some() && (self.hover || self.press.is_some())
    }

    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    /// The window's size in points.
    pub fn resize(&mut self, w: f64, h: f64) {
        self.view = (w, h);
        self.rehover();
    }

    /// A session started: whether its host takes bitrate changes.
    pub fn session(&mut self, fixed_bitrate: bool) {
        self.fixed_bitrate = fixed_bitrate;
        self.dropped = None;
        if self.notice == Some(Notice::Applying) {
            self.notice = None;
        }
    }

    /// A change is on its way: the client reconnects with it, and the top
    /// line says so until the next session starts.
    pub fn applying(&mut self) {
        self.notice = Some(Notice::Applying);
    }

    /// The PC refused changes: `keys` go back to their values in `before`,
    /// and the top line says so until the next change, or until the panel
    /// is closed.
    pub fn refused(&mut self, keys: &[Key], before: &Prefs) {
        self.put_back(keys, before, Notice::Refused);
    }

    /// The PC never answered with changes: they go back as in
    /// [`Menu::refused`], and the top line says it did not answer.
    pub fn unanswered(&mut self, keys: &[Key], before: &Prefs) {
        self.put_back(keys, before, Notice::NoAnswer);
    }

    fn put_back(&mut self, keys: &[Key], before: &Prefs, notice: Notice) {
        for &key in keys {
            self.prefs.set_from(before, key);
        }
        if !keys.is_empty() {
            self.notice = Some(notice);
        }
    }

    /// The PC refused the saved settings at launch, and the session runs
    /// without them: the settings open on the red line. The first key or
    /// click away from them closes them, as always.
    pub fn refused_at_launch(&mut self) {
        self.notice = Some(Notice::Refused);
        self.open();
    }

    /// The last second's statistics, for the panel's top line.
    pub fn stats(&mut self, s: &Stats) {
        let dropped = self.dropped.map_or(0, |d| s.frames_dropped.saturating_sub(d)) as f64;
        self.dropped = Some(s.frames_dropped);
        let loss = if s.fps + dropped > 0.0 { dropped * 100.0 / (s.fps + dropped) } else { 0.0 };
        let latency = s.latency_ms.map_or("-".into(), |l| format!("{l:.0} ms"));
        self.stats = format!("Latency {latency}   {:.0} fps   {:.1} Mbit/s   Loss {loss:.1}%", s.fps, s.mbps);
        if s.relayed {
            self.stats += "   Relay";
        }
    }

    /// When `tick` has something to do next, if it ever has.
    pub fn deadline(&self) -> Option<Instant> {
        (self.shown == Shown::Pill && !self.touched && !self.hover).then(|| self.shown_at + PILL_TIMEOUT)
    }

    /// Hides a pill the pointer never reached once its time is up.
    pub fn tick(&mut self, now: Instant) {
        if self.deadline().is_some_and(|d| now >= d) {
            self.hide();
        }
    }

    /// Ctrl+Option+Cmd+M, with `key` the M: opens the settings, or hides
    /// them. The M is the menu's until it comes up.
    pub fn toggle(&mut self, key: u32) {
        self.take(key);
        if self.shown == Shown::Open {
            self.hide();
        } else {
            self.open();
        }
    }

    fn open(&mut self) {
        self.shown = Shown::Open;
        self.tap.other();
        self.selected = None;
        self.release();
        self.rehover();
    }

    /// The PC lets go of every key and button held there.
    fn release(&mut self) {
        self.pc_buttons = 0;
        self.actions.push(Action::Release);
    }

    fn show_pill(&mut self, now: Instant) {
        // Shown from hidden only: the pointer may be on the microphone's
        // dot, which let what is held through. The pill takes it.
        let on_dot = self.holds_pointer();
        self.shown = Shown::Pill;
        self.shown_at = now;
        self.touched = false;
        self.rehover();
        if on_dot && self.holds_pointer() {
            self.release();
        }
    }

    fn hide(&mut self) {
        if self.press.take().is_some_and(|p| p.dragging) {
            self.actions.push(Action::Moved);
        }
        if self.shown == Shown::Open && self.notice.is_some_and(Notice::put_back) {
            self.notice = None;
        }
        self.shown = Shown::Hidden;
        self.hover = false;
        self.selected = None;
        // The microphone's dot may be under the pointer.
        self.rehover();
    }

    /// Where the menu is: the pill, the settings, or, hidden while the
    /// microphone is captured, its dot.
    fn box_rect(&self) -> Option<Rect> {
        match self.shown {
            Shown::Hidden if self.mic_live => {
                let p = place(self.view, PILL, self.prefs.position);
                Some(Rect { x: p.x + (p.w - DOT) / 2.0, y: p.y + (p.h - DOT) / 2.0, w: DOT, h: DOT })
            }
            Shown::Hidden => None,
            Shown::Pill => Some(place(self.view, PILL, self.prefs.position)),
            Shown::Open => Some(place(self.view, self.panel_size(), self.prefs.position)),
        }
    }

    fn panel_size(&self) -> (f64, f64) {
        (PANEL_W, HEADER_H + STATS_H + ROWS.len() as f64 * ROW_H + HINT_H)
    }

    /// Whether the pointer is over the menu, now that something moved;
    /// never while a button pressed in the video is held. When the menu
    /// takes the mouse, the PC lets go of what was held; not for the
    /// microphone's dot, which lets the keys through. The row under the
    /// pointer is the selected one; off the panel, none is.
    fn rehover(&mut self) {
        let held = self.holds_pointer();
        self.hover =
            self.pc_buttons == 0 && matches!((self.pointer, self.box_rect()), (Some(p), Some(r)) if r.contains(p));
        self.touched |= self.hover;
        if self.holds_pointer() && !held && self.shown != Shown::Hidden {
            self.release();
        }
        if !self.hover {
            self.selected = None;
        } else if let (Shown::Open, Some(Target::Row(i, _))) = (self.shown, self.pointer.map(|p| self.target(p))) {
            self.selected = Some(i);
        }
    }

    fn target(&self, p: (f64, f64)) -> Target {
        let Some(r) = self.box_rect().filter(|r| r.contains(p)) else { return Target::Outside };
        if self.shown == Shown::Hidden {
            return Target::Dot;
        }
        if self.shown == Shown::Pill {
            return Target::Pill;
        }
        let y = p.1 - r.y;
        if y < HEADER_H {
            return if p.0 >= r.x + r.w - CLOSE_W { Target::Close } else { Target::Header };
        }
        let y = y - HEADER_H - STATS_H;
        if y < 0.0 || y >= ROWS.len() as f64 * ROW_H {
            return Target::Panel;
        }
        let i = (y / ROW_H) as usize;
        let value_x = r.x + r.w - PAD - VALUE_W;
        Target::Row(i, ROWS[i].steps() && p.0 >= value_x && p.0 < value_x + ARROW_W)
    }

    pub fn pointer_moved(&mut self, p: (f64, f64)) {
        self.pointer = Some(p);
        if let Some(press) = self.press.as_mut() {
            let (dx, dy) = (p.0 - press.at.0, p.1 - press.at.1);
            let drags = matches!(press.target, Target::Pill | Target::Header);
            if drags && !press.dragging && dx.hypot(dy) > DRAG_START {
                press.dragging = true;
            }
            if press.dragging {
                let o = press.origin;
                self.prefs.position = position(self.view, (o.w, o.h), (o.x + dx, o.y + dy), self.prefs.position);
            }
        }
        self.rehover();
    }

    /// The pointer left the window.
    pub fn pointer_left(&mut self) {
        self.pointer = None;
        self.rehover();
    }

    /// A mouse button (by its wire number) went down or up at the pointer.
    /// True: it goes to the PC. A release goes where its press went, and
    /// nowhere when the PC got no press for it.
    pub fn button(&mut self, button: u8, down: bool) -> bool {
        let bit = 1u8 << button.min(7);
        if !down {
            if self.pc_buttons & bit != 0 {
                self.pc_buttons &= !bit;
                self.rehover();
                return true;
            }
            if self.captured & bit == 0 {
                return false;
            }
            self.captured &= !bit;
            if button == 0 {
                if let Some(p) = self.press.take() {
                    self.released(p);
                }
            }
            self.rehover();
            return false;
        }
        if self.box_rect().is_none() || self.pc_buttons != 0 {
            self.pc_buttons |= bit;
            return true;
        }
        if self.holds_pointer() {
            self.captured |= bit;
            if let (0, None, true, Some(at), Some(origin)) = (button, self.press, self.hover, self.pointer, self.box_rect()) {
                self.press = Some(Press { at, origin, target: self.target(at), dragging: false });
            }
            return false;
        }
        // A click in the video hides the menu. It goes on to the PC past
        // the pill, but not past the settings: that click was to close them.
        let open = self.shown == Shown::Open;
        self.hide();
        if open {
            self.captured |= bit;
        } else {
            self.pc_buttons |= bit;
        }
        !open
    }

    fn released(&mut self, p: Press) {
        if p.dragging {
            self.actions.push(Action::Moved);
            return;
        }
        if self.pointer.map(|q| self.target(q)) != Some(p.target) {
            return;
        }
        match p.target {
            Target::Pill | Target::Dot => self.open(),
            Target::Close => self.hide(),
            Target::Row(i, back) => self.activate(i, !back),
            Target::Header | Target::Panel | Target::Outside => {}
        }
    }

    /// The wheel turned: true when it goes to the PC.
    pub fn wheel(&self) -> bool {
        !self.holds_pointer()
    }

    /// The window lost the keyboard and mouse: a press on the menu ends there.
    pub fn focus_lost(&mut self) {
        if self.press.take().is_some_and(|p| p.dragging) {
            self.actions.push(Action::Moved);
        }
        self.captured = 0;
        self.pc_buttons = 0;
        self.taken.clear();
    }

    fn take(&mut self, key: u32) {
        if !self.taken.contains(&key) {
            self.taken.push(key);
        }
    }

    /// A key went down: true when it goes to the PC. `key` is the Mac's
    /// code for it, `k` what it means to the menu. A key goes where its
    /// press went until it comes up: its repeats follow the press and
    /// change nothing here.
    pub fn key_down(&mut self, key: u32, k: MenuKey, repeat: bool, now: Instant) -> bool {
        if repeat {
            return !self.taken.contains(&key);
        }
        self.taken.retain(|&t| t != key);
        let to_pc = self.press(k, now);
        if !to_pc {
            self.take(key);
        }
        to_pc
    }

    /// A key went up: true when it goes to the PC, false when its press was
    /// the menu's.
    pub fn key_up(&mut self, key: u32) -> bool {
        let n = self.taken.len();
        self.taken.retain(|&t| t != key);
        self.taken.len() == n
    }

    /// A key went down, not a repeat: true when it goes to the PC.
    fn press(&mut self, k: MenuKey, now: Instant) -> bool {
        match self.shown {
            Shown::Hidden => {
                if k == MenuKey::Escape && self.prefs.shortcut == Shortcut::DoubleEscape {
                    // The first Escape went on to the PC; the second shows
                    // the pill and is the menu's: the PC sees one Escape.
                    if self.tap.press(now) {
                        self.show_pill(now);
                        return false;
                    }
                } else {
                    self.tap.other();
                }
                true
            }
            _ if k == MenuKey::Modifier => !self.hover,
            Shown::Pill if self.hover => {
                match k {
                    MenuKey::Enter | MenuKey::Space => self.open(),
                    MenuKey::Escape => self.hide(),
                    _ => {}
                }
                false
            }
            Shown::Pill => {
                self.hide();
                true
            }
            // The pointer is elsewhere: the key is for the PC.
            Shown::Open if !self.hover => {
                self.hide();
                true
            }
            Shown::Open => {
                match k {
                    MenuKey::Up | MenuKey::Down => {
                        let n = ROWS.len();
                        let down = k == MenuKey::Down;
                        self.selected = Some(match self.selected {
                            None if down => 0,
                            None => n - 1,
                            Some(i) if down => (i + 1) % n,
                            Some(i) => (i + n - 1) % n,
                        });
                    }
                    MenuKey::Left | MenuKey::Right => self.activate_selected(k == MenuKey::Right),
                    MenuKey::Enter | MenuKey::Space => self.activate_selected(true),
                    MenuKey::Escape => self.hide(),
                    _ => {}
                }
                false
            }
        }
    }

    /// A key on the selected row. Disconnect is by a click only: a key
    /// meant for the PC must never end the session.
    fn activate_selected(&mut self, forward: bool) {
        if let Some(i) = self.selected.filter(|&i| ROWS[i] != Row::Disconnect) {
            self.activate(i, forward);
        }
    }

    /// Why a row cannot be changed now, if it cannot.
    fn lock(&self, row: Row) -> Option<String> {
        let by = row.key().filter(|&k| k != Key::Fullscreen).and_then(|k| self.pinned.by(k));
        if let Some(option) = by {
            return Some(format!("Set by {option} for this run."));
        }
        (row == Row::Bitrate && self.fixed_bitrate).then(|| "This PC's stream has a fixed bitrate.".into())
    }

    fn activate(&mut self, i: usize, forward: bool) {
        let row = ROWS[i];
        if self.lock(row).is_some() {
            return;
        }
        let Some(key) = row.key() else {
            if row == Row::Microphone {
                self.mic = !self.mic;
                self.mic_note = None;
                if !self.mic {
                    self.mic_level = None;
                }
                self.actions.push(Action::Mic(self.mic));
            } else {
                self.actions.push(Action::Disconnect);
            }
            return;
        };
        let p = &mut self.prefs;
        match row {
            Row::Bitrate => p.bitrate_kbps = step(&BITRATES, p.bitrate_kbps, forward),
            Row::Fps => p.fps = step(&FRAME_RATES, p.fps as u32, forward) as u16,
            Row::Codec => p.codecs = cycle(&codecs(), p.codecs, forward),
            Row::Keys => p.key_mode = cycle(&MODES, p.key_mode, forward),
            Row::Clipboard => p.clipboard = !p.clipboard,
            Row::Fullscreen => p.fullscreen = !p.fullscreen,
            Row::TitleStats => p.title_stats = !p.title_stats,
            Row::Shortcut => p.shortcut = cycle(&[Shortcut::DoubleEscape, Shortcut::Off], p.shortcut, forward),
            Row::Microphone | Row::Disconnect => {}
        }
        if self.notice.is_some_and(Notice::put_back) {
            self.notice = None;
        }
        self.actions.push(Action::Changed(key));
    }

    /// A row's value as the panel shows it.
    fn value(&self, row: Row) -> String {
        let p = &self.prefs;
        match row {
            Row::Microphone => on_off(self.mic).into(),
            Row::Bitrate if p.bitrate_kbps == 0 => "Auto".into(),
            Row::Bitrate => format!("{} Mbit/s", mbit_text(p.bitrate_kbps)),
            Row::Fps if p.fps == 0 => "Display".into(),
            Row::Fps => format!("{} fps", p.fps),
            Row::Codec if p.codecs == Codec::Hevc.mask() => "HEVC".into(),
            Row::Codec if p.codecs == Codec::H264.mask() => "H.264".into(),
            Row::Codec => "Auto".into(),
            Row::Keys => match p.key_mode {
                Mode::CmdAsWin => "Windows",
                Mode::CmdAsCtrl => "Ctrl",
                Mode::CmdAsAlt => "Alt",
            }
            .into(),
            Row::Clipboard => on_off(p.clipboard).into(),
            Row::Fullscreen => on_off(p.fullscreen).into(),
            Row::TitleStats => on_off(p.title_stats).into(),
            Row::Shortcut if p.shortcut == Shortcut::DoubleEscape => "Double Esc".into(),
            Row::Shortcut => "Off".into(),
            Row::Disconnect => String::new(),
        }
    }

    /// The help line under the rows: for the selected row, or how to use the panel.
    fn hint(&self) -> String {
        let Some(row) = self.selected.map(|i| ROWS[i]) else {
            return "Click a row, or point at the panel and use the arrow keys and Enter. Drag the title to move the menu."
                .into();
        };
        if let Some(why) = self.lock(row) {
            return why;
        }
        if let Some(note) = self.mic_note.filter(|_| row == Row::Microphone) {
            return note.text().into();
        }
        match self.pinned.by(Key::Fullscreen) {
            Some(option) if row == Row::Fullscreen => format!("Set by {option} for this run: changes here are not saved."),
            _ => row.help().into(),
        }
    }

    pub fn scene(&self) -> Scene {
        let Some(r) = self.box_rect() else { return Scene::default() };
        if self.shown == Shown::Hidden {
            let c = (DOT - DOT_CORE) / 2.0;
            let core = Rect { x: r.x + c, y: r.y + c, w: DOT_CORE, h: DOT_CORE };
            let items = vec![
                Item::Fill { rect: r, color: BACKGROUND, radius: DOT / 2.0 },
                Item::Fill { rect: core, color: DANGER, radius: DOT_CORE / 2.0 },
            ];
            return Scene { items, opacity: if self.holds_pointer() { 1.0 } else { PILL_ALPHA } };
        }
        if self.shown == Shown::Pill {
            let items = vec![Item::Fill { rect: r, color: BACKGROUND, radius: r.h / 2.0 }, text(r, "Menu", 12.0, TEXT, Align::Center)];
            return Scene { items, opacity: if self.holds_pointer() { 1.0 } else { PILL_ALPHA } };
        }
        let at = |y: f64, h: f64| Rect { x: r.x + PAD, y: r.y + y, w: r.w - 2.0 * PAD, h };
        let line = |y: f64| Item::Fill { rect: Rect { x: r.x, y: r.y + y, w: r.w, h: 1.0 }, color: LINE, radius: 0.0 };
        let pointed = self.pointer.map(|p| self.target(p));
        let mut items = vec![Item::Fill { rect: r, color: BACKGROUND, radius: 10.0 }];
        items.push(text(at(0.0, HEADER_H), "Settings", 13.0, TEXT, Align::Left));
        let close = Rect { x: r.x + r.w - CLOSE_W, y: r.y, w: CLOSE_W, h: HEADER_H };
        if pointed == Some(Target::Close) {
            let inset = Rect { x: close.x + 4.0, y: close.y + 4.0, w: close.w - 8.0, h: close.h - 8.0 };
            items.push(Item::Fill { rect: inset, color: SELECTED, radius: 5.0 });
        }
        items.push(text(close, "\u{d7}", 16.0, DIM, Align::Center));
        items.push(line(HEADER_H));
        let (top_line, color) = match self.notice {
            Some(n @ (Notice::Refused | Notice::NoAnswer)) => (n.text(), DANGER),
            Some(Notice::Applying) => (Notice::Applying.text(), TEXT),
            None if self.stats.is_empty() => ("Waiting for the first second of video", DIM),
            None => (self.stats.as_str(), DIM),
        };
        items.push(text(at(HEADER_H, STATS_H), top_line, 11.0, color, Align::Left));
        let top = HEADER_H + STATS_H;
        for (i, &row) in ROWS.iter().enumerate() {
            let y = top + i as f64 * ROW_H;
            if self.selected == Some(i) {
                let rect = Rect { x: r.x + 4.0, y: r.y + y + 1.0, w: r.w - 8.0, h: ROW_H - 2.0 };
                items.push(Item::Fill { rect, color: SELECTED, radius: 5.0 });
            }
            let locked = self.lock(row).is_some();
            let label = match row {
                Row::Disconnect => DANGER,
                _ if locked => DIM,
                _ => TEXT,
            };
            items.push(text(at(y, ROW_H), row.label(), 13.0, label, Align::Left));
            let value = Rect { x: r.x + r.w - PAD - VALUE_W, y: r.y + y, w: VALUE_W, h: ROW_H };
            let color = if locked { DIM } else { TEXT };
            if row.steps() {
                if !locked {
                    let arrow = |x: f64| Rect { x, y: value.y, w: ARROW_W, h: ROW_H };
                    items.push(text(arrow(value.x), "\u{2039}", 15.0, DIM, Align::Center));
                    items.push(text(arrow(value.x + VALUE_W - ARROW_W), "\u{203a}", 15.0, DIM, Align::Center));
                }
                items.push(text(value, self.value(row), 13.0, color, Align::Center));
            } else if row != Row::Disconnect {
                if let Some(level) = self.mic_level.filter(|_| row == Row::Microphone) {
                    items.extend(level_bar(value, level));
                }
                let on = self.value(row) == "On";
                let color = if locked || !on { DIM } else { ON };
                items.push(text(Rect { w: VALUE_W - ARROW_W, ..value }, self.value(row), 13.0, color, Align::Right));
            }
        }
        let hint_y = top + ROWS.len() as f64 * ROW_H;
        items.push(line(hint_y));
        let hint = Rect { y: r.y + hint_y + 6.0, h: HINT_H - 10.0, ..at(0.0, 0.0) };
        items.push(Item::Text { rect: hint, text: self.hint(), size: 11.0, color: DIM, align: Align::Left, wrap: true });
        Scene { items, opacity: if self.holds_pointer() { 1.0 } else { PANEL_ALPHA } }
    }
}

/// The microphone's level as a row of segments at the left of a value
/// column, lit up to `level`.
fn level_bar(value: Rect, level: u8) -> impl Iterator<Item = Item> {
    (0..LEVEL_STEPS).map(move |i| {
        let x = value.x + f64::from(i) * (LEVEL_SEG_W + LEVEL_GAP);
        let rect = Rect { x, y: value.y + (value.h - LEVEL_H) / 2.0, w: LEVEL_SEG_W, h: LEVEL_H };
        Item::Fill { rect, color: if i < level { ON } else { LINE }, radius: 1.0 }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn menu() -> Menu {
        let mut m = Menu::new(Prefs::default(), Pinned::default(), Instant::now());
        m.resize(1280.0, 800.0);
        m
    }

    /// The Mac's code for a test key: one per meaning is enough here.
    fn code(k: MenuKey) -> u32 {
        k as u32
    }

    /// The M of Ctrl+Option+Cmd+M.
    const KEY_M: u32 = 46;

    /// Escape twice: the pill shows. The first Escape, press and release,
    /// goes to the PC; the second is the menu's.
    fn show_pill(m: &mut Menu, t: Instant) {
        let esc = code(MenuKey::Escape);
        assert!(m.key_down(esc, MenuKey::Escape, false, t));
        assert!(m.key_up(esc));
        assert!(!m.key_down(esc, MenuKey::Escape, false, t + ms(200)));
        assert_eq!(m.shown(), Shown::Pill);
        assert!(!m.key_up(esc), "the PC sees one Escape");
    }

    fn centre(r: Rect) -> (f64, f64) {
        (r.x + r.w / 2.0, r.y + r.h / 2.0)
    }

    fn row_point(m: &Menu, row: Row, back: bool) -> (f64, f64) {
        let r = m.box_rect().unwrap();
        let i = ROWS.iter().position(|&x| x == row).unwrap();
        let y = r.y + HEADER_H + STATS_H + i as f64 * ROW_H + ROW_H / 2.0;
        let value_x = r.x + r.w - PAD - VALUE_W;
        (if back { value_x + 4.0 } else { value_x + VALUE_W - 4.0 }, y)
    }

    fn click(m: &mut Menu, p: (f64, f64)) -> (bool, bool) {
        m.pointer_moved(p);
        (m.button(0, true), m.button(0, false))
    }

    /// Positions are saved as f32: equal to within a hundredth of a point.
    fn near(a: (f64, f64), b: (f64, f64)) {
        assert!((a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01, "{a:?} != {b:?}");
    }

    fn click_row(m: &mut Menu, row: Row, back: bool) {
        let p = row_point(m, row, back);
        assert_eq!(click(m, p), (false, false));
    }

    #[test]
    fn a_double_tap_is_two_presses_close_together() {
        let t = Instant::now();
        let mut tap = DoubleTap::new(DOUBLE_ESCAPE);
        assert!(!tap.press(t));
        assert!(tap.press(t + ms(350)));
        // A third press starts a new pair.
        assert!(!tap.press(t + ms(400)));
        assert!(tap.press(t + ms(500)));
        // Too slow.
        assert!(!tap.press(t + ms(1000)));
        assert!(!tap.press(t + ms(1351)));
        // Another key in between.
        assert!(!tap.press(t + ms(2000)));
        tap.other();
        assert!(!tap.press(t + ms(2100)));
        assert!(tap.press(t + ms(2200)));
    }

    #[test]
    fn escape_twice_shows_the_pill_and_the_pc_sees_one_escape() {
        let t = Instant::now();
        let mut m = menu();
        // Key repeats and other keys do not count.
        assert!(m.key_down(code(MenuKey::Escape), MenuKey::Escape, false, t));
        assert!(m.key_down(code(MenuKey::Escape), MenuKey::Escape, true, t + ms(100)));
        assert!(m.key_down(code(MenuKey::Other), MenuKey::Other, false, t + ms(150)));
        assert!(m.key_down(code(MenuKey::Escape), MenuKey::Escape, false, t + ms(200)));
        assert_eq!(m.shown(), Shown::Hidden);
        show_pill(&mut m, t + ms(1000));
        assert!(m.take_actions().is_empty(), "showing the pill sends nothing");
        assert!(!m.holds_pointer());
        // With the shortcut off, Escape is only Escape.
        let mut m = Menu::new(Prefs { shortcut: Shortcut::Off, ..Prefs::default() }, Pinned::default(), t);
        m.resize(1280.0, 800.0);
        for i in 0..4 {
            assert!(m.key_down(code(MenuKey::Escape), MenuKey::Escape, false, t + ms(i * 100)));
        }
        assert_eq!(m.shown(), Shown::Hidden);
        m.toggle(KEY_M);
        assert_eq!(m.shown(), Shown::Open);
    }

    #[test]
    fn a_pill_the_pointer_never_reaches_hides_after_a_while() {
        let t = Instant::now();
        let mut m = menu();
        assert_eq!(m.deadline(), None);
        show_pill(&mut m, t);
        assert_eq!(m.deadline(), Some(t + ms(200) + PILL_TIMEOUT));
        m.tick(t + ms(4000));
        assert_eq!(m.shown(), Shown::Pill);
        m.tick(t + ms(5300));
        assert_eq!(m.shown(), Shown::Hidden);
        assert_eq!(m.deadline(), None);
        // Once reached, it stays.
        show_pill(&mut m, t + ms(6000));
        m.pointer_moved(centre(m.box_rect().unwrap()));
        m.pointer_moved((10.0, 700.0));
        assert_eq!(m.deadline(), None);
        m.tick(t + ms(20_000));
        assert_eq!(m.shown(), Shown::Pill);
    }

    #[test]
    fn the_pointer_over_the_menu_keeps_the_mouse_and_keys_off_the_pc() {
        let t = Instant::now();
        let mut m = menu();
        show_pill(&mut m, t);
        let pill = m.box_rect().unwrap();
        // The pill sits centred at the top by default.
        assert_eq!((pill.x + pill.w / 2.0, pill.y), (640.0, MARGIN));
        m.pointer_moved(centre(pill));
        assert!(m.holds_pointer());
        assert_eq!(m.take_actions(), [Action::Release]);
        assert_eq!(m.scene().opacity, 1.0);
        assert!(!m.key_down(code(MenuKey::Other), MenuKey::Other, false, t));
        assert!(!m.key_down(code(MenuKey::Modifier), MenuKey::Modifier, false, t));
        assert!(!m.wheel());
        // A release the PC got no press for goes nowhere.
        assert!(!m.button(1, false));
        // A right click on the pill is the menu's, down and up.
        assert!(!m.button(1, true));
        assert!(!m.button(1, false));
        assert_eq!(m.shown(), Shown::Pill);
        // Off it again: the video has the mouse.
        m.pointer_moved((10.0, 700.0));
        assert!(!m.holds_pointer());
        assert!(m.wheel());
        assert_eq!(m.scene().opacity, PILL_ALPHA);
        // A key while the pointer is elsewhere hides the pill and goes on.
        assert!(m.key_down(code(MenuKey::Other), MenuKey::Other, false, t));
        assert_eq!(m.shown(), Shown::Hidden);
    }

    #[test]
    fn a_click_on_the_pill_opens_the_settings_and_a_click_outside_closes_them() {
        let t = Instant::now();
        let mut m = menu();
        show_pill(&mut m, t);
        let pill = centre(m.box_rect().unwrap());
        assert_eq!(click(&mut m, pill), (false, false));
        assert_eq!(m.shown(), Shown::Open);
        assert_eq!(m.take_actions(), [Action::Release, Action::Release]);
        // Outside the settings, the click closes them and stays here.
        assert_eq!(click(&mut m, (10.0, 790.0)), (false, false));
        assert_eq!(m.shown(), Shown::Hidden);
        // Outside the pill, it hides the pill and goes on to the PC.
        show_pill(&mut m, t + ms(1000));
        assert_eq!(click(&mut m, (10.0, 790.0)), (true, true));
        assert_eq!(m.shown(), Shown::Hidden);
        // A button down on the menu that comes up after it hid stays here.
        m.toggle(KEY_M);
        m.pointer_moved(centre(m.box_rect().unwrap()));
        assert!(!m.button(2, true));
        assert!(!m.key_down(code(MenuKey::Escape), MenuKey::Escape, false, t));
        assert_eq!(m.shown(), Shown::Hidden);
        assert!(!m.button(2, false));
        assert!(!m.button(2, false), "never a release the PC got no press for");
    }

    #[test]
    fn a_drag_from_the_video_stays_the_pc_s_across_the_menu() {
        let t = Instant::now();
        let mut m = menu();
        // Pressed in the video; Escape twice shows the pill during the drag.
        m.pointer_moved((10.0, 700.0));
        assert!(m.button(0, true));
        show_pill(&mut m, t);
        m.pointer_moved(centre(m.box_rect().unwrap()));
        assert!(!m.holds_pointer(), "the drag keeps the mouse on the PC");
        assert!(m.take_actions().is_empty(), "nothing is let go on the PC");
        assert!(m.wheel());
        assert_eq!(m.scene().opacity, PILL_ALPHA);
        // Another button goes to the PC too, down and up.
        assert_eq!((m.button(1, true), m.button(1, false)), (true, true));
        // Let go over the pill: one release, to the PC; then the pill has
        // the mouse.
        assert!(m.button(0, false));
        assert!(m.holds_pointer());
        assert_eq!(m.take_actions(), [Action::Release]);
        assert!(!m.button(0, false));
        assert_eq!(m.shown(), Shown::Pill);
        // From the pill: a press in the video hides it and is the PC's, up
        // to its release, wherever the pointer goes.
        m.pointer_moved((10.0, 700.0));
        assert!(m.button(0, true));
        assert_eq!(m.shown(), Shown::Hidden);
        assert!(m.button(0, false));
        // The settings opened by Ctrl+Option+Cmd+M during a drag end it on
        // the PC; its release then goes nowhere.
        let mut m = menu();
        m.pointer_moved((640.0, 100.0));
        assert!(m.button(0, true));
        m.toggle(KEY_M);
        assert!(m.take_actions().contains(&Action::Release));
        assert!(m.holds_pointer());
        assert!(!m.button(0, false));
    }

    #[test]
    fn a_release_the_pc_got_no_press_for_goes_nowhere() {
        // Pressed on the settings, focus lost, let go in the video.
        let mut m = menu();
        m.toggle(KEY_M);
        m.pointer_moved(centre(m.box_rect().unwrap()));
        assert!(!m.button(0, true));
        m.focus_lost();
        m.pointer_moved((10.0, 700.0));
        assert!(!m.button(0, false));
        // Pressed outside the window, let go inside.
        assert!(!m.button(1, false));
        // Pressed in the video, focus lost: the PC let go of it then.
        let mut m = menu();
        assert!(m.button(0, true));
        m.focus_lost();
        assert!(!m.button(0, false));
    }

    #[test]
    fn the_keys_drive_the_settings_while_the_pointer_is_over_them() {
        let t = Instant::now();
        let mut m = menu();
        m.toggle(KEY_M);
        assert_eq!(m.take_actions(), [Action::Release]);
        assert_eq!(m.selected, None, "no row for the keys yet");
        // The pointer on the title: the keys are the menu's.
        let r = m.box_rect().unwrap();
        m.pointer_moved((r.x + 20.0, r.y + 10.0));
        assert_eq!(m.take_actions(), [Action::Release]);
        assert!(!m.key_down(code(MenuKey::Down), MenuKey::Down, false, t));
        assert!(!m.key_down(code(MenuKey::Down), MenuKey::Down, false, t));
        assert_eq!(ROWS[m.selected.unwrap()], Row::Bitrate);
        assert!(!m.key_down(code(MenuKey::Right), MenuKey::Right, false, t));
        assert_eq!(m.prefs().bitrate_kbps, 5_000);
        assert_eq!(m.take_actions(), [Action::Changed(Key::Bitrate)]);
        // A held arrow steps once: each step can reconnect.
        assert!(!m.key_down(code(MenuKey::Right), MenuKey::Right, true, t));
        assert!(!m.key_down(code(MenuKey::Left), MenuKey::Left, false, t));
        assert_eq!(m.prefs().bitrate_kbps, 0);
        // Up from the top: Disconnect, which no key ends the session with.
        assert!(!m.key_down(code(MenuKey::Up), MenuKey::Up, false, t));
        assert!(!m.key_down(code(MenuKey::Up), MenuKey::Up, false, t));
        assert_eq!(m.selected, Some(ROWS.len() - 1));
        // A held Up steps once too.
        assert!(!m.key_down(code(MenuKey::Up), MenuKey::Up, true, t));
        assert_eq!(m.selected, Some(ROWS.len() - 1));
        m.take_actions();
        for k in [MenuKey::Right, MenuKey::Left, MenuKey::Enter, MenuKey::Space] {
            assert!(!m.key_down(code(k), k, false, t));
        }
        assert!(m.take_actions().is_empty());
        assert_eq!(m.shown(), Shown::Open);
        // Any other key, a modifier too, stays here.
        assert!(!m.key_down(code(MenuKey::Other), MenuKey::Other, false, t));
        assert!(!m.key_down(code(MenuKey::Modifier), MenuKey::Modifier, false, t));
        assert_eq!(m.shown(), Shown::Open);
        // Escape closes them; Ctrl+Option+Cmd+M opens and closes them.
        assert!(!m.key_down(code(MenuKey::Escape), MenuKey::Escape, false, t));
        assert_eq!(m.shown(), Shown::Hidden);
        m.toggle(KEY_M);
        m.toggle(KEY_M);
        assert_eq!(m.shown(), Shown::Hidden);
    }

    #[test]
    fn a_key_goes_where_its_press_went_until_it_comes_up() {
        let t = Instant::now();
        let esc = code(MenuKey::Escape);
        let a = code(MenuKey::Other);
        let mut m = menu();
        // The Escape that showed the pill, held: its repeats and its
        // release stay here, and the pill stays.
        assert!(m.key_down(esc, MenuKey::Escape, false, t));
        assert!(m.key_up(esc));
        assert!(!m.key_down(esc, MenuKey::Escape, false, t + ms(200)));
        assert_eq!(m.shown(), Shown::Pill);
        for i in 1..5 {
            assert!(!m.key_down(esc, MenuKey::Escape, true, t + ms(200 + i * 50)));
        }
        assert_eq!(m.shown(), Shown::Pill);
        assert!(!m.key_up(esc));
        // The M that opened the settings is not the PC's either.
        m.toggle(KEY_M);
        assert!(!m.key_down(KEY_M, MenuKey::Other, true, t + ms(600)));
        assert!(!m.key_up(KEY_M));
        // The Escape that closed them, held, the same.
        let r = m.box_rect().unwrap();
        m.pointer_moved((r.x + 20.0, r.y + 10.0));
        assert!(!m.key_down(esc, MenuKey::Escape, false, t + ms(2000)));
        assert_eq!(m.shown(), Shown::Hidden);
        assert!(!m.key_down(esc, MenuKey::Escape, true, t + ms(2050)));
        assert!(!m.key_up(esc));
        // A key held from before the pill: its repeats and its release go on
        // to the PC, and do not hide the pill.
        let mut m = menu();
        assert!(m.key_down(a, MenuKey::Other, false, t));
        show_pill(&mut m, t + ms(100));
        assert!(m.key_down(a, MenuKey::Other, true, t + ms(400)));
        assert_eq!(m.shown(), Shown::Pill);
        assert!(m.key_up(a));
        // A key that folded the settings with the pointer away is the PC's.
        m.toggle(KEY_M);
        assert!(!m.key_up(KEY_M));
        assert!(m.key_down(a, MenuKey::Other, false, t + ms(1000)));
        assert_eq!(m.shown(), Shown::Hidden);
        assert!(m.key_down(a, MenuKey::Other, true, t + ms(1050)));
        assert!(m.key_up(a));
        // Focus lost with a key of the menu's held: nothing is kept.
        m.toggle(KEY_M);
        m.focus_lost();
        assert!(m.taken.is_empty());
    }

    #[test]
    fn with_the_pointer_off_the_settings_a_key_folds_them_and_goes_to_the_pc() {
        let t = Instant::now();
        use MenuKey::{Enter, Escape, Left, Other, Right, Space, Up};
        for k in [Space, Enter, Left, Right, Up, Escape, Other] {
            for row in [Row::Disconnect, Row::Bitrate, Row::Codec, Row::Microphone] {
                let mut m = menu();
                m.toggle(KEY_M);
                // Out of the panel across a row, into the video.
                m.pointer_moved(row_point(&m, row, false));
                assert_eq!(m.selected.map(|i| ROWS[i]), Some(row));
                m.pointer_moved((10.0, 790.0));
                assert_eq!(m.selected, None, "off the panel, no row is selected");
                m.take_actions();
                assert!(m.key_down(code(k), k, false, t), "{k:?} after {row:?}");
                assert_eq!(m.shown(), Shown::Hidden);
                assert!(m.take_actions().is_empty(), "{k:?} after {row:?}: nothing changed, no disconnect");
                assert_eq!((*m.prefs(), m.mic()), (Prefs::default(), false));
            }
        }
        // Modifiers go to the PC and leave the settings open.
        let mut m = menu();
        m.toggle(KEY_M);
        assert!(m.key_down(code(MenuKey::Modifier), MenuKey::Modifier, false, t));
        assert_eq!(m.shown(), Shown::Open);
        // The pointer left the window from a row: the same.
        m.pointer_moved(row_point(&m, Row::Disconnect, false));
        m.pointer_left();
        assert_eq!(m.selected, None);
        assert!(m.key_down(code(MenuKey::Enter), MenuKey::Enter, false, t));
        assert_eq!(m.shown(), Shown::Hidden);
        assert!(m.take_actions().iter().all(|a| *a == Action::Release));
        // Opened again with the pointer away: no row.
        m.toggle(KEY_M);
        assert_eq!(m.selected, None);
        // Opened under the pointer: the row under it.
        m.toggle(KEY_M);
        m.pointer_moved((640.0, 100.0));
        m.toggle(KEY_M);
        assert!(m.selected.is_some());
        assert_eq!(m.pointer.map(|p| m.target(p)), Some(Target::Row(m.selected.unwrap(), false)));
    }

    #[test]
    fn clicks_step_the_choices_both_ways_and_flip_the_switches() {
        let mut m = menu();
        m.toggle(KEY_M);
        click_row(&mut m, Row::Fps, false);
        assert_eq!(m.prefs().fps, 30);
        click_row(&mut m, Row::Fps, true);
        click_row(&mut m, Row::Fps, true);
        assert_eq!(m.prefs().fps, 60);
        click_row(&mut m, Row::Codec, false);
        assert_eq!(m.prefs().codecs, Codec::Hevc.mask());
        click_row(&mut m, Row::Keys, true);
        assert_eq!(m.prefs().key_mode, Mode::CmdAsAlt);
        click_row(&mut m, Row::Clipboard, true);
        assert!(!m.prefs().clipboard);
        click_row(&mut m, Row::Shortcut, false);
        assert_eq!(m.prefs().shortcut, Shortcut::Off);
        let changed: Vec<Action> = [Key::Fps, Key::Fps, Key::Fps, Key::Codec, Key::Keys, Key::Clipboard, Key::MenuShortcut]
            .into_iter()
            .map(Action::Changed)
            .collect();
        let actions: Vec<Action> = m.take_actions().into_iter().filter(|a| *a != Action::Release).collect();
        assert_eq!(actions, changed);
        // A press that moves to another row before it comes up does nothing.
        m.pointer_moved(row_point(&m, Row::Fps, false));
        assert!(!m.button(0, true));
        m.pointer_moved(row_point(&m, Row::Codec, false));
        assert!(!m.button(0, false));
        assert_eq!(m.prefs().fps, 60);
        // The close cross.
        let r = m.box_rect().unwrap();
        assert_eq!(click(&mut m, (r.x + r.w - 10.0, r.y + 10.0)), (false, false));
        assert_eq!(m.shown(), Shown::Hidden);
    }

    #[test]
    fn the_microphone_switch_is_the_app_s_and_shows_why_it_is_off() {
        let t = Instant::now();
        let mut m = menu();
        m.toggle(KEY_M);
        assert_eq!(ROWS[0], Row::Microphone, "first, to be found at once");
        assert_eq!(Row::Microphone.key(), None, "never saved");
        assert_eq!(m.value(Row::Microphone), "Off");
        click_row(&mut m, Row::Microphone, false);
        assert_eq!(m.value(Row::Microphone), "On");
        assert_eq!(m.hint(), Row::Microphone.help());
        // The arrows and Enter switch it too.
        assert!(!m.key_down(code(MenuKey::Left), MenuKey::Left, false, t));
        assert!(!m.key_down(code(MenuKey::Enter), MenuKey::Enter, false, t));
        let actions: Vec<Action> = m.take_actions().into_iter().filter(|a| *a != Action::Release).collect();
        assert_eq!(actions, [Action::Mic(true), Action::Mic(false), Action::Mic(true)]);
        assert_eq!(*m.prefs(), Prefs::default(), "no setting changed");
        // macOS asks, then says no: the app switches it off and says why.
        m.set_mic_note(Some(MicNote::Asking));
        assert!(m.hint().contains("macOS dialog"));
        m.set_mic(false);
        m.set_mic_note(Some(MicNote::Refused));
        assert_eq!(m.value(Row::Microphone), "Off");
        assert!(m.hint().contains("Privacy & Security > Microphone"));
        // The note is the microphone row's only.
        assert!(!m.key_down(code(MenuKey::Down), MenuKey::Down, false, t));
        assert_eq!(m.hint(), Row::Bitrate.help());
        // Switched on again, the old note goes.
        assert!(!m.key_down(code(MenuKey::Up), MenuKey::Up, false, t));
        assert!(!m.key_down(code(MenuKey::Enter), MenuKey::Enter, false, t));
        assert_eq!(m.hint(), Row::Microphone.help());
        assert!(m.hint().contains("before you press record on the PC"));
        m.set_mic_note(Some(MicNote::NotTaken));
        // No virtual microphone ready, or a host older than 0.6.0: both answer without the microphone bit.
        assert!(m.hint().contains("run hyperspace-host --mic-setup on the PC"));
        assert!(m.hint().contains("or update its hyperspace"));
        // A Mac whose administrator forbids it: no advice about the terminal.
        m.set_mic_note(Some(MicNote::Restricted));
        assert!(m.hint().starts_with("This Mac does not allow the microphone"));
        assert!(!m.hint().contains("terminal"));
        m.set_mic_note(None);
        assert_eq!(m.hint(), Row::Microphone.help());
    }

    #[test]
    fn the_microphone_level_shows_as_a_bar_left_of_its_switch() {
        let mut m = menu();
        // Wanted only while the settings are open, where the bar is.
        assert!(!m.shows_level());
        show_pill(&mut m, Instant::now());
        assert!(!m.shows_level());
        m.toggle(KEY_M);
        assert!(m.shows_level());
        let lit = |m: &Menu| {
            let fills: Vec<Rgba> = m
                .scene()
                .items
                .iter()
                .filter_map(|i| match i {
                    Item::Fill { rect, color, .. } if rect.w == LEVEL_SEG_W => Some(*color),
                    _ => None,
                })
                .collect();
            (fills.len(), fills.iter().filter(|&&c| c == ON).count())
        };
        assert_eq!(lit(&m), (0, 0), "no bar while nothing is captured");
        click_row(&mut m, Row::Microphone, false);
        m.set_mic_level(Some(0));
        assert_eq!(lit(&m), (usize::from(LEVEL_STEPS), 0));
        m.set_mic_level(Some(4));
        assert_eq!(lit(&m), (usize::from(LEVEL_STEPS), 4));
        m.set_mic_level(Some(200));
        assert_eq!(lit(&m), (usize::from(LEVEL_STEPS), usize::from(LEVEL_STEPS)));
        // The bar stays clear of the switch's value.
        let r = m.box_rect().unwrap();
        let value_x = r.x + r.w - PAD - VALUE_W;
        let right = value_x + f64::from(LEVEL_STEPS) * (LEVEL_SEG_W + LEVEL_GAP);
        assert!(right < value_x + VALUE_W - ARROW_W - 30.0);
        // Off, from the menu or by the app: no bar.
        click_row(&mut m, Row::Microphone, false);
        assert_eq!(lit(&m), (0, 0));
        m.set_mic(true);
        m.set_mic_level(Some(3));
        m.set_mic(false);
        assert_eq!(lit(&m), (0, 0));
    }

    #[test]
    fn while_the_microphone_is_captured_a_red_dot_shows_where_the_pill_sits() {
        let t = Instant::now();
        let mut m = menu();
        let away = (20.0, 780.0);
        m.pointer_moved(away);
        assert!(m.scene().items.is_empty());
        m.set_mic_live(true);
        let dot = m.box_rect().unwrap();
        near(centre(dot), centre(place(m.view, PILL, m.prefs.position)));
        let s = m.scene();
        assert_eq!(s.opacity, PILL_ALPHA, "faint, as the pill at rest");
        assert!(s.items.iter().any(|i| matches!(i, Item::Fill { color, .. } if *color == DANGER)));
        // Elsewhere, the mouse and the keys are the PC's.
        assert_eq!(click(&mut m, away), (true, true));
        assert!(m.wheel());
        assert!(m.key_down(code(MenuKey::Enter), MenuKey::Enter, false, t));
        assert_eq!(m.shown(), Shown::Hidden);
        // Over it, the mouse is the Mac's, as over the pill.
        m.pointer_moved(centre(dot));
        assert!(m.holds_pointer());
        assert!(!m.wheel());
        assert_eq!(m.scene().opacity, 1.0);
        // A press dragged off it moves nothing and does nothing.
        let at = m.prefs().position;
        assert!(!m.button(0, true));
        m.pointer_moved((centre(dot).0 + 60.0, centre(dot).1 + 60.0));
        assert!(!m.button(0, false));
        assert_eq!((m.prefs().position, m.shown()), (at, Shown::Hidden));
        // A click on it opens the settings, which hide it.
        assert_eq!(click(&mut m, centre(dot)), (false, false));
        assert_eq!(m.shown(), Shown::Open);
        assert!(!m.scene().items.iter().any(|i| matches!(i, Item::Fill { rect, .. } if *rect == dot)));
        assert!(!m.take_actions().contains(&Action::Moved));
        // Closed with the pointer still there: the dot has the mouse at once.
        assert!(!m.key_down(code(MenuKey::Escape), MenuKey::Escape, false, t));
        assert_eq!(m.shown(), Shown::Hidden);
        assert!(m.holds_pointer());
        assert_eq!(click(&mut m, centre(dot)), (false, false));
        m.toggle(KEY_M);
        // Capture over: no dot, and the mouse is the PC's there again.
        m.set_mic_live(false);
        assert!(m.scene().items.is_empty());
        assert!(!m.holds_pointer());
        assert_eq!(click(&mut m, centre(dot)), (true, true));
    }

    #[test]
    fn the_microphone_dot_lets_go_of_nothing_the_pc_holds() {
        let t = Instant::now();
        let mut m = menu();
        let away = (20.0, 780.0);
        m.pointer_moved(away);
        m.set_mic_live(true);
        let dot = centre(m.box_rect().unwrap());
        // Crossing the dot, back and forth: the PC keeps its keys, and they
        // still go there.
        for _ in 0..3 {
            m.pointer_moved(dot);
            assert!(m.holds_pointer());
            assert!(m.key_down(code(MenuKey::Other), MenuKey::Other, false, t));
            m.pointer_moved(away);
        }
        // Capture starting with the pointer already there: the same.
        m.set_mic_live(false);
        m.pointer_moved(dot);
        m.set_mic_live(true);
        assert!(m.holds_pointer());
        assert!(m.take_actions().is_empty());
        // The pill showing under the pointer takes the keys: the PC lets go,
        // once.
        show_pill(&mut m, t + ms(1000));
        assert!(m.holds_pointer());
        assert_eq!(m.take_actions(), [Action::Release]);
        assert!(!m.key_down(code(MenuKey::Other), MenuKey::Other, false, t + ms(1100)));
        // Closed with the pointer still there, back on the dot: nothing more.
        assert!(!m.key_down(code(MenuKey::Escape), MenuKey::Escape, false, t + ms(1200)));
        assert_eq!(m.shown(), Shown::Hidden);
        assert!(m.holds_pointer());
        assert!(m.take_actions().is_empty());
        // A click on the dot opens the settings: the PC lets go there.
        assert_eq!(click(&mut m, dot), (false, false));
        assert_eq!(m.shown(), Shown::Open);
        assert!(m.take_actions().contains(&Action::Release));
    }

    #[test]
    fn the_bitrate_steps_through_its_list_from_any_value() {
        assert_eq!(step(&BITRATES, 0, true), 5_000);
        assert_eq!(step(&BITRATES, 0, false), 80_000);
        assert_eq!(step(&BITRATES, 80_000, true), 0);
        assert_eq!(step(&BITRATES, 12_500, true), 20_000);
        assert_eq!(step(&BITRATES, 12_500, false), 10_000);
        assert_eq!(step(&BITRATES, 150_000, true), 0);
        assert_eq!(step(&BITRATES, 150_000, false), 80_000);
        assert_eq!(step(&FRAME_RATES, 120, true), 0);
        assert_eq!(step(&FRAME_RATES, 120, false), 60);
        assert_eq!(cycle(&codecs(), 0, true), wire::CODEC_MASK_ALL);
        let m = Menu::new(Prefs { bitrate_kbps: 12_500, fps: 120, ..Prefs::default() }, Pinned::default(), Instant::now());
        assert_eq!((m.value(Row::Bitrate), m.value(Row::Fps)), ("12.5 Mbit/s".into(), "120 fps".into()));
        assert_eq!((m.value(Row::Codec), m.value(Row::Keys)), ("Auto".into(), "Windows".into()));
    }

    #[test]
    fn a_setting_an_option_gave_is_locked_but_full_screen_still_switches() {
        let mut pinned = Pinned::default();
        pinned.pin(Key::Fps, "--fps");
        pinned.pin(Key::Fullscreen, "--fullscreen");
        let mut m = Menu::new(Prefs { fps: 30, fullscreen: true, ..Prefs::default() }, pinned, Instant::now());
        m.resize(1280.0, 800.0);
        m.toggle(KEY_M);
        click_row(&mut m, Row::Fps, false);
        assert_eq!(m.prefs().fps, 30);
        assert_eq!(m.hint(), "Set by --fps for this run.");
        click_row(&mut m, Row::Fullscreen, false);
        assert!(!m.prefs().fullscreen);
        assert!(m.take_actions().contains(&Action::Changed(Key::Fullscreen)));
        assert!(m.hint().contains("not saved"));
        // A host that cannot change its bitrate.
        m.session(true);
        click_row(&mut m, Row::Bitrate, false);
        assert_eq!(m.prefs().bitrate_kbps, 0);
        assert!(m.hint().contains("fixed bitrate"));
        m.session(false);
        click_row(&mut m, Row::Bitrate, false);
        assert_eq!(m.prefs().bitrate_kbps, 5_000);
    }

    #[test]
    fn dragging_moves_the_menu_and_saves_once_it_is_let_go() {
        let t = Instant::now();
        let mut m = menu();
        show_pill(&mut m, t);
        let start = centre(m.box_rect().unwrap());
        m.pointer_moved(start);
        assert!(!m.button(0, true));
        // A small slip is still a click.
        m.pointer_moved((start.0 + 2.0, start.1 + 1.0));
        assert_eq!(m.prefs().position, (0.5, 0.0));
        // Into the bottom-left corner, and past it.
        m.pointer_moved((-500.0, 5000.0));
        assert_eq!(m.prefs().position, (0.0, 1.0));
        assert!(m.holds_pointer(), "the drag keeps the mouse");
        // Another button during the drag stays here too.
        assert_eq!((m.button(1, true), m.button(1, false)), (false, false));
        assert_eq!(m.shown(), Shown::Pill);
        m.take_actions();
        m.pointer_moved((start.0 - 300.0, start.1 + 100.0));
        assert!(m.take_actions().is_empty());
        assert!(!m.button(0, false));
        assert_eq!(m.take_actions(), [Action::Moved]);
        assert_eq!(m.shown(), Shown::Pill, "a drag is not a click");
        let r = m.box_rect().unwrap();
        near((r.x, r.y), (640.0 - PILL.0 / 2.0 - 300.0, MARGIN + 100.0));
        // The settings open at the same place in their own room.
        m.toggle(KEY_M);
        let p = m.box_rect().unwrap();
        let (fx, fy) = m.prefs().position;
        assert_eq!((p.x, p.y), (MARGIN + fx as f64 * (1280.0 - 2.0 * MARGIN - PANEL_W), MARGIN + fy as f64 * (800.0 - 2.0 * MARGIN - p.h)));
        // They drag by their title only.
        m.pointer_moved(row_point(&m, Row::Codec, false));
        m.button(0, true);
        m.pointer_moved((10.0, 10.0));
        m.button(0, false);
        assert_eq!(m.box_rect().unwrap(), p);
        m.pointer_moved((p.x + 20.0, p.y + 10.0));
        m.button(0, true);
        m.pointer_moved((p.x + 60.0, p.y + 10.0));
        m.button(0, false);
        near((m.box_rect().unwrap().x, 0.0), (p.x + 40.0, 0.0));
        // A window too narrow for the menu shows it at the left edge, and
        // its saved place stays.
        let saved = m.prefs().position;
        m.resize(200.0, 800.0);
        assert_eq!((m.box_rect().unwrap().x, m.prefs().position), (MARGIN, saved));
    }

    #[test]
    fn the_scene_stays_inside_the_menu() {
        let t = Instant::now();
        let mut m = menu();
        assert_eq!(m.scene(), Scene::default());
        m.stats(&Stats {
            fps: 58.0,
            mbps: 18.44,
            latency_ms: Some(12.4),
            handler_ms: 3.0,
            rtt_ms: Some(1.0),
            frames_dropped: 10,
            nacks: 0,
            keyframe_requests: 0,
            duplicate_frags: 0,
            relayed: true,
        });
        // The first second has no earlier count of dropped frames to compare with.
        assert_eq!(m.stats, "Latency 12 ms   58 fps   18.4 Mbit/s   Loss 0.0%   Relay");
        let s = Stats { fps: 58.0, mbps: 1.0, latency_ms: None, handler_ms: 0.0, rtt_ms: None, frames_dropped: 12, nacks: 0, keyframe_requests: 0, duplicate_frags: 0, relayed: false };
        m.stats(&s);
        assert_eq!(m.stats, "Latency -   58 fps   1.0 Mbit/s   Loss 3.3%");
        show_pill(&mut m, t);
        m.toggle(KEY_M);
        let scene = m.scene();
        let r = m.box_rect().unwrap();
        assert_eq!(scene.opacity, PANEL_ALPHA);
        for item in &scene.items {
            let (Item::Fill { rect, .. } | Item::Text { rect, .. }) = item;
            assert!(rect.x >= r.x && rect.y >= r.y && rect.x + rect.w <= r.x + r.w && rect.y + rect.h <= r.y + r.h + 0.001, "{item:?}");
        }
        let texts: Vec<&str> = scene.items.iter().filter_map(|i| if let Item::Text { text, .. } = i { Some(text.as_str()) } else { None }).collect();
        for row in ROWS {
            assert!(texts.contains(&row.label()));
        }
        assert!(texts.contains(&"Auto") && texts.contains(&"Display") && texts.contains(&"Double Esc"));
    }

    /// The panel's top line, under the title: its text and colour.
    fn top_line(m: &Menu) -> (String, Rgba) {
        let y = m.box_rect().unwrap().y + HEADER_H;
        m.scene()
            .items
            .into_iter()
            .find_map(|i| match i {
                Item::Text { rect, text, color, .. } if rect.y == y && rect.h == STATS_H => Some((text, color)),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn a_reconnect_shows_on_the_top_line_until_the_session_starts() {
        let mut m = menu();
        m.toggle(KEY_M);
        assert_eq!(top_line(&m), ("Waiting for the first second of video".into(), DIM));
        m.applying();
        assert_eq!(top_line(&m), ("Applying the new settings\u{2026}".into(), TEXT));
        // Closing the panel during it changes nothing.
        m.toggle(KEY_M);
        m.toggle(KEY_M);
        assert_eq!(top_line(&m).0, "Applying the new settings\u{2026}");
        m.session(false);
        assert_eq!(top_line(&m), ("Waiting for the first second of video".into(), DIM));
    }

    #[test]
    fn a_refused_change_goes_back_and_says_so_until_the_next_change() {
        let before = Prefs::default();
        let mut m = menu();
        m.toggle(KEY_M);
        click_row(&mut m, Row::Codec, false);
        click_row(&mut m, Row::Fps, false);
        assert_ne!((m.prefs().codecs, m.prefs().fps), (before.codecs, before.fps));
        m.take_actions();
        // Only the codec went back: the frame rate was not part of it.
        m.applying();
        m.refused(&[Key::Codec], &before);
        assert_eq!(m.prefs().codecs, before.codecs);
        assert_ne!(m.prefs().fps, before.fps);
        let refused = ("The PC refused the change: settings put back.".to_string(), DANGER);
        assert_eq!(top_line(&m), refused);
        // The session that follows, on the old settings, leaves the line.
        m.session(false);
        assert_eq!(top_line(&m), refused);
        // The next change clears it.
        click_row(&mut m, Row::Keys, false);
        assert_eq!(top_line(&m).1, DIM);
        // So does closing the panel.
        m.refused(&[Key::Fps], &before);
        assert_eq!((m.prefs().fps, top_line(&m)), (before.fps, refused.clone()));
        m.toggle(KEY_M);
        m.toggle(KEY_M);
        assert_eq!(top_line(&m).1, DIM);
        // Refused while the panel is away: it shows when it opens.
        m.toggle(KEY_M);
        m.refused(&[Key::Codec], &before);
        m.toggle(KEY_M);
        assert_eq!(top_line(&m), refused);
        // Nothing went back (it was changed again since): no line.
        m.toggle(KEY_M);
        m.toggle(KEY_M);
        m.refused(&[], &before);
        assert_eq!(top_line(&m).1, DIM);
    }

    #[test]
    fn a_change_the_pc_never_answered_goes_back_without_blaming_it() {
        let before = Prefs::default();
        let mut m = menu();
        m.toggle(KEY_M);
        click_row(&mut m, Row::Codec, false);
        m.take_actions();
        m.applying();
        // The link stayed down for all the change's tries: the PC never saw
        // it, so it did not refuse it.
        m.unanswered(&[Key::Codec], &before);
        assert_eq!(m.prefs().codecs, before.codecs);
        let unanswered = ("No answer from the PC: settings put back.".to_string(), DANGER);
        assert_eq!(top_line(&m), unanswered);
        // It goes as the refused line goes: with the next change...
        click_row(&mut m, Row::Keys, false);
        assert_eq!(top_line(&m).1, DIM);
        // ...or when the panel closes.
        m.unanswered(&[Key::Codec], &before);
        assert_eq!(top_line(&m), unanswered);
        m.toggle(KEY_M);
        m.toggle(KEY_M);
        assert_eq!(top_line(&m).1, DIM);
        // A refusal after it says so, in its own words.
        m.refused(&[Key::Codec], &before);
        assert_eq!(top_line(&m), ("The PC refused the change: settings put back.".to_string(), DANGER));
    }

    #[test]
    fn saved_settings_refused_at_launch_open_the_panel_on_the_red_line() {
        let mut m = menu();
        m.session(false);
        m.refused_at_launch();
        assert_eq!(m.shown(), Shown::Open);
        assert_eq!(top_line(&m), ("The PC refused the change: settings put back.".to_string(), DANGER));
        // The first key, the pointer away from the panel, is the PC's and
        // closes it; the line goes with it.
        let a = code(MenuKey::Other);
        assert!(m.key_down(a, MenuKey::Other, false, Instant::now()));
        assert!(m.key_up(a));
        assert_eq!(m.shown(), Shown::Hidden);
        m.toggle(KEY_M);
        assert_eq!(top_line(&m).1, DIM);
    }
}
