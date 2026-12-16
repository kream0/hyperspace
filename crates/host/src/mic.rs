//! The client's microphone, played on the PC: what the client's microphone
//! sends goes into a virtual microphone, so the PC's programs can record it.
//!
//! It is opt-in on both sides. The client offers [`feature::MIC`] in its
//! HELLO; the host grants it in the WELCOME only when it can play it, after
//! one check of the device. Nothing is opened before the first MIC packet:
//! a burst (the client's microphone switched on) opens the playback, and
//! makes the virtual microphone the PC's recording default if the host was
//! asked to. The playback closes soon after the burst ends; the recording
//! default goes back at the burst's end, at the end of the session, or
//! after [`RESTORE_AFTER`] without a packet, so a short gap in the network
//! does not flip it twice.
//!
//! Only counts and levels are logged, at the start and end of a burst:
//! never the sound, never a line per packet.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hyperspace_proto::log;
use hyperspace_proto::mic::{Jitter, JitterCounts, Level, SAMPLE_RATE};
use hyperspace_proto::wire::{feature, MicChunk};

/// The test seam: when set (non-empty), a session that offers its
/// microphone is granted it on any system, and plays it into a sink that
/// takes the samples at the pace of a sound card and plays them nowhere.
/// It switches no default. For tests only.
pub const TEST_ENV: &str = "HYPERSPACE_TEST_MIC";

/// The virtual microphone played into, by default: the name its driver
/// gives it, the same in every language of Windows.
pub const DEFAULT_DEVICE: &str = "Steam Streaming Microphone";

/// A burst with no packet for this long is cut short (its LAST packet was
/// lost, or the client went away), and the playback closes.
pub const BURST_TIMEOUT: Duration = Duration::from_secs(1);
/// The playback stays open this long after a burst's end, for the next one.
pub const CLOSE_AFTER_END: Duration = Duration::from_millis(300);
/// With no packet for this long, the recording default goes back.
pub const RESTORE_AFTER: Duration = Duration::from_secs(5);

/// The playback takes this many samples at a time: 10 ms.
const PULL: usize = (SAMPLE_RATE / 100) as usize;

/// What the microphone options say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// `--mic auto|off`: grant the microphone to a client that offers it.
    pub on: bool,
    /// `--mic-device`: the name of the virtual microphone played into.
    pub device: String,
    /// `--mic-default switch|keep`: make the virtual microphone the PC's
    /// recording default while the client's microphone is on.
    pub switch_default: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { on: true, device: DEFAULT_DEVICE.to_string(), switch_default: true }
    }
}

/// Grants the microphone to one session: checks the device once and
/// returns it, or says why it cannot be played.
pub type Grant = Box<dyn Fn() -> Result<Box<dyn Device>, String> + Send + Sync>;

/// The microphone this host takes, for every session.
pub enum Setting {
    On(Grant),
    /// Turned off, with the option that did it.
    Off(&'static str),
    /// No way to play it on this host, and why. (Windows looks at its
    /// device when a client asks, through the grant.)
    #[cfg_attr(windows, allow(dead_code))]
    Unavailable(String),
}

impl std::fmt::Debug for Setting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Setting::On(_) => f.write_str("On"),
            Setting::Off(why) => write!(f, "Off({why})"),
            Setting::Unavailable(why) => write!(f, "Unavailable({why})"),
        }
    }
}

/// The microphone setting. `--mic off` turns it off, and so does
/// `--view-only`: a client that only watches puts nothing on the PC. The
/// test seam ([`TEST_ENV`]) stands in for the PC's sound on any system.
/// `config_dir` is where the recording defaults are written down while
/// they are switched (see [`DEFAULTS_FILE`]).
pub fn setting(opts: &Options, view_only: bool, config_dir: &Path) -> Setting {
    if !opts.on {
        return Setting::Off("--mic off");
    }
    if view_only {
        return Setting::Off("--view-only");
    }
    if std::env::var_os(TEST_ENV).is_some_and(|v| !v.is_empty()) {
        return Setting::On(Box::new(|| Ok(Box::new(TestSink) as Box<dyn Device>)));
    }
    system(opts, config_dir)
}

#[cfg(windows)]
fn system(opts: &Options, config_dir: &Path) -> Setting {
    crate::win::mic::setting(opts, config_dir)
}

/// No playback backend on this system: a client that offers its
/// microphone is told no in the WELCOME, and the session goes on.
#[cfg(not(windows))]
fn system(_opts: &Options, _config_dir: &Path) -> Setting {
    Setting::Unavailable("this host has no virtual microphone to play it into".into())
}

// What follows is used by the Windows side (win/mic.rs) and tested on
// every system; other systems switch no default.

