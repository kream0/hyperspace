//! The client's microphone, played on the PC: what the client's microphone
//! sends goes into a virtual microphone, so the PC's programs can record it.
//!
//! It is opt-in on both sides. The client offers [`feature::MIC`] in its
//! HELLO; the host grants it in the WELCOME only when it can play it (on
//! Windows, by the list of sound devices taken at host start and refreshed
//! since). Nothing is opened before the first MIC packet: a burst (the
//! client's microphone switched on) opens the playback and, once it plays,
//! makes the virtual microphone the PC's recording default if the host was
//! asked to. The playback closes [`CLOSE_AFTER_END`] after the burst ends.
//! The recording default goes back [`RESTORE_AFTER`] after the last MIC
//! packet, however the burst ended (a burst within that time finds it still
//! switched: no second switch), and at once when the session ends.
//!
//! The server loop never waits on the system: opening the playback,
//! switching the default and putting it back are asked of other threads,
//! and their answers are read at the next tick. Packets that come meanwhile
//! wait in the jitter, bounded as always.
//!
//! Only counts and levels are logged, at the start and end of a burst:
//! never the sound, never a line per packet.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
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
/// lost, or the client went away), and the playback closes. Shorter than
/// [`RESTORE_AFTER`]: the playback is closed before the default goes back.
pub const BURST_TIMEOUT: Duration = Duration::from_secs(2);
/// The playback stays open this long after a burst's end, for the next one.
pub const CLOSE_AFTER_END: Duration = Duration::from_millis(300);
/// The recording default goes back this long after the last MIC packet,
/// however the burst ended.
pub const RESTORE_AFTER: Duration = Duration::from_secs(3);
/// A playback that has not started this long after it was asked is given
/// up, and asked again [`REOPEN_AFTER`] later while its burst lasts.
const OPEN_LIMIT: Duration = Duration::from_secs(2);
/// A playback lost while its burst lasts (it could not open, or stopped by
/// itself) opens again this long after: the client keeps one burst open as
/// long as its switch is on.
const REOPEN_AFTER: Duration = Duration::from_secs(1);
/// The system not answering a switch or a put-back for this long is said,
/// once.
const ANSWER_LIMIT: Duration = Duration::from_secs(5);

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

/// Grants the microphone to one session, at once (the server loop calls
/// it): returns the device, or says why it cannot be played.
pub type Grant = Box<dyn Fn() -> Result<Box<dyn Device>, String> + Send + Sync>;

/// The microphone this host takes, for every session.
pub enum Setting {
    On(Grant),
    /// Turned off, with the option that did it.
    Off(&'static str),
    /// No way to play it on this host, and why. (Windows lists its sound
    /// devices at host start, and its grant reads that list.)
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

// Asking another thread, without waiting: the server loop posts a request
// and reads its answer at a later tick.

enum Slot<T> {
    Waiting,
    Ready(T),
    /// Taken, given up by the asker, or never to come.
    Done,
}

struct Shared<T> {
    slot: Mutex<Slot<T>>,
    cond: Condvar,
}

fn slot<T>(s: &Shared<T>) -> MutexGuard<'_, Slot<T>> {
    s.slot.lock().unwrap_or_else(|e| e.into_inner())
}

/// What became of something asked of another thread.
#[derive(Debug, PartialEq, Eq)]
pub enum Asked<T> {
    /// Not answered yet.
    Waiting,
    /// The answer (taken: it is given once).
    Answered(T),
    /// No answer will come: the thread that had to give it is gone, or it
    /// was taken already.
    Dropped,
}

fn take_slot<T>(s: &mut Slot<T>) -> Asked<T> {
    match std::mem::replace(s, Slot::Done) {
        Slot::Waiting => {
            *s = Slot::Waiting;
            Asked::Waiting
        }
        Slot::Ready(v) => Asked::Answered(v),
        Slot::Done => Asked::Dropped,
    }
}

/// The side that answers, held by the thread that does the work. Dropped
/// without an answer, the asker sees [`Asked::Dropped`].
pub struct Reply<T>(Arc<Shared<T>>);

/// The side that asked: it looks for the answer without waiting, or waits
/// for it a bounded time.
pub struct Answer<T>(Arc<Shared<T>>);

impl<T> Reply<T> {
    /// Answer. Err(v): nobody waits for it any more (the asker gave up), so
    /// `v` is still the caller's to deal with.
    pub fn give(self, v: T) -> Result<(), T> {
        {
            let mut s = slot(&self.0);
            if !matches!(*s, Slot::Waiting) {
                return Err(v);
            }
            *s = Slot::Ready(v);
        }
        self.0.cond.notify_all();
        Ok(())
    }
}

impl<T> Drop for Reply<T> {
    fn drop(&mut self) {
        let mut s = slot(&self.0);
        if matches!(*s, Slot::Waiting) {
            *s = Slot::Done;
            drop(s);
            self.0.cond.notify_all();
        }
    }
}

impl<T> Answer<T> {
    /// A question and its answer to come: the [`Reply`] goes to the thread
    /// that answers.
    pub fn pending() -> (Reply<T>, Answer<T>) {
        let shared = Arc::new(Shared { slot: Mutex::new(Slot::Waiting), cond: Condvar::new() });
        (Reply(shared.clone()), Answer(shared))
    }

    /// An answer known at once.
    pub fn ready(v: T) -> Answer<T> {
        Answer(Arc::new(Shared { slot: Mutex::new(Slot::Ready(v)), cond: Condvar::new() }))
    }

    /// The answer if it came, without waiting.
    pub fn take(&mut self) -> Asked<T> {
        take_slot(&mut slot(&self.0))
    }

    /// The answer, waiting at most `limit` for it. Not for the server loop.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn wait(&mut self, limit: Duration) -> Asked<T> {
        let deadline = Instant::now() + limit;
        let mut s = slot(&self.0);
        loop {
            if !matches!(*s, Slot::Waiting) {
                return take_slot(&mut s);
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
                return Asked::Waiting;
            };
            s = self.0.cond.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Stop waiting: the answer if it came. If not, the thread that answers
    /// finds nobody waiting ([`Reply::give`] says Err) and deals with it.
    pub fn abandon(self) -> Option<T> {
        let got = {
            let mut s = slot(&self.0);
            std::mem::replace(&mut *s, Slot::Done)
        };
        match got {
            Slot::Ready(v) => Some(v),
            _ => None,
        }
    }
}

impl<T> Drop for Answer<T> {
    fn drop(&mut self) {
        let mut s = slot(&self.0);
        if matches!(*s, Slot::Waiting) {
            *s = Slot::Done;
        }
    }
}

/// At most this many jobs wait for a [`Worker`], the one running included:
/// past that, its thread is stuck (the system's sound service hangs), and
/// nothing more is asked of it.
#[cfg_attr(not(windows), allow(dead_code))]
const WORKER_QUEUE: usize = 64;

#[cfg_attr(not(windows), allow(dead_code))]
type Job = Box<dyn FnOnce() + Send>;

/// One thread that does jobs in the order they are posted, for callers that
/// must not wait on them. Being one, it adds no thread when the system
/// hangs: what is posted meanwhile waits, up to [`WORKER_QUEUE`].
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Worker {
    tx: Option<mpsc::Sender<Job>>,
    waiting: Arc<AtomicUsize>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Worker {
    /// Start the thread. `init` runs on it first; what it returns lives as
    /// long as the thread (on Windows: COM).
    pub fn start<G>(name: &str, init: impl FnOnce() -> G + Send + 'static) -> Worker {
        let (tx, rx) = mpsc::channel::<Job>();
        let waiting = Arc::new(AtomicUsize::new(0));
        let left = waiting.clone();
        let spawned = std::thread::Builder::new().name(name.into()).spawn(move || {
            let _init = init();
            for job in rx {
                job();
                left.fetch_sub(1, Ordering::SeqCst);
            }
        });
        match spawned {
            Ok(_) => Worker { tx: Some(tx), waiting },
            Err(e) => {
                log!("mic: cannot start the {name} thread: {e}");
                Worker { tx: None, waiting }
            }
        }
    }

    /// Post a job. False when it cannot be: no thread, or
    /// [`WORKER_QUEUE`] jobs wait already.
    pub fn post(&self, job: impl FnOnce() + Send + 'static) -> bool {
        let Some(tx) = &self.tx else { return false };
        if self.waiting.fetch_add(1, Ordering::SeqCst) >= WORKER_QUEUE {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        if tx.send(Box::new(job)).is_err() {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// Ask for `f`'s value, to be read from the answer. None: it could not
    /// be asked (see [`Worker::post`]). A value nobody waits for any more
    /// goes to `late`, on the worker's thread.
    pub fn query<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
        late: impl FnOnce(T) + Send + 'static,
    ) -> Option<Answer<T>> {
        let (reply, answer) = Answer::pending();
        let posted = self.post(move || {
            if let Err(v) = reply.give(f()) {
                late(v);
            }
        });
        posted.then_some(answer)
    }
}

// What follows is used by the Windows side (win/mic.rs) and tested on
// every system; other systems switch no default.

/// The file, in the config folder, that holds the recording defaults while
/// the virtual microphone stands in for them: device ids only. A host that
/// did not end cleanly finds it at its next start and puts back what is
/// still the virtual microphone's.
#[cfg_attr(not(windows), allow(dead_code))]
pub const DEFAULTS_FILE: &str = "mic-defaults";

/// Where [`DEFAULTS_FILE`] is written before it is renamed into place; one
/// left over (a run stopped mid-write) is removed at start.
#[cfg_attr(not(windows), allow(dead_code))]
const DEFAULTS_TMP: &str = "mic-defaults.tmp";

/// Starts that try to put back a leftover [`DEFAULTS_FILE`] before giving
/// up on it (the old default was unplugged, say).
#[cfg_attr(not(windows), allow(dead_code))]
const LEFTOVER_TRIES: u32 = 3;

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
    /// Starts that could not put it back (see [`LEFTOVER_TRIES`]).
    pub tries: u32,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Switched {
    /// The file's text: one `<key> <id>` line each, `none` for no default,
    /// and the count of tries when there were some.
    pub fn to_text(&self) -> String {
        let mut text = format!("ours {}\n", self.ours);
        for (role, was) in ROLES.iter().zip(&self.was) {
            text.push_str(&format!("{role} {}\n", was.as_deref().unwrap_or("none")));
        }
        if self.tries > 0 {
            text.push_str(&format!("tries {}\n", self.tries));
        }
        text
    }

    /// Reads [`Switched::to_text`] back; anything else (a key twice or
    /// missing, an empty id, spaces or control characters in one, tries
    /// that are not a plain number) is None.
    pub fn parse(text: &str) -> Option<Switched> {
        let mut ours = None;
        let mut was: [Option<Option<String>>; 3] = [None, None, None];
        let mut tries = None;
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
            } else if key == "tries" {
                if tries.is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                tries = Some(value.parse::<u32>().ok()?);
            } else {
                let i = ROLES.iter().position(|r| *r == key)?;
                if was[i].is_some() {
                    return None;
                }
                was[i] = Some((value != "none").then(|| value.to_string()));
            }
        }
        let [a, b, c] = was;
        Some(Switched { ours: ours?, was: [a?, b?, c?], tries: tries.unwrap_or(0) })
    }
}

/// Write `rec` down in `file`, whole or not at all: into a file beside it,
/// renamed over it.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn write_down(file: &Path, rec: &Switched) -> io::Result<()> {
    let tmp = file.with_file_name(DEFAULTS_TMP);
    let written = std::fs::write(&tmp, rec.to_text()).and_then(|()| std::fs::rename(&tmp, file));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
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

/// "a", "a and b", "a, b and c"; None for no role.
#[cfg_attr(not(windows), allow(dead_code))]
fn roles_text(roles: &[&str]) -> Option<String> {
    match roles.split_last() {
        None => None,
        Some((last, [])) => Some(last.to_string()),
        Some((last, rest)) => Some(format!("{} and {last}", rest.join(", "))),
    }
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
        let Some(roles) = roles_text(&roles) else { continue };
        parts.push(format!("{roles} {said}"));
    }
    format!("recording default: {}", parts.join("; "))
}

/// What a switch that worked says, `took_ms` after it was asked: roles that
/// had no default before stay on the virtual microphone afterwards (there
/// is nothing to put back), and it says so.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn switched_text(rec: &Switched, took_ms: u128) -> String {
    let mut text = format!("recording default switched to the virtual microphone in {took_ms} ms");
    let none: Vec<&str> = (0..3).filter(|&i| rec.was[i].is_none()).map(|i| ROLES[i]).collect();
    if let Some(roles) = roles_text(&none) {
        text.push_str(&format!("; {roles} had none before: left on the virtual microphone afterwards"));
    }
    text
}

/// At start: puts back, with `put`, what a host that did not end cleanly
/// left switched, as written in [`DEFAULTS_FILE`] in `dir`. Returns None
/// when there is no such file; else the line to log, and the record when
/// it could not all be put back: the file is kept with one more try
/// counted, for the next put-back of this run or the next start. After
/// [`LEFTOVER_TRIES`] starts it is given up, and the line says what to do.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn put_back_leftover_in(
    dir: &Path,
    put: impl FnOnce(&Switched) -> [Outcome; 3],
) -> Option<(String, Option<Switched>)> {
    let file = dir.join(DEFAULTS_FILE);
    let _ = std::fs::remove_file(dir.join(DEFAULTS_TMP));
    let text = match std::fs::read_to_string(&file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        text => text.ok(),
    };
    let Some(mut rec) = text.as_deref().and_then(Switched::parse) else {
        let _ = std::fs::remove_file(&file);
        let line = format!("mic: {DEFAULTS_FILE} left by an earlier run is unreadable; removed, nothing put back");
        return Some((line, None));
    };
    let out = put(&rec);
    let said = put_back_text(&out);
    if !out.contains(&Outcome::Failed) {
        let _ = std::fs::remove_file(&file);
        return Some((format!("mic: {DEFAULTS_FILE} left by an earlier run: {said}; the file is removed"), None));
    }
    rec.tries += 1;
    if rec.tries >= LEFTOVER_TRIES {
        let _ = std::fs::remove_file(&file);
        let line = format!(
            "mic: {DEFAULTS_FILE} left by an earlier run: {said}; given up after {LEFTOVER_TRIES} tries: \
             set the recording default by hand in Sound settings"
        );
        return Some((line, None));
    }
    let mut line = format!(
        "mic: {DEFAULTS_FILE} left by an earlier run: {said}; kept for the next start (try {} of {LEFTOVER_TRIES})",
        rec.tries
    );
    if let Err(e) = write_down(&file, &rec) {
        line.push_str(&format!("; its count of tries could not be written: {e}"));
    }
    Some((line, Some(rec)))
}

