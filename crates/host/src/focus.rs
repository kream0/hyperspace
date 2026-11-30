//! Whether the remote mouse and keyboard can reach the window in front.
//!
//! Windows drops injected input aimed at a window whose process runs at a
//! higher integrity level than the host (a window that runs as administrator,
//! when the host does not), and says so nowhere: SendInput still reports
//! success and the picture keeps coming. So a host that runs without
//! administrator rights looks at the window in front itself, and says in its
//! log when input cannot land. Everything here but the look itself
//! (`win::input`) is plain logic.

// Outside Windows nothing looks at the window in front: only the tests build
// the states below.
#![cfg_attr(not(windows), allow(dead_code))]

/// The window in front on the PC, compared with the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Foreground {
    /// Its process runs at a higher integrity level: Windows drops the input.
    /// The executable's file name, when it could be read.
    Higher(Option<String>),
    /// Same level or lower: the input lands.
    NotHigher,
    /// No window in front: the secure desktop, or focus changing hands.
    NoWindow,
    /// Its level could not be read.
    Unknown { name: Option<String>, reason: String },
}

/// Looks at the window in front. Called for every input event, so it must
/// be cheap when the window has not changed.
pub trait Probe {
    fn foreground(&mut self) -> &Foreground;
}

/// Refusals said per session; later ones are only counted.
pub const SAID_EPISODES: u32 = 5;

/// What a session's input met, as the window in front changed.
#[derive(Default)]
struct Episodes {
    /// An administrator window was in front at the last event that told.
    blocked: bool,
    /// Times an administrator window came to the front.
    episodes: u32,
    /// Input events received while one was in front.
    blocked_events: u64,
    unknown_said: bool,
}

impl Episodes {
    /// One input event; the line to log, if any.
    fn on_event(&mut self, fg: &Foreground) -> Option<String> {
        match fg {
            Foreground::Higher(name) => {
                self.blocked_events += 1;
                if self.blocked {
                    return None;
                }
                self.blocked = true;
                self.episodes += 1;
                if self.episodes > SAID_EPISODES {
                    return None;
                }
                Some(refused_line(name.as_deref(), self.episodes == SAID_EPISODES))
            }
            Foreground::NotHigher => {
                if !self.blocked {
                    return None;
                }
                self.blocked = false;
                // Only after a refusal that was said.
                if self.episodes > SAID_EPISODES {
                    return None;
                }
                Some("input reaches the active window again".into())
            }
            // Neither ends an episode nor starts one: there is also no window
            // in front for an instant while focus changes hands, and a window
            // whose level is unknown tells nothing either way.
            Foreground::NoWindow => None,
            Foreground::Unknown { name, reason } => {
                if self.unknown_said {
                    return None;
                }
                self.unknown_said = true;
                Some(unknown_line(name.as_deref(), reason))
            }
        }
    }
}

fn refused_line(name: Option<&str>, last: bool) -> String {
    format!(
        "input refused: the active window on this PC{} runs as administrator, so Windows drops the remote mouse \
         and keyboard; start hyperspace-host as administrator to control it{}",
        name.map(|n| format!(" ({n})")).unwrap_or_default(),
        if last { " (not repeated this session)" } else { "" }
    )
}

fn unknown_line(name: Option<&str>, reason: &str) -> String {
    format!(
        "could not check whether the active window on this PC{} runs as administrator ({reason}); \
         if the remote mouse and keyboard do nothing, start hyperspace-host as administrator",
        name.map(|n| format!(" ({n})")).unwrap_or_default()
    )
}

/// One session's watch on the window in front.
pub struct FocusWatch {
    /// None when there is nothing to watch for.
    probe: Option<Box<dyn Probe>>,
    episodes: Episodes,
}

impl FocusWatch {
    /// `elevated` is the host's own check. Only a host known to run without
    /// administrator rights looks at the window in front: an elevated one
    /// reaches administrator windows, and one that could not read its own
    /// level has nothing to compare with. Nor does `--view-only`, which
    /// sends no input.
    pub fn new(elevated: &Result<bool, String>, view_only: bool, probe: Option<Box<dyn Probe>>) -> FocusWatch {
        let watch = !view_only && matches!(elevated, Ok(false));
        FocusWatch { probe: if watch { probe } else { None }, episodes: Episodes::default() }
    }

    /// Watches nothing.
    pub fn off() -> FocusWatch {
        FocusWatch { probe: None, episodes: Episodes::default() }
    }

    /// One input event received, before it is injected: the line to log, if
    /// any.
    pub fn on_input(&mut self) -> Option<String> {
        let probe = self.probe.as_mut()?;
        self.episodes.on_event(probe.foreground())
    }