/// The file, in the config folder, that holds the recording defaults while
/// the virtual microphone stands in for them: device ids only. A host that
/// did not end cleanly finds it at its next start and puts back what is
/// still the virtual microphone's.
#[cfg_attr(not(windows), allow(dead_code))]
pub const DEFAULTS_FILE: &str = "mic-defaults";

/// The three recording defaults Windows keeps, one per role, in that order.
#[cfg_attr(not(windows), allow(dead_code))]
pub const ROLES: [&str; 3] = ["console", "multimedia", "communications"];

/// What a switch of the recording defaults changed: the virtual
/// microphone's id, and each role's default before it (None: there was
/// none).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Switched {
    pub ours: String,
    pub was: [Option<String>; 3],
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Switched {
    /// The file's text: one `<key> <id>` line each, `none` for no default.
    pub fn to_text(&self) -> String {
        let mut text = format!("ours {}\n", self.ours);
        for (role, was) in ROLES.iter().zip(&self.was) {
            text.push_str(&format!("{role} {}\n", was.as_deref().unwrap_or("none")));
        }
        text
    }

    /// Reads [`Switched::to_text`] back; anything else (a key twice or
    /// missing, an empty id, spaces or control characters in one) is None.
    pub fn parse(text: &str) -> Option<Switched> {
        let mut ours = None;
        let mut was: [Option<Option<String>>; 3] = [None, None, None];
        for line in text.lines() {
            let (key, value) = line.split_once(' ')?;
            if value.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return None;
            }
            if key == "ours" {
                if ours.is_some() || value == "none" {
                    return None;
                }
                ours = Some(value.to_string());
            } else {
                let i = ROLES.iter().position(|r| *r == key)?;
                if was[i].is_some() {
                    return None;
                }
                was[i] = Some((value != "none").then(|| value.to_string()));
            }
        }
        let [a, b, c] = was;
        Some(Switched { ours: ours?, was: [a?, b?, c?] })
    }
}

/// What putting a role's recording default back did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Outcome {
    /// It was the virtual microphone; it is what it was before again.
    Put,
    /// It already was what it was before.
    AlreadyBack,
    /// Someone chose another device since: left alone.
    Moved,
    /// There was no default before: left on the virtual microphone.
    NoneBefore,
    /// It could not be read or set.
    Failed,
}

/// Puts back each role's default, but only where it is still the virtual
/// microphone: a device chosen since is left alone. `now` is each role's
/// default as it is (Err: it could not be read); `set(i, id)` makes `id`
/// role `i`'s default and says whether it worked.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn put_back(
    rec: &Switched,
    now: &[Result<Option<String>, String>; 3],
    mut set: impl FnMut(usize, &str) -> bool,
) -> [Outcome; 3] {
    std::array::from_fn(|i| match &now[i] {
        Err(_) => Outcome::Failed,
        Ok(cur) if *cur == rec.was[i] => Outcome::AlreadyBack,
        Ok(cur) if cur.as_deref() != Some(rec.ours.as_str()) => Outcome::Moved,
        Ok(_) => match &rec.was[i] {
            None => Outcome::NoneBefore,
            Some(was) if set(i, was) => Outcome::Put,
            Some(_) => Outcome::Failed,
        },
    })
}

/// What [`put_back`] did, in a few words: roles and outcomes, never a
/// device.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn put_back_text(out: &[Outcome; 3]) -> String {
    if out.iter().all(|o| *o == Outcome::AlreadyBack) {
        return "recording default already back".into();
    }
    if out.iter().all(|o| matches!(o, Outcome::Put | Outcome::AlreadyBack)) {
        return "recording default put back".into();
    }
    let mut parts = Vec::new();
    for (what, said) in [
        (Outcome::Put, "put back"),
        (Outcome::AlreadyBack, "already back"),
        (Outcome::Moved, "changed since, left alone"),
        (Outcome::NoneBefore, "had none before, left on the virtual microphone"),
        (Outcome::Failed, "could not be put back"),
    ] {
        let roles: Vec<&str> = (0..3).filter(|&i| out[i] == what).map(|i| ROLES[i]).collect();
        let roles = match roles.split_last() {
            None => continue,
            Some((last, [])) => last.to_string(),
            Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        };
        parts.push(format!("{roles} {said}"));
    }
    format!("recording default: {}", parts.join("; "))
}

impl Setting {
    /// The device for a session whose client sent `peer` as its features
    /// (None: a client older than 0.4.0), and the line to log about it.
    /// A client that did not offer its microphone gets neither: there is
    /// nothing to say.
    pub fn negotiate(&self, peer: Option<u8>) -> (Option<Box<dyn Device>>, Option<String>) {
        if peer.unwrap_or(0) & feature::MIC == 0 {
            return (None, None);
        }
        match self {
            Setting::Off(why) => (None, Some(format!("mic: off ({why})"))),
            Setting::Unavailable(why) => (None, Some(format!("mic: not available: {why}"))),
            Setting::On(grant) => match grant() {
                Ok(device) => {
                    let line = format!("mic: on, {}", device.describe());
                    (Some(device), Some(line))
                }
                Err(why) => (None, Some(format!("mic: not available: {why}"))),
            },
        }
    }
}