/// One side's volume, as Windows applies it to the sound: where its slider
/// is (0 to 1; Sound settings shows it as a percent) and the gain that
/// gives, in dB.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Volume {
    pub scalar: f32,
    pub db: f32,
}

/// The virtual microphone's two sides, in the order their volumes are read
/// and set: the side the host plays into, then the side programs record
/// from; and the tab of Sound settings where each is.
#[cfg_attr(not(windows), allow(dead_code))]
const VOLUME_SIDES: [(&str, &str); 2] = [("playback", "Playback"), ("recording", "Recording")];
/// A volume this close to 0 dB is at 0 dB.
#[cfg_attr(not(windows), allow(dead_code))]
const AT_0_DB: f32 = 0.05;
/// The two volumes together changing the sound by more than this many dB
/// is said in the log.
#[cfg_attr(not(windows), allow(dead_code))]
const GAIN_SAID_OVER: f32 = 1.0;

#[cfg_attr(not(windows), allow(dead_code))]
impl Volume {
    fn at_0_db(&self) -> bool {
        self.db.abs() < AT_0_DB
    }

    /// The slider's place as a percent, to 0.1.
    fn percent(&self) -> String {
        let mut p = format!("{:.1}", self.scalar * 100.0);
        if p.ends_with(".0") {
            p.truncate(p.len() - 2);
        }
        p
    }

    fn text(&self) -> String {
        if self.at_0_db() {
            format!("{} % (0 dB)", self.percent())
        } else {
            format!("{} % ({:+.1} dB)", self.percent(), self.db)
        }
    }
}

/// What `--mic-setup` sets a volume to: 0 dB, or back to the slider's
/// place it was found at.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum VolumeTo {
    ZeroDb,
    Scalar(f32),
}

/// What a gain of `db` does to the client's microphone, in words.
#[cfg_attr(not(windows), allow(dead_code))]
fn gain_words(db: f32) -> String {
    if db.abs() < AT_0_DB {
        "as loud as it is sent".into()
    } else if db > 0.0 {
        format!("{db:.1} dB louder than it is sent")
    } else {
        format!("{:.1} dB quieter than it is sent", -db)
    }
}

/// The line the host logs, once per start, when the virtual microphone's
/// two volumes (`play`, the side it plays into; `rec`, the side programs
/// record from) together make the client's microphone louder or quieter on
/// the PC than it is sent, by more than [`GAIN_SAID_OVER`] dB. The host
/// never changes them itself: `--mic-setup` does.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn gain_line(play: Volume, rec: Volume) -> Option<String> {
    let gain = play.db + rec.db;
    if gain.is_nan() || gain.abs() <= GAIN_SAID_OVER {
        return None;
    }
    let clipped = if gain > 0.0 { " (loud sounds come out clipped)" } else { "" };
    Some(format!(
        "mic: the virtual microphone's volumes (playback {} %, recording {} %) make the client's microphone {}{clipped}: \
         run --mic-setup to set them to 0 dB",
        play.percent(),
        rec.percent(),
        gain_words(gain)
    ))
}

/// Where side `tab`'s volume of `name` is set by hand.
#[cfg_attr(not(windows), allow(dead_code))]
fn levels(tab: &str, name: &str) -> String {
    format!("Sound settings > {tab} > right-click '{name}' > Properties > Levels")
}

/// How to show a volume in dB in Levels.
#[cfg_attr(not(windows), allow(dead_code))]
const IN_DB: &str = "in Levels, right-click the number to show it in dB";

