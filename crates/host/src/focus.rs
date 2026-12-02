//! Whether the remote keyboard and mouse reach the window they are aimed at.
//!
//! Windows drops injected input when the window that would get it belongs to
//! a process at a higher integrity level than the host (a window that runs
//! as administrator, when the host does not), and says so nowhere: SendInput
//! does not report it and the picture keeps coming. So a host that runs
//! without administrator rights looks at the window each key, click and
//! wheel turn goes to (the window in front for a key, the window under the
//! pointer for a click or a wheel turn), and says in its log when input
//! cannot land. Everything here but the look itself (`win::input`) is plain
//! logic.

// Outside Windows nothing looks at any window: only the tests build the
// states below.
#![cfg_attr(not(windows), allow(dead_code))]

use hyperspace_proto::input::InputEvent;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The integrity level of a process that runs as administrator
/// (SECURITY_MANDATORY_HIGH_RID; medium is 0x2000, system 0x4000).
pub const HIGH_RID: u32 = 0x3000;

/// The window an input event goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aim {
    /// A key: the window in front.
    Keyboard,
    /// A button or the wheel: the window under the pointer.
    Pointer,
}

/// Where an event goes, or None for an event not looked at:
/// - a pointer move: the pointer crosses many windows on its way, and
///   looking at each would only make the verdict flicker;
/// - a button release: it goes to the window that has the mouse captured
///   (the one the button went down on), not to the window under the pointer.
///
/// With "Scroll inactive windows" off in Windows' settings, a wheel turn
/// goes to the window with the keyboard focus, not the one under the
/// pointer: a wheel turn over a window that runs as administrator is then
/// counted as refused although it landed (and the other way round).
pub fn aim(ev: &InputEvent) -> Option<Aim> {
    match ev {
        InputEvent::Key { .. } => Some(Aim::Keyboard),
        InputEvent::Button { down: true, .. } | InputEvent::Wheel { .. } => Some(Aim::Pointer),
        InputEvent::Button { down: false, .. } | InputEvent::MouseAbs { .. } | InputEvent::MouseRel { .. } => None,
    }
}

/// The window an event goes to, compared with the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Its process runs at a higher integrity level: Windows drops the input.
    /// `name` is the executable's file name, when it could be read. `admin`
    /// is false for a process above the host but below administrator, and
    /// for one whose level could not be read but which Windows keeps from
    /// the host all the same (see `settle`).
    Higher { name: Option<String>, admin: bool },
    /// Same level or lower: the input lands.
    NotHigher,
    /// No window: the secure desktop, focus changing hands, or a process
    /// that has just ended.
    NoWindow,
    /// Its level could not be read, nor settled with a test message.
    Unknown { name: Option<String>, reason: String },
}

/// Looks at the window an event goes to. Called for every key, click and
/// wheel turn, so it must be cheap when that window has not changed.
pub trait Probe {
    fn target(&mut self, aim: Aim) -> &Target;
}

/// A process at integrity level `target_rid` compared with a host at
/// `own_rid`: input reaches only a process at the host's level or below.
pub fn by_level(target_rid: u32, own_rid: u32, name: Option<String>) -> Target {
    if target_rid > own_rid {
        Target::Higher { name, admin: target_rid >= HIGH_RID }
    } else {
        Target::NotHigher
    }
}

/// Whether a host runs as administrator: its token is elevated, or it is at
/// the administrator level anyway.
pub fn runs_as_admin(elevated: bool, rid: u32) -> bool {
    elevated || rid >= HIGH_RID
}

/// The Windows error a message refused by Windows' input isolation gets
/// (ERROR_ACCESS_DENIED).
const ACCESS_DENIED: u32 = 5;
/// The Windows error for a window that does not exist
/// (ERROR_INVALID_WINDOW_HANDLE).
pub const INVALID_WINDOW: u32 = 1400;

/// Settles a window whose level could not be read with a test message
/// posted to it (`post`: Ok, or the Windows error code): Windows refuses
/// that message with "access denied" when it keeps the host from the
/// window, as it does the input, and finds no window when it closed between
/// the look and the message. Any other answer leaves it unknown.
pub fn settle(target: Target, post: Result<(), u32>) -> Target {
    match target {
        Target::Unknown { name, reason } => match post {
            Ok(()) => Target::NotHigher,
            Err(ACCESS_DENIED) => Target::Higher { name, admin: false },
            Err(INVALID_WINDOW) => Target::NoWindow,
            Err(code) => {
                Target::Unknown { name, reason: format!("{reason}; a test message to it failed with error {code}") }
            }
        },
        known => known,
    }
}

/// The Windows error code inside an HRESULT that carries one, else the
/// HRESULT itself.
pub fn win32_code(hresult: i32) -> u32 {
    let hr = hresult as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 {
        hr & 0xFFFF
    } else {
        hr
    }
}

/// The verdict for the window last looked at, kept by window and process,
/// so that a run of keys or clicks on one window costs one look.
pub struct Cache {
    /// The window and process `state` is kept for; None when it is not kept.
    last: Option<(usize, u32)>,
    state: Target,
}

impl Cache {
    pub fn new() -> Cache {
        Cache { last: None, state: Target::NoWindow }
    }

    /// The verdict for window `hwnd` (as an integer, 0 for none) of process
    /// `pid` (0 when the window has gone): `look` runs only when either has
    /// changed or the last verdict was not kept, and never without a window.
    /// `look` gives the verdict and whether it lasts: one that does not is
    /// returned for this event only.
    pub fn get(&mut self, hwnd: usize, pid: u32, look: impl FnOnce() -> (Target, bool)) -> &Target {
        if self.last != Some((hwnd, pid)) {
            let (state, lasts) = if hwnd == 0 || pid == 0 { (Target::NoWindow, true) } else { look() };
            self.last = if lasts { Some((hwnd, pid)) } else { None };
            self.state = state;
        }
        &self.state
    }
}

/// Test messages kept: a window among the last this many settled is not
/// posted to again.
pub const POSTS_KEPT: usize = 32;

/// The answers to the test messages (see `settle`), by window and process,
/// so that each window gets one message, not one per key or click on it.
pub struct Posts {
    kept: VecDeque<((usize, u32), Result<(), u32>)>,
}

impl Posts {
    pub fn new() -> Posts {
        Posts { kept: VecDeque::with_capacity(POSTS_KEPT) }
    }

    /// The answer for window `hwnd` of process `pid`: `post` runs only for a
    /// window not among the last `POSTS_KEPT` asked about. Only a lasting
    /// answer is kept (see `lasts`). Any other is not kept here, nor is the
    /// verdict it settles kept in the `Cache` (see `Judge`), so the next
    /// event to that window posts again.
    pub fn answer(&mut self, hwnd: usize, pid: u32, post: impl FnOnce() -> Result<(), u32>) -> Result<(), u32> {
        if let Some((_, answer)) = self.kept.iter().find(|(key, _)| *key == (hwnd, pid)) {
            return *answer;
        }
        let answer = post();
        if lasts(answer) {
            if self.kept.len() == POSTS_KEPT {
                self.kept.pop_front();
            }
            self.kept.push_back(((hwnd, pid), answer));
        }
        answer
    }
}

/// Whether an answer to a test message holds for the next one too: it went
/// through, or Windows refused it (error 5). Any other (the window had just
/// closed, a full message queue) says nothing about the next message.
fn lasts(answer: Result<(), u32>) -> bool {
    answer == Ok(()) || answer == Err(ACCESS_DENIED)
}

/// What a probe keeps between looks: the last verdict for keys and the last
/// for the pointer (keys and clicks often go to different windows, so each
/// keeps its own), and the answers to its test messages, for both alike.
pub struct Judge {
    /// Whether a window whose level cannot be read gets a test message.
    test: bool,
    keyboard: Cache,
    pointer: Cache,
    posts: Posts,
}

impl Judge {
    pub fn new(test: bool) -> Judge {
        Judge { test, keyboard: Cache::new(), pointer: Cache::new(), posts: Posts::new() }
    }

    /// The verdict for the window that gets an event aimed at `aim`. It is
    /// kept under `root`, the top-level window as an integer (the controls
    /// of one window share it), and `pid`, the process of the window that
    /// gets the event (0 if none). `state` reads that process's level, and
    /// runs only when `root` or `pid` changed, or the last verdict was not
    /// kept. `post` sends the test message to the window that gets the
    /// event, which may be a control inside `root`, and runs only when the
    /// level cannot be read and no answer is kept for `root` and `pid`. A
    /// verdict settled by an answer that does not last (see `lasts`) is
    /// returned for this event only: the next event asks again. One that the
    /// level alone settled is kept.
    pub fn target(
        &mut self,
        aim: Aim,
        root: usize,
        pid: u32,
        state: impl FnOnce() -> Target,
        post: impl FnOnce() -> Result<(), u32>,
    ) -> &Target {
        let Judge { test, keyboard, pointer, posts } = self;
        let cache = match aim {
            Aim::Keyboard => keyboard,
            Aim::Pointer => pointer,
        };
        cache.get(root, pid, || {
            let state = state();
            if !*test || !matches!(state, Target::Unknown { .. }) {
                return (state, true);
            }
            let answer = posts.answer(root, pid, post);
            (settle(state, answer), lasts(answer))
        })
    }
}