/// Where the microphone plays.
pub trait Device: Send {
    /// How it plays, for the line that grants the microphone.
    fn describe(&self) -> String;
    /// Start the playback: a thread that takes samples from `play` (with
    /// [`Play::pull`]) as the device asks for them, until `stop` is set.
    fn open(&mut self, play: Arc<Mutex<Play>>, stop: Arc<AtomicBool>) -> Result<JoinHandle<()>, String>;
    /// Make the virtual microphone the PC's recording default. Ok(None):
    /// left alone, as asked. Ok(Some(line)): switched, and what to say.
    /// Err(line): it could not be, and why.
    fn switch_default(&mut self) -> Result<Option<String>, String>;
    /// Put back what [`Device::switch_default`] changed, and say so.
    fn restore_default(&mut self) -> Option<String>;
}

/// What the playback thread shares with the session.
#[derive(Default)]
pub struct Play {
    pub jitter: Jitter,
    /// A burst's last sample has played; the session takes it.
    pub ended: bool,
}

impl Play {
    /// Fill `out` with the samples due, for the playback thread.
    pub fn pull(&mut self, out: &mut [i16]) {
        if self.jitter.pull(out) {
            self.ended = true;
        }
    }
}

/// The lock on what is shared with the playback; a thread that panicked
/// holding it left nothing half-done that matters here.
pub fn lock(play: &Mutex<Play>) -> MutexGuard<'_, Play> {
    play.lock().unwrap_or_else(|e| e.into_inner())
}

/// The test seam's device.
struct TestSink;

impl Device for TestSink {
    fn describe(&self) -> String {
        format!("into a test sink that plays nothing ({TEST_ENV})")
    }

    fn open(&mut self, play: Arc<Mutex<Play>>, stop: Arc<AtomicBool>) -> Result<JoinHandle<()>, String> {
        std::thread::Builder::new()
            .name("mic-test".into())
            .spawn(move || paced(&play, &stop))
            .map_err(|e| format!("cannot start the test sink: {e}"))
    }

    fn switch_default(&mut self) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn restore_default(&mut self) -> Option<String> {
        None
    }
}

/// Take 10 ms of samples every 10 ms, as a sound card does, until `stop`.
fn paced(play: &Mutex<Play>, stop: &AtomicBool) {
    const PERIOD: Duration = Duration::from_millis(10);
    let mut out = [0i16; PULL];
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        lock(play).pull(&mut out);
        next += PERIOD;
        let now = Instant::now();
        match next.checked_duration_since(now) {
            Some(wait) => std::thread::sleep(wait),
            // Far behind (the PC stalled): go on from now, as a sound card
            // that skipped would.
            None if now.duration_since(next) > 10 * PERIOD => next = now,
            None => {}
        }
    }
}

struct Stream {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

struct Burst {
    n: u64,
    started: Instant,
    at_start: JitterCounts,
}

/// One session's microphone: a granted device, the jitter in front of it,
/// and when to open and close the playback and switch the default.
pub struct MicSession {
    device: Box<dyn Device>,
    play: Arc<Mutex<Play>>,
    stream: Option<Stream>,
    burst: Option<Burst>,
    bursts: u64,
    last_packet: Option<Instant>,
    /// When the playback closes, after a burst's end.
    close_at: Option<Instant>,
    /// The recording default is the virtual microphone, by this session.
    switched: bool,
    /// The switch failed: it is not tried again in this session.
    switch_failed: bool,
    /// A packet in a format this host does not know came (said once).
    unknown_format: bool,
    samples: Vec<i16>,
}

impl MicSession {
    pub fn new(device: Box<dyn Device>) -> MicSession {
        MicSession {
            device,
            play: Arc::new(Mutex::new(Play::default())),
            stream: None,
            burst: None,
            bursts: 0,
            last_packet: None,
            close_at: None,
            switched: false,
            switch_failed: false,
            unknown_format: false,
            samples: Vec::with_capacity(PULL),
        }
    }

