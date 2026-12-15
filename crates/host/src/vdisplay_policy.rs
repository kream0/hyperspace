//! When the host stands a virtual display in for a monitor that is off.
//!
//! With every monitor off or unplugged, Windows keeps a "ghost" of the last
//! one attached to the desktop: Desktop Duplication on it delivers a frame or
//! none at all, so the client shows black. A virtual display (win/vdisplay.rs)
//! gives Windows a screen to draw on again. This file holds the decisions,
//! free of Windows calls, so they are tested on every platform.

use std::time::Duration;

/// `--virtual-display`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtualDisplayMode {
    /// Add a virtual display while no monitor is connected.
    Auto,
    /// Never add one.
    Off,
}

impl VirtualDisplayMode {
    pub fn parse(s: &str) -> Result<VirtualDisplayMode, String> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(VirtualDisplayMode::Auto),
            "off" => Ok(VirtualDisplayMode::Off),
            other => Err(format!("unknown --virtual-display '{other}' (auto or off)")),
        }
    }
}

/// `DISPLAYCONFIG_PATH_TARGET_INFO.statusFlags`: the target is only kept
/// available by Windows (at boot, for a path, or by the system), not by a
/// monitor that answers. The ghost of a monitor that was turned off carries
/// `FORCED_AVAILABILITY_SYSTEM`.
const FORCED_AVAILABILITY: u32 = 0x4 | 0x8 | 0x10;

/// `DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED`: a USB monitor, and also
/// what the Parsec virtual display reports.
const INDIRECT_WIRED: i32 = 16;

/// `DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL`: a display that only
/// exists in software.
const INDIRECT_VIRTUAL: i32 = 17;

/// Monitor id of the Parsec virtual display (in its device path and its
/// hardware id), and the name it reports.
pub const VDD_MONITOR_ID: &str = "PSCCDD0";
pub const VDD_MONITOR_NAME: &str = "ParsecVDA";

/// One display target, as QueryDisplayConfig and DisplayConfigGetDeviceInfo
/// describe it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Target {
    /// `targetAvailable`.
    pub available: bool,
    /// `statusFlags`.
    pub status_flags: u32,
    /// `outputTechnology`.
    pub technology: i32,
    /// `monitorDevicePath` (empty for a ghost).
    pub device_path: String,
    /// `monitorFriendlyDeviceName` (a ghost keeps the last monitor's name).
    pub friendly_name: String,
    /// Whether the two names above could be read: false when Windows
    /// refused the question or answered with both names empty.
    pub named: bool,
}

impl Target {
    /// A virtual display added by this host (or anyone else using the same driver).
    pub fn is_ours(&self) -> bool {
        self.device_path.to_ascii_uppercase().contains(VDD_MONITOR_ID) || self.friendly_name == VDD_MONITOR_NAME
    }

    /// A monitor that is really there: available, not kept available by
    /// Windows alone, and not a display that only exists in software. A
    /// target whose names cannot be read is unknown when it is indirect and
    /// wired, as the Parsec virtual display is: it does not count, and the
    /// PnP devices decide. On any other connector it cannot be ours, and it
    /// counts: a wrong "absent" is the costly side.
    pub fn is_physical(&self) -> bool {
        self.available
            && self.status_flags & FORCED_AVAILABILITY == 0
            && self.technology != INDIRECT_VIRTUAL
            && (self.named || self.technology != INDIRECT_WIRED)
            && !self.is_ours()
    }
}

/// Whether the display configuration shows a physical monitor.
pub fn any_physical(targets: &[Target]) -> bool {
    targets.iter().any(Target::is_physical)
}

/// Whether a PnP monitor device that is present is a real monitor (not the
/// Parsec virtual display), from its hardware ids. A device whose ids
/// cannot be read is unknown and does not count: it may be ours.
pub fn is_physical_monitor_device(hardware_ids: &[String]) -> bool {
    !hardware_ids.is_empty() && !hardware_ids.iter().any(|id| id.to_ascii_uppercase().contains(VDD_MONITOR_ID))
}