    /// An administrator window is in front, so input does not land. It stays
    /// set while no window is in front or the window's level is unknown.
    #[allow(dead_code)] // for the client's status message, in a later change
    pub fn input_blocked(&self) -> bool {
        self.episodes.blocked
    }

    /// Input events received while an administrator window was in front.
    pub fn blocked_events(&self) -> u64 {
        self.episodes.blocked_events
    }
}

/// The session's watch on the window in front.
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
pub fn elevation_line(elevated: &Result<bool, String>) -> String {
    match elevated {
        Ok(true) => "running as administrator: the remote mouse and keyboard also reach windows that run as \
                     administrator (UAC prompts and the lock screen still need someone at the PC)"
            .into(),
        Ok(false) => "running without administrator rights: the remote mouse and keyboard cannot reach a window \
                      that runs as administrator (an administrator terminal, an installer); start \
                      hyperspace-host as administrator to control those"
            .into(),
        Err(e) => format!("could not tell whether hyperspace-host runs as administrator: {e}"),
    }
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

/// The input count on the line that ends a session, with the share received
/// while an administrator window was in front when there was one.
pub fn input_events_text(total: u64, blocked: u64) -> String {
    if blocked == 0 {
        format!("{total} input events")
    } else {
        format!("{total} input events ({blocked} while an administrator window was in front)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn higher(name: &str) -> Foreground {
        Foreground::Higher(Some(name.into()))
    }

    fn unknown(name: Option<&str>, reason: &str) -> Foreground {
        Foreground::Unknown { name: name.map(Into::into), reason: reason.into() }
    }

    const BACK: &str = "input reaches the active window again";

    #[test]
    fn a_refusal_is_said_once_per_episode_and_its_end_once() {
        let mut e = Episodes::default();
        assert_eq!(e.on_event(&Foreground::NotHigher), None);
        assert!(!e.blocked);
        assert_eq!(
            e.on_event(&higher("WindowsTerminal.exe")).as_deref(),
            Some(
                "input refused: the active window on this PC (WindowsTerminal.exe) runs as administrator, so \
                 Windows drops the remote mouse and keyboard; start hyperspace-host as administrator to control it"
            )
        );
        assert!(e.blocked);
        // Every further mouse move in the same window: counted, not said.
        for _ in 0..3 {
            assert_eq!(e.on_event(&higher("WindowsTerminal.exe")), None);
        }
        assert_eq!(e.on_event(&Foreground::NotHigher).as_deref(), Some(BACK));
        assert!(!e.blocked);
        assert_eq!(e.on_event(&Foreground::NotHigher), None);
        assert_eq!(e.blocked_events, 4);
        assert_eq!(e.episodes, 1);
    }

    #[test]
    fn a_refusal_without_a_name_leaves_it_out() {
        let mut e = Episodes::default();
        assert_eq!(
            e.on_event(&Foreground::Higher(None)).as_deref(),
            Some(
                "input refused: the active window on this PC runs as administrator, so Windows drops the remote \
                 mouse and keyboard; start hyperspace-host as administrator to control it"
            )
        );
    }

    #[test]
    fn no_window_in_front_neither_ends_an_episode_nor_counts() {
        let mut e = Episodes::default();
        // Alone: nothing said, nothing counted, nothing blocked.
        assert_eq!(e.on_event(&Foreground::NoWindow), None);
        assert!(!e.blocked);
        assert_eq!(e.blocked_events, 0);
        // Focus passing between two administrator windows, or a UAC prompt
        // over one: still the same episode.
        assert!(e.on_event(&higher("a.exe")).is_some());
        assert_eq!(e.on_event(&Foreground::NoWindow), None);
        assert_eq!(e.on_event(&Foreground::NoWindow), None);
        assert!(e.blocked);
        assert_eq!(e.on_event(&higher("a.exe")), None);
        assert_eq!(e.episodes, 1);
        assert_eq!(e.blocked_events, 2);
    }

    #[test]
    fn an_unknown_window_is_said_once_per_session_and_never_counted() {
        let mut e = Episodes::default();
        assert_eq!(
            e.on_event(&unknown(Some("setup.exe"), "cannot open its access token: Access is denied. (0x80070005)"))
                .as_deref(),
            Some(
                "could not check whether the active window on this PC (setup.exe) runs as administrator (cannot \
                 open its access token: Access is denied. (0x80070005)); if the remote mouse and keyboard do \
                 nothing, start hyperspace-host as administrator"
            )
        );
        assert_eq!(e.on_event(&Foreground::NotHigher), None);
        assert_eq!(e.on_event(&unknown(None, "cannot open its process: other")), None);
        assert!(!e.blocked);
        assert_eq!(e.blocked_events, 0);
        let mut e = Episodes::default();
        assert_eq!(
            e.on_event(&unknown(None, "why")).as_deref(),
            Some(
                "could not check whether the active window on this PC runs as administrator (why); if the remote \
                 mouse and keyboard do nothing, start hyperspace-host as administrator"
            )
        );
    }

    #[test]
    fn an_unknown_window_after_a_refusal_does_not_say_input_is_back() {
        let mut e = Episodes::default();
        assert!(e.on_event(&higher("a.exe")).is_some());
        let line = e.on_event(&unknown(Some("b.exe"), "why")).unwrap();
        assert!(line.starts_with("could not check"), "{line}");
        assert!(e.blocked);
        assert_eq!(e.blocked_events, 1);
        assert_eq!(e.on_event(&Foreground::NotHigher).as_deref(), Some(BACK));
    }

    #[test]
    fn refusals_past_the_cap_are_counted_but_not_said() {
        let mut e = Episodes::default();
        let mut lines = Vec::new();
        for _ in 0..SAID_EPISODES + 2 {
            for _ in 0..3 {
                lines.extend(e.on_event(&higher("a.exe")));
            }
            lines.extend(e.on_event(&Foreground::NotHigher));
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
        assert_eq!(e.on_event(&higher("a.exe")), None);
        assert!(e.blocked);
    }

    /// Counts its calls and answers an administrator window.
    struct Counting(Rc<Cell<u32>>, Foreground);

    impl Probe for Counting {
        fn foreground(&mut self) -> &Foreground {
            self.0.set(self.0.get() + 1);
            &self.1
        }
    }

    fn watch(elevated: Result<bool, String>, view_only: bool) -> (FocusWatch, Rc<Cell<u32>>) {
        let calls = Rc::new(Cell::new(0));
        let probe = Box::new(Counting(calls.clone(), higher("a.exe")));
        (FocusWatch::new(&elevated, view_only, Some(probe)), calls)
    }

    #[test]
    fn only_a_host_known_to_run_without_administrator_rights_looks() {
        for (elevated, view_only) in
            [(Ok(true), false), (Err("cannot open its access token".to_string()), false), (Ok(false), true)]
        {
            let (mut w, calls) = watch(elevated.clone(), view_only);
            for _ in 0..10 {
                assert_eq!(w.on_input(), None);
            }
            assert_eq!(calls.get(), 0, "{elevated:?}, view only {view_only}");
            assert!(!w.input_blocked());
            assert_eq!(w.blocked_events(), 0);
        }
        let mut w = FocusWatch::off();
        assert_eq!(w.on_input(), None);
        // Without administrator rights: every input event looks.
        let (mut w, calls) = watch(Ok(false), false);
        assert!(w.on_input().unwrap().starts_with("input refused: "));
        assert_eq!(w.on_input(), None);
        assert_eq!(calls.get(), 2);
        assert!(w.input_blocked());
        assert_eq!(w.blocked_events(), 2);
    }

    #[test]
    fn the_startup_line_says_whether_the_host_runs_as_administrator() {
        assert_eq!(
            elevation_line(&Ok(true)),
            "running as administrator: the remote mouse and keyboard also reach windows that run as \
             administrator (UAC prompts and the lock screen still need someone at the PC)"
        );
        assert_eq!(
            elevation_line(&Ok(false)),
            "running without administrator rights: the remote mouse and keyboard cannot reach a window that runs \
             as administrator (an administrator terminal, an installer); start hyperspace-host as administrator \
             to control those"
        );
        assert_eq!(
            elevation_line(&Err("cannot open its access token: x".into())),
            "could not tell whether hyperspace-host runs as administrator: cannot open its access token: x"
        );
    }

    #[test]
    fn only_the_file_name_of_an_executable_is_kept() {
        let name = |p: &str| exe_name(p);
        assert_eq!(
            name(r"C:\Users\someone\AppData\Local\Microsoft\WindowsApps\WindowsTerminal.exe").as_deref(),
            Some("WindowsTerminal.exe")
        );
        assert_eq!(name(r"\\?\C:\Windows\System32\cmd.exe").as_deref(), Some("cmd.exe"));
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
    fn the_session_end_count_names_blocked_input_only_when_there_was_some() {
        assert_eq!(input_events_text(1759, 0), "1759 input events");
        assert_eq!(input_events_text(0, 0), "0 input events");
        assert_eq!(input_events_text(1759, 1759), "1759 input events (1759 while an administrator window was in front)");
        assert_eq!(input_events_text(1759, 12), "1759 input events (12 while an administrator window was in front)");
    }
}