    /// A MIC packet from the client. Returns the lines to log.
    pub fn packet(&mut self, m: &MicChunk, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        let Some(pcm) = m.pcm16() else {
            if !self.unknown_format {
                self.unknown_format = true;
                lines.push(format!("mic: packets in format {} ignored (unknown to this host)", m.format));
            }
            return lines;
        };
        self.samples.clear();
        self.samples.extend(pcm);
        self.last_packet = Some(now);
        let (active, before) = {
            let mut p = lock(&self.play);
            let before = p.jitter.counts();
            p.jitter.push(m.start, &self.samples, m.last);
            (p.jitter.is_active(), before)
        };
        if self.burst.is_none() && active {
            self.start_burst(before, now, &mut lines);
        }
        if m.last && self.burst.is_some() && self.stream.is_none() {
            // Nothing plays it, so nothing will reach its end: it ends here.
            lock(&self.play).jitter.cut();
            let line = self.end_burst(now, " unplayed");
            lines.extend(line);
            self.restore(&mut lines);
        }
        lines
    }

    fn start_burst(&mut self, at_start: JitterCounts, now: Instant, lines: &mut Vec<String>) {
        self.bursts += 1;
        self.close_at = None;
        let mut line = format!("mic: burst {} started", self.bursts);
        if self.stream.is_none() {
            let stop = Arc::new(AtomicBool::new(false));
            match self.device.open(self.play.clone(), stop.clone()) {
                Ok(thread) => self.stream = Some(Stream { stop, thread }),
                Err(why) => {
                    line.push_str("; cannot play it: ");
                    line.push_str(&why);
                }
            }
        }
        // The default changes only for a microphone that plays.
        if self.stream.is_some() && !self.switched && !self.switch_failed {
            match self.device.switch_default() {
                Ok(None) => {}
                Ok(Some(said)) => {
                    self.switched = true;
                    line.push_str("; ");
                    line.push_str(&said);
                }
                Err(why) => {
                    self.switch_failed = true;
                    line.push_str("; ");
                    line.push_str(&why);
                    line.push_str(" (it plays all the same; not tried again in this session)");
                }
            }
        }
        lines.push(line);
        self.burst = Some(Burst { n: self.bursts, started: now, at_start });
    }

    /// The line that ends the open burst, if one is.
    fn end_burst(&mut self, now: Instant, how: &str) -> Option<String> {
        let b = self.burst.take()?;
        let (c, level) = {
            let mut p = lock(&self.play);
            (p.jitter.counts().since(&b.at_start), p.jitter.take_level())
        };
        Some(format!(
            "mic: burst {}{how} after {:.1}s: {}",
            b.n,
            now.duration_since(b.started).as_secs_f64(),
            burst_text(&c, &level)
        ))
    }

    /// Timers, after every packet or read timeout. Returns the lines to log.
    pub fn tick(&mut self, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        // A playback that stopped by itself: its device failed (and said
        // why). The next burst opens it again.
        if self.stream.as_ref().is_some_and(|s| s.thread.is_finished()) {
            self.close();
        }
        if std::mem::take(&mut lock(&self.play).ended) {
            let mut line = self.end_burst(now, " ended");
            if lock(&self.play).jitter.is_active() {
                // The next burst came before this one finished playing.
                lines.extend(line);
                let at = lock(&self.play).jitter.counts();
                self.start_burst(at, now, &mut lines);
            } else {
                if let Some(said) = self.restore_text() {
                    match line.as_mut() {
                        Some(l) => {
                            l.push_str("; ");
                            l.push_str(&said);
                        }
                        None => line = Some(said),
                    }
                }
                lines.extend(line);
                self.close_at = Some(now + CLOSE_AFTER_END);
            }
        }
        if self.burst.is_some() && self.last_packet.is_some_and(|t| now.duration_since(t) >= BURST_TIMEOUT) {
            {
                let mut p = lock(&self.play);
                p.jitter.cut();
                p.ended = false;
            }
            lines.extend(self.end_burst(now, " cut short (no packet for 1 s)"));
            self.close();
        }
        if self.burst.is_none() && self.close_at.is_some_and(|t| now >= t) {
            self.close();
        }
        if self.burst.is_none() && self.last_packet.is_some_and(|t| now.duration_since(t) >= RESTORE_AFTER) {
            self.restore(&mut lines);
        }
        lines
    }

    /// The session ends: the playback closes and the default goes back.
    /// Returns the lines to log and the totals for the session's last line.
    pub fn end(&mut self, now: Instant) -> (Vec<String>, String) {
        let mut lines = Vec::new();
        if self.burst.is_some() {
            lock(&self.play).jitter.cut();
            lines.extend(self.end_burst(now, " ended with the session"));
        }
        self.close();
        self.restore(&mut lines);
        let c = lock(&self.play).jitter.counts();
        let totals = format!(
            "{}, {} packets, {} late, {} gaps",
            if self.bursts == 1 { "1 burst".to_string() } else { format!("{} bursts", self.bursts) },
            c.packets,
            c.late,
            c.gaps
        );
        (lines, totals)
    }

    fn close(&mut self) {
        self.close_at = None;
        if let Some(s) = self.stream.take() {
            s.stop.store(true, Ordering::Relaxed);
            let _ = s.thread.join();
        }
    }