/// Whether a monitor is connected, from two independent views: the display
/// configuration and the PnP monitor devices that are present (`None`: that
/// query failed). "Absent" only when both answered and both say so: a wrong
/// "absent" would extend the desktop of someone sitting at the PC, a wrong
/// "present" only leaves things as they were.
pub fn monitor_present(display_config: Option<bool>, devices: Option<bool>) -> bool {
    !matches!((display_config, devices), (Some(false), Some(false)))
}

/// The mode a virtual display gets when nothing better is known.
pub const DEFAULT_MODE: (u32, u32, u32) = (1920, 1080, 60);

/// The mode of a virtual display added when a session starts, from the size
/// of the primary display (the ghost) just before. The ghost's size is used
/// only when it is at least as large as DEFAULT_MODE: Windows brings a ghost
/// back at 1024x768 after a virtual display has left the desktop, so a small
/// ghost says nothing about the monitor that was there.
pub fn start_mode(ghost: Option<(u32, u32)>) -> (u32, u32, u32) {
    let (dw, dh, hz) = DEFAULT_MODE;
    match ghost {
        Some((w, h)) if u64::from(w) * u64::from(h) >= u64::from(dw) * u64::from(dh) => (w, h, hz),
        _ => DEFAULT_MODE,
    }
}

/// The displays to put back in their mode once a virtual display is gone:
/// `saved` holds each display's mode just before it was added, `now` the
/// modes after it left. Windows brings a ghost back at 1024x768, so a ghost
/// whose mode changed gets its old one again. A display that is not back is
/// left alone, and so is everything once a monitor is connected: the monitor
/// brings its own mode.
pub fn restore_plan(
    saved: &[(String, (u32, u32, u32))],
    now: &[(String, (u32, u32, u32))],
    monitor_present: bool,
) -> Vec<(String, (u32, u32, u32))> {
    if monitor_present {
        return Vec::new();
    }
    saved
        .iter()
        .filter(|(name, mode)| now.iter().any(|(n, m)| n.eq_ignore_ascii_case(name) && m != mode))
        .cloned()
        .collect()
}

/// How often a session looks for the monitor while it matters.
pub const CHECK_EVERY: Duration = Duration::from_secs(2);

/// How long a session waits before it tries a virtual display again after
/// an add that failed, and the most it waits after several in a row.
pub const RETRY_FIRST: Duration = Duration::from_secs(5);
pub const RETRY_MAX: Duration = Duration::from_secs(60);

/// The wait before the next try once `failures` adds in a row have failed:
/// RETRY_FIRST, twice as long after each new failure, at most RETRY_MAX. A
/// one-off failure is tried again within seconds; a driver that is not
/// installed is looked for once a minute.
pub fn retry_after(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    RETRY_FIRST.saturating_mul(1 << doublings).min(RETRY_MAX)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Keep,
    /// Add a virtual display and capture it.
    Add,
    /// Remove the virtual display and capture the monitor again.
    Remove,
}

/// Per-session state: whether a virtual display stands in, and whether the
/// last tries to add one failed.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    mode: VirtualDisplayMode,
    active: bool,
    /// Adds that failed in a row: the driver is missing or refused.
    failures: u32,
    /// Whether the wait after the last of them is still running: no add,
    /// and no check that would lead to one, until `retry_due` says so.
    holding: bool,
    /// Someone turned the virtual display off in the display settings: no
    /// other one for the rest of the session.
    declined: bool,
    /// What the last check would have done, waiting for the next one to agree.
    last: Option<Action>,
    /// Checks in a row that did not find the virtual display on the desktop.
    missing: u32,
}