/// `--mic-setup`'s volume step for the virtual microphone `name`: sets
/// both its volumes to 0 dB, so the PC hears the client's microphone as
/// loud as it is sent. `read(i)` reads side `i`'s volume, `range(i)` its
/// range in dB (lowest, highest), `set(i, level)` sets it (sides in the
/// order of [`VOLUME_SIDES`]). A side already at 0 dB is not set; when both
/// are, nothing is. Nothing is set either unless every side to set can
/// reach 0 dB, and when one cannot be set, those already set are put back
/// as they were found: one side alone at 0 dB could make the sound louder
/// than both as found. Returns the lines to print (the volumes found, the
/// volumes now, and how to put them back by hand), and Err when the
/// volumes could not all be set to 0 dB.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn volumes_to_zero(
    name: &str,
    mut read: impl FnMut(usize) -> Result<Volume, String>,
    mut range: impl FnMut(usize) -> Result<(f32, f32), String>,
    mut set: impl FnMut(usize, VolumeTo) -> Result<(), String>,
) -> (Vec<String>, Result<(), String>) {
    let mut lines = vec!["Volumes found:".to_string()];
    let mut found = Vec::new();
    for (i, (side, _)) in VOLUME_SIDES.iter().enumerate() {
        match read(i) {
            Ok(v) => {
                lines.push(format!("  {side} side: {}", v.text()));
                found.push(v);
            }
            Err(e) => {
                lines.push(format!("  {side} side: cannot be read ({e})"));
                return (lines, Err(format!("the {side} side's volume cannot be read, so no volume is changed")));
            }
        }
    }
    let gain = found.iter().map(|v| v.db).sum::<f32>();
    if found.iter().all(Volume::at_0_db) {
        lines.push("Both are at 0 dB already: nothing changed.".into());
        return (lines, Ok(()));
    }
    for (i, ((side, _), was)) in VOLUME_SIDES.iter().zip(&found).enumerate() {
        if was.at_0_db() {
            continue;
        }
        match range(i) {
            Ok((min, max)) if (min..=max).contains(&0.0) => {}
            Ok((min, max)) => {
                return (
                    lines,
                    Err(format!(
                        "'{name}' cannot be brought to 0 dB: its {side} side's volume only goes from \
                         {min:+.1} to {max:+.1} dB. No volume was changed"
                    )),
                )
            }
            Err(e) => {
                return (
                    lines,
                    Err(format!("the {side} side's volume range cannot be read ({e}), so no volume is changed")),
                )
            }
        }
    }
    lines.push(format!("Together they make the client's microphone {}: each is set to 0 dB.", gain_words(gain)));
    lines.push("Volumes now:".into());
    let mut set_ones = Vec::new();
    let mut failed = None;
    for (i, ((side, _), was)) in VOLUME_SIDES.iter().zip(&found).enumerate() {
        if was.at_0_db() {
            lines.push(format!("  {side} side: {} (unchanged)", was.text()));
            continue;
        }
        if let Err(e) = set(i, VolumeTo::ZeroDb) {
            lines.push(format!("  {side} side: {} (not changed: {e})", was.text()));
            failed = Some(format!("the {side} side's volume could not be set to 0 dB ({e})"));
            break;
        }
        set_ones.push(i);
        match read(i) {
            Ok(now) => {
                lines.push(format!("  {side} side: {}", now.text()));
                if !now.at_0_db() {
                    failed = Some(format!("the {side} side's volume is {} after it was set to 0 dB", now.text()));
                    break;
                }
            }
            Err(e) => lines.push(format!("  {side} side: set to 0 dB, but it cannot be read back ({e})")),
        }
    }
    let undo = |i: usize| {
        let ((_, tab), was) = (VOLUME_SIDES[i], found[i]);
        format!("{}: {}", levels(tab, name), was.text())
    };
    let Some(failed) = failed else {
        let ways: Vec<String> = set_ones.into_iter().map(undo).collect();
        lines.push(format!("To put them back as they were: {} ({IN_DB}).", ways.join("; ")));
        return (lines, Ok(()));
    };
    // Put back the sides already set, so the two stay as they were found.
    let mut not_back = Vec::new();
    for i in set_ones.into_iter().rev() {
        let (side, _) = VOLUME_SIDES[i];
        match set(i, VolumeTo::Scalar(found[i].scalar)) {
            Ok(()) => lines.push(format!("  {side} side: put back to {}, as it was found", found[i].text())),
            Err(e) => {
                lines.push(format!("  {side} side: cannot be put back ({e})"));
                not_back.push(i);
            }
        }
    }
    let err = if not_back.is_empty() {
        let tabs: Vec<&str> = VOLUME_SIDES.iter().map(|(_, tab)| *tab).collect();
        format!(
            "{failed}; both volumes are as they were found. To set them to 0 dB by hand: {} ({IN_DB})",
            levels(&tabs.join(", then "), name)
        )
    } else {
        let ways: Vec<String> = not_back.into_iter().map(undo).collect();
        format!("{failed}; put back by hand what was set: {} ({IN_DB})", ways.join("; "))
    };
    (lines, Err(err))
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

/// Where the microphone plays. Every call returns at once: what takes time
/// is done on other threads, and answered through an [`Answer`]. The texts
/// answered carry no "mic: ": the session adds it.
pub trait Device: Send {
    /// How it plays, for the line that grants the microphone.
    fn describe(&self) -> String;
    /// Start the playback: a thread that takes samples from `play` (with
    /// [`Play::pull`]) as the device asks for them, until `stop` is set.
    /// The answer says when it plays (Ok), or why it cannot (Err, and the
    /// thread ends). Err here: no thread could be started.
    #[allow(clippy::type_complexity)]
    fn open(
        &mut self,
        play: Arc<Mutex<Play>>,
        stop: Arc<AtomicBool>,
    ) -> Result<(JoinHandle<()>, Answer<Result<(), String>>), String>;
    /// Ask to make the virtual microphone the PC's recording default.
    /// Ok(None): left alone, as asked. Ok(Some(text)): switched, and what to
    /// say. Err(text): it could not be, and why.
    fn switch_default(&mut self) -> Answer<Result<Option<String>, String>>;
    /// Ask to put back what the switches changed; the answer is what to say,
    /// if anything. None: not asked, the system is busy with earlier
    /// requests; ask again later.
    fn restore_default(&mut self) -> Option<Answer<Option<String>>>;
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

    fn open(
        &mut self,
        play: Arc<Mutex<Play>>,
        stop: Arc<AtomicBool>,
    ) -> Result<(JoinHandle<()>, Answer<Result<(), String>>), String> {
        let thread = std::thread::Builder::new()
            .name("mic-test".into())
            .spawn(move || paced(&play, &stop))
            .map_err(|e| format!("cannot start the test sink: {e}"))?;
        Ok((thread, Answer::ready(Ok(()))))
    }

    fn switch_default(&mut self) -> Answer<Result<Option<String>, String>> {
        Answer::ready(Ok(None))
    }

    fn restore_default(&mut self) -> Option<Answer<Option<String>>> {
        Some(Answer::ready(None))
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
    /// Never joined: it ends by itself once `stop` is set.
    thread: JoinHandle<()>,
    /// Asked to start, and when; None once it plays.
    opening: Option<(Answer<Result<(), String>>, Instant)>,
}

struct Burst {
    n: u64,
    started: Instant,
    at_start: JitterCounts,
    /// Its LAST packet came.
    got_last: bool,
    /// Its playback was lost and has not played since (why is said once).
    lost: bool,
    /// When a lost playback opens again.
    reopen_at: Option<Instant>,
}

/// What the device was asked about the recording default, not answered
/// yet: whether it said so already.
enum Asking {
    Switch { answer: Answer<Result<Option<String>, String>>, since: Instant, late_said: bool },
    Restore { answer: Answer<Option<String>>, since: Instant, late_said: bool },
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
    /// The recording default may be the virtual microphone, by this
    /// session: from asking the switch until a put-back answers.
    switched: bool,
    /// The switch is not asked again in this session: the device leaves the
    /// default alone, or the switch failed.
    switch_off: bool,
    /// One question at a time about the default, in the order asked.
    asking: Option<Asking>,
    /// A put-back was refused as the system is busy (said once).
    busy_said: bool,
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
            switch_off: false,
            asking: None,
            busy_said: false,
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
        if m.last {
            if let Some(b) = self.burst.as_mut() {
                b.got_last = true;
            }
            if self.burst.is_some() && self.stream.is_none() {
                // Nothing plays it, so nothing will reach its end: it ends here.
                self.cut(now, " unplayed", &mut lines);
            }
        }
        lines
    }

    fn start_burst(&mut self, at_start: JitterCounts, now: Instant, lines: &mut Vec<String>) {
        self.bursts += 1;
        self.close_at = None;
        lines.push(format!("mic: burst {} started", self.bursts));
        self.burst =
            Some(Burst { n: self.bursts, started: now, at_start, got_last: false, lost: false, reopen_at: None });
        if self.stream.is_none() {
            self.open_playback(now, lines);
        }
    }

    fn open_playback(&mut self, now: Instant, lines: &mut Vec<String>) {
        let stop = Arc::new(AtomicBool::new(false));
        match self.device.open(self.play.clone(), stop.clone()) {
            Ok((thread, answer)) => self.stream = Some(Stream { stop, thread, opening: Some((answer, now)) }),
            Err(why) => self.lost(now, Some(why), lines),
        }
    }

    /// The playback could not open, or is gone: it opens again
    /// [`REOPEN_AFTER`] later while the burst lasts. Why is said once until
    /// it plays again (None: the device said it).
    fn lost(&mut self, now: Instant, why: Option<String>, lines: &mut Vec<String>) {
        self.close();
        let said = self.burst.as_ref().is_some_and(|b| b.lost);
        if let (Some(why), false) = (why, said) {
            lines.push(format!("mic: burst {}: cannot play it: {why}", self.bursts));
        }
        if let Some(b) = self.burst.as_mut() {
            b.lost = true;
            b.reopen_at = Some(now + REOPEN_AFTER);
        }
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

    /// End the open burst before its end has played: what is held is
    /// dropped.
    fn cut(&mut self, now: Instant, how: &str, lines: &mut Vec<String>) {
        {
            let mut p = lock(&self.play);
            p.jitter.cut();
            p.ended = false;
        }
        lines.extend(self.end_burst(now, how));
    }

    /// Timers and answers, after every packet or read timeout. Returns the
    /// lines to log.
    pub fn tick(&mut self, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        self.poll_open(now, &mut lines);
        // Before the burst's end is taken: a burst that ended as it started
        // to play still switches.
        self.poll_default(now, &mut lines);
        if std::mem::take(&mut lock(&self.play).ended) {
            lines.extend(self.end_burst(now, " ended"));
            let active = lock(&self.play).jitter.is_active();
            if active {
                // The next burst came before this one finished playing.
                let at = lock(&self.play).jitter.counts();
                self.start_burst(at, now, &mut lines);
            } else {
                self.close_at = Some(now + CLOSE_AFTER_END);
            }
        }
        // A playback that stopped by itself: its device failed (and said
        // why). It opens again below while the burst lasts.
        if self.stream.as_ref().is_some_and(|s| s.opening.is_none() && s.thread.is_finished()) {
            self.lost(now, None, &mut lines);
        }
        if self.burst.is_some() && self.last_packet.is_some_and(|t| now.duration_since(t) >= BURST_TIMEOUT) {
            self.cut(now, &format!(" cut short (no packet for {} s)", BURST_TIMEOUT.as_secs()), &mut lines);
            self.close();
        }
        // A burst still open here had a packet within BURST_TIMEOUT, and
        // lasts as long as the client's switch is on: a playback lost in it
        // opens again, at most once a second.
        let reopen = self.stream.is_none()
            && self.burst.as_ref().is_some_and(|b| b.reopen_at.is_some_and(|t| now >= t));
        if reopen {
            self.open_playback(now, &mut lines);
        }
        if self.burst.is_none() && self.close_at.is_some_and(|t| now >= t) {
            self.close();
        }
        lines
    }

    /// The playback asked to open: plays, or is given up.
    fn poll_open(&mut self, now: Instant, lines: &mut Vec<String>) {
        let Some(stream) = self.stream.as_mut() else { return };
        let Some((answer, since)) = stream.opening.as_mut() else { return };
        let opened = match answer.take() {
            Asked::Answered(r) => r,
            Asked::Dropped => Err("the playback stopped before it opened".to_string()),
            Asked::Waiting if now.duration_since(*since) >= OPEN_LIMIT => {
                Err(format!("the playback did not open within {} s", OPEN_LIMIT.as_secs()))
            }
            Asked::Waiting => return,
        };
        stream.opening = None;
        match opened {
            Err(why) => {
                self.lost(now, Some(why), lines);
                if self.burst.as_ref().is_some_and(|b| b.got_last) {
                    // Its end came already and nothing will play it.
                    self.cut(now, " unplayed", lines);
                }
            }
            Ok(()) => {
                if let Some(b) = self.burst.as_mut().filter(|b| b.lost) {
                    b.lost = false;
                    lines.push(format!("mic: burst {}: plays again", b.n));
                }
            }
        }
    }

    /// The recording default: switched once the playback plays, put back
    /// [`RESTORE_AFTER`] after the last packet; one question at a time.
    fn poll_default(&mut self, now: Instant, lines: &mut Vec<String>) {
        self.read_answer(now, lines);
        if self.asking.is_some() {
            return;
        }
        if self.switched {
            let quiet = self.last_packet.is_none_or(|t| now.duration_since(t) >= RESTORE_AFTER);
            if self.burst.is_none() && quiet {
                self.ask_restore(now, lines);
            }
        } else if !self.switch_off
            && self.burst.is_some()
            && self.stream.as_ref().is_some_and(|s| s.opening.is_none())
        {
            // From here on it may be switched, whenever the answer comes.
            self.switched = true;
            let answer = self.device.switch_default();
            self.asking = Some(Asking::Switch { answer, since: now, late_said: false });
        }
        self.read_answer(now, lines);
    }

    fn read_answer(&mut self, now: Instant, lines: &mut Vec<String>) {
        let Some(asking) = self.asking.as_mut() else { return };
        match asking {
            Asking::Switch { answer, since, late_said } => match answer.take() {
                Asked::Waiting => {
                    if !*late_said && now.duration_since(*since) >= ANSWER_LIMIT {
                        *late_said = true;
                        lines.push(format!(
                            "mic: recording default: no answer from Windows within {} s; \
                             whatever it switches is put back all the same",
                            ANSWER_LIMIT.as_secs()
                        ));
                    }
                    return;
                }
                Asked::Answered(Ok(None)) => {
                    self.switched = false;
                    self.switch_off = true;
                }
                Asked::Answered(Ok(Some(said))) => lines.push(format!("mic: {said}")),
                Asked::Answered(Err(why)) => {
                    // Still maybe switched: part of it may have been.
                    self.switch_off = true;
                    lines.push(format!("mic: {why} (it plays all the same; not tried again in this session)"));
                }
                Asked::Dropped => {
                    self.switch_off = true;
                    lines.push(
                        "mic: the recording default was not switched: Windows stopped answering \
                         (it plays all the same; not tried again in this session)"
                            .into(),
                    );
                }
            },
            Asking::Restore { answer, since, late_said } => match answer.take() {
                Asked::Waiting => {
                    if !*late_said && now.duration_since(*since) >= ANSWER_LIMIT {
                        *late_said = true;
                        lines.push(format!(
                            "mic: recording default: no answer from Windows within {} s; put back when it answers",
                            ANSWER_LIMIT.as_secs()
                        ));
                    }
                    return;
                }
                Asked::Answered(said) => {
                    self.switched = false;
                    lines.extend(said.map(|s| format!("mic: {s}")));
                }
                Asked::Dropped => {
                    self.switched = false;
                    lines.push(
                        "mic: recording default not put back: Windows stopped answering \
                         (the host puts it back when it exits, or at its next start)"
                            .into(),
                    );
                }
            },
        }
        self.asking = None;
    }

    fn ask_restore(&mut self, now: Instant, lines: &mut Vec<String>) {
        match self.device.restore_default() {
            Some(answer) => {
                self.busy_said = false;
                self.asking = Some(Asking::Restore { answer, since: now, late_said: false });
            }
            None if !self.busy_said => {
                self.busy_said = true;
                lines.push(
                    "mic: recording default not put back yet: Windows is busy with earlier requests; \
                     asked again until it takes it"
                        .into(),
                );
            }
            None => {}
        }
    }

    /// The session ends: the playback closes and the default goes back.
    /// Returns the lines to log and the totals for the session's last line.
    pub fn end(&mut self, now: Instant) -> (Vec<String>, String) {
        let mut lines = Vec::new();
        self.stop_all(now, &mut lines);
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

    /// End the burst, close the playback and ask the put-back, waiting for
    /// none of it: an answer not there yet is logged by the thread that
    /// gives it.
    fn stop_all(&mut self, now: Instant, lines: &mut Vec<String>) {
        if self.burst.is_some() {
            self.cut(now, " ended with the session", lines);
        }
        self.close();
        match self.asking.take() {
            Some(Asking::Switch { answer, .. }) => match answer.abandon() {
                Some(Ok(None)) => self.switched = false,
                Some(Ok(Some(said)) | Err(said)) => lines.push(format!("mic: {said}")),
                None => {}
            },
            Some(Asking::Restore { answer, .. }) => {
                if let Some(Some(said)) = answer.abandon() {
                    lines.push(format!("mic: {said}"));
                }
                self.switched = false;
            }
            None => {}
        }
        if std::mem::take(&mut self.switched) {
            match self.device.restore_default() {
                Some(answer) => {
                    if let Some(Some(said)) = answer.abandon() {
                        lines.push(format!("mic: {said}"));
                    }
                }
                None => lines.push(
                    "mic: recording default not put back: Windows is still busy with earlier requests \
                     (the host puts it back when it exits, or at its next start)"
                        .into(),
                ),
            }
        }
    }

    /// Stop the playback without waiting for its thread.
    fn close(&mut self) {
        self.close_at = None;
        if let Some(s) = self.stream.take() {
            s.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Never leave the playback running or the default switched, whatever ends
/// the session.
impl Drop for MicSession {
    fn drop(&mut self) {
        let mut lines = Vec::new();
        self.stop_all(Instant::now(), &mut lines);
        for line in lines {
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
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use hyperspace_proto::wire::mic_format;

    #[derive(Clone, Copy, PartialEq)]
    enum Switch {
        Keep,
        Works,
        Fails,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Open {
        Plays,
        /// Answers when the test gives `World::opening`.
        Held,
        Fails,
    }

    type Later = Box<dyn FnOnce(&mut World) + Send>;

    /// What the fake device did, and what the test holds back.
    #[derive(Default)]
    struct World {
        calls: Vec<&'static str>,
        /// Switches and put-backs not answered yet (see `hold`).
        later: VecDeque<Later>,
        /// Answer switches and put-backs only when the test runs `later`.
        hold: bool,
        /// Refuse this many put-backs, as a busy system does.
        refuse: u32,
        /// The fake default is the virtual microphone.
        switched: bool,
        stops: Vec<Arc<AtomicBool>>,
        opening: Option<Reply<Result<(), String>>>,
        /// Refuse this many opens first, as a device not there yet does.
        fail_opens: u32,
        /// The playbacks end by themselves, as when the device goes away.
        gone: Arc<AtomicBool>,
    }

    type W = Arc<Mutex<World>>;

    fn world(w: &W) -> MutexGuard<'_, World> {
        w.lock().unwrap()
    }

    /// Answer with `f`: now, or when the test runs the jobs held.
    fn ask<T: Send + 'static>(w: &mut World, f: impl FnOnce(&mut World) -> T + Send + 'static) -> Answer<T> {
        if !w.hold {
            return Answer::ready(f(w));
        }
        let (reply, answer) = Answer::pending();
        w.later.push_back(Box::new(move |w: &mut World| {
            let v = f(w);
            if reply.give(v).is_err() {
                w.calls.push("late");
            }
        }));
        answer
    }

    fn run_jobs(w: &W) {
        let mut w = world(w);
        while let Some(job) = w.later.pop_front() {
            job(&mut w);
        }
    }

    /// A device whose playback takes nothing by itself: the test pulls.
    struct Fake {
        w: W,
        switch: Switch,
        open: Open,
    }

    impl Device for Fake {
        fn describe(&self) -> String {
            "into the fake".into()
        }

        fn open(
            &mut self,
            _play: Arc<Mutex<Play>>,
            stop: Arc<AtomicBool>,
        ) -> Result<(JoinHandle<()>, Answer<Result<(), String>>), String> {
            let mut w = world(&self.w);
            w.calls.push("open");
            if w.fail_opens > 0 {
                w.fail_opens -= 1;
                return Err("no such device".into());
            }
            if self.open == Open::Fails {
                return Err("no such device".into());
            }
            w.stops.push(stop.clone());
            let gone = w.gone.clone();
            let thread = std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) && !gone.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
            if self.open == Open::Held {
                let (reply, answer) = Answer::pending();
                w.opening = Some(reply);
                return Ok((thread, answer));
            }
            Ok((thread, Answer::ready(Ok(()))))
        }

        fn switch_default(&mut self) -> Answer<Result<Option<String>, String>> {
            let mut w = world(&self.w);
            w.calls.push("switch");
            let switch = self.switch;
            ask(&mut w, move |w| match switch {
                Switch::Keep => Ok(None),
                Switch::Works => {
                    w.switched = true;
                    Ok(Some("recording default switched".to_string()))
                }
                Switch::Fails => Err("the recording default could not be switched".to_string()),
            })
        }

        fn restore_default(&mut self) -> Option<Answer<Option<String>>> {
            let mut w = world(&self.w);
            if w.refuse > 0 {
                w.refuse -= 1;
                w.calls.push("refused");
                return None;
            }
            w.calls.push("restore");
            Some(ask(&mut w, |w| std::mem::take(&mut w.switched).then(|| "recording default put back".to_string())))
        }
    }

    fn session(switch: Switch, open: Open) -> (MicSession, W) {
        let w = W::default();
        (MicSession::new(Box::new(Fake { w: w.clone(), switch, open })), w)
    }

    fn calls(w: &W) -> Vec<&'static str> {
        world(w).calls.clone()
    }

    /// Whether each playback opened was told to stop.
    fn stops(w: &W) -> Vec<bool> {
        world(w).stops.iter().map(|s| s.load(Ordering::Relaxed)).collect()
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

    const PUT_BACK: &str = "mic: recording default put back";
    const SWITCHED: &str = "mic: recording default switched";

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

    #[test]
    fn an_answer_is_taken_once_and_says_when_none_will_come() {
        let (reply, mut answer) = Answer::<u32>::pending();
        assert_eq!(answer.take(), Asked::Waiting);
        assert_eq!(reply.give(7), Ok(()));
        assert_eq!(answer.take(), Asked::Answered(7));
        assert_eq!(answer.take(), Asked::Dropped);

        let (reply, mut answer) = Answer::<u32>::pending();
        drop(reply);
        assert_eq!(answer.take(), Asked::Dropped);

        // Given up: the answer comes back to the one who gives it.
        let (reply, answer) = Answer::<u32>::pending();
        assert_eq!(answer.abandon(), None);
        assert_eq!(reply.give(7), Err(7));
        let (reply, answer) = Answer::<u32>::pending();
        drop(answer);
        assert_eq!(reply.give(8), Err(8));

        let (reply, answer) = Answer::<u32>::pending();
        reply.give(9).unwrap();
        assert_eq!(answer.abandon(), Some(9));
        assert_eq!(Answer::ready(3).take(), Asked::Answered(3));
    }

    #[test]
    fn waiting_for_an_answer_stops_at_its_limit() {
        let (reply, mut answer) = Answer::<u32>::pending();
        let t = Instant::now();
        assert_eq!(answer.wait(Duration::from_millis(10)), Asked::Waiting);
        assert!(t.elapsed() >= Duration::from_millis(10));
        let giver = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            reply.give(5)
        });
        assert_eq!(answer.wait(Duration::from_secs(10)), Asked::Answered(5));
        assert_eq!(giver.join().unwrap(), Ok(()));
    }

    #[test]
    fn a_worker_does_its_jobs_in_order_and_answers() {
        let w = Worker::start("mic-test-worker", || ());
        let (tx, rx) = mpsc::channel();
        for i in 0..5 {
            let tx = tx.clone();
            assert!(w.post(move || tx.send(i).unwrap()));
        }
        let mut answer = w.query(|| 42, |_| panic!("waited for")).unwrap();
        assert_eq!(answer.wait(Duration::from_secs(10)), Asked::Answered(42));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn an_answer_nobody_waits_for_goes_to_late() {
        let w = Worker::start("mic-test-worker", || ());
        let (gate, gated) = mpsc::channel::<()>();
        assert!(w.post(move || {
            let _ = gated.recv();
        }));
        let (late_tx, late_rx) = mpsc::channel();
        let answer = w.query(|| 9, move |v| late_tx.send(v).unwrap()).unwrap();
        drop(answer);
        gate.send(()).unwrap();
        assert_eq!(late_rx.recv_timeout(Duration::from_secs(10)), Ok(9));
    }

    #[test]
    fn a_stuck_worker_takes_no_more_than_its_queue() {
        let w = Worker::start("mic-test-worker", || ());
        let (gate, gated) = mpsc::channel::<()>();
        assert!(w.post(move || {
            let _ = gated.recv();
        }));
        for _ in 1..WORKER_QUEUE {
            assert!(w.post(|| {}));
        }
        assert!(!w.post(|| {}));
        assert!(w.query(|| 1, |_| {}).is_none());
        gate.send(()).unwrap();
        let t = Instant::now();
        while w.waiting.load(Ordering::SeqCst) > 0 && t.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(w.post(|| {}));
    }

    // Invented ids, in the shape Windows gives them.
    const OURS: &str = "{0.0.1.00000000}.{11111111-2222-3333-4444-555555555555}";
    const HEADSET: &str = "{0.0.1.00000000}.{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}";
    const WEBCAM: &str = "{0.0.1.00000000}.{99999999-8888-7777-6666-555555555555}";

    fn rec(was: [Option<&str>; 3]) -> Switched {
        Switched { ours: OURS.into(), was: was.map(|w| w.map(String::from)), tries: 0 }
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
    fn the_defaults_file_counts_the_starts_that_could_not_put_it_back() {
        let mut r = rec([Some(HEADSET), None, Some(WEBCAM)]);
        r.tries = 2;
        let text = r.to_text();
        assert!(text.ends_with(&format!("communications {WEBCAM}\ntries 2\n")), "{text:?}");
        assert_eq!(Switched::parse(&text), Some(r));
        let good = rec([Some(HEADSET); 3]).to_text();
        for bad in ["tries x", "tries +1", "tries -1", "tries 99999999999", "tries none", "tries 1\ntries 1"] {
            let text = format!("{good}{bad}\n");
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
    fn the_switch_line_says_which_roles_had_no_default_before() {
        assert_eq!(
            switched_text(&rec([Some(HEADSET); 3]), 12),
            "recording default switched to the virtual microphone in 12 ms"
        );
        assert_eq!(
            switched_text(&rec([None, Some(HEADSET), None]), 7),
            "recording default switched to the virtual microphone in 7 ms; \
             console and communications had none before: left on the virtual microphone afterwards"
        );
    }

    fn vol(scalar: f32, db: f32) -> Volume {
        Volume { scalar, db }
    }

    #[test]
    fn the_log_says_when_the_virtual_microphone_volumes_change_the_sound() {
        // As Steam installs it: 21 % on the side played into, the most on
        // the side recorded from.
        assert_eq!(
            gain_line(vol(0.21, -23.62), vol(1.0, 30.0)).as_deref(),
            Some(
                "mic: the virtual microphone's volumes (playback 21 %, recording 100 %) make the client's \
                 microphone 6.4 dB louder than it is sent (loud sounds come out clipped): \
                 run --mic-setup to set them to 0 dB"
            )
        );
        assert_eq!(
            gain_line(vol(0.8, -3.0), vol(0.7, 0.0)).as_deref(),
            Some(
                "mic: the virtual microphone's volumes (playback 80 %, recording 70 %) make the client's \
                 microphone 3.0 dB quieter than it is sent: run --mic-setup to set them to 0 dB"
            )
        );
        // Within 1 dB of 0 dB together: nothing said.
        assert_eq!(gain_line(vol(1.0, 0.0), vol(0.7, 0.0)), None);
        assert_eq!(gain_line(vol(1.0, 0.0), vol(0.7, 1.0)), None);
        assert_eq!(gain_line(vol(1.0, 0.0), vol(0.6, -1.0)), None);
        assert_eq!(gain_line(vol(0.5, -10.0), vol(0.9, 10.0)), None);
        assert!(gain_line(vol(1.0, 0.0), vol(0.7, 1.5)).is_some());
    }

    /// The virtual microphone's two volumes, as a fake: setting one to 0 dB
    /// puts its slider at `zero`, unless refused or ignored; setting it back
    /// puts it at the slider's place given, unless that is refused too.
    struct Volumes {
        now: [Volume; 2],
        found: [Volume; 2],
        zero: [f32; 2],
        ranges: [(f32, f32); 2],
        unreadable: Option<usize>,
        range_unreadable: Option<usize>,
        refused: Option<usize>,
        refused_back: Option<usize>,
        ignored: Option<usize>,
        sets: Vec<(usize, VolumeTo)>,
    }

    impl Volumes {
        fn new(play: Volume, rec: Volume) -> std::cell::RefCell<Volumes> {
            std::cell::RefCell::new(Volumes {
                now: [play, rec],
                found: [play, rec],
                zero: [1.0, 0.537],
                ranges: [(-96.0, 0.0), (-96.0, 30.0)],
                unreadable: None,
                range_unreadable: None,
                refused: None,
                refused_back: None,
                ignored: None,
                sets: Vec::new(),
            })
        }
    }

    const STEAM: &str = "Steam Streaming Microphone";

    fn to_zero(v: &std::cell::RefCell<Volumes>) -> (Vec<String>, Result<(), String>) {
        volumes_to_zero(
            STEAM,
            |i| {
                let v = v.borrow();
                if v.unreadable == Some(i) {
                    return Err("0x88890004".into());
                }
                Ok(v.now[i])
            },
            |i| {
                let v = v.borrow();
                if v.range_unreadable == Some(i) {
                    return Err("0x88890004".into());
                }
                Ok(v.ranges[i])
            },
            |i, level| {
                let mut v = v.borrow_mut();
                v.sets.push((i, level));
                match level {
                    VolumeTo::ZeroDb if v.refused == Some(i) => Err("Windows refused (it may take an administrator)".into()),
                    VolumeTo::ZeroDb => {
                        if v.ignored != Some(i) {
                            v.now[i] = vol(v.zero[i], 0.0);
                        }
                        Ok(())
                    }
                    VolumeTo::Scalar(_) if v.refused_back == Some(i) => Err("0x8007001f".into()),
                    VolumeTo::Scalar(s) => {
                        assert_eq!(s, v.found[i].scalar, "put back elsewhere than found");
                        v.now[i] = v.found[i];
                        Ok(())
                    }
                }
            },
        )
    }

    #[test]
    fn mic_setup_sets_both_volumes_to_0_db_and_says_how_to_put_them_back() {
        let v = Volumes::new(vol(0.21, -23.62), vol(1.0, 30.0));
        let (lines, done) = to_zero(&v);
        assert_eq!(done, Ok(()));
        assert_eq!(
            lines,
            [
                "Volumes found:",
                "  playback side: 21 % (-23.6 dB)",
                "  recording side: 100 % (+30.0 dB)",
                "Together they make the client's microphone 6.4 dB louder than it is sent: each is set to 0 dB.",
                "Volumes now:",
                "  playback side: 100 % (0 dB)",
                "  recording side: 53.7 % (0 dB)",
                "To put them back as they were: \
                 Sound settings > Playback > right-click 'Steam Streaming Microphone' > Properties > Levels: \
                 21 % (-23.6 dB); \
                 Sound settings > Recording > right-click 'Steam Streaming Microphone' > Properties > Levels: \
                 100 % (+30.0 dB) (in Levels, right-click the number to show it in dB).",
            ]
        );
        assert_eq!(v.borrow().sets, [(0, VolumeTo::ZeroDb), (1, VolumeTo::ZeroDb)]);
    }

    #[test]
    fn mic_setup_changes_no_volume_already_at_0_db() {
        let v = Volumes::new(vol(1.0, 0.0), vol(0.68, 0.02));
        let (lines, done) = to_zero(&v);
        assert_eq!(done, Ok(()));
        assert_eq!(
            lines,
            [
                "Volumes found:",
                "  playback side: 100 % (0 dB)",
                "  recording side: 68 % (0 dB)",
                "Both are at 0 dB already: nothing changed.",
            ]
        );
        assert!(v.borrow().sets.is_empty());

        // One at 0 dB: only the other is set, and only it is in the way
        // back; the range of the one at 0 dB is not needed.
        let v = Volumes::new(vol(1.0, 0.0), vol(1.0, 30.0));
        v.borrow_mut().range_unreadable = Some(0);
        let (lines, done) = to_zero(&v);
        assert_eq!(done, Ok(()));
        assert_eq!(v.borrow().sets, [(1, VolumeTo::ZeroDb)]);
        assert_eq!(lines[5], "  playback side: 100 % (0 dB) (unchanged)");
        assert_eq!(lines[6], "  recording side: 53.7 % (0 dB)");
        assert_eq!(
            lines[7],
            "To put them back as they were: \
             Sound settings > Recording > right-click 'Steam Streaming Microphone' > Properties > Levels: \
             100 % (+30.0 dB) (in Levels, right-click the number to show it in dB)."
        );
    }

    #[test]
    fn mic_setup_changes_no_volume_when_one_cannot_reach_0_db() {
        // 0 dB out of a side's range: said plainly, and nothing set.
        let v = Volumes::new(vol(0.21, -23.62), vol(1.0, 30.0));
        v.borrow_mut().ranges[1] = (6.0, 30.0);
        let (lines, done) = to_zero(&v);
        assert_eq!(
            done,
            Err("'Steam Streaming Microphone' cannot be brought to 0 dB: its recording side's volume only goes \
                 from +6.0 to +30.0 dB. No volume was changed"
                .into())
        );
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(v.borrow().sets.is_empty());

        // A range that cannot be read: nothing set either.
        let v = Volumes::new(vol(0.21, -23.62), vol(1.0, 30.0));
        v.borrow_mut().range_unreadable = Some(1);
        let (_, done) = to_zero(&v);
        assert_eq!(
            done,
            Err("the recording side's volume range cannot be read (0x88890004), so no volume is changed".into())
        );
        assert!(v.borrow().sets.is_empty());
    }

    #[test]
    fn mic_setup_says_which_volume_could_not_be_read_or_set() {
        let found = [vol(0.21, -23.62), vol(1.0, 30.0)];
        let both_by_hand = "both volumes are as they were found. To set them to 0 dB by hand: \
             Sound settings > Playback, then Recording > right-click 'Steam Streaming Microphone' > Properties > \
             Levels (in Levels, right-click the number to show it in dB)";

        // Unreadable: nothing is set.
        let v = Volumes::new(found[0], found[1]);
        v.borrow_mut().unreadable = Some(1);
        let (lines, done) = to_zero(&v);
        assert_eq!(done, Err("the recording side's volume cannot be read, so no volume is changed".into()));
        assert_eq!(lines.last().map(String::as_str), Some("  recording side: cannot be read (0x88890004)"));
        assert!(v.borrow().sets.is_empty());

        // Refused on the second side: the first, already at 0 dB, is put
        // back, since 0 dB on one side alone (here +30 dB in all) is louder
        // than both as found.
        let v = Volumes::new(found[0], found[1]);
        v.borrow_mut().refused = Some(1);
        let (lines, done) = to_zero(&v);
        assert_eq!(
            done,
            Err(format!(
                "the recording side's volume could not be set to 0 dB \
                 (Windows refused (it may take an administrator)); {both_by_hand}"
            ))
        );
        assert_eq!(v.borrow().sets, [(0, VolumeTo::ZeroDb), (1, VolumeTo::ZeroDb), (0, VolumeTo::Scalar(0.21))]);
        assert_eq!(v.borrow().now, found);
        assert_eq!(
            lines[5..],
            [
                "  playback side: 100 % (0 dB)",
                "  recording side: 100 % (+30.0 dB) (not changed: Windows refused (it may take an administrator))",
                "  playback side: put back to 21 % (-23.6 dB), as it was found",
            ]
        );

        // Refused on the first side: the second is not tried.
        let v = Volumes::new(found[0], found[1]);
        v.borrow_mut().refused = Some(0);
        let (lines, done) = to_zero(&v);
        assert_eq!(
            done,
            Err(format!(
                "the playback side's volume could not be set to 0 dB \
                 (Windows refused (it may take an administrator)); {both_by_hand}"
            ))
        );
        assert_eq!(v.borrow().sets, [(0, VolumeTo::ZeroDb)]);
        assert_eq!(v.borrow().now, found);
        assert_eq!(lines.len(), 6, "{lines:?}");

        // Refused, and the side already set cannot be put back: its old
        // value is given, to put back by hand.
        let v = Volumes::new(found[0], found[1]);
        v.borrow_mut().refused = Some(1);
        v.borrow_mut().refused_back = Some(0);
        let (lines, done) = to_zero(&v);
        assert_eq!(
            done,
            Err("the recording side's volume could not be set to 0 dB \
                 (Windows refused (it may take an administrator)); put back by hand what was set: \
                 Sound settings > Playback > right-click 'Steam Streaming Microphone' > Properties > Levels: \
                 21 % (-23.6 dB) (in Levels, right-click the number to show it in dB)"
                .into())
        );
        assert_eq!(lines.last().map(String::as_str), Some("  playback side: cannot be put back (0x8007001f)"));

        // Set, but it did not move: said, it is put back, and the second
        // side is not tried.
        let v = Volumes::new(found[0], found[1]);
        v.borrow_mut().ignored = Some(0);
        let (lines, done) = to_zero(&v);
        assert_eq!(
            done,
            Err(format!("the playback side's volume is 21 % (-23.6 dB) after it was set to 0 dB; {both_by_hand}"))
        );
        assert_eq!(v.borrow().sets, [(0, VolumeTo::ZeroDb), (0, VolumeTo::Scalar(0.21))]);
        assert_eq!(lines[5], "  playback side: 21 % (-23.6 dB)");
        assert_eq!(lines[6], "  playback side: put back to 21 % (-23.6 dB), as it was found");
    }

    fn temp_dir(test: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("hyperspace-host-{test}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_leftover_is_put_back_or_kept_for_a_few_starts() {
        let dir = temp_dir("leftover");
        let file = dir.join(DEFAULTS_FILE);
        let tmp = dir.join(DEFAULTS_TMP);
        let never = |_: &Switched| -> [Outcome; 3] { panic!("nothing to put back") };
        assert_eq!(put_back_leftover_in(&dir, never), None);

        // Half written by a run that stopped then: removed.
        std::fs::write(&tmp, "ours x").unwrap();
        assert_eq!(put_back_leftover_in(&dir, never), None);
        assert!(!tmp.exists());

        std::fs::write(&file, "garbage").unwrap();
        let (line, kept) = put_back_leftover_in(&dir, never).unwrap();
        assert_eq!(line, "mic: mic-defaults left by an earlier run is unreadable; removed, nothing put back");
        assert_eq!(kept, None);
        assert!(!file.exists());

        let r = rec([Some(HEADSET), Some(HEADSET), None]);
        write_down(&file, &r).unwrap();
        assert!(!tmp.exists());
        let (line, kept) = put_back_leftover_in(&dir, |got| {
            assert_eq!(got, &r);
            [Outcome::Put, Outcome::Put, Outcome::NoneBefore]
        })
        .unwrap();
        assert_eq!(
            line,
            "mic: mic-defaults left by an earlier run: recording default: console and multimedia put back; \
             communications had none before, left on the virtual microphone; the file is removed"
        );
        assert_eq!(kept, None);
        assert!(!file.exists());

        // Not put back: kept, in the file and for this run, a few starts.
        write_down(&file, &r).unwrap();
        let fail = |_: &Switched| [Outcome::Failed, Outcome::Put, Outcome::Put];
        let (line, kept) = put_back_leftover_in(&dir, fail).unwrap();
        assert_eq!(
            line,
            "mic: mic-defaults left by an earlier run: recording default: multimedia and communications put back; \
             console could not be put back; kept for the next start (try 1 of 3)"
        );
        let once = Switched { tries: 1, ..r.clone() };
        assert_eq!(kept.as_ref(), Some(&once));
        assert_eq!(Switched::parse(&std::fs::read_to_string(&file).unwrap()), Some(once));
        let (line, kept) = put_back_leftover_in(&dir, fail).unwrap();
        assert!(line.ends_with("; kept for the next start (try 2 of 3)"), "{line}");
        assert_eq!(kept.map(|k| k.tries), Some(2));
        let (line, kept) = put_back_leftover_in(&dir, fail).unwrap();
        assert!(
            line.ends_with(
                "console could not be put back; given up after 3 tries: \
                 set the recording default by hand in Sound settings"
            ),
            "{line}"
        );
        assert_eq!(kept, None);
        assert!(!file.exists());
        assert_eq!(put_back_leftover_in(&dir, never), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_burst_switches_once_it_plays_and_the_default_goes_back_3_s_after_the_last_packet() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        let t = Instant::now();
        assert!(s.tick(t).is_empty());
        assert!(calls(&w).is_empty(), "nothing opened before a packet");
        assert_eq!(send(&mut s, 0, 480, false, t), ["mic: burst 1 started"]);
        assert_eq!(calls(&w), ["open"]);
        assert_eq!(s.tick(t), [SWITCHED]);
        for i in 1..5 {
            assert!(send(&mut s, i * 480, 480, i == 4, after(t, 10 * u64::from(i))).is_empty());
        }
        play_out(&s);
        assert_eq!(
            s.tick(after(t, 100)),
            [
                "mic: burst 1 ended after 0.1s: 5 packets, 0 late, 0 gaps (0 ms of silence), 0 underruns, \
                 0 ms dropped; level -6.0 dBFS, peak -6.0 dBFS"
            ]
        );
        // The playback stays open a little, for the next burst.
        assert!(s.tick(after(t, 300)).is_empty());
        assert_eq!(stops(&w), [false]);
        assert!(s.tick(after(t, 400)).is_empty());
        assert_eq!(stops(&w), [true]);
        assert!(s.tick(after(t, 3039)).is_empty());
        assert_eq!(s.tick(after(t, 3040)), [PUT_BACK]);
        assert!(s.tick(after(t, 9000)).is_empty());
        let (lines, totals) = s.end(after(t, 9000));
        assert!(lines.is_empty(), "{lines:?}");
        assert_eq!(totals, "1 burst, 5 packets, 0 late, 0 gaps");
        assert_eq!(calls(&w), ["open", "switch", "restore"]);
    }

    #[test]
    fn a_burst_within_3_s_finds_the_default_still_switched() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        let t = Instant::now();
        send(&mut s, 0, 480, true, t);
        assert_eq!(s.tick(t), [SWITCHED]);
        play_out(&s);
        assert_eq!(s.tick(after(t, 20)).len(), 1);
        assert!(s.tick(after(t, 400)).is_empty());
        assert_eq!(send(&mut s, 480, 480, true, after(t, 2000)), ["mic: burst 2 started"]);
        assert!(s.tick(after(t, 2000)).is_empty());
        play_out(&s);
        assert_eq!(s.tick(after(t, 2020)).len(), 1);
        assert_eq!(calls(&w), ["open", "switch", "open"]);
        assert!(s.tick(after(t, 4999)).is_empty());
        assert_eq!(s.tick(after(t, 5000)), [PUT_BACK]);
        assert_eq!(calls(&w), ["open", "switch", "open", "restore"]);
    }

    #[test]
    fn a_burst_cut_short_closes_the_playback_and_the_default_still_goes_back_3_s_after() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        let t = Instant::now();
        for i in 0..4 {
            send(&mut s, i * 480, 480, false, after(t, 10 * u64::from(i)));
        }
        play_out(&s);
        assert_eq!(s.tick(after(t, 500)), [SWITCHED]);
        // Cut short 2 s after the last packet (at 30 ms), not before.
        assert!(s.tick(after(t, 2029)).is_empty());
        assert_eq!(stops(&w), [false]);
        let lines = s.tick(after(t, 2030));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("mic: burst 1 cut short (no packet for 2 s) after 2.0s: 4 packets, 0 late"), "{lines:?}");
        assert!(lines[0].contains("1 underruns"), "{lines:?}");
        assert_eq!(stops(&w), [true]);
        assert!(s.tick(after(t, 3029)).is_empty());
        assert_eq!(s.tick(after(t, 3030)), [PUT_BACK]);
        let (lines, totals) = s.end(after(t, 4000));
        assert!(lines.is_empty(), "{lines:?}");
        assert_eq!(totals, "1 burst, 4 packets, 0 late, 0 gaps");
        assert_eq!(calls(&w), ["open", "switch", "restore"]);
    }

    #[test]
    fn a_switch_that_fails_is_said_once_and_the_microphone_still_plays() {
        let (mut s, w) = session(Switch::Fails, Open::Plays);
        let t = Instant::now();
        assert_eq!(send(&mut s, 0, 480, true, t), ["mic: burst 1 started"]);
        assert_eq!(
            s.tick(t),
            ["mic: the recording default could not be switched (it plays all the same; not tried again in this session)"]
        );
        play_out(&s);
        let lines = s.tick(after(t, 20));
        assert!(lines[0].starts_with("mic: burst 1 ended after"), "{lines:?}");
        assert!(lines[0].ends_with("level -6.0 dBFS, peak -6.0 dBFS"), "{lines:?}");
        assert!(s.tick(after(t, 400)).is_empty());
        assert_eq!(send(&mut s, 480, 480, true, after(t, 2000)), ["mic: burst 2 started"]);
        play_out(&s);
        assert_eq!(s.tick(after(t, 2020)).len(), 1);
        // Part of it may have been switched: what was is put back, quietly.
        assert!(s.tick(after(t, 5020)).is_empty());
        let (lines, totals) = s.end(after(t, 6000));
        assert!(lines.is_empty(), "{lines:?}");
        assert_eq!(totals, "2 bursts, 2 packets, 0 late, 0 gaps");
        assert_eq!(calls(&w), ["open", "switch", "open", "restore"]);
    }

    #[test]
    fn keep_leaves_the_default_alone() {
        let (mut s, w) = session(Switch::Keep, Open::Plays);
        let t = Instant::now();
        assert_eq!(send(&mut s, 0, 480, true, t), ["mic: burst 1 started"]);
        assert!(s.tick(t).is_empty());
        play_out(&s);
        assert_eq!(s.tick(after(t, 20)).len(), 1);
        assert!(s.tick(after(t, 6000)).is_empty());
        send(&mut s, 480, 480, true, after(t, 7000));
        assert!(s.tick(after(t, 7000)).is_empty());
        let (lines, _) = s.end(after(t, 7010));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(calls(&w), ["open", "switch", "open"]);
    }

    #[test]
    fn a_playback_that_cannot_open_is_said_once_per_burst_and_switches_nothing() {
        let (mut s, w) = session(Switch::Works, Open::Fails);
        let t = Instant::now();
        assert_eq!(
            send(&mut s, 0, 480, false, t),
            ["mic: burst 1 started", "mic: burst 1: cannot play it: no such device"]
        );
        assert!(s.tick(t).is_empty());
        assert!(send(&mut s, 480, 480, false, after(t, 10)).is_empty());
        // Nothing plays it, so its LAST packet ends it.
        assert_eq!(
            send(&mut s, 960, 480, true, after(t, 20)),
            [
                "mic: burst 1 unplayed after 0.0s: 3 packets, 0 late, 0 gaps (0 ms of silence), 0 underruns, \
                 30 ms dropped; nothing played"
            ]
        );
        assert!(s.tick(after(t, 6000)).is_empty());
        assert_eq!(
            send(&mut s, 1440, 480, false, after(t, 7000)),
            ["mic: burst 2 started", "mic: burst 2: cannot play it: no such device"]
        );
        assert_eq!(calls(&w), ["open", "open"]);
    }

    #[test]
    fn a_playback_that_cannot_open_opens_again_once_a_second_while_its_burst_lasts() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        world(&w).fail_opens = 2;
        let t = Instant::now();
        assert_eq!(
            send(&mut s, 0, 480, false, t),
            ["mic: burst 1 started", "mic: burst 1: cannot play it: no such device"]
        );
        // The client keeps the burst open: packets go on.
        for (i, ms) in [400, 800].into_iter().enumerate() {
            assert!(send(&mut s, 480 * (i as u32 + 1), 480, false, after(t, ms)).is_empty());
            assert!(s.tick(after(t, ms)).is_empty());
        }
        assert!(s.tick(after(t, 999)).is_empty());
        assert_eq!(calls(&w), ["open"]);
        // Tried again a second later; failing again is not said again.
        assert!(s.tick(after(t, 1000)).is_empty());
        assert_eq!(calls(&w), ["open", "open"]);
        for (i, ms) in [1200, 1600].into_iter().enumerate() {
            assert!(send(&mut s, 480 * (i as u32 + 3), 480, false, after(t, ms)).is_empty());
            assert!(s.tick(after(t, ms)).is_empty());
        }
        assert!(s.tick(after(t, 1999)).is_empty());
        assert_eq!(calls(&w), ["open", "open"]);
        assert!(s.tick(after(t, 2000)).is_empty());
        // It plays: said, and the default switches.
        assert_eq!(s.tick(after(t, 2010)), ["mic: burst 1: plays again", SWITCHED]);
        assert_eq!(calls(&w), ["open", "open", "open", "switch"]);
        assert!(send(&mut s, 480 * 5, 480, true, after(t, 2020)).is_empty());
        play_out(&s);
        let lines = s.tick(after(t, 2030));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("mic: burst 1 ended after 2.0s: 6 packets, 0 late"), "{lines:?}");
        assert!(s.tick(after(t, 2400)).is_empty());
        assert_eq!(stops(&w), [true]);
        assert!(s.tick(after(t, 5019)).is_empty());
        assert_eq!(s.tick(after(t, 5020)), [PUT_BACK]);
        assert_eq!(calls(&w), ["open", "open", "open", "switch", "restore"]);
    }

    /// Wait for the playback thread to end by itself.
    fn wait_ended(s: &MicSession) {
        let since = Instant::now();
        while !s.stream.as_ref().unwrap().thread.is_finished() {
            assert!(since.elapsed() < Duration::from_secs(5), "the playback thread did not end");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_playback_that_stops_by_itself_opens_again_a_second_later_while_its_burst_lasts() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        let t = Instant::now();
        send(&mut s, 0, 480, false, t);
        assert_eq!(s.tick(t), [SWITCHED]);
        // The device goes away (it says why itself).
        let gone = world(&w).gone.clone();
        gone.store(true, Ordering::Relaxed);
        wait_ended(&s);
        gone.store(false, Ordering::Relaxed);
        assert!(send(&mut s, 480, 480, false, after(t, 100)).is_empty());
        assert!(s.tick(after(t, 100)).is_empty());
        assert!(s.stream.is_none());
        assert!(send(&mut s, 960, 480, false, after(t, 600)).is_empty());
        assert!(s.tick(after(t, 1099)).is_empty());
        assert_eq!(calls(&w), ["open", "switch"]);
        assert!(s.tick(after(t, 1100)).is_empty());
        // Still switched: the default is not asked again.
        assert_eq!(s.tick(after(t, 1110)), ["mic: burst 1: plays again"]);
        assert_eq!(calls(&w), ["open", "switch", "open"]);
        assert_eq!(stops(&w), [true, false]);
        let (lines, _) = s.end(after(t, 1200));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("mic: burst 1 ended with the session after 1.2s: 3 packets"), "{lines:?}");
        assert_eq!(lines[1], PUT_BACK);
        assert_eq!(stops(&w), [true, true]);
    }

    #[test]
    fn packets_wait_in_the_jitter_while_the_playback_opens_and_the_switch_waits_for_it() {
        let (mut s, w) = session(Switch::Works, Open::Held);
        let t = Instant::now();
        assert_eq!(send(&mut s, 0, 480, false, t), ["mic: burst 1 started"]);
        assert!(s.tick(t).is_empty());
        assert!(send(&mut s, 480, 480, false, after(t, 10)).is_empty());
        assert!(s.tick(after(t, 10)).is_empty());
        assert_eq!(calls(&w), ["open"]);
        world(&w).opening.take().unwrap().give(Ok(())).unwrap();
        assert_eq!(s.tick(after(t, 20)), [SWITCHED]);
        let (lines, _) = s.end(after(t, 30));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("mic: burst 1 ended with the session after 0.0s: 2 packets"), "{lines:?}");
        assert_eq!(lines[1], PUT_BACK);
        assert_eq!(calls(&w), ["open", "switch", "restore"]);
        assert_eq!(stops(&w), [true]);
    }

    #[test]
    fn a_playback_that_does_not_open_within_2_s_is_given_up() {
        let (mut s, w) = session(Switch::Works, Open::Held);
        let t = Instant::now();
        for i in 0..4 {
            send(&mut s, i * 480, 480, false, after(t, 500 * u64::from(i)));
            assert!(s.tick(after(t, 500 * u64::from(i))).is_empty());
        }
        assert_eq!(s.tick(after(t, 2000)), ["mic: burst 1: cannot play it: the playback did not open within 2 s"]);
        assert_eq!(stops(&w), [true]);
        let late = world(&w).opening.take().unwrap();
        assert_eq!(late.give(Ok(())), Err(Ok(())), "nobody waits for it any more");
        assert_eq!(
            send(&mut s, 1920, 480, true, after(t, 2010)),
            [
                "mic: burst 1 unplayed after 2.0s: 5 packets, 0 late, 0 gaps (0 ms of silence), 0 underruns, \
                 50 ms dropped; nothing played"
            ]
        );
        assert!(s.tick(after(t, 9000)).is_empty());
        assert_eq!(calls(&w), ["open"]);
    }

    #[test]
    fn a_playback_given_up_is_asked_again_a_second_later_while_its_burst_lasts() {
        let (mut s, w) = session(Switch::Works, Open::Held);
        let t = Instant::now();
        for i in 0..5 {
            send(&mut s, i * 480, 480, false, after(t, 500 * u64::from(i)));
            let lines = s.tick(after(t, 500 * u64::from(i)));
            if i == 4 {
                assert_eq!(lines, ["mic: burst 1: cannot play it: the playback did not open within 2 s"]);
            } else {
                assert!(lines.is_empty(), "{lines:?}");
            }
        }
        send(&mut s, 5 * 480, 480, false, after(t, 2500));
        assert!(s.tick(after(t, 2999)).is_empty());
        assert_eq!(calls(&w), ["open"]);
        assert!(s.tick(after(t, 3000)).is_empty());
        assert_eq!(calls(&w), ["open", "open"]);
        world(&w).opening.take().unwrap().give(Ok(())).unwrap();
        assert_eq!(s.tick(after(t, 3010)), ["mic: burst 1: plays again", SWITCHED]);
        assert_eq!(stops(&w), [true, false]);
    }

    #[test]
    fn a_playback_that_fails_as_it_opens_ends_a_burst_whose_end_came() {
        let (mut s, w) = session(Switch::Works, Open::Held);
        let t = Instant::now();
        send(&mut s, 0, 480, false, t);
        assert!(send(&mut s, 480, 480, true, after(t, 10)).is_empty());
        assert!(s.tick(after(t, 20)).is_empty());
        world(&w).opening.take().unwrap().give(Err("the device went away".into())).unwrap();
        let lines = s.tick(after(t, 30));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0], "mic: burst 1: cannot play it: the device went away");
        assert!(lines[1].starts_with("mic: burst 1 unplayed after 0.0s: 2 packets"), "{lines:?}");

        // A playback thread gone without a word.
        send(&mut s, 960, 480, false, after(t, 1000));
        drop(world(&w).opening.take());
        assert_eq!(s.tick(after(t, 1010)), ["mic: burst 2: cannot play it: the playback stopped before it opened"]);
        assert_eq!(calls(&w), ["open", "open"]);
    }

    #[test]
    fn a_switch_late_to_answer_is_said_once_and_still_put_back() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        world(&w).hold = true;
        let t = Instant::now();
        send(&mut s, 0, 480, true, t);
        assert!(s.tick(t).is_empty());
        play_out(&s);
        assert_eq!(s.tick(after(t, 20)).len(), 1);
        assert!(s.tick(after(t, 4999)).is_empty());
        assert_eq!(
            s.tick(after(t, 5000)),
            ["mic: recording default: no answer from Windows within 5 s; whatever it switches is put back all the same"]
        );
        assert!(s.tick(after(t, 5010)).is_empty());
        run_jobs(&w);
        // Switched at last: quiet for long enough, so it goes back at once.
        assert_eq!(s.tick(after(t, 5020)), [SWITCHED]);
        assert_eq!(calls(&w), ["open", "switch", "restore"]);
        run_jobs(&w);
        assert_eq!(s.tick(after(t, 5030)), [PUT_BACK]);
        assert!(!world(&w).switched);
    }

    #[test]
    fn the_session_end_does_not_wait_for_a_switch_and_puts_it_back_after_it() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        world(&w).hold = true;
        let t = Instant::now();
        send(&mut s, 0, 480, false, t);
        assert!(s.tick(t).is_empty());
        let (lines, _) = s.end(after(t, 10));
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(calls(&w), ["open", "switch", "restore"]);
        // What lands afterwards lands in order: switched, then put back.
        run_jobs(&w);
        assert_eq!(calls(&w), ["open", "switch", "restore", "late", "late"]);
        assert!(!world(&w).switched);
    }

    #[test]
    fn a_put_back_refused_as_busy_is_asked_again_and_said_once() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        world(&w).refuse = 2;
        let t = Instant::now();
        send(&mut s, 0, 480, true, t);
        assert_eq!(s.tick(t), [SWITCHED]);
        play_out(&s);
        s.tick(after(t, 20));
        assert_eq!(
            s.tick(after(t, 3000)),
            [
                "mic: recording default not put back yet: Windows is busy with earlier requests; \
                 asked again until it takes it"
            ]
        );
        assert!(s.tick(after(t, 3020)).is_empty());
        assert_eq!(s.tick(after(t, 3040)), [PUT_BACK]);
        assert_eq!(calls(&w), ["open", "switch", "refused", "refused", "restore"]);
    }

    #[test]
    fn a_put_back_refused_at_the_session_end_is_left_to_the_exit() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        world(&w).refuse = 1;
        let t = Instant::now();
        send(&mut s, 0, 480, false, t);
        assert_eq!(s.tick(t), [SWITCHED]);
        let (lines, _) = s.end(after(t, 10));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[1],
            "mic: recording default not put back: Windows is still busy with earlier requests \
             (the host puts it back when it exits, or at its next start)"
        );
        assert_eq!(calls(&w), ["open", "switch", "refused"]);
    }

    #[test]
    fn a_client_ending_a_burst_every_10_ms_switches_once() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        let t = Instant::now();
        for i in 0..100u32 {
            let at = after(t, 10 * u64::from(i));
            assert_eq!(send(&mut s, i, 1, true, at), [format!("mic: burst {} started", i + 1)]);
            s.tick(at);
            play_out(&s);
            let lines = s.tick(at);
            assert!(lines.last().is_some_and(|l| l.starts_with(&format!("mic: burst {} ended", i + 1))), "{lines:?}");
        }
        assert_eq!(calls(&w), ["open", "switch"]);
        assert!(s.tick(after(t, 3989)).is_empty());
        assert_eq!(s.tick(after(t, 3990)), [PUT_BACK]);
        let (_, totals) = s.end(after(t, 4000));
        assert_eq!(totals, "100 bursts, 100 packets, 0 late, 0 gaps");
        assert_eq!(calls(&w), ["open", "switch", "restore"]);
    }

    #[test]
    fn a_burst_during_a_put_back_switches_again_once_it_is_answered() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        let t = Instant::now();
        send(&mut s, 0, 480, true, t);
        assert_eq!(s.tick(t), [SWITCHED]);
        play_out(&s);
        s.tick(after(t, 20));
        world(&w).hold = true;
        assert!(s.tick(after(t, 3000)).is_empty());
        assert_eq!(calls(&w), ["open", "switch", "restore"]);
        send(&mut s, 480, 480, false, after(t, 3010));
        assert!(s.tick(after(t, 3010)).is_empty());
        assert_eq!(calls(&w), ["open", "switch", "restore", "open"]);
        run_jobs(&w);
        assert_eq!(s.tick(after(t, 3020)), [PUT_BACK]);
        assert_eq!(calls(&w), ["open", "switch", "restore", "open", "switch"]);
        run_jobs(&w);
        world(&w).hold = false;
        assert_eq!(s.tick(after(t, 3030)), [SWITCHED]);
        let (lines, _) = s.end(after(t, 3040));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[1], PUT_BACK);
    }

    #[test]
    fn the_session_end_closes_the_playback_puts_the_default_back_and_gives_totals() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        let t = Instant::now();
        for i in 0..3 {
            send(&mut s, i * 480, 480, false, after(t, 10 * u64::from(i)));
        }
        assert_eq!(s.tick(after(t, 20)), [SWITCHED]);
        let (lines, totals) = s.end(after(t, 30));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("mic: burst 1 ended with the session after 0.0s: 3 packets"), "{lines:?}");
        assert!(lines[0].contains("30 ms dropped; nothing played"), "{lines:?}");
        assert_eq!(lines[1], PUT_BACK);
        assert_eq!(totals, "1 burst, 3 packets, 0 late, 0 gaps");
        assert_eq!(calls(&w), ["open", "switch", "restore"]);
        assert_eq!(stops(&w), [true]);
        drop(s);
        assert_eq!(calls(&w), ["open", "switch", "restore"], "the drop after end does nothing");
    }

    #[test]
    fn dropping_a_session_still_closes_and_restores() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        let t = Instant::now();
        send(&mut s, 0, 480, false, t);
        assert_eq!(s.tick(t), [SWITCHED]);
        drop(s);
        assert_eq!(calls(&w), ["open", "switch", "restore"]);
        assert_eq!(stops(&w), [true]);
        assert!(!world(&w).switched);
    }

    #[test]
    fn packets_in_an_unknown_format_are_ignored_and_said_once() {
        let (mut s, w) = session(Switch::Works, Open::Plays);
        let t = Instant::now();
        let data = [0u8; 960];
        let m = MicChunk { start: 0, format: 9, last: false, data: &data };
        assert_eq!(s.packet(&m, t), ["mic: packets in format 9 ignored (unknown to this host)"]);
        assert!(s.packet(&m, t).is_empty());
        assert!(s.tick(t).is_empty());
        assert!(calls(&w).is_empty());
        assert_eq!(s.end(t).1, "0 bursts, 0 packets, 0 late, 0 gaps");
    }

    #[test]
    fn the_test_sink_plays_at_the_pace_of_a_sound_card() {
        let mut sink = TestSink;
        assert_eq!(sink.switch_default().take(), Asked::Answered(Ok(None)));
        assert_eq!(sink.restore_default().map(|mut a| a.take()), Some(Asked::Answered(None)));
        let play = Arc::new(Mutex::new(Play::default()));
        lock(&play).jitter.push(0, &[100; 960], true);
        let stop = Arc::new(AtomicBool::new(false));
        let t = Instant::now();
        let (thread, mut opened) = sink.open(play.clone(), stop.clone()).unwrap();
        assert_eq!(opened.take(), Asked::Answered(Ok(())));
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