    fn restore_text(&mut self) -> Option<String> {
        if !self.switched {
            return None;
        }
        self.switched = false;
        self.device.restore_default()
    }

    fn restore(&mut self, lines: &mut Vec<String>) {
        lines.extend(self.restore_text());
    }
}

/// Never leave the playback running or the default switched, whatever ends
/// the session.
impl Drop for MicSession {
    fn drop(&mut self) {
        self.close();
        if let Some(line) = self.restore_text() {
            log!("{line}");
        }
    }
}

fn ms(samples: u64) -> u64 {
    samples * 1000 / u64::from(SAMPLE_RATE)
}

/// A burst's counts and loudness: what the burst-end line says.
fn burst_text(c: &JitterCounts, level: &Level) -> String {
    format!(
        "{} packets, {} late, {} gaps ({} ms of silence), {} underruns, {} ms dropped; {level}",
        c.packets,
        c.late,
        c.gaps,
        ms(c.gap_samples),
        c.underruns,
        ms(c.dropped)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperspace_proto::wire::mic_format;

    #[derive(Clone, Copy, PartialEq)]
    enum Switch {
        Keep,
        Works,
        Fails,
    }

    #[derive(Clone, Default)]
    struct Calls(Arc<Mutex<Vec<&'static str>>>);

    impl Calls {
        fn add(&self, c: &'static str) {
            self.0.lock().unwrap().push(c);
        }
        fn list(&self) -> Vec<&'static str> {
            self.0.lock().unwrap().clone()
        }
    }

    /// A device whose playback takes nothing by itself: the test pulls.
    struct Fake {
        calls: Calls,
        switch: Switch,
        open_fails: bool,
    }

    impl Device for Fake {
        fn describe(&self) -> String {
            "into the fake".into()
        }

        fn open(&mut self, _play: Arc<Mutex<Play>>, stop: Arc<AtomicBool>) -> Result<JoinHandle<()>, String> {
            self.calls.add("open");
            if self.open_fails {
                return Err("no such device".into());
            }
            let calls = self.calls.clone();
            Ok(std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                calls.add("closed");
            }))
        }

        fn switch_default(&mut self) -> Result<Option<String>, String> {
            self.calls.add("switch");
            match self.switch {
                Switch::Keep => Ok(None),
                Switch::Works => Ok(Some("recording default switched".into())),
                Switch::Fails => Err("the recording default could not be switched".into()),
            }
        }

        fn restore_default(&mut self) -> Option<String> {
            self.calls.add("restore");
            Some("mic: recording default put back".into())
        }
    }

    fn session(switch: Switch, open_fails: bool) -> (MicSession, Calls) {
        let calls = Calls::default();
        let fake = Fake { calls: calls.clone(), switch, open_fails };
        (MicSession::new(Box::new(fake)), calls)
    }

    /// A PCM16 packet of `n` samples at half of full scale.
    fn send(s: &mut MicSession, start: u32, n: usize, last: bool, now: Instant) -> Vec<String> {
        let data: Vec<u8> = (0..n).flat_map(|_| 16_384i16.to_le_bytes()).collect();
        s.packet(&MicChunk { start, format: mic_format::PCM16, last, data: &data }, now)
    }

    /// Play what is held, as the device would.
    fn play_out(s: &MicSession) {
        let mut out = [0i16; PULL];
        for _ in 0..20 {
            lock(&s.play).pull(&mut out);
        }
    }

    fn after(t: Instant, ms: u64) -> Instant {
        t + Duration::from_millis(ms)
    }

    #[test]
    fn negotiate_says_nothing_to_a_client_that_did_not_offer_its_microphone() {
        let on = Setting::On(Box::new(|| Ok(Box::new(TestSink) as Box<dyn Device>)));
        for s in [&on, &Setting::Off("--mic off"), &Setting::Unavailable("why".into())] {
            for peer in [None, Some(0), Some(feature::CLIPBOARD)] {
                let (device, line) = s.negotiate(peer);
                assert!(device.is_none() && line.is_none(), "{s:?} {peer:?}");
            }
        }
    }

    #[test]
    fn negotiate_grants_or_says_why_not() {
        let offer = Some(feature::CLIPBOARD | feature::MIC);
        let (d, line) = Setting::Off("--view-only").negotiate(offer);
        assert!(d.is_none());
        assert_eq!(line.as_deref(), Some("mic: off (--view-only)"));
        let (d, line) = Setting::Unavailable("no device".into()).negotiate(offer);
        assert!(d.is_none());
        assert_eq!(line.as_deref(), Some("mic: not available: no device"));
        let refused = Setting::On(Box::new(|| Err("its recording side is disabled".into())));
        let (d, line) = refused.negotiate(offer);
        assert!(d.is_none());
        assert_eq!(line.as_deref(), Some("mic: not available: its recording side is disabled"));
        let on = Setting::On(Box::new(|| Ok(Box::new(TestSink) as Box<dyn Device>)));
        let (d, line) = on.negotiate(Some(feature::MIC));
        assert!(d.is_some());
        assert_eq!(line.as_deref(), Some("mic: on, into a test sink that plays nothing (HYPERSPACE_TEST_MIC)"));
    }

