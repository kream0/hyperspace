//! Test hook, set by a test on Windows only, and built only into the
//! headless client (the Mac app must never press keys on the PC for a
//! test): `HYPERSPACE_TEST_KEYS` lists cases of modifier keys, each pressed
//! in the order written and released in reverse, so that a test on the PC
//! can see which keys the host injects. Unset, nothing here runs.
//!
//! The value is one or more cases separated by single spaces; a case is 1
//! to 4 key names joined by `+` (see [`NAMES`]), at most 16 cases, as in
//! `LAlt+V RAlt+V LWin+V`. The first case starts 10 s after the first
//! session does, 50 ms go by between the events of a case and 2 s between
//! cases; 2 s after the last event, the client stops as on Ctrl+C. A wrong
//! value stops the client before it connects.
#![cfg(not(target_os = "macos"))]

use crate::session::{InputTx, TEST_PASTE_ENV};
use hyperspace_proto::input::InputEvent;
use hyperspace_proto::{clock::now_us, log};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

pub const KEYS_ENV: &str = "HYPERSPACE_TEST_KEYS";

/// Set 1 scancodes; an extended key (E0 prefix) has this bit.
const EXT: u16 = 0x100;
/// The key names a case may use and their scancodes (the Mac's keymap.rs
/// has the same codes, and the host injects them as written).
const NAMES: [(&str, u16); 9] = [
    ("LCtrl", 0x1d),
    ("RCtrl", EXT | 0x1d),
    ("LAlt", 0x38),
    ("RAlt", EXT | 0x38),
    ("LWin", EXT | 0x5b),
    ("RWin", EXT | 0x5c),
    ("LShift", 0x2a),
    ("RShift", 0x36),
    ("V", 0x2f),
];
const MAX_KEYS: usize = 4;
const MAX_CASES: usize = 16;
/// From the first session's start to the first event.
const FIRST_WAIT: Duration = Duration::from_secs(10);
/// Between two events of a case.
const KEY_WAIT: Duration = Duration::from_millis(50);
/// From a case's last event to the next case's first.
const CASE_WAIT: Duration = Duration::from_secs(2);
/// From the last event to the stop.
const END_WAIT: Duration = Duration::from_secs(2);

/// One case: its text as written and its keys, in that order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Case {
    text: String,
    keys: Vec<(&'static str, u16)>,
}

/// One key event of the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    /// The wait since the previous event (for the first, since the first
    /// session started).
    pub wait: Duration,
    /// The case it belongs to, from 0.
    pub case: usize,
    pub name: &'static str,
    pub scancode: u16,
    pub down: bool,
}

/// A token as an error shows it: quoted, escaped (one line whatever it
/// holds) and cut after 32 characters.
fn shown(t: &str) -> String {
    let head: String = t.chars().take(32).collect();
    let more = if t.chars().count() > 32 { "..." } else { "" };
    format!("{head:?}{more}")
}

/// The cases in `keys` (the value of HYPERSPACE_TEST_KEYS), or `None` when it
/// is unset. `paste` is HYPERSPACE_TEST_PASTE, set when not empty as the
/// client's arguments read it; the two cannot be used together.
pub fn parse(keys: Option<&str>, paste: Option<&str>) -> Result<Option<Vec<Case>>, String> {
    let Some(value) = keys else { return Ok(None) };
    if paste.is_some_and(|p| !p.is_empty()) {
        return Err(format!("{KEYS_ENV} and {TEST_PASTE_ENV} cannot be set together"));
    }
    if value.is_empty() {
        return Err(format!("{KEYS_ENV} is set but empty"));
    }
    let texts: Vec<&str> = value.split(' ').collect();
    if texts.len() > MAX_CASES {
        return Err(format!("{KEYS_ENV} has {} cases, at most {MAX_CASES}", texts.len()));
    }
    let mut cases = Vec::with_capacity(texts.len());
    for (i, text) in texts.iter().enumerate() {
        let n = i + 1;
        if text.is_empty() {
            return Err(format!("{KEYS_ENV}: case {n} is empty (a leading, trailing or doubled space)"));
        }
        let names: Vec<&str> = text.split('+').collect();
        if names.len() > MAX_KEYS {
            return Err(format!("{KEYS_ENV}: case {n} {} has {} keys, at most {MAX_KEYS}", shown(text), names.len()));
        }
        let mut keys: Vec<(&'static str, u16)> = Vec::with_capacity(names.len());
        for name in names {
            if name.is_empty() {
                return Err(format!(
                    "{KEYS_ENV}: case {n} {} has an empty key name (a leading, trailing or doubled \"+\")",
                    shown(text)
                ));
            }
            let Some(&key) = NAMES.iter().find(|(k, _)| *k == name) else {
                let known = NAMES.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(" ");
                return Err(format!("{KEYS_ENV}: unknown key name {} in case {n} (known: {known})", shown(name)));
            };
            if keys.iter().any(|(k, _)| *k == key.0) {
                return Err(format!("{KEYS_ENV}: case {n} {} has {} twice", shown(text), shown(name)));
            }
            keys.push(key);
        }
        cases.push(Case { text: text.to_string(), keys });
    }
    Ok(Some(cases))
}

/// Every key event of `cases` in order: each case's keys pressed as
/// written, then released in reverse.
pub fn plan(cases: &[Case]) -> Vec<Step> {
    let mut steps = Vec::new();
    for (case, c) in cases.iter().enumerate() {
        let presses = c.keys.iter().map(|&k| (k, true));
        let releases = c.keys.iter().rev().map(|&k| (k, false));
        for (j, ((name, scancode), down)) in presses.chain(releases).enumerate() {
            let wait = if j > 0 {
                KEY_WAIT
            } else if case == 0 {
                FIRST_WAIT
            } else {
                CASE_WAIT
            };
            steps.push(Step { wait, case, name, scancode, down });
        }
    }
    steps
}

/// What is due now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tick {
    Wait,
    /// Send this event; `first` of its case, `last` of all.
    Key { step: Step, first: bool, last: bool },
    /// Stop the client, once.
    Stop,
}