/// Refusals said per session; later ones are only counted.
pub const SAID_EPISODES: u32 = 5;

/// What a session's keys, clicks and wheel turns met.
#[derive(Default)]
struct Episodes {
    /// For keys and for the pointer: the last look that told found a window
    /// that refuses input. A look is made by an event, or between events by
    /// a key that landed (see `FocusWatch::on_input`) or by
    /// `FocusWatch::refresh` (which clears it only after a second of looks
    /// that all find it clear), and only an event sets it. Input is refused
    /// while either is.
    blocked: [bool; 2],
    /// Times input started being refused.
    episodes: u32,
    /// Events that went to such a window.
    blocked_events: u64,
    unknown_said: bool,
}

const BACK: &str = "input reaches the window it is aimed at again";

fn slot(aim: Aim) -> usize {
    match aim {
        Aim::Keyboard => 0,
        Aim::Pointer => 1,
    }
}

impl Episodes {
    fn blocked(&self) -> bool {
        self.blocked.iter().any(|&b| b)
    }

    /// One key, click or wheel turn going where `aim` says; the line to log,
    /// if any. Lines mark when input as a whole starts and stops being
    /// refused: typing into a window that runs as administrator while
    /// scrolling a normal one beside it is one refusal, not one per switch.
    fn on_event(&mut self, aim: Aim, target: &Target) -> Option<String> {
        match target {
            Target::Higher { name, admin } => {
                self.blocked_events += 1;
                let already = self.blocked();
                self.blocked[slot(aim)] = true;
                if already {
                    return None;
                }
                self.episodes += 1;
                if self.episodes > SAID_EPISODES {
                    return None;
                }
                Some(refused_line(name.as_deref(), *admin, self.episodes == SAID_EPISODES))
            }
            Target::NotHigher => {
                if !self.blocked[slot(aim)] {
                    return None;
                }
                self.blocked[slot(aim)] = false;
                // Not while the other is refused, and only after a refusal
                // that was said.
                if self.blocked() || self.episodes > SAID_EPISODES {
                    return None;
                }
                Some(BACK.into())
            }
            // Neither ends an episode nor starts one: there is also no window
            // for an instant while focus changes hands, and a window whose
            // level is unknown tells nothing either way.
            Target::NoWindow => None,
            Target::Unknown { name, reason } => {
                if self.unknown_said {
                    return None;
                }
                self.unknown_said = true;
                Some(unknown_line(name.as_deref(), reason))
            }
        }
    }
}

fn refused_line(name: Option<&str>, admin: bool, last: bool) -> String {
    format!(
        "input refused: the remote keyboard or mouse is aimed at a window on this PC that {}{}, and by Windows' \
         rules that input does not reach it; start hyperspace-host as administrator to control it{}",
        if admin { "runs as administrator" } else { "runs with higher rights than hyperspace-host" },
        name.map(|n| format!(" ({n})")).unwrap_or_default(),
        if last { " (not repeated this session)" } else { "" }
    )
}

fn unknown_line(name: Option<&str>, reason: &str) -> String {
    format!(
        "could not check whether the window on this PC getting the remote keyboard or mouse{} runs as \
         administrator ({reason}); if the remote keyboard and mouse do nothing, start hyperspace-host as \
         administrator",
        name.map(|n| format!(" ({n})")).unwrap_or_default()
    )
}

/// How often keys that land look again under a pointer whose last press or
/// wheel turn was refused (see `FocusWatch::on_input`).
const RECHECK: Duration = Duration::from_secs(1);

/// How long `FocusWatch::refresh` must keep finding keys or the pointer
/// clear, look after look, before it clears them (see `clears`).
const SETTLE: Duration = Duration::from_secs(1);

/// Whether a look that finds `target` where `aim` goes counts toward
/// clearing a refusal there between events: a normal window, or for keys no
/// window in front at all (the refusing window closed and nothing took its
/// place, so keys go nowhere rather than to a window that drops them). No
/// window under the pointer, or one whose level is unknown, tells nothing.
fn clears(aim: Aim, target: &Target) -> bool {
    match target {
        Target::NotHigher => true,
        Target::NoWindow => aim == Aim::Keyboard,
        Target::Higher { .. } | Target::Unknown { .. } => false,
    }
}

/// One session's watch on the windows its input goes to.
pub struct FocusWatch {
    /// None when there is nothing to watch for.
    probe: Option<Box<dyn Probe>>,
    episodes: Episodes,
    /// When a key that landed last looked under a refused pointer.
    rechecked: Option<Instant>,
    /// For keys and for the pointer, while refused: when the looks that all
    /// found it clear began (see `refresh`). Any look that does not clear
    /// starts them again.
    clear_since: [Option<Instant>; 2],
}

impl FocusWatch {
    /// `admin` is the host's own check. Only a host known to run without
    /// administrator rights looks: one that runs as administrator reaches
    /// administrator windows, and one that could not read its own level has
    /// nothing to compare with. Nor does `--view-only`, which sends no input.
    /// `probe` makes the probe, and runs only when the watch looks.
    pub fn new(
        admin: &Result<bool, String>,
        view_only: bool,
        probe: impl FnOnce() -> Box<dyn Probe>,
    ) -> FocusWatch {
        let watch = !view_only && matches!(admin, Ok(false));
        let probe = if watch { Some(probe()) } else { None };
        FocusWatch { probe, episodes: Episodes::default(), rechecked: None, clear_since: [None; 2] }
    }

    /// Watches nothing.
    pub fn off() -> FocusWatch {
        FocusWatch { probe: None, episodes: Episodes::default(), rechecked: None, clear_since: [None; 2] }
    }

    /// One input event received, before it is injected: the line to log, if
    /// any. Pointer moves and button releases are not looked at, nor
    /// counted (see `aim`).
    ///
    /// Only a press or a wheel turn looks under the pointer, so after one
    /// was refused, someone who switches to a normal window with the
    /// keyboard and types would leave input refused for as long as they do
    /// not click. So a key that lands while the pointer is refused also
    /// looks under the pointer, at once and then at most once per `RECHECK`,
    /// through the same probe and cache as a press: a normal window there
    /// clears the pointer. That look is not an event: it is not counted, and
    /// finding no window, an unknown one or a refusing one there changes
    /// nothing and says nothing.
    ///
    /// Input that lands clears at once. A look here that does not clear (see
    /// `clears`) starts `refresh`'s second again.
    pub fn on_input(&mut self, ev: &InputEvent) -> Option<String> {
        self.on_input_at(ev, Instant::now())
    }

    /// `on_input` at time `now`.
    fn on_input_at(&mut self, ev: &InputEvent, now: Instant) -> Option<String> {
        let probe = self.probe.as_mut()?;
        let aim = aim(ev)?;
        let target = probe.target(aim);
        if !clears(aim, target) {
            self.clear_since[slot(aim)] = None;
        }
        let landed = aim == Aim::Keyboard && *target == Target::NotHigher;
        let line = self.episodes.on_event(aim, target);
        if !landed || !self.episodes.blocked[slot(Aim::Pointer)] {
            return line;
        }
        if matches!(self.rechecked, Some(at) if now.saturating_duration_since(at) < RECHECK) {
            return line;
        }
        self.rechecked = Some(now);
        if *probe.target(Aim::Pointer) != Target::NotHigher {
            self.clear_since[slot(Aim::Pointer)] = None;
            return line;
        }
        self.episodes.on_event(Aim::Pointer, &Target::NotHigher).or(line)
    }

    /// Looks again, between events, at whatever is refused: the window in
    /// front for refused keys, the window under the pointer for a refused
    /// pointer, through the same probe and cache as an event. Called on each
    /// status tick. Once every look for `SETTLE` has found it clear (see
    /// `clears`: a normal window, or for keys no window in front), it is
    /// cleared, and the line to log, if any, is the one that says input is
    /// back once both are clear. A single look that does not clear, here or
    /// by an event, starts that second again, so Alt+Tab back and forth
    /// across a window that runs as administrator never clears it. It never
    /// starts a refusal nor counts one, and looks at nothing when the watch
    /// is off or nothing is refused. So someone who typed into a window that
    /// runs as administrator, then clicked a normal window and only reads,
    /// is not left refused until their next key.
    pub fn refresh(&mut self) -> Option<String> {
        self.refresh_at(Instant::now())
    }