    #[test]
    fn mic_off_and_view_only_turn_it_off_and_say_which() {
        let off = Options { on: false, ..Options::default() };
        let dir = Path::new("no-such-config-dir");
        assert_eq!(format!("{:?}", setting(&off, false, dir)), "Off(--mic off)");
        assert_eq!(format!("{:?}", setting(&off, true, dir)), "Off(--mic off)");
        assert_eq!(format!("{:?}", setting(&Options::default(), true, dir)), "Off(--view-only)");
    }

    // Invented ids, in the shape Windows gives them.
    const OURS: &str = "{0.0.1.00000000}.{11111111-2222-3333-4444-555555555555}";
    const HEADSET: &str = "{0.0.1.00000000}.{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}";
    const WEBCAM: &str = "{0.0.1.00000000}.{99999999-8888-7777-6666-555555555555}";

    fn rec(was: [Option<&str>; 3]) -> Switched {
        Switched { ours: OURS.into(), was: was.map(|w| w.map(String::from)) }
    }

    fn now(ids: [Option<&str>; 3]) -> [Result<Option<String>, String>; 3] {
        ids.map(|id| Ok(id.map(String::from)))
    }

    #[test]
    fn the_defaults_file_holds_ids_only_and_reads_back() {
        let r = rec([Some(HEADSET), None, Some(WEBCAM)]);
        let text = r.to_text();
        assert_eq!(
            text,
            format!("ours {OURS}\nconsole {HEADSET}\nmultimedia none\ncommunications {WEBCAM}\n")
        );
        assert_eq!(Switched::parse(&text), Some(r.clone()));
        assert_eq!(Switched::parse(&text.replace('\n', "\r\n")), Some(r));
    }

    #[test]
    fn a_defaults_file_that_is_not_ours_is_refused() {
        let good = rec([Some(HEADSET), Some(HEADSET), Some(HEADSET)]).to_text();
        let bad = [
            String::new(),
            "garbage".into(),
            good.replace(&format!("ours {OURS}\n"), ""),
            good.replace("communications", "speakers"),
            good.replace(&format!("communications {HEADSET}\n"), ""),
            format!("{good}console {HEADSET}\n"),
            format!("{good}ours {OURS}\n"),
            good.replace(&format!("ours {OURS}"), "ours none"),
            good.replace(&format!("console {HEADSET}"), "console "),
            good.replace(&format!("console {HEADSET}"), "console two words"),
            good.replace(&format!("console {HEADSET}"), "console a\u{0}b"),
            format!("{good}\n"),
        ];
        for text in bad {
            assert_eq!(Switched::parse(&text), None, "{text:?}");
        }
    }

    #[test]
    fn put_back_only_touches_what_is_still_the_virtual_microphone() {
        let r = rec([Some(HEADSET), Some(HEADSET), None]);
        let mut set = Vec::new();
        let out = put_back(&r, &now([Some(OURS), Some(WEBCAM), Some(OURS)]), |i, id| {
            set.push((i, id.to_string()));
            true
        });
        assert_eq!(out, [Outcome::Put, Outcome::Moved, Outcome::NoneBefore]);
        assert_eq!(set, [(0, HEADSET.to_string())]);
        assert_eq!(
            put_back_text(&out),
            "recording default: console put back; multimedia changed since, left alone; \
             communications had none before, left on the virtual microphone"
        );
    }

    #[test]
    fn put_back_says_already_back_and_what_failed() {
        let r = rec([Some(HEADSET), Some(HEADSET), Some(WEBCAM)]);
        let mut calls = 0;
        let out = put_back(&r, &now([Some(HEADSET), Some(HEADSET), Some(WEBCAM)]), |_, _| {
            calls += 1;
            true
        });
        assert_eq!(out, [Outcome::AlreadyBack; 3]);
        assert_eq!(calls, 0);
        assert_eq!(put_back_text(&out), "recording default already back");

        let out = put_back(&r, &now([Some(OURS), Some(HEADSET), Some(OURS)]), |_, _| true);
        assert_eq!(out, [Outcome::Put, Outcome::AlreadyBack, Outcome::Put]);
        assert_eq!(put_back_text(&out), "recording default put back");

        let read = [Ok(Some(OURS.to_string())), Err("0x88890004".to_string()), Ok(Some(OURS.to_string()))];
        let out = put_back(&r, &read, |i, _| i == 0);
        assert_eq!(out, [Outcome::Put, Outcome::Failed, Outcome::Failed]);
        assert_eq!(
            put_back_text(&out),
            "recording default: console put back; multimedia and communications could not be put back"
        );
        let out = [Outcome::Moved, Outcome::Moved, Outcome::Moved];
        assert_eq!(
            put_back_text(&out),
            "recording default: console, multimedia and communications changed since, left alone"
        );
        let out = [Outcome::AlreadyBack, Outcome::Moved, Outcome::Put];
        assert_eq!(
            put_back_text(&out),
            "recording default: communications put back; console already back; multimedia changed since, left alone"
        );
    }