impl Policy {
    pub fn new(mode: VirtualDisplayMode) -> Policy {
        Policy { mode, active: false, failures: 0, holding: false, declined: false, last: None, missing: 0 }
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// Whether a virtual display may be added now.
    fn may_add(&self) -> bool {
        self.mode == VirtualDisplayMode::Auto && !self.declined && !self.holding
    }

    /// What to do now, from this answer alone (when a session starts).
    pub fn decide(&self, monitor_present: bool) -> Action {
        match (self.mode, self.active, monitor_present) {
            (VirtualDisplayMode::Auto, false, false) if self.may_add() => Action::Add,
            (VirtualDisplayMode::Auto, true, true) => Action::Remove,
            _ => Action::Keep,
        }
    }

    /// What to do after a check during a session: only what two checks in a
    /// row agree on, the previous one at most two check periods ago. A
    /// monitor in standby can vanish and come back for a moment; one such
    /// blip must not switch the display twice.
    pub fn check(&mut self, monitor_present: bool, since_last_check: Duration) -> Action {
        let want = self.decide(monitor_present);
        if want != Action::Keep && self.last == Some(want) && since_last_check <= 2 * CHECK_EVERY {
            self.last = None;
            return want;
        }
        self.last = (want != Action::Keep).then_some(want);
        Action::Keep
    }

    /// Whether the virtual display left the desktop for good: someone turned
    /// it off in the display settings. `missing`: this check did not find it.
    /// Only after two checks in a row, and only while no monitor is
    /// connected: when one is, Windows may have taken the display off itself,
    /// and `check` removes it as usual.
    pub fn left_desktop(&mut self, missing: bool, monitor_present: bool) -> bool {
        if !self.active || !missing || monitor_present {
            self.missing = 0;
            return false;
        }
        self.missing += 1;
        self.missing >= 2
    }

    pub fn added(&mut self) {
        self.active = true;
        self.failures = 0;
        self.holding = false;
        self.last = None;
        self.missing = 0;
    }

    /// The driver is missing or refused: the session carries on without a
    /// virtual display and tries again once `retry_after` has passed.
    pub fn add_failed(&mut self) {
        self.failures = self.failures.saturating_add(1);
        self.holding = true;
        self.last = None;
    }

    /// Someone turned the virtual display off in the display settings:
    /// respected for the rest of the session.
    pub fn declined(&mut self) {
        self.declined = true;
        self.holding = false;
        self.last = None;
    }

    /// Whether the wait after a failed add is over, `since_failure` after
    /// it: true once, and from then on a virtual display may be added again.
    pub fn retry_due(&mut self, since_failure: Duration) -> bool {
        if !self.holding || self.declined || self.mode == VirtualDisplayMode::Off {
            return false;
        }
        if since_failure < retry_after(self.failures) {
            return false;
        }
        self.holding = false;
        true
    }

    pub fn removed(&mut self) {
        self.active = false;
        self.last = None;
        self.missing = 0;
    }

    /// Whether to look for the monitor now. While a virtual display stands
    /// in: every CHECK_EVERY, to give the screen back once the monitor
    /// returns. Otherwise only once the picture has been still for
    /// CHECK_EVERY, and while a virtual display may be added: a monitor
    /// turned off stops it, and so does a desktop where nothing moves, which
    /// the check tells apart. A moving picture costs nothing.
    pub fn should_check(&self, since_image: Duration, since_check: Duration) -> bool {
        if self.mode == VirtualDisplayMode::Off || since_check < CHECK_EVERY {
            return false;
        }
        self.active || (self.may_add() && since_image >= CHECK_EVERY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(available: bool, status_flags: u32, technology: i32, path: &str, name: &str) -> Target {
        Target { available, status_flags, technology, device_path: path.into(), friendly_name: name.into(), named: true }
    }

    /// The same target, its names unreadable.
    fn unnamed(t: Target) -> Target {
        Target { device_path: String::new(), friendly_name: String::new(), named: false, ..t }
    }

    /// A monitor on DisplayPort: in use, nothing forced.
    fn monitor() -> Target {
        target(true, 0x1, 10, r"\\?\DISPLAY#ABC1234#5&1a2b3c4d&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}", "Monitor")
    }

    /// What is left of it once it is turned off: still in use and
    /// available, kept so by the system, no device path, the old name.
    fn ghost() -> Target {
        target(true, 0x1 | 0x10, 10, "", "Monitor")
    }

    fn parsec() -> Target {
        target(
            true,
            0x1,
            16,
            r"\\?\DISPLAY#PSCCDD0#4&2b3c4d5e&0&UID0#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}",
            "ParsecVDA",
        )
    }

    #[test]
    fn a_monitor_counts_and_its_ghost_does_not() {
        assert!(monitor().is_physical());
        assert!(!ghost().is_physical());
        assert!(any_physical(&[ghost(), monitor()]));
        assert!(!any_physical(&[ghost()]));
        assert!(!any_physical(&[]));
    }

    #[test]
    fn every_forced_availability_marks_a_ghost() {
        for forced in [0x4, 0x8, 0x10] {
            let mut t = monitor();
            t.status_flags |= forced;
            assert!(!t.is_physical(), "status 0x{:x}", t.status_flags);
        }
        // In use and forcible are what a connected monitor shows.
        let mut t = monitor();
        t.status_flags = 0x1 | 0x2;
        assert!(t.is_physical());
    }

    #[test]
    fn an_unavailable_target_is_no_monitor() {
        let mut t = monitor();
        t.available = false;
        assert!(!t.is_physical());
    }

    #[test]
    fn virtual_displays_are_no_monitor() {
        assert!(parsec().is_ours());
        assert!(!parsec().is_physical());
        // Found by name alone, or by device path alone.
        let mut by_name = parsec();
        by_name.device_path.clear();
        assert!(by_name.is_ours());
        let mut by_path = parsec();
        by_path.friendly_name.clear();
        assert!(by_path.is_ours());
        // Another product's display that says it is virtual.
        assert!(!target(true, 0x1, 17, r"\\?\DISPLAY#XYZ0001#1", "Virtual").is_physical());
        // A USB monitor (indirect, wired) is a monitor.
        assert!(target(true, 0x1, 16, r"\\?\DISPLAY#DLX0001#1", "USB monitor").is_physical());
        assert!(!any_physical(&[ghost(), parsec()]));
    }

    #[test]
    fn an_unreadable_indirect_target_may_be_ours_and_does_not_count() {
        // Our own display, its names unreadable: indirect and wired.
        assert!(!unnamed(parsec()).is_physical());
        assert!(!any_physical(&[ghost(), unnamed(parsec())]));
        // A monitor on DisplayPort or HDMI cannot be ours: it still counts.
        assert!(unnamed(monitor()).is_physical());
        // Unreadable and kept by Windows alone: a ghost all the same.
        assert!(!unnamed(ghost()).is_physical());
    }

    #[test]
    fn monitor_devices_other_than_parsec_count() {
        assert!(is_physical_monitor_device(&["MONITOR\\ABC1234".into(), "MONITOR\\GENERIC".into()]));
        assert!(!is_physical_monitor_device(&["MONITOR\\PSCCDD0".into()]));
        assert!(!is_physical_monitor_device(&["monitor\\psccdd0".into()]));
        // Ids that cannot be read: it may be ours.
        assert!(!is_physical_monitor_device(&[]));
    }

    #[test]
    fn absent_only_when_both_answers_say_so() {
        assert!(!monitor_present(Some(false), Some(false)));
        assert!(monitor_present(Some(true), Some(false)));
        assert!(monitor_present(Some(false), Some(true)));
        assert!(monitor_present(Some(true), None));
        // One view failed: the other does not decide "absent" alone.
        assert!(monitor_present(Some(false), None));
        assert!(monitor_present(None, Some(false)));
        // Nothing answered: leave things as they are.
        assert!(monitor_present(None, None));
    }

    #[test]
    fn mode_parses() {
        assert_eq!(VirtualDisplayMode::parse("auto"), Ok(VirtualDisplayMode::Auto));
        assert_eq!(VirtualDisplayMode::parse("off"), Ok(VirtualDisplayMode::Off));
        assert_eq!(VirtualDisplayMode::parse("OFF"), Ok(VirtualDisplayMode::Off));
        assert!(VirtualDisplayMode::parse("on").unwrap_err().contains("auto or off"));
        assert!(VirtualDisplayMode::parse("").is_err());
    }

    #[test]
    fn a_small_or_unknown_ghost_gives_the_default_size() {
        // The size Windows gives a ghost after a virtual display left.
        assert_eq!(start_mode(Some((1024, 768))), (1920, 1080, 60));
        assert_eq!(start_mode(Some((1600, 1200))), (1920, 1080, 60));
        assert_eq!(start_mode(None), (1920, 1080, 60));
        assert_eq!(start_mode(Some((0, 0))), (1920, 1080, 60));
    }

    #[test]
    fn a_large_ghost_keeps_its_size() {
        assert_eq!(start_mode(Some((1920, 1080))), (1920, 1080, 60));
        assert_eq!(start_mode(Some((2560, 1440))), (2560, 1440, 60));
        assert_eq!(start_mode(Some((3440, 1440))), (3440, 1440, 60));
        assert_eq!(start_mode(Some((1920, 1200))), (1920, 1200, 60));
    }

    fn modes(list: &[(&str, (u32, u32, u32))]) -> Vec<(String, (u32, u32, u32))> {
        list.iter().map(|(n, m)| (n.to_string(), *m)).collect()
    }

    #[test]
    fn a_ghost_brought_back_smaller_gets_its_mode_again() {
        let saved = modes(&[(r"\\.\DISPLAY1", (1920, 1080, 60))]);
        let now = modes(&[(r"\\.\display1", (1024, 768, 60))]);
        assert_eq!(restore_plan(&saved, &now, false), saved);
        // Only the rate changed.
        let now = modes(&[(r"\\.\DISPLAY1", (1920, 1080, 59))]);
        assert_eq!(restore_plan(&saved, &now, false), saved);
    }

    #[test]
    fn nothing_to_put_back() {
        let saved = modes(&[(r"\\.\DISPLAY1", (1920, 1080, 60)), (r"\\.\DISPLAY2", (2560, 1440, 144))]);
        // Same mode as before.
        assert!(restore_plan(&saved, &saved, false).is_empty());
        // A display that did not come back.
        assert!(restore_plan(&saved, &[], false).is_empty());
        // A monitor is connected again: it brings its own mode.
        let now = modes(&[(r"\\.\DISPLAY1", (1024, 768, 60))]);
        assert!(restore_plan(&saved, &now, true).is_empty());
        // Nothing was saved.
        assert!(restore_plan(&[], &now, false).is_empty());
    }

    #[test]
    fn only_the_displays_that_changed_are_put_back() {
        let saved = modes(&[(r"\\.\DISPLAY1", (1920, 1080, 60)), (r"\\.\DISPLAY2", (2560, 1440, 144))]);
        let now = modes(&[(r"\\.\DISPLAY2", (2560, 1440, 144)), (r"\\.\DISPLAY1", (1024, 768, 60))]);
        assert_eq!(restore_plan(&saved, &now, false), modes(&[(r"\\.\DISPLAY1", (1920, 1080, 60))]));
    }

    #[test]
    fn a_monitor_keeps_things_as_they_are() {
        let p = Policy::new(VirtualDisplayMode::Auto);
        assert_eq!(p.decide(true), Action::Keep);
        assert!(!p.active());
    }

    #[test]
    fn added_while_the_monitor_is_off_and_removed_when_it_returns() {
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        assert_eq!(p.decide(false), Action::Add);
        p.added();
        assert!(p.active());
        // Kept while the monitor stays off.
        assert_eq!(p.decide(false), Action::Keep);
        assert_eq!(p.decide(true), Action::Remove);
        p.removed();
        assert!(!p.active());
        assert_eq!(p.decide(true), Action::Keep);
        // Off again later in the same session: added again.
        assert_eq!(p.decide(false), Action::Add);
    }

    #[test]
    fn a_driver_that_says_no_is_not_asked_again_before_the_wait() {
        let s = Duration::from_secs;
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        assert_eq!(p.decide(false), Action::Add);
        p.add_failed();
        assert_eq!(p.decide(false), Action::Keep);
        assert_eq!(p.decide(true), Action::Keep);
        assert!(!p.should_check(s(60), s(60)));
        assert!(!p.retry_due(RETRY_FIRST - Duration::from_millis(1)));
        assert_eq!(p.decide(false), Action::Keep);
    }

    #[test]
    fn an_add_that_failed_once_is_tried_again_and_the_next_try_succeeds() {
        let s = Duration::from_secs;
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        // The monitor goes off mid-session; the add fails.
        assert_eq!(p.check(false, NEXT), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Add);
        p.add_failed();
        assert_eq!(p.check(false, NEXT), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Keep);
        // A few seconds later the next try is due, once.
        assert!(p.retry_due(RETRY_FIRST));
        assert!(!p.retry_due(RETRY_FIRST));
        assert_eq!(p.decide(false), Action::Add);
        // The still picture of the ghost leads to it as well.
        assert!(p.should_check(s(60), s(60)));
        assert_eq!(p.check(false, NEXT), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Add);
        p.added();
        assert!(p.active());
        assert_eq!(p.decide(false), Action::Keep);
        assert_eq!(p.decide(true), Action::Remove);
        // A failure later on starts again from the first wait.
        p.removed();
        p.add_failed();
        assert!(p.retry_due(RETRY_FIRST));
    }

    #[test]
    fn each_failure_in_a_row_waits_longer_up_to_a_minute() {
        let s = Duration::from_secs;
        assert_eq!(retry_after(1), s(5));
        assert_eq!(retry_after(2), s(10));
        assert_eq!(retry_after(3), s(20));
        assert_eq!(retry_after(4), s(40));
        assert_eq!(retry_after(5), s(60));
        assert_eq!(retry_after(1000), RETRY_MAX);
        assert_eq!(retry_after(u32::MAX), RETRY_MAX);
        // The driver is missing for good: a slow retry, never a stop.
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        for n in 1..=10 {
            p.add_failed();
            assert!(!p.retry_due(retry_after(n) - Duration::from_millis(1)), "failure {n}");
            assert!(p.retry_due(retry_after(n)), "failure {n}");
            assert_eq!(p.decide(false), Action::Add);
        }
    }

    #[test]
    fn a_retry_that_finds_a_monitor_is_not_lost_when_it_goes_off_again() {
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        p.add_failed();
        assert!(p.retry_due(RETRY_FIRST));
        // A monitor was there at that moment, then went off again before
        // anything could capture it: the add is still allowed.
        assert_eq!(p.check(true, NEXT), Action::Keep);
        assert_eq!(p.decide(false), Action::Add);
        assert_eq!(p.check(false, NEXT), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Add);
    }

    #[test]
    fn a_virtual_display_turned_off_by_someone_is_not_added_again() {
        let s = Duration::from_secs;
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        p.added();
        p.removed();
        p.declined();
        assert_eq!(p.decide(false), Action::Keep);
        assert!(!p.should_check(s(60), s(60)));
        assert!(!p.retry_due(s(3600)));
        assert_eq!(p.check(false, NEXT), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Keep);
        // Even after an add that failed before.
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        p.add_failed();
        p.declined();
        assert!(!p.retry_due(s(3600)));
        assert_eq!(p.decide(false), Action::Keep);
    }

    #[test]
    fn off_never_adds_nor_checks() {
        let mut p = Policy::new(VirtualDisplayMode::Off);
        assert_eq!(p.decide(false), Action::Keep);
        assert_eq!(p.decide(true), Action::Keep);
        assert!(!p.should_check(Duration::from_secs(60), Duration::from_secs(60)));
        assert!(!p.retry_due(Duration::from_secs(3600)));
    }

    #[test]
    fn checks_only_when_the_picture_stops_or_a_virtual_display_stands_in() {
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        // A moving picture: no check.
        assert!(!p.should_check(ms(16), s(60)));
        // Still for two seconds: check, but not more often than every two.
        assert!(p.should_check(s(2), s(60)));
        assert!(!p.should_check(s(30), ms(1500)));
        p.added();
        // Standing in: check even while the picture moves.
        assert!(p.should_check(ms(16), s(2)));
        assert!(!p.should_check(ms(16), ms(500)));
    }

    const NEXT: Duration = CHECK_EVERY;

    #[test]
    fn two_checks_in_a_row_must_agree() {
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        // The monitor goes: nothing on the first check, added on the second.
        assert_eq!(p.check(false, NEXT), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Add);
        p.added();
        // It comes back: the same.
        assert_eq!(p.check(true, NEXT), Action::Keep);
        assert_eq!(p.check(true, NEXT), Action::Remove);
        p.removed();
        assert_eq!(p.check(true, NEXT), Action::Keep);
    }

    #[test]
    fn a_blip_switches_nothing() {
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        // A monitor in standby vanishes for one check.
        assert_eq!(p.check(false, NEXT), Action::Keep);
        assert_eq!(p.check(true, NEXT), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Keep);
        assert_eq!(p.check(true, NEXT), Action::Keep);
        // Standing in, the monitor shows up for one check.
        p.added();
        assert_eq!(p.check(true, NEXT), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Keep);
        assert_eq!(p.check(true, NEXT), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Keep);
    }

    #[test]
    fn an_old_answer_does_not_count() {
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        assert_eq!(p.check(false, NEXT), Action::Keep);
        // The picture moved meanwhile, so the next check came much later.
        assert_eq!(p.check(false, Duration::from_secs(30)), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Add);
    }

    #[test]
    fn what_was_done_starts_a_new_count() {
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        assert_eq!(p.check(false, NEXT), Action::Keep);
        // Added by other means (the session started) before the second check.
        p.added();
        assert_eq!(p.check(true, NEXT), Action::Keep);
        p.removed();
        assert_eq!(p.check(false, NEXT), Action::Keep);
        p.add_failed();
        assert_eq!(p.check(false, NEXT), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Keep);
    }

    #[test]
    fn left_the_desktop_only_when_missing_twice_with_no_monitor() {
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        p.added();
        assert!(!p.left_desktop(true, false));
        assert!(p.left_desktop(true, false));
    }

    #[test]
    fn found_again_or_a_monitor_back_is_no_leaving() {
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        p.added();
        // Missing once, then back.
        assert!(!p.left_desktop(true, false));
        assert!(!p.left_desktop(false, false));
        assert!(!p.left_desktop(true, false));
        // The monitor is back and Windows took our display off: that is a
        // removal, not someone's choice.
        assert!(!p.left_desktop(true, true));
        assert!(!p.left_desktop(true, true));
        assert!(!p.left_desktop(true, false));
        // No display of ours: nothing can leave.
        p.removed();
        assert!(!p.left_desktop(true, false));
        assert!(!p.left_desktop(true, false));
    }

    #[test]
    fn taken_off_by_windows_then_the_monitor_goes_again() {
        let mut p = Policy::new(VirtualDisplayMode::Auto);
        p.added();
        // The monitor returns; Windows takes our display off the desktop.
        assert!(!p.left_desktop(true, true));
        assert_eq!(p.check(true, NEXT), Action::Keep);
        assert!(!p.left_desktop(true, true));
        assert_eq!(p.check(true, NEXT), Action::Remove);
        p.removed();
        // The monitor goes again later: a virtual display is added again.
        assert_eq!(p.check(false, NEXT), Action::Keep);
        assert_eq!(p.check(false, NEXT), Action::Add);
    }
}