    /// `refresh` at time `now`.
    fn refresh_at(&mut self, now: Instant) -> Option<String> {
        let probe = self.probe.as_mut()?;
        let mut line = None;
        for aim in [Aim::Keyboard, Aim::Pointer] {
            let i = slot(aim);
            if !self.episodes.blocked[i] || !clears(aim, probe.target(aim)) {
                self.clear_since[i] = None;
                continue;
            }
            let since = *self.clear_since[i].get_or_insert(now);
            if now.saturating_duration_since(since) < SETTLE {
                continue;
            }
            self.clear_since[i] = None;
            line = self.episodes.on_event(aim, &Target::NotHigher).or(line);
        }
        line
    }

    /// Whether a key, or a click or wheel turn, would now go to a window that
    /// refuses input, as far as the last look at each tells: the last event
    /// aimed there, a look by a key that landed (see `on_input`), or a
    /// second of looks by `refresh`. Sent to the client in STATUS.
    pub fn input_blocked(&self) -> bool {
        self.episodes.blocked()
    }

    /// Keys, clicks and wheel turns that went to a window that refuses input.
    pub fn blocked_events(&self) -> u64 {
        self.episodes.blocked_events
    }
}

/// The session's watch on the windows its input goes to.
pub fn session_watch(view_only: bool) -> FocusWatch {
    #[cfg(windows)]
    {
        crate::win::input::session_watch(view_only)
    }
    #[cfg(not(windows))]
    {
        let _ = view_only;
        FocusWatch::off()
    }
}

/// The startup line: whether the host runs as administrator.
pub fn elevation_line(admin: &Result<bool, String>) -> String {
    match admin {
        Ok(true) => "running as administrator: by Windows' rules, the remote mouse and keyboard also reach windows \
                     that run as administrator (UAC prompts and the lock screen still need someone at the PC)"
            .into(),
        Ok(false) => "running without administrator rights: by Windows' rules, the remote mouse and keyboard cannot \
                      reach a window that runs as administrator (an administrator terminal, an installer); start \
                      hyperspace-host as administrator to control those"
            .into(),
        Err(e) => format!("could not tell whether hyperspace-host runs as administrator: {e}"),
    }
}

/// The warning when SendInput itself refuses an event (`code` is the
/// Windows error, `msg` its text). A window that runs as administrator is
/// not the cause: Windows drops input to it without failing.
pub fn send_refused_line(code: u32, msg: &str) -> String {
    let msg = msg.replace(['\r', '\n'], " ");
    let msg = msg.trim().trim_end_matches('.');
    let why = match (code, msg.is_empty()) {
        (0, _) => String::new(),
        (_, true) => format!(" (error {code})"),
        (_, false) => format!(" (error {code}: {msg})"),
    };
    format!(
        "input was refused by Windows{why}: the lock screen or a UAC prompt may be in front, or another program \
         is blocking input"
    )
}

/// Longest executable name put in a log line.
const NAME_MAX: usize = 64;

/// The file name at the end of an executable's path, for a log line. Never
/// the folders, which can name the user. None if the path ends without one.
pub fn exe_name(path: &str) -> Option<String> {
    let name = path.rsplit(|c: char| c == '\\' || c == '/').next()?.trim();
    if name.is_empty() {
        return None;
    }
    let mut out: String = name.chars().take(NAME_MAX).map(|c| if c.is_control() { '?' } else { c }).collect();
    if name.chars().count() > NAME_MAX {
        out.push_str("...");
    }
    Some(out)
}