    #[test]
    fn a_burst_switches_the_default_plays_and_puts_it_back_at_its_end() {
        let (mut s, calls) = session(Switch::Works, false);
        let t = Instant::now();
        assert!(s.tick(t).is_empty());
        assert!(calls.list().is_empty(), "nothing opened before a packet");
        let lines = send(&mut s, 0, 480, false, t);
        assert_eq!(lines, ["mic: burst 1 started; recording default switched"]);
        assert_eq!(calls.list(), ["open", "switch"]);
        for i in 1..5 {
            assert!(send(&mut s, i * 480, 480, i == 4, after(t, 10 * u64::from(i))).is_empty());
        }
        play_out(&s);
        let lines = s.tick(after(t, 100));
        assert_eq!(
            lines,
            [
                "mic: burst 1 ended after 0.1s: 5 packets, 0 late, 0 gaps (0 ms of silence), 0 underruns, \
                 0 ms dropped; level -6.0 dBFS, peak -6.0 dBFS; mic: recording default put back"
            ]
        );
        assert_eq!(calls.list(), ["open", "switch", "restore"]);
        // The playback stays open a little, for the next burst.
        assert!(s.tick(after(t, 300)).is_empty());
        assert_eq!(calls.list(), ["open", "switch", "restore"]);
        assert!(s.tick(after(t, 400)).is_empty());
        assert_eq!(calls.list(), ["open", "switch", "restore", "closed"]);
        let (lines, totals) = s.end(after(t, 500));
        assert!(lines.is_empty());
        assert_eq!(totals, "1 burst, 5 packets, 0 late, 0 gaps");
        assert_eq!(calls.list(), ["open", "switch", "restore", "closed"]);
    }