/// Plays the plan on the clock of `now_us`.
struct Player {
    cases: Vec<Case>,
    steps: Vec<Step>,
    next: usize,
    /// When the next event (after the last, the stop) is due; `None` until
    /// the first session starts.
    due: Option<u64>,
    stopped: bool,
}

fn us(d: Duration) -> u64 {
    d.as_micros() as u64
}

impl Player {
    fn new(cases: Vec<Case>) -> Self {
        let steps = plan(&cases);
        Player { cases, steps, next: 0, due: None, stopped: false }
    }

    /// The first session has started (a later one keeps the plan's clock).
    fn begin(&mut self, now: u64) {
        if self.due.is_none() {
            self.due = Some(now + self.steps.first().map_or(0, |s| us(s.wait)));
        }
    }

    fn due(&self) -> Option<u64> {
        self.due.filter(|_| !self.stopped)
    }

    /// Each wait counts from when the previous event went out, so no gap is
    /// ever shorter than planned.
    fn tick(&mut self, now: u64) -> Tick {
        if !self.due().is_some_and(|d| now >= d) {
            return Tick::Wait;
        }
        let i = self.next;
        let Some(&step) = self.steps.get(i) else {
            self.stopped = true;
            return Tick::Stop;
        };
        self.next = i + 1;
        let last = self.next == self.steps.len();
        let wait = if last { END_WAIT } else { self.steps[self.next].wait };
        self.due = Some(now + us(wait));
        let first = i == 0 || self.steps[i - 1].case != step.case;
        Tick::Key { step, first, last }
    }
}

/// Whether a player is installed: unset, the receive loop pays one load.
static ACTIVE: AtomicBool = AtomicBool::new(false);
static PLAYER: Mutex<Option<Player>> = Mutex::new(None);
static CHECKED: OnceLock<Result<(), String>> = OnceLock::new();

/// The variables as [`parse`] takes them; a value that is not UTF-8 is an
/// error, not "unset".
fn from_env() -> Result<Option<Vec<Case>>, String> {
    let keys = std::env::var_os(KEYS_ENV);
    let keys = match keys.as_deref().map(|v| v.to_str()) {
        None => None,
        Some(Some(v)) => Some(v),
        Some(None) => return Err(format!("{KEYS_ENV} is not valid UTF-8")),
    };
    let paste = std::env::var_os(TEST_PASTE_ENV);
    let paste = paste.as_deref().map(|v| v.to_string_lossy());
    parse(keys, paste.as_deref())
}

/// Reads HYPERSPACE_TEST_KEYS once per process, before the first connect: an
/// error is the line the client stops with. A later call gives the same.
pub fn check() -> Result<(), String> {
    CHECKED
        .get_or_init(|| {
            if let Some(cases) = from_env()? {
                *PLAYER.lock().unwrap() = Some(Player::new(cases));
                ACTIVE.store(true, Ordering::Relaxed);
            }
            Ok(())
        })
        .clone()
}

fn with_player<T>(f: impl FnOnce(&mut Player) -> T) -> Option<T> {
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let mut p = PLAYER.lock().unwrap();
    p.as_mut().map(f)
}

/// A session's receive loop has started at `now`.
pub fn begin(now: u64) {
    with_player(|p| p.begin(now));
}