/// The input count on the line that ends a session, with the events a
/// window with higher rights refused when there were some.
pub fn input_events_text(total: u64, refused: u64) -> String {
    if refused == 0 {
        format!("{total} input events")
    } else {
        format!("{total} input events ({refused} refused by a window with higher rights)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    fn higher(name: &str) -> Target {
        Target::Higher { name: Some(name.into()), admin: true }
    }

    fn unknown(name: Option<&str>, reason: &str) -> Target {
        Target::Unknown { name: name.map(Into::into), reason: reason.into() }
    }

    const K: Aim = Aim::Keyboard;
    const P: Aim = Aim::Pointer;

    const KEY: InputEvent = InputEvent::Key { scancode: 0x1e, down: true };
    const CLICK: InputEvent = InputEvent::Button { button: 0, down: true };
    const RELEASE: InputEvent = InputEvent::Button { button: 0, down: false };
    const WHEEL: InputEvent = InputEvent::Wheel { dx: 0, dy: 120 };
    const MOVE: InputEvent = InputEvent::MouseAbs { x: 100, y: 200 };
    const NUDGE: InputEvent = InputEvent::MouseRel { dx: 3, dy: -2 };

    #[test]
    fn a_refusal_is_said_once_per_episode_and_its_end_once() {
        let mut e = Episodes::default();
        assert_eq!(e.on_event(K, &Target::NotHigher), None);
        assert!(!e.blocked());
        assert_eq!(
            e.on_event(K, &higher("admin-tool.exe")).as_deref(),
            Some(
                "input refused: the remote keyboard or mouse is aimed at a window on this PC that runs as \
                 administrator (admin-tool.exe), and by Windows' rules that input does not reach it; start \
                 hyperspace-host as administrator to control it"
            )
        );
        assert!(e.blocked());
        // Every further key into the same window: counted, not said.
        for _ in 0..3 {
            assert_eq!(e.on_event(K, &higher("admin-tool.exe")), None);
        }
        assert_eq!(e.on_event(K, &Target::NotHigher).as_deref(), Some(BACK));
        assert_eq!(BACK, "input reaches the window it is aimed at again");
        assert!(!e.blocked());
        assert_eq!(e.on_event(K, &Target::NotHigher), None);
        assert_eq!(e.blocked_events, 4);
        assert_eq!(e.episodes, 1);
    }

    #[test]
    fn a_refusal_without_a_name_leaves_it_out() {
        let mut e = Episodes::default();
        assert_eq!(
            e.on_event(K, &Target::Higher { name: None, admin: true }).as_deref(),
            Some(
                "input refused: the remote keyboard or mouse is aimed at a window on this PC that runs as \
                 administrator, and by Windows' rules that input does not reach it; start hyperspace-host as \
                 administrator to control it"
            )
        );
    }

    #[test]
    fn a_window_above_the_host_but_not_administrator_is_named_for_its_rights() {
        let mut e = Episodes::default();
        assert_eq!(
            e.on_event(K, &Target::Higher { name: Some("helper.exe".into()), admin: false }).as_deref(),
            Some(
                "input refused: the remote keyboard or mouse is aimed at a window on this PC that runs with \
                 higher rights than hyperspace-host (helper.exe), and by Windows' rules that input does not \
                 reach it; start hyperspace-host as administrator to control it"
            )
        );
    }

    #[test]
    fn no_window_neither_ends_an_episode_nor_counts() {
        let mut e = Episodes::default();
        // Alone: nothing said, nothing counted, nothing blocked.
        assert_eq!(e.on_event(K, &Target::NoWindow), None);
        assert!(!e.blocked());
        assert_eq!(e.blocked_events, 0);
        // Focus passing between two administrator windows, or a UAC prompt
        // over one: still the same episode.
        assert!(e.on_event(K, &higher("a.exe")).is_some());
        assert_eq!(e.on_event(K, &Target::NoWindow), None);
        assert_eq!(e.on_event(K, &Target::NoWindow), None);
        assert!(e.blocked());
        assert_eq!(e.on_event(K, &higher("a.exe")), None);
        assert_eq!(e.episodes, 1);
        assert_eq!(e.blocked_events, 2);
    }

    #[test]
    fn a_refusal_then_no_window_then_a_normal_window_says_input_is_back() {
        let mut e = Episodes::default();
        assert!(e.on_event(K, &higher("a.exe")).is_some());
        assert_eq!(e.on_event(K, &Target::NoWindow), None);
        assert_eq!(e.on_event(K, &Target::NotHigher).as_deref(), Some(BACK));
        assert!(!e.blocked());
        assert_eq!(e.blocked_events, 1);
    }

    #[test]
    fn an_unknown_window_is_said_once_per_session_and_never_counted() {
        let mut e = Episodes::default();
        assert_eq!(
            e.on_event(K, &unknown(Some("setup.exe"), "cannot open its access token: Access is denied. (0x80070005)"))
                .as_deref(),
            Some(
                "could not check whether the window on this PC getting the remote keyboard or mouse (setup.exe) \
                 runs as administrator (cannot open its access token: Access is denied. (0x80070005)); if the \
                 remote keyboard and mouse do nothing, start hyperspace-host as administrator"
            )
        );
        assert_eq!(e.on_event(K, &Target::NotHigher), None);
        assert_eq!(e.on_event(K, &unknown(None, "cannot open its process: other")), None);
        assert!(!e.blocked());
        assert_eq!(e.blocked_events, 0);
        let mut e = Episodes::default();
        assert_eq!(
            e.on_event(K, &unknown(None, "why")).as_deref(),
            Some(
                "could not check whether the window on this PC getting the remote keyboard or mouse runs as \
                 administrator (why); if the remote keyboard and mouse do nothing, start hyperspace-host as \
                 administrator"
            )
        );
    }

    #[test]
    fn an_unknown_window_after_a_refusal_does_not_say_input_is_back() {
        let mut e = Episodes::default();
        assert!(e.on_event(K, &higher("a.exe")).is_some());
        let line = e.on_event(K, &unknown(Some("b.exe"), "why")).unwrap();
        assert!(line.starts_with("could not check"), "{line}");
        assert!(e.blocked());
        assert_eq!(e.blocked_events, 1);
        assert_eq!(e.on_event(K, &Target::NotHigher).as_deref(), Some(BACK));
    }

    #[test]
    fn a_refusal_after_an_unknown_window_is_still_said() {
        let mut e = Episodes::default();
        assert!(e.on_event(K, &unknown(None, "why")).unwrap().starts_with("could not check"));
        assert!(!e.blocked());
        assert!(e.on_event(K, &higher("a.exe")).unwrap().starts_with("input refused: "));
        assert!(e.blocked());
        assert_eq!(e.blocked_events, 1);
    }

    #[test]
    fn refusals_past_the_cap_are_counted_but_not_said() {
        let mut e = Episodes::default();
        let mut lines = Vec::new();
        for _ in 0..SAID_EPISODES + 2 {
            for _ in 0..3 {
                lines.extend(e.on_event(K, &higher("a.exe")));
            }
            lines.extend(e.on_event(K, &Target::NotHigher));
        }
        // Each said refusal with its end, and nothing after the cap.
        assert_eq!(lines.len(), 2 * SAID_EPISODES as usize);
        for pair in lines.chunks(2) {
            assert!(pair[0].starts_with("input refused: "), "{}", pair[0]);
            assert_eq!(pair[1], BACK);
        }
        assert!(!lines[0].ends_with("(not repeated this session)"));
        assert!(lines[2 * SAID_EPISODES as usize - 2].ends_with("to control it (not repeated this session)"));
        assert_eq!(e.episodes, SAID_EPISODES + 2);
        assert_eq!(e.blocked_events, 3 * (SAID_EPISODES as u64 + 2));
        // Still blocked when it should be, past the cap too.
        assert_eq!(e.on_event(K, &higher("a.exe")), None);
        assert!(e.blocked());
    }

    /// Records where it was asked to look, and answers `keys` for a key and
    /// `pointer` for the pointer.
    struct Scripted {
        asked: Rc<RefCell<Vec<Aim>>>,
        keys: Rc<RefCell<Target>>,
        pointer: Rc<RefCell<Target>>,
        state: Target,
    }

    impl Probe for Scripted {
        fn target(&mut self, aim: Aim) -> &Target {
            self.asked.borrow_mut().push(aim);
            let answer = match aim {
                Aim::Keyboard => &self.keys,
                Aim::Pointer => &self.pointer,
            };
            self.state = answer.borrow().clone();
            &self.state
        }
    }

    struct Watched {
        watch: FocusWatch,
        asked: Rc<RefCell<Vec<Aim>>>,
        /// What a key finds in front.
        keys: Rc<RefCell<Target>>,
        /// What a look under the pointer finds.
        pointer: Rc<RefCell<Target>>,
        /// The probe was made.
        made: Rc<Cell<bool>>,
    }

    impl Watched {
        /// Keys and the pointer both find `target`.
        fn answer(&self, target: Target) {
            *self.keys.borrow_mut() = target.clone();
            *self.pointer.borrow_mut() = target;
        }

        /// Looks under the pointer so far.
        fn pointer_looks(&self) -> usize {
            self.asked.borrow().iter().filter(|&&a| a == P).count()
        }
    }

    fn watched(admin: Result<bool, String>, view_only: bool) -> Watched {
        let asked = Rc::new(RefCell::new(Vec::new()));
        let keys = Rc::new(RefCell::new(higher("a.exe")));
        let pointer = Rc::new(RefCell::new(higher("a.exe")));
        let made = Rc::new(Cell::new(false));
        let probe =
            Scripted { asked: asked.clone(), keys: keys.clone(), pointer: pointer.clone(), state: Target::NoWindow };
        let made_by = made.clone();
        let watch = FocusWatch::new(&admin, view_only, move || {
            made_by.set(true);
            Box::new(probe) as Box<dyn Probe>
        });
        Watched { watch, asked, keys, pointer, made }
    }

    #[test]
    fn a_key_looks_in_front_a_press_or_wheel_under_the_pointer_and_a_move_or_release_nowhere() {
        assert_eq!(aim(&KEY), Some(Aim::Keyboard));
        assert_eq!(aim(&InputEvent::Key { scancode: 0x11d, down: false }), Some(Aim::Keyboard));
        assert_eq!(aim(&CLICK), Some(Aim::Pointer));
        assert_eq!(aim(&InputEvent::Button { button: 4, down: true }), Some(Aim::Pointer));
        assert_eq!(aim(&WHEEL), Some(Aim::Pointer));
        assert_eq!(aim(&RELEASE), None);
        assert_eq!(aim(&InputEvent::Button { button: 4, down: false }), None);
        assert_eq!(aim(&MOVE), None);
        assert_eq!(aim(&NUDGE), None);

        let mut w = watched(Ok(false), false);
        assert!(w.watch.on_input(&KEY).unwrap().starts_with("input refused: "));
        assert_eq!(w.watch.on_input(&CLICK), None);
        assert_eq!(w.watch.on_input(&WHEEL), None);
        assert_eq!(*w.asked.borrow(), [Aim::Keyboard, Aim::Pointer, Aim::Pointer]);
        assert_eq!(w.watch.blocked_events(), 3);
        // Moves and button releases over any window: not looked at, not
        // counted, and the refusal goes on even though a look would now find
        // a normal window.
        w.answer(Target::NotHigher);
        for _ in 0..50 {
            assert_eq!(w.watch.on_input(&MOVE), None);
            assert_eq!(w.watch.on_input(&NUDGE), None);
            assert_eq!(w.watch.on_input(&RELEASE), None);
        }
        assert_eq!(w.asked.borrow().len(), 3);
        assert_eq!(w.watch.blocked_events(), 3);
        assert!(w.watch.input_blocked());
        // A press lands: the pointer is clear, but keys still are refused.
        assert_eq!(w.watch.on_input(&CLICK), None);
        assert!(w.watch.input_blocked());
        // A key lands too: input is back.
        assert_eq!(w.watch.on_input(&KEY).as_deref(), Some(BACK));
        assert!(!w.watch.input_blocked());
        assert_eq!(w.asked.borrow().len(), 5);
    }

    #[test]
    fn a_drag_released_over_a_refusing_window_is_not_a_refusal() {
        // Pressed on a normal window, released over one that runs as
        // administrator: the release goes to the pressed window.
        let mut w = watched(Ok(false), false);
        w.answer(Target::NotHigher);
        assert_eq!(w.watch.on_input(&CLICK), None);
        assert_eq!(w.watch.on_input(&MOVE), None);
        w.answer(higher("a.exe"));
        assert_eq!(w.watch.on_input(&RELEASE), None);
        assert_eq!(*w.asked.borrow(), [Aim::Pointer]);
        assert_eq!(w.watch.blocked_events(), 0);
        assert!(!w.watch.input_blocked());
    }

    #[test]
    fn typing_into_a_refusing_window_while_scrolling_a_normal_one_is_one_refusal() {
        let mut e = Episodes::default();
        let mut lines = Vec::new();
        // An administrator terminal in front, a normal window under the
        // pointer: keys refused, wheel turns land, again and again.
        for _ in 0..20 {
            lines.extend(e.on_event(K, &higher("admin-tool.exe")));
            lines.extend(e.on_event(P, &Target::NotHigher));
            lines.extend(e.on_event(P, &Target::NotHigher));
        }
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("input refused: "), "{}", lines[0]);
        assert!(e.blocked());
        assert_eq!(e.episodes, 1);
        assert_eq!(e.blocked_events, 20);
        // A key that lands: both are clear, input is back.
        assert_eq!(e.on_event(K, &Target::NotHigher).as_deref(), Some(BACK));
        assert!(!e.blocked());
    }

    #[test]
    fn a_refused_pointer_keeps_input_refused_while_keys_land() {
        let mut e = Episodes::default();
        assert!(e.on_event(P, &higher("a.exe")).unwrap().starts_with("input refused: "));
        assert_eq!(e.on_event(K, &Target::NotHigher), None);
        assert_eq!(e.on_event(K, &Target::NotHigher), None);
        assert!(e.blocked());
        // The refusal moves from the pointer to the keys: nothing new said.
        assert_eq!(e.on_event(K, &higher("b.exe")), None);
        assert_eq!(e.on_event(P, &Target::NotHigher), None);
        assert!(e.blocked());
        assert_eq!(e.episodes, 1);
        assert_eq!(e.blocked_events, 2);
        // Both refused: no window or an unknown one, for keys or for the
        // pointer, clears neither.
        assert_eq!(e.on_event(P, &higher("a.exe")), None);
        assert_eq!(e.blocked, [true, true]);
        assert_eq!(e.on_event(K, &Target::NoWindow), None);
        assert_eq!(e.on_event(P, &Target::NoWindow), None);
        let line = e.on_event(K, &unknown(Some("c.exe"), "cannot open its process")).unwrap();
        assert!(line.starts_with("could not check "), "{line}");
        assert_eq!(e.on_event(P, &unknown(None, "cannot open its process")), None);
        assert_eq!(e.blocked, [true, true]);
        assert_eq!(e.episodes, 1);
        assert_eq!(e.blocked_events, 3);
        // Each clears with a normal window: input is back once both are.
        assert_eq!(e.on_event(K, &Target::NotHigher), None);
        assert_eq!(e.blocked, [false, true]);
        assert_eq!(e.on_event(P, &Target::NotHigher).as_deref(), Some(BACK));
        assert!(!e.blocked());
    }

    #[test]
    fn a_key_that_lands_looks_again_under_a_refused_pointer_at_most_once_a_second() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut w = watched(Ok(false), false);
        // A click on a terminal that runs as administrator: refused.
        assert!(w.watch.on_input_at(&CLICK, at(0)).unwrap().starts_with("input refused: "));
        // Alt+Tab to a normal window, and typing into it, the pointer still
        // over the terminal: the first key that lands looks under it at once.
        *w.keys.borrow_mut() = Target::NotHigher;
        assert_eq!(w.watch.on_input_at(&KEY, at(100)), None);
        assert_eq!(*w.asked.borrow(), [P, K, P]);
        // Then at most once a second, however many keys land.
        for ms in (150..=1050).step_by(50) {
            assert_eq!(w.watch.on_input_at(&KEY, at(ms)), None);
        }
        assert_eq!(w.pointer_looks(), 2);
        assert!(w.watch.input_blocked());
        assert_eq!(w.watch.on_input_at(&KEY, at(1100)), None);
        assert_eq!(w.pointer_looks(), 3);
        assert!(w.watch.input_blocked());
        // The look is not a click: not counted.
        assert_eq!(w.watch.blocked_events(), 1);
        // The terminal is now behind the normal window: the next look finds
        // the normal window under the pointer, and input is back.
        *w.pointer.borrow_mut() = Target::NotHigher;
        assert_eq!(w.watch.on_input_at(&KEY, at(2050)), None);
        assert!(w.watch.input_blocked());
        assert_eq!(w.watch.on_input_at(&KEY, at(2100)).as_deref(), Some(BACK));
        assert!(!w.watch.input_blocked());
        assert_eq!(w.pointer_looks(), 4);
        // Nothing refused: keys look in front only.
        for ms in 3000..3020 {
            assert_eq!(w.watch.on_input_at(&KEY, at(ms * 10)), None);
        }
        assert_eq!(w.pointer_looks(), 4);
        assert_eq!(w.watch.blocked_events(), 1);
    }

    #[test]
    fn only_a_key_that_lands_looks_under_a_refused_pointer_and_only_a_normal_window_there_clears_it() {
        let t0 = Instant::now();
        let mut w = watched(Ok(false), false);
        assert!(w.watch.on_input_at(&WHEEL, t0).unwrap().starts_with("input refused: "));
        // Keys refused too, or that find no window: no look under the pointer.
        assert_eq!(w.watch.on_input_at(&KEY, t0), None);
        *w.keys.borrow_mut() = Target::NoWindow;
        assert_eq!(w.watch.on_input_at(&KEY, t0), None);
        assert_eq!(*w.asked.borrow(), [P, K, K]);
        assert_eq!(w.watch.blocked_events(), 2);
        // Keys that land look, but no window, an unknown one or a refusing
        // one under the pointer leaves it refused, and says nothing.
        *w.keys.borrow_mut() = Target::NotHigher;
        *w.pointer.borrow_mut() = Target::NoWindow;
        assert_eq!(w.watch.on_input_at(&KEY, t0), None);
        *w.pointer.borrow_mut() = unknown(Some("x.exe"), "cannot open its process");
        assert_eq!(w.watch.on_input_at(&KEY, t0 + RECHECK), None);
        *w.pointer.borrow_mut() = higher("b.exe");
        assert_eq!(w.watch.on_input_at(&KEY, t0 + RECHECK * 2), None);
        assert_eq!(*w.asked.borrow(), [P, K, K, K, P, K, P, K, P]);
        assert!(w.watch.input_blocked());
        assert_eq!(w.watch.blocked_events(), 2);
        // A normal window there clears it.
        *w.pointer.borrow_mut() = Target::NotHigher;
        assert_eq!(w.watch.on_input_at(&KEY, t0 + RECHECK * 3).as_deref(), Some(BACK));
        assert!(!w.watch.input_blocked());
        // And a press that is refused again starts a new refusal.
        *w.pointer.borrow_mut() = higher("b.exe");
        assert!(w.watch.on_input_at(&CLICK, t0 + RECHECK * 3).unwrap().starts_with("input refused: "));
        assert_eq!(w.watch.blocked_events(), 3);
    }

    #[test]
    fn a_refresh_clears_refused_keys_once_a_normal_window_has_been_in_front_for_a_second() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // Typing into a terminal that runs as administrator: keys refused.
        let mut w = watched(Ok(false), false);
        *w.pointer.borrow_mut() = Target::NotHigher;
        assert!(w.watch.on_input_at(&KEY, at(0)).unwrap().starts_with("input refused: "));
        // Still in front, then a window whose level is unknown there, for as
        // long as it lasts: nothing changes and nothing is said; only the
        // keys are looked at.
        assert_eq!(w.watch.refresh_at(at(200)), None);
        *w.keys.borrow_mut() = unknown(Some("x.exe"), "cannot open its process");
        for ms in (400..=3000).step_by(200) {
            assert_eq!(w.watch.refresh_at(at(ms)), None, "{ms}");
        }
        assert_eq!(*w.asked.borrow(), [K; 16]);
        assert!(w.watch.input_blocked());
        assert!(!w.watch.episodes.unknown_said);
        // A click on a normal window lands and brings it in front, then only
        // reading: the refreshes find it there, and clear the keys once it
        // has been there for a second of looks.
        assert_eq!(w.watch.on_input_at(&CLICK, at(3100)), None);
        assert!(w.watch.input_blocked());
        *w.keys.borrow_mut() = Target::NotHigher;
        for ms in (3200..=4000).step_by(200) {
            assert_eq!(w.watch.refresh_at(at(ms)), None, "{ms}");
            assert!(w.watch.input_blocked(), "{ms}");
        }
        assert_eq!(w.watch.refresh_at(at(4200)).as_deref(), Some(BACK));
        assert!(!w.watch.input_blocked());
        assert_eq!(w.asked.borrow().len(), 16 + 1 + 6);
        assert_eq!(w.asked.borrow()[16], P);
        // Nothing refused: a refresh looks at nothing and says nothing, even
        // with refusing windows in front and under the pointer.
        w.answer(higher("a.exe"));
        for ms in (4400..=6200).step_by(200) {
            assert_eq!(w.watch.refresh_at(at(ms)), None);
        }
        assert_eq!(w.asked.borrow().len(), 23);
        assert!(!w.watch.input_blocked());
        // Never counted, never a new refusal.
        assert_eq!(w.watch.blocked_events(), 1);
        assert_eq!(w.watch.episodes.episodes, 1);
    }

    #[test]
    fn a_refresh_clears_a_refused_pointer_only_over_a_normal_window_and_says_input_is_back_once_both_are_clear() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut w = watched(Ok(false), false);
        // A wheel turn over a window that runs as administrator, and keys
        // into one too.
        assert!(w.watch.on_input_at(&WHEEL, at(0)).unwrap().starts_with("input refused: "));
        assert_eq!(w.watch.on_input_at(&KEY, at(10)), None);
        assert_eq!(*w.asked.borrow(), [P, K]);
        // Both still there: both looked at, nothing changes.
        assert_eq!(w.watch.refresh_at(at(200)), None);
        assert_eq!(*w.asked.borrow(), [P, K, K, P]);
        // A normal window in front now: a second later the keys clear, but
        // the pointer is still refused, so nothing is said.
        *w.keys.borrow_mut() = Target::NotHigher;
        for ms in (400..=1400).step_by(200) {
            assert_eq!(w.watch.refresh_at(at(ms)), None, "{ms}");
        }
        assert!(!w.watch.episodes.blocked[slot(K)]);
        assert!(w.watch.input_blocked());
        assert_eq!(w.asked.borrow().len(), 4 + 12);
        // No window, then a hung one whose level is unknown, under the
        // pointer, for a minute: still refused, and only the pointer is
        // looked at.
        *w.pointer.borrow_mut() = Target::NoWindow;
        for n in 1..=150u64 {
            assert_eq!(w.watch.refresh_at(at(1400 + n * 200)), None, "{n}");
        }
        *w.pointer.borrow_mut() = unknown(None, "cannot open its process");
        for n in 151..=300u64 {
            assert_eq!(w.watch.refresh_at(at(1400 + n * 200)), None, "{n}");
        }
        assert!(w.watch.input_blocked());
        assert!(!w.watch.episodes.unknown_said);
        assert_eq!(w.asked.borrow().len(), 16 + 300);
        assert!(w.asked.borrow()[16..].iter().all(|&a| a == P));
        // A normal window under the pointer: a second later, input is back.
        *w.pointer.borrow_mut() = Target::NotHigher;
        for n in 301..=305u64 {
            assert_eq!(w.watch.refresh_at(at(1400 + n * 200)), None, "{n}");
        }
        assert_eq!(w.watch.refresh_at(at(1400 + 306 * 200)).as_deref(), Some(BACK));
        assert!(!w.watch.input_blocked());
        assert_eq!(w.asked.borrow().len(), 16 + 306);
        assert_eq!(w.watch.blocked_events(), 2);
        assert_eq!(w.watch.episodes.episodes, 1);
        // Both refused again, both clear: one line, once both have been
        // clear for a second.
        w.answer(higher("b.exe"));
        assert!(w.watch.on_input_at(&KEY, at(63000)).unwrap().starts_with("input refused: "));
        assert_eq!(w.watch.on_input_at(&CLICK, at(63010)), None);
        w.answer(Target::NotHigher);
        for ms in (63200..=64000).step_by(200) {
            assert_eq!(w.watch.refresh_at(at(ms)), None, "{ms}");
        }
        assert_eq!(w.watch.refresh_at(at(64200)).as_deref(), Some(BACK));
        assert_eq!(w.watch.refresh_at(at(64400)), None);
        assert!(!w.watch.input_blocked());
        assert_eq!(w.watch.blocked_events(), 4);
        assert_eq!(w.watch.episodes.episodes, 2);
    }

    #[test]
    fn any_look_that_does_not_find_it_clear_starts_the_refresh_second_again() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut w = watched(Ok(false), false);
        *w.pointer.borrow_mut() = Target::NotHigher;
        assert!(w.watch.on_input_at(&KEY, at(0)).unwrap().starts_with("input refused: "));
        // Alt+Tab back and forth between a normal window and the terminal,
        // each refresh finding the other one: never a second of normal
        // windows only, so never cleared, for two minutes.
        for n in 1..=600u64 {
            *w.keys.borrow_mut() = if n % 2 == 1 { Target::NotHigher } else { higher("a.exe") };
            assert_eq!(w.watch.refresh_at(at(n * 200)), None, "{n}");
        }
        assert!(w.watch.input_blocked());
        // Nor between no window in front and one whose level is unknown.
        for n in 601..=900u64 {
            *w.keys.borrow_mut() =
                if n % 2 == 1 { Target::NoWindow } else { unknown(None, "cannot open its process") };
            assert_eq!(w.watch.refresh_at(at(n * 200)), None, "{n}");
        }
        assert!(w.watch.input_blocked());
        // A normal window in front for most of a second, then one key into
        // the terminal (Alt+Tab there and back between two looks): refused,
        // and the second starts again from the next look.
        let t = 900 * 200;
        *w.keys.borrow_mut() = Target::NotHigher;
        for ms in [200, 400, 600, 800] {
            assert_eq!(w.watch.refresh_at(at(t + ms)), None, "{ms}");
        }
        *w.keys.borrow_mut() = higher("a.exe");
        assert_eq!(w.watch.on_input_at(&KEY, at(t + 900)), None);
        *w.keys.borrow_mut() = Target::NotHigher;
        for ms in [1000, 1200, 1400, 1600, 1800] {
            assert_eq!(w.watch.refresh_at(at(t + ms)), None, "{ms}");
        }
        assert_eq!(w.watch.refresh_at(at(t + 2000)).as_deref(), Some(BACK));
        assert_eq!(w.watch.blocked_events(), 2);
        // The same for the pointer, through the look a key that lands makes
        // under it: a click on the terminal, a normal window under the
        // pointer for a while, the terminal under it again when a key lands
        // in a normal window, then the normal window again.
        let t = t + 3000;
        *w.pointer.borrow_mut() = higher("a.exe");
        assert!(w.watch.on_input_at(&CLICK, at(t)).unwrap().starts_with("input refused: "));
        *w.pointer.borrow_mut() = Target::NotHigher;
        for ms in [200, 400, 600] {
            assert_eq!(w.watch.refresh_at(at(t + ms)), None, "{ms}");
        }
        *w.pointer.borrow_mut() = higher("a.exe");
        let asked = w.asked.borrow().len();
        assert_eq!(w.watch.on_input_at(&KEY, at(t + 700)), None);
        assert_eq!(w.asked.borrow()[asked..], [K, P]);
        *w.pointer.borrow_mut() = Target::NotHigher;
        for ms in [800, 1000, 1200, 1400, 1600] {
            assert_eq!(w.watch.refresh_at(at(t + ms)), None, "{ms}");
        }
        assert_eq!(w.watch.refresh_at(at(t + 1800)).as_deref(), Some(BACK));
        // Input that lands clears at once, without waiting: a click on a
        // normal window right after a refused one.
        let t = t + 3000;
        *w.pointer.borrow_mut() = higher("a.exe");
        assert!(w.watch.on_input_at(&CLICK, at(t)).unwrap().starts_with("input refused: "));
        *w.pointer.borrow_mut() = Target::NotHigher;
        assert_eq!(w.watch.on_input_at(&CLICK, at(t + 50)).as_deref(), Some(BACK));
        assert!(!w.watch.input_blocked());
        // Refused keys (the key into the terminal mid-second was in the same
        // episode), then the pointer twice.
        assert_eq!(w.watch.blocked_events(), 4);
        assert_eq!(w.watch.episodes.episodes, 3);
    }

    #[test]
    fn a_refresh_clears_refused_keys_after_a_second_with_no_window_in_front() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut w = watched(Ok(false), false);
        *w.pointer.borrow_mut() = Target::NotHigher;
        assert!(w.watch.on_input_at(&KEY, at(0)).unwrap().starts_with("input refused: "));
        // The terminal closes and no window takes its place in front: keys
        // go nowhere, not to a window that drops them. No window for an
        // instant, as focus changes hands, changes nothing.
        *w.keys.borrow_mut() = Target::NoWindow;
        assert_eq!(w.watch.refresh_at(at(200)), None);
        *w.keys.borrow_mut() = higher("a.exe");
        assert_eq!(w.watch.refresh_at(at(400)), None);
        *w.keys.borrow_mut() = Target::NoWindow;
        for ms in (600..=1000).step_by(200) {
            assert_eq!(w.watch.refresh_at(at(ms)), None, "{ms}");
            assert!(w.watch.input_blocked(), "{ms}");
        }
        // A key typed meanwhile goes nowhere: not counted, and the second
        // goes on.
        assert_eq!(w.watch.on_input_at(&KEY, at(1100)), None);
        for ms in [1200, 1400] {
            assert_eq!(w.watch.refresh_at(at(ms)), None, "{ms}");
            assert!(w.watch.input_blocked(), "{ms}");
        }
        assert_eq!(w.watch.refresh_at(at(1600)).as_deref(), Some(BACK));
        assert!(!w.watch.input_blocked());
        // A normal window in front, then none: one second all the same.
        *w.keys.borrow_mut() = higher("a.exe");
        assert!(w.watch.on_input_at(&KEY, at(2000)).unwrap().starts_with("input refused: "));
        *w.keys.borrow_mut() = Target::NotHigher;
        assert_eq!(w.watch.refresh_at(at(2200)), None);
        *w.keys.borrow_mut() = Target::NoWindow;
        for ms in (2400..=3000).step_by(200) {
            assert_eq!(w.watch.refresh_at(at(ms)), None, "{ms}");
        }
        assert_eq!(w.watch.refresh_at(at(3200)).as_deref(), Some(BACK));
        assert!(!w.watch.input_blocked());
        // The pointer was never looked at: it was not refused.
        assert!(!w.asked.borrow().contains(&P));
        assert_eq!(w.watch.blocked_events(), 2);
        assert_eq!(w.watch.episodes.episodes, 2);
    }

    #[test]
    fn a_refresh_does_nothing_when_the_watch_is_off_or_nothing_is_refused() {
        for (admin, view_only) in
            [(Ok(true), false), (Err("cannot open its access token".to_string()), false), (Ok(false), true)]
        {
            let mut w = watched(admin.clone(), view_only);
            for _ in 0..3 {
                assert_eq!(w.watch.on_input(&KEY), None);
                assert_eq!(w.watch.refresh(), None);
            }
            assert!(!w.made.get(), "{admin:?}, view only {view_only}");
            assert!(w.asked.borrow().is_empty(), "{admin:?}, view only {view_only}");
        }
        let mut off = FocusWatch::off();
        assert_eq!(off.refresh(), None);
        assert!(!off.input_blocked());
        // Watching, but nothing refused yet: no look, even with refusing
        // windows in front and under the pointer.
        let mut w = watched(Ok(false), false);
        assert_eq!(w.watch.refresh(), None);
        assert!(w.asked.borrow().is_empty());
        assert_eq!(w.watch.blocked_events(), 0);
        assert_eq!(w.watch.episodes.episodes, 0);
    }

    #[test]
    fn only_a_host_known_to_run_without_administrator_rights_looks() {
        for (admin, view_only) in
            [(Ok(true), false), (Err("cannot open its access token".to_string()), false), (Ok(false), true)]
        {
            let mut w = watched(admin.clone(), view_only);
            // Not even made.
            assert!(!w.made.get(), "{admin:?}, view only {view_only}");
            for _ in 0..10 {
                assert_eq!(w.watch.on_input(&KEY), None);
                assert_eq!(w.watch.on_input(&CLICK), None);
            }
            assert!(w.asked.borrow().is_empty(), "{admin:?}, view only {view_only}");
            assert!(!w.watch.input_blocked());
            assert_eq!(w.watch.blocked_events(), 0);
        }
        let mut w = FocusWatch::off();
        assert_eq!(w.on_input(&KEY), None);
        // Without administrator rights: every key, click and wheel turn looks.
        let mut w = watched(Ok(false), false);
        assert!(w.made.get());
        assert!(w.watch.on_input(&KEY).unwrap().starts_with("input refused: "));
        assert_eq!(w.watch.on_input(&KEY), None);
        assert_eq!(w.asked.borrow().len(), 2);
        assert!(w.watch.input_blocked());
        assert_eq!(w.watch.blocked_events(), 2);
    }

    #[test]
    fn the_cache_looks_again_only_when_the_window_or_its_process_changes() {
        let looks = Cell::new(0);
        let look = |t: Target| {
            looks.set(looks.get() + 1);
            (t, true)
        };
        let mut c = Cache::new();
        assert_eq!(c.get(0x10, 40, || look(higher("a.exe"))), &higher("a.exe"));
        // The same window and process: no look, the same verdict.
        for _ in 0..5 {
            assert_eq!(c.get(0x10, 40, || look(Target::NotHigher)), &higher("a.exe"));
        }
        assert_eq!(looks.get(), 1);
        // Another window, then another process behind the same window.
        assert_eq!(c.get(0x20, 40, || look(Target::NotHigher)), &Target::NotHigher);
        assert_eq!(looks.get(), 2);
        assert_eq!(c.get(0x20, 44, || look(higher("b.exe"))), &higher("b.exe"));
        assert_eq!(looks.get(), 3);
        // A window that has gone (process 0) or no window at all: no look.
        assert_eq!(c.get(0x20, 0, || look(higher("c.exe"))), &Target::NoWindow);
        assert_eq!(c.get(0, 0, || look(higher("c.exe"))), &Target::NoWindow);
        assert_eq!(looks.get(), 3);
        // Back to a window seen before: looked at again (only the last is kept).
        assert_eq!(c.get(0x20, 44, || look(Target::NotHigher)), &Target::NotHigher);
        assert_eq!(looks.get(), 4);
        // A verdict that does not last is given once: the same window and
        // process is looked at again, until a verdict lasts.
        assert_eq!(c.get(0x30, 48, || (Target::NoWindow, false)), &Target::NoWindow);
        assert_eq!(c.get(0x30, 48, || (unknown(None, "test"), false)), &unknown(None, "test"));
        assert_eq!(c.get(0x30, 48, || look(higher("d.exe"))), &higher("d.exe"));
        assert_eq!(c.get(0x30, 48, || look(Target::NotHigher)), &higher("d.exe"));
        assert_eq!(looks.get(), 5);
    }

    #[test]
    fn each_window_gets_one_test_message_while_it_is_among_the_last_asked_about() {
        let posted = RefCell::new(Vec::new());
        let post = |key: (usize, u32), answer: Result<(), u32>| {
            posted.borrow_mut().push(key);
            answer
        };
        let mut p = Posts::new();
        assert_eq!(p.answer(0x10, 40, || post((0x10, 40), Err(5))), Err(5));
        assert_eq!(p.answer(0x20, 44, || post((0x20, 44), Ok(()))), Ok(()));
        // Back to the first window after another: its kept answer, no message.
        assert_eq!(p.answer(0x10, 40, || post((0x10, 40), Ok(()))), Err(5));
        assert_eq!(p.answer(0x20, 44, || post((0x20, 44), Err(5))), Ok(()));
        assert_eq!(*posted.borrow(), [(0x10_usize, 40_u32), (0x20, 44)]);
        // The same window with another process behind it is another window.
        assert_eq!(p.answer(0x10, 48, || post((0x10, 48), Ok(()))), Ok(()));
        assert_eq!(posted.borrow().len(), 3);
        // Past the limit the oldest is let go, and asked again.
        for hwnd in 0x100..0x100 + POSTS_KEPT {
            let _ = p.answer(hwnd, 4, || post((hwnd, 4), Ok(())));
        }
        assert_eq!(p.kept.len(), POSTS_KEPT);
        assert_eq!(posted.borrow().len(), 3 + POSTS_KEPT);
        assert_eq!(p.answer(0x10, 40, || post((0x10, 40), Ok(()))), Ok(()));
        assert_eq!(posted.borrow().len(), 4 + POSTS_KEPT);
        // The most recent are still kept.
        let last = 0x100 + POSTS_KEPT - 1;
        assert_eq!(p.answer(last, 4, || post((last, 4), Err(5))), Ok(()));
        assert_eq!(posted.borrow().len(), 4 + POSTS_KEPT);
    }

    #[test]
    fn only_a_lasting_answer_to_a_test_message_is_kept() {
        let mut p = Posts::new();
        // The window had just closed, then a full message queue: asked again.
        assert_eq!(p.answer(0x10, 40, || Err(INVALID_WINDOW)), Err(INVALID_WINDOW));
        assert_eq!(p.answer(0x10, 40, || Err(1816)), Err(1816));
        assert!(p.kept.is_empty());
        // Refused, or through: kept.
        assert_eq!(p.answer(0x10, 40, || Err(ACCESS_DENIED)), Err(ACCESS_DENIED));
        assert_eq!(p.answer(0x10, 40, || Ok(())), Err(ACCESS_DENIED));
        assert_eq!(p.answer(0x20, 44, || Ok(())), Ok(()));
        assert_eq!(p.answer(0x20, 44, || Err(ACCESS_DENIED)), Ok(()));
        assert_eq!(p.kept.len(), 2);
        // Through the judge, two clicks on the same window with nothing in
        // between: error 1400 (the control under the pointer had just
        // closed), then error 5, is a refusal on the second click, kept.
        let state = || unknown(Some("x.exe"), "cannot open its process");
        let refused = Target::Higher { name: Some("x.exe".into()), admin: false };
        let mut j = Judge::new(true);
        assert_eq!(j.target(P, 0x30, 48, state, || Err(INVALID_WINDOW)), &Target::NoWindow);
        assert_eq!(j.target(P, 0x30, 48, state, || Err(ACCESS_DENIED)), &refused);
        assert_eq!(j.target(P, 0x30, 48, || panic!("looked again"), || panic!("posted again")), &refused);
        assert_eq!(j.target(K, 0x30, 48, state, || panic!("posted again")), &refused);
        // Keys too: a full message queue, then a message that goes through,
        // on the same window.
        let full = j.target(K, 0x50, 52, state, || Err(1816)).clone();
        assert!(matches!(&full, Target::Unknown { reason, .. } if reason.ends_with("failed with error 1816")), "{full:?}");
        assert_eq!(j.target(K, 0x50, 52, state, || Ok(())), &Target::NotHigher);
        assert_eq!(j.target(K, 0x50, 52, || panic!("looked again"), || panic!("posted again")), &Target::NotHigher);
    }

    #[test]
    fn a_verdict_is_kept_under_the_top_level_window_and_the_test_message_goes_to_the_control() {
        let posted = RefCell::new(Vec::new());
        let post = |hwnd: usize, answer: Result<(), u32>| {
            posted.borrow_mut().push(hwnd);
            answer
        };
        let state = || unknown(Some("x.exe"), "cannot open its process");
        let refused = Target::Higher { name: Some("x.exe".into()), admin: false };
        let mut j = Judge::new(true);
        // Under the pointer, control 0x101 of top-level window 0x100, whose
        // process's level cannot be read: the test message goes to the
        // control, and Windows refuses it.
        assert_eq!(j.target(P, 0x100, 40, state, || post(0x101, Err(ACCESS_DENIED))), &refused);
        assert_eq!(*posted.borrow(), [0x101]);
        // Another control of the same window: the same verdict, no look.
        let looked = Cell::new(false);
        let look = || {
            looked.set(true);
            Target::NotHigher
        };
        assert_eq!(j.target(P, 0x100, 40, look, || post(0x102, Ok(()))), &refused);
        assert!(!looked.get());
        // After another window, a third control of it: looked at again, but
        // the answer kept for the top-level window stands, no new message.
        assert_eq!(j.target(P, 0x200, 44, || Target::NotHigher, || post(0x200, Ok(()))), &Target::NotHigher);
        assert_eq!(j.target(P, 0x100, 40, state, || post(0x103, Ok(()))), &refused);
        // Keys to the top-level window itself share that answer.
        assert_eq!(j.target(K, 0x100, 40, state, || post(0x100, Ok(()))), &refused);
        assert_eq!(*posted.borrow(), [0x101]);
        // Without a test message the level stays unknown.
        let mut j = Judge::new(false);
        assert_eq!(j.target(P, 0x100, 40, state, || post(0x101, Err(ACCESS_DENIED))), &state());
        assert_eq!(*posted.borrow(), [0x101]);
    }

    #[test]
    fn the_level_decides_and_names_the_rights() {
        const MEDIUM: u32 = 0x2000;
        const SYSTEM: u32 = 0x4000;
        let name = || Some("x.exe".to_string());
        assert_eq!(by_level(MEDIUM, MEDIUM, name()), Target::NotHigher);
        assert_eq!(by_level(MEDIUM - 0x1000, MEDIUM, name()), Target::NotHigher);
        assert_eq!(by_level(HIGH_RID, MEDIUM, name()), Target::Higher { name: name(), admin: true });
        assert_eq!(by_level(SYSTEM, MEDIUM, name()), Target::Higher { name: name(), admin: true });
        // Above the host but below administrator (a medium process with UI
        // access, for one).
        assert_eq!(by_level(MEDIUM + 0x10, MEDIUM, name()), Target::Higher { name: name(), admin: false });
        assert_eq!(by_level(HIGH_RID, HIGH_RID, None), Target::NotHigher);
        // The host's own rule.
        assert!(runs_as_admin(true, MEDIUM));
        assert!(runs_as_admin(false, HIGH_RID));
        assert!(runs_as_admin(false, SYSTEM));
        assert!(!runs_as_admin(false, MEDIUM));
        assert!(!runs_as_admin(false, MEDIUM + 0x10));
    }

    #[test]
    fn a_test_message_settles_a_window_whose_level_is_unknown() {
        let u = || unknown(Some("a.exe"), "cannot open its access token: denied");
        assert_eq!(settle(u(), Err(5)), Target::Higher { name: Some("a.exe".into()), admin: false });
        assert_eq!(settle(u(), Ok(())), Target::NotHigher);
        // The window closed between the look and the message.
        assert_eq!(settle(u(), Err(INVALID_WINDOW)), Target::NoWindow);
        assert_eq!(INVALID_WINDOW, 1400);
        assert_eq!(
            settle(u(), Err(1816)),
            unknown(Some("a.exe"), "cannot open its access token: denied; a test message to it failed with error 1816")
        );
        // A known verdict is left as it is.
        for t in [higher("a.exe"), Target::NotHigher, Target::NoWindow] {
            assert_eq!(settle(t.clone(), Err(5)), t);
            assert_eq!(settle(t.clone(), Err(INVALID_WINDOW)), t);
            assert_eq!(settle(t.clone(), Ok(())), t);
        }
        // HRESULTs from Windows errors, and others.
        assert_eq!(win32_code(0x8007_0005_u32 as i32), 5);
        assert_eq!(win32_code(0x8007_0578_u32 as i32), 1400);
        assert_eq!(win32_code(0), 0);
        assert_eq!(win32_code(0x8000_4005_u32 as i32), 0x8000_4005);
    }

    #[test]
    fn the_startup_line_says_whether_the_host_runs_as_administrator() {
        assert_eq!(
            elevation_line(&Ok(true)),
            "running as administrator: by Windows' rules, the remote mouse and keyboard also reach windows that \
             run as administrator (UAC prompts and the lock screen still need someone at the PC)"
        );
        assert_eq!(
            elevation_line(&Ok(false)),
            "running without administrator rights: by Windows' rules, the remote mouse and keyboard cannot reach \
             a window that runs as administrator (an administrator terminal, an installer); start \
             hyperspace-host as administrator to control those"
        );
        assert_eq!(
            elevation_line(&Err("cannot open its access token: x".into())),
            "could not tell whether hyperspace-host runs as administrator: cannot open its access token: x"
        );
    }

    #[test]
    fn the_sendinput_warning_names_the_error_only_when_there_is_one() {
        const TAIL: &str = ": the lock screen or a UAC prompt may be in front, or another program is blocking input";
        assert_eq!(send_refused_line(0, ""), format!("input was refused by Windows{TAIL}"));
        assert_eq!(send_refused_line(0, "The operation completed successfully.\r\n"), format!("input was refused by Windows{TAIL}"));
        assert_eq!(
            send_refused_line(5, "Access is denied.\r\n"),
            format!("input was refused by Windows (error 5: Access is denied){TAIL}")
        );
        assert_eq!(send_refused_line(1234, "  "), format!("input was refused by Windows (error 1234){TAIL}"));
        assert_eq!(send_refused_line(7, "one\r\ntwo."), format!("input was refused by Windows (error 7: one  two){TAIL}"));
    }

    #[test]
    fn only_the_file_name_of_an_executable_is_kept() {
        let name = |p: &str| exe_name(p);
        assert_eq!(
            name(r"C:\Users\someone\AppData\Local\Example\Tools\admin-tool.exe").as_deref(),
            Some("admin-tool.exe")
        );
        assert_eq!(name(r"\\?\C:\Program Files\Example\tool.exe").as_deref(), Some("tool.exe"));
        assert_eq!(name("setup.exe").as_deref(), Some("setup.exe"));
        assert_eq!(name("C:/tools/x.exe").as_deref(), Some("x.exe"));
        assert_eq!(name(r"C:\folder\"), None);
        assert_eq!(name(""), None);
        assert_eq!(name("a\u{7}b.exe").as_deref(), Some("a?b.exe"));
        let long = format!(r"C:\x\{}.exe", "n".repeat(100));
        let short = name(&long).unwrap();
        assert_eq!(short, format!("{}...", "n".repeat(NAME_MAX)));
    }

    #[test]
    fn the_session_end_count_names_refused_input_only_when_there_was_some() {
        assert_eq!(input_events_text(1759, 0), "1759 input events");
        assert_eq!(input_events_text(0, 0), "0 input events");
        assert_eq!(input_events_text(1759, 1759), "1759 input events (1759 refused by a window with higher rights)");
        assert_eq!(input_events_text(1759, 12), "1759 input events (12 refused by a window with higher rights)");
    }
}