    #[test]
    fn a_short_gap_closes_the_playback_but_keeps_the_default() {
        let (mut s, calls) = session(Switch::Works, false);
        let t = Instant::now();
        for i in 0..4 {
            send(&mut s, i * 480, 480, false, after(t, 10 * u64::from(i)));
        }
        play_out(&s);
        assert!(s.tick(after(t, 500)).is_empty());
        let lines = s.tick(after(t, 1030));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("mic: burst 1 cut short (no packet for 1 s) after 1.0s: 4 packets, 0 late"), "{lines:?}");
        assert!(lines[0].contains("1 underruns"), "{lines:?}");
        assert_eq!(calls.list(), ["open", "switch", "closed"]);
        // Back 2 s later: a new burst opens the playback, the default is still switched.
        let lines = send(&mut s, 4 * 480, 480, false, after(t, 3000));
        assert_eq!(lines, ["mic: burst 2 started"]);
        assert_eq!(calls.list(), ["open", "switch", "closed", "open"]);
        assert_eq!(s.tick(after(t, 4000)).len(), 1);
        assert!(s.tick(after(t, 7990)).is_empty());
        assert_eq!(s.tick(after(t, 8000)), ["mic: recording default put back"]);
        assert_eq!(calls.list(), ["open", "switch", "closed", "open", "closed", "restore"]);
        assert!(s.tick(after(t, 9000)).is_empty());
        let (lines, totals) = s.end(after(t, 9000));
        assert!(lines.is_empty());
        assert_eq!(totals, "2 bursts, 5 packets, 0 late, 0 gaps");
        assert_eq!(calls.list().iter().filter(|c| **c == "restore").count(), 1);
    }

    #[test]
    fn a_switch_that_fails_is_said_once_and_the_microphone_still_plays() {
        let (mut s, calls) = session(Switch::Fails, false);
        let t = Instant::now();
        let lines = send(&mut s, 0, 480, true, t);
        assert_eq!(
            lines,
            [
                "mic: burst 1 started; the recording default could not be switched \
                 (it plays all the same; not tried again in this session)"
            ]
        );
        play_out(&s);
        let lines = s.tick(after(t, 20));
        assert!(lines[0].starts_with("mic: burst 1 ended after"), "{lines:?}");
        assert!(lines[0].ends_with("level -6.0 dBFS, peak -6.0 dBFS"), "{lines:?}");
        assert!(s.tick(after(t, 400)).is_empty());
        assert_eq!(send(&mut s, 480, 480, true, after(t, 2000)), ["mic: burst 2 started"]);
        let (_, totals) = s.end(after(t, 2100));
        assert_eq!(totals, "2 bursts, 2 packets, 0 late, 0 gaps");
        assert_eq!(calls.list(), ["open", "switch", "closed", "open", "closed"]);
    }

    #[test]
    fn keep_leaves_the_default_alone() {
        let (mut s, calls) = session(Switch::Keep, false);
        let t = Instant::now();
        assert_eq!(send(&mut s, 0, 480, true, t), ["mic: burst 1 started"]);
        play_out(&s);
        assert_eq!(s.tick(after(t, 20)).len(), 1);
        assert!(s.tick(after(t, 6000)).is_empty());
        s.end(after(t, 6000));
        assert_eq!(calls.list(), ["open", "switch", "closed"]);
    }

    #[test]
    fn a_playback_that_cannot_open_is_said_once_per_burst_and_switches_nothing() {
        let (mut s, calls) = session(Switch::Works, true);
        let t = Instant::now();
        assert_eq!(send(&mut s, 0, 480, false, t), ["mic: burst 1 started; cannot play it: no such device"]);
        assert!(send(&mut s, 480, 480, false, after(t, 10)).is_empty());
        // Nothing plays it, so its LAST packet ends it.
        let lines = send(&mut s, 960, 480, true, after(t, 20));
        assert_eq!(
            lines,
            [
                "mic: burst 1 unplayed after 0.0s: 3 packets, 0 late, 0 gaps (0 ms of silence), 0 underruns, \
                 30 ms dropped; nothing played"
            ]
        );
        assert!(s.tick(after(t, 6000)).is_empty());
        assert_eq!(
            send(&mut s, 1440, 480, false, after(t, 7000)),
            ["mic: burst 2 started; cannot play it: no such device"]
        );
        assert_eq!(calls.list(), ["open", "open"]);
    }

    #[test]
    fn the_session_end_closes_the_playback_puts_the_default_back_and_gives_totals() {
        let (mut s, calls) = session(Switch::Works, false);
        let t = Instant::now();
        for i in 0..3 {
            send(&mut s, i * 480, 480, false, after(t, 10 * u64::from(i)));
        }
        let (lines, totals) = s.end(after(t, 30));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("mic: burst 1 ended with the session after 0.0s: 3 packets"), "{lines:?}");
        assert!(lines[0].contains("30 ms dropped; nothing played"), "{lines:?}");
        assert_eq!(lines[1], "mic: recording default put back");
        assert_eq!(totals, "1 burst, 3 packets, 0 late, 0 gaps");
        assert_eq!(calls.list(), ["open", "switch", "closed", "restore"]);
        drop(s);
        assert_eq!(calls.list(), ["open", "switch", "closed", "restore"], "the drop after end does nothing");
    }

    #[test]
    fn dropping_a_session_still_closes_and_restores() {
        let (mut s, calls) = session(Switch::Works, false);
        send(&mut s, 0, 480, false, Instant::now());
        drop(s);
        assert_eq!(calls.list(), ["open", "switch", "closed", "restore"]);
    }

    #[test]
    fn packets_in_an_unknown_format_are_ignored_and_said_once() {
        let (mut s, calls) = session(Switch::Works, false);
        let t = Instant::now();
        let data = [0u8; 960];
        let m = MicChunk { start: 0, format: 9, last: false, data: &data };
        assert_eq!(s.packet(&m, t), ["mic: packets in format 9 ignored (unknown to this host)"]);
        assert!(s.packet(&m, t).is_empty());
        assert!(calls.list().is_empty());
        assert_eq!(s.end(t).1, "0 bursts, 0 packets, 0 late, 0 gaps");
    }

    #[test]
    fn the_test_sink_plays_at_the_pace_of_a_sound_card() {
        let mut sink = TestSink;
        assert_eq!(sink.switch_default(), Ok(None));
        let play = Arc::new(Mutex::new(Play::default()));
        lock(&play).jitter.push(0, &[100; 960], true);
        let stop = Arc::new(AtomicBool::new(false));
        let t = Instant::now();
        let thread = sink.open(play.clone(), stop.clone()).unwrap();
        while !lock(&play).ended && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let took = t.elapsed();
        stop.store(true, Ordering::Relaxed);
        thread.join().unwrap();
        assert!(lock(&play).ended);
        // 20 ms of sound: two pulls 10 ms apart, the second one ends it.
        assert!(took >= Duration::from_millis(10) && took < Duration::from_secs(1), "{took:?}");
        assert_eq!(lock(&play).jitter.counts().played, 960);
    }
}