/// The receive loop's wait in ms, `want_ms` at most, cut so it wakes when
/// the next event is due.
pub fn wait_ms(want_ms: u64) -> u64 {
    match with_player(|p| p.due()).flatten() {
        Some(due) => want_ms.min((due.saturating_sub(now_us()) / 1000).max(1)),
        None => want_ms,
    }
}

/// Sends what is due at `now`; at the end, sets `stop`, as Ctrl+C does.
pub fn poll(now: u64, input: &InputTx, stop: &AtomicBool) {
    with_player(|p| match p.tick(now) {
        Tick::Wait => {}
        Tick::Key { step, first, last } => {
            if first {
                log!("test: key case {} of {}: {}", step.case + 1, p.cases.len(), p.cases[step.case].text);
            }
            input.send(InputEvent::Key { scancode: step.scancode, down: step.down });
            log!("test: key {} (0x{:02x}) {}", step.name, step.scancode, if step.down { "down" } else { "up" });
            if last {
                log!("test: all key cases sent");
            }
        }
        Tick::Stop => stop.store(true, Ordering::Relaxed),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cases(v: &str) -> Vec<Case> {
        parse(Some(v), None).unwrap().unwrap()
    }

    fn err(keys: &str, paste: Option<&str>) -> String {
        parse(Some(keys), paste).unwrap_err()
    }

    /// (wait, scancode, down) of every event.
    fn timeline(v: &str) -> Vec<(Duration, u16, bool)> {
        plan(&cases(v)).iter().map(|s| (s.wait, s.scancode, s.down)).collect()
    }

    #[test]
    fn unset_is_no_plan_whatever_the_paste_variable() {
        assert_eq!(parse(None, None), Ok(None));
        assert_eq!(parse(None, Some("1")), Ok(None));
        assert_eq!(parse(None, Some("")), Ok(None));
    }

    #[test]
    fn each_name_has_its_set_1_scancode() {
        let want = [
            ("LCtrl", 0x1d),
            ("RCtrl", 0x11d),
            ("LAlt", 0x38),
            ("RAlt", 0x138),
            ("LWin", 0x15b),
            ("RWin", 0x15c),
            ("LShift", 0x2a),
            ("RShift", 0x36),
            ("V", 0x2f),
        ];
        assert_eq!(NAMES, want);
        for (name, code) in want {
            let c = cases(name);
            assert_eq!(c, vec![Case { text: name.into(), keys: vec![(name, code)] }]);
            assert_eq!(timeline(name), vec![(FIRST_WAIT, code, true), (KEY_WAIT, code, false)]);
        }
    }

    #[test]
    fn keys_go_down_as_written_and_up_in_reverse() {
        let c = cases("LCtrl+LAlt+LShift+V");
        let steps = plan(&c);
        let order: Vec<(&str, bool)> = steps.iter().map(|s| (s.name, s.down)).collect();
        assert_eq!(
            order,
            [
                ("LCtrl", true),
                ("LAlt", true),
                ("LShift", true),
                ("V", true),
                ("V", false),
                ("LShift", false),
                ("LAlt", false),
                ("LCtrl", false),
            ]
        );
        assert!(steps.iter().all(|s| s.case == 0));
        // The order written is kept, not sorted.
        let names: Vec<&str> = plan(&cases("V+RWin")).iter().map(|s| s.name).collect();
        assert_eq!(names, ["V", "RWin", "RWin", "V"]);
    }

    #[test]
    fn the_timeline_waits_10_s_then_50_ms_in_a_case_and_2_s_between_cases() {
        let ms = Duration::from_millis;
        assert_eq!(
            timeline("LAlt+V RAlt+V LAlt RCtrl LWin+V"),
            vec![
                (ms(10_000), 0x38, true),
                (ms(50), 0x2f, true),
                (ms(50), 0x2f, false),
                (ms(50), 0x38, false),
                (ms(2000), 0x138, true),
                (ms(50), 0x2f, true),
                (ms(50), 0x2f, false),
                (ms(50), 0x138, false),
                (ms(2000), 0x38, true),
                (ms(50), 0x38, false),
                (ms(2000), 0x11d, true),
                (ms(50), 0x11d, false),
                (ms(2000), 0x15b, true),
                (ms(50), 0x2f, true),
                (ms(50), 0x2f, false),
                (ms(50), 0x15b, false),
            ]
        );
        let c = cases("LAlt+V RAlt+V LAlt RCtrl LWin+V");
        assert_eq!(c.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["LAlt+V", "RAlt+V", "LAlt", "RCtrl", "LWin+V"]);
        let per_case: Vec<usize> = plan(&c).iter().map(|s| s.case).collect();
        assert_eq!(per_case, [0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 4, 4]);
        // Sixteen cases of four keys: the most there can be.
        let most = vec!["LCtrl+RCtrl+LAlt+RAlt"; 16].join(" ");
        assert_eq!(plan(&cases(&most)).len(), 16 * 8);
    }

    #[test]
    fn the_player_sends_on_time_then_stops_once() {
        let mut p = Player::new(cases("LAlt+V RCtrl"));
        // Nothing before the first session starts.
        assert_eq!(p.due(), None);
        assert_eq!(p.tick(u64::MAX), Tick::Wait);
        p.begin(1_000_000);
        // A later session keeps the plan's clock.
        p.begin(3_000_000);
        assert_eq!(p.due(), Some(11_000_000));
        assert_eq!(p.tick(10_999_999), Tick::Wait);
        let mut got = Vec::new();
        let mut now = 11_000_000;
        loop {
            match p.tick(now) {
                Tick::Wait => now += 1_000,
                Tick::Key { step, first, last } => got.push((now, step.scancode, step.down, first, last)),
                Tick::Stop => break,
            }
        }
        assert_eq!(
            got,
            [
                (11_000_000, 0x38, true, true, false),
                (11_050_000, 0x2f, true, false, false),
                (11_100_000, 0x2f, false, false, false),
                (11_150_000, 0x38, false, false, false),
                (13_150_000, 0x11d, true, true, false),
                (13_200_000, 0x11d, false, false, true),
            ]
        );
        // The stop comes 2 s after the last event, and only once.
        assert_eq!(now, 15_200_000);
        assert_eq!(p.due(), None);
        assert_eq!(p.tick(u64::MAX), Tick::Wait);
        // A late wake-up delays what follows: no gap is shorter than planned.
        let mut p = Player::new(cases("LAlt+V"));
        p.begin(0);
        assert!(matches!(p.tick(10_030_000), Tick::Key { .. }));
        assert_eq!(p.due(), Some(10_080_000));
    }

    #[test]
    fn a_wrong_value_is_one_line_naming_the_variable() {
        let paste = err("LAlt+V", Some("1"));
        assert_eq!(paste, "HYPERSPACE_TEST_KEYS and HYPERSPACE_TEST_PASTE cannot be set together");
        // An empty HYPERSPACE_TEST_PASTE is unset, as the client's arguments read it.
        assert!(parse(Some("LAlt+V"), Some("")).unwrap().is_some());
        assert_eq!(err("", None), "HYPERSPACE_TEST_KEYS is set but empty");
        assert_eq!(err("", Some("1")), paste);
        assert_eq!(
            err("LCtrl+Ctrl", None),
            "HYPERSPACE_TEST_KEYS: unknown key name \"Ctrl\" in case 1 (known: LCtrl RCtrl LAlt RAlt LWin RWin LShift \
             RShift V)"
        );
        // Names are exact: no other case, no space around them.
        assert!(err("lalt", None).contains("unknown key name \"lalt\" in case 1"));
        assert!(err("LAlt+v", None).contains("unknown key name \"v\" in case 1"));
        assert!(err("LAlt\t+V", None).contains("unknown key name \"LAlt\\t\" in case 1"));
        for (v, n) in [("+V", 1), ("V+", 1), ("LAlt++V", 1), ("V LAlt+", 2), ("+", 1)] {
            assert!(err(v, None).ends_with("has an empty key name (a leading, trailing or doubled \"+\")"), "{v}");
            assert!(err(v, None).contains(&format!("case {n} ")), "{v}");
        }
        for (v, n) in [(" V", 1), ("V ", 2), ("V  LAlt", 2), (" ", 1)] {
            assert_eq!(
                err(v, None),
                format!("HYPERSPACE_TEST_KEYS: case {n} is empty (a leading, trailing or doubled space)"),
                "{v:?}"
            );
        }
        assert_eq!(err("V LAlt+V+LAlt", None), "HYPERSPACE_TEST_KEYS: case 2 \"LAlt+V+LAlt\" has \"LAlt\" twice");
        assert_eq!(
            err("LCtrl+LAlt+LShift+LWin+V", None),
            "HYPERSPACE_TEST_KEYS: case 1 \"LCtrl+LAlt+LShift+LWin+V\" has 5 keys, at most 4"
        );
        assert_eq!(err(&vec!["V"; 17].join(" "), None), "HYPERSPACE_TEST_KEYS has 17 cases, at most 16");
        // A token stays on one line and short, whatever it holds.
        let long = format!("{}\n", "x".repeat(40));
        let e = err(&long, None);
        assert!(!e.contains('\n'), "{e}");
        assert!(e.contains(&format!("unknown key name \"{}\"...", "x".repeat(32))), "{e}");
        for e in [err("LAlt+V\nRCtrl", None), err("V\r", None)] {
            assert!(!e.contains('\n') && !e.contains('\r'), "{e}");
        }
    }
}
