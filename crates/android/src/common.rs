//! What the library does that does not depend on Android: the saved pairing,
//! the session options, splitting the log into lines, the handles, and which
//! states the listener may be told. Unit-tested on the development machine.

use hyperspace_proto::log;
use hyperspace_proto::pairing::{resolve_addr, Pairing};
use hyperspace_proto::secure::Key;
use hyperspace_proto::DEFAULT_PORT;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// The saved pairing, in the desktop client's file format.
const HOST_FILE: &str = "host.txt";
/// The relay setting the desktop client's `--relay` writes. The app never
/// writes it, but reads it the same way, and forgetting the pairing removes it.
const RELAY_FILE: &str = "relay.txt";

pub fn host_path(dir: &Path) -> PathBuf {
    dir.join(HOST_FILE)
}

pub fn relay_path(dir: &Path) -> PathBuf {
    dir.join(RELAY_FILE)
}

pub fn pairing_saved(dir: &Path) -> bool {
    Pairing::load(&host_path(dir)).is_ok()
}

/// The sentences `save_pairing` answers with. None of them quotes what was typed.
pub const NOT_A_PAIRING: &str = "That is not a pairing string: copy the whole line the PC shows.";
pub const INVALID_PAIRING: &str = "That pairing string is not valid: copy it again from the PC.";
pub const CANNOT_SAVE: &str = "The pairing could not be saved on this device.";
pub const CANNOT_READ: &str = "The pairing could not be read.";

/// Checks a pairing string and saves it, as `hyperspace-client pair` does.
pub fn save_pairing(dir: &Path, text: &str) -> Result<(), &'static str> {
    if !Pairing::looks_like(text) {
        return Err(NOT_A_PAIRING);
    }
    let pairing = Pairing::parse(text).ok_or(INVALID_PAIRING)?;
    pairing.save(&host_path(dir)).map_err(|_| CANNOT_SAVE)
}

/// The temporary file of `save_remembered`: not `host.tmp`, which
/// `Pairing::save` (and so `save_pairing`) writes, so that a run remembering
/// addresses and a new pairing being saved never write the same file.
fn remember_tmp(host: &Path) -> PathBuf {
    host.with_extension("remember.tmp")
}

/// Saves what a run learned (see `remembered`) over the saved pairing, in the
/// same format and mode as `Pairing::save`, through a temporary file of its
/// own. Nothing is written when the saved pairing is gone, forgotten during
/// the run: Ok(false). The second look, just before the rename, makes the
/// window for a forget small, not zero.
pub fn save_remembered(dir: &Path, pairing: &Pairing) -> std::io::Result<bool> {
    let host = host_path(dir);
    if !host.exists() {
        return Ok(false);
    }
    let tmp = remember_tmp(&host);
    let written = write_private(&tmp, &pairing.encode());
    if written.is_err() || !host.exists() {
        let _ = std::fs::remove_file(&tmp);
        return written.map(|()| false);
    }
    std::fs::rename(&tmp, &host).map(|()| true)
}

/// One line in a file only its owner can read.
fn write_private(path: &Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    writeln!(f, "{line}")
}

/// Removes the saved pairing, the saves left half done, and the relay
/// setting. Files already gone are fine; the first other failure is returned
/// after every file was tried.
pub fn forget_pairing(dir: &Path) -> std::io::Result<()> {
    let host = host_path(dir);
    let mut first_error = None;
    for path in [
        host.with_extension("tmp"),
        remember_tmp(&host),
        host,
        relay_path(dir),
    ] {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                first_error.get_or_insert(e);
            }
            _ => {}
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Frames per second asked of the host: 0 (or less) means 60.
pub fn fps(requested: i32) -> u16 {
    if requested <= 0 {
        60
    } else {
        u16::try_from(requested).unwrap_or(u16::MAX)
    }
}

/// The bitrate asked of the host, in kbit/s: 0 (or less) means the host's default.
pub fn bitrate_kbps(requested: i32) -> u32 {
    u32::try_from(requested).unwrap_or(0)
}

/// The pairing's direct addresses, resolved, without repeats, as the desktop
/// client builds them.
pub fn candidates(pairing: &Pairing) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for entry in pairing.addresses() {
        for addr in resolve_addr(entry, DEFAULT_PORT) {
            if !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out
}

/// The pairing to save after a lookup: the addresses it found, and the relay
/// the pairing named, if any (as the desktop client's `remembered`).
pub fn remembered(key: &Key, learned: &[String], relay: Option<&str>) -> Pairing {
    let mut p = Pairing {
        key: key.clone(),
        addrs: learned.to_vec(),
    };
    if relay.is_some() {
        if let Err(e) = p.set_relay(relay) {
            log!("not keeping the pairing's relay: {e}");
        }
    }
    p
}

/// ENDED's detail when the PC could not be reached. The error itself names
/// the addresses tried and the relay: it goes to the log, never the screen.
pub const CONNECT_FAILED: &str =
    "The PC did not answer. Check that hyperspace-host is running on the PC.";
/// ENDED's detail when the network failed during a session (the error, which
/// may name an address, goes to the log).
pub const NETWORK_FAILED: &str = "The network connection to the PC failed.";

/// The shortest time between two requests for a keyframe passed on to the PC.
pub const KEYFRAME_EVERY_MS: u64 = 500;

/// Holds back a decoder's requests for a keyframe: a decoder that keeps
/// failing answers false on every frame, and each request makes the PC send
/// a large keyframe. A false within `KEYFRAME_EVERY_MS` of the last false
/// passed on becomes true.
#[derive(Debug, Default)]
pub struct KeyframeLimiter {
    last_asked_ms: Option<u64>,
}

impl KeyframeLimiter {
    pub const fn new() -> KeyframeLimiter {
        KeyframeLimiter {
            last_asked_ms: None,
        }
    }

    /// What the session hears for a frame the listener answered `decoded`
    /// for, at `now_ms`: false asks the PC for a keyframe.
    pub fn answer(&mut self, decoded: bool, now_ms: u64) -> bool {
        if decoded {
            return true;
        }
        if self
            .last_asked_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < KEYFRAME_EVERY_MS)
        {
            return true;
        }
        self.last_asked_ms = Some(now_ms);
        false
    }
}

/// What the listener's `onState` detail says for a connection.
pub fn connected_detail(relayed: bool) -> &'static str {
    if relayed {
        "through the relay"
    } else {
        "direct"
    }
}

/// An absolute pointer coordinate, held to 0..=65535.
pub fn abs_coord(v: i32) -> u16 {
    u16::try_from(v.max(0)).unwrap_or(u16::MAX)
}

/// A relative motion or wheel amount, held to the range of an i16.
pub fn rel_amount(v: i32) -> i16 {
    i16::try_from(v).unwrap_or(if v < 0 { i16::MIN } else { i16::MAX })
}

/// The longest line passed on at once (logcat cuts entries a little above 4000 bytes).
pub const MAX_LINE: usize = 4000;

/// Cuts what is written to stderr into lines: without the line end (`\n` or
/// `\r\n`), invalid UTF-8 replaced, and a very long line cut into pieces.
#[derive(Default)]
pub struct LineSplitter {
    buf: Vec<u8>,
}

impl LineSplitter {
    /// The lines `bytes` completes.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        for &b in bytes {
            if b == b'\n' {
                lines.push(self.take());
            } else {
                self.buf.push(b);
                if self.buf.len() >= MAX_LINE {
                    lines.push(self.take());
                }
            }
        }
        lines
    }

    /// The last line, if it had no line end.
    pub fn finish(&mut self) -> Option<String> {
        (!self.buf.is_empty()).then(|| self.take())
    }

    fn take(&mut self) -> String {
        if self.buf.last() == Some(&b'\r') {
            self.buf.pop();
        }
        let line = String::from_utf8_lossy(&self.buf).into_owned();
        self.buf.clear();
        line
    }
}

/// The runs, by handle. Handles start at 1 and are never 0 nor given twice.
pub struct Registry<T> {
    last: i64,
    entries: Vec<(i64, T)>,
}

impl<T> Registry<T> {
    pub const fn new() -> Registry<T> {
        Registry {
            last: 0,
            entries: Vec::new(),
        }
    }

    /// A handle that was never given, without an entry.
    pub fn reserve(&mut self) -> i64 {
        self.last = self.last.checked_add(1).unwrap_or(1);
        self.last
    }

    pub fn insert(&mut self, value: T) -> i64 {
        let id = self.reserve();
        self.entries.push((id, value));
        id
    }

    pub fn get(&self, id: i64) -> Option<&T> {
        self.entries.iter().find(|(i, _)| *i == id).map(|(_, v)| v)
    }

    pub fn remove(&mut self, id: i64) -> Option<T> {
        let at = self.entries.iter().position(|(i, _)| *i == id)?;
        Some(self.entries.swap_remove(at).1)
    }
}

/// The states of the listener's `onState`, by their number in the contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Connecting = 1,
    Connected = 2,
    Reconnecting = 3,
    Ended = 4,
}

/// Which state the listener was last told, so that it hears each change in
/// order: CONNECTING first, RECONNECTING only after CONNECTED, ENDED exactly
/// once and last. Nothing at all is called after ENDED.
#[derive(Debug, Default)]
pub struct Gate {
    shown: Option<State>,
    relayed: bool,
}

impl Gate {
    pub const fn new() -> Gate {
        Gate {
            shown: None,
            relayed: false,
        }
    }

    /// Whether the listener may still be called.
    pub fn open(&self) -> bool {
        self.shown != Some(State::Ended)
    }

    pub fn connecting(&mut self) -> bool {
        self.show(self.shown.is_none(), State::Connecting)
    }

    pub fn connected(&mut self, relayed: bool) -> bool {
        let shown = self.show(self.open(), State::Connected);
        if shown {
            self.relayed = relayed;
        }
        shown
    }

    pub fn reconnecting(&mut self) -> bool {
        self.show(self.shown == Some(State::Connected), State::Reconnecting)
    }

    /// The session turned out to be alive after RECONNECTING was shown:
    /// whether it goes through the relay, to show CONNECTED again.
    pub fn heal(&mut self) -> Option<bool> {
        self.show(self.shown == Some(State::Reconnecting), State::Connected)
            .then_some(self.relayed)
    }

    pub fn ended(&mut self) -> bool {
        self.show(self.open(), State::Ended)
    }

    fn show(&mut self, allowed: bool, state: State) -> bool {
        if allowed {
            self.shown = Some(state);
        }
        allowed
    }
}

/// The network thread has not been heard from in `threshold_ms`: it is
/// between sessions, waiting to connect again. While a session runs it is
/// heard from at least every 20 ms.
pub fn stalled(now_ms: u64, beat_ms: u64, threshold_ms: u64) -> bool {
    now_ms.saturating_sub(beat_ms) >= threshold_ms
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up key and documentation addresses only.
    fn made_up(addrs: &[&str]) -> Pairing {
        Pairing {
            key: Key::from_bytes([7; 32]),
            addrs: addrs.iter().map(|a| a.to_string()).collect(),
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir()
                .join(format!("hyperspace-android-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_saved_pairing_reads_back_and_is_forgotten() {
        let dir = TempDir::new("save");
        assert!(!pairing_saved(&dir.0), "no folder yet");
        let pairing = made_up(&["192.0.2.1/45800"]);
        assert_eq!(
            save_pairing(&dir.0, &format!("  {}\n", pairing.encode())),
            Ok(())
        );
        assert!(pairing_saved(&dir.0));
        let back = Pairing::load(&host_path(&dir.0)).unwrap();
        assert!(back.key == pairing.key);
        assert_eq!(back.addrs, pairing.addrs);
        std::fs::write(relay_path(&dir.0), "off\n").unwrap();
        forget_pairing(&dir.0).unwrap();
        assert!(!pairing_saved(&dir.0));
        assert!(!relay_path(&dir.0).exists());
        // Forgetting twice is fine.
        forget_pairing(&dir.0).unwrap();
    }

    #[test]
    fn a_bad_pairing_string_is_refused_without_being_quoted() {
        let dir = TempDir::new("refuse");
        let good = made_up(&["192.0.2.1/45800"]).encode();
        let typed = [
            String::new(),
            "hello there".to_string(),
            "hs1.not-a-key.192.0.2.1/45800".to_string(),
            good.replacen("hs1.", "hs2.", 1),
            good[..good.len() / 2].to_string(),
        ];
        for text in &typed {
            let err = save_pairing(&dir.0, text).unwrap_err();
            assert!([NOT_A_PAIRING, INVALID_PAIRING].contains(&err), "{err}");
            if !text.is_empty() {
                assert!(
                    !err.contains(text.as_str()),
                    "the answer quotes what was typed"
                );
            }
            assert!(!pairing_saved(&dir.0));
        }
        assert!(!dir.0.exists(), "nothing written for a refused string");
    }

    #[test]
    fn a_folder_that_cannot_be_made_is_a_plain_sentence() {
        let dir = TempDir::new("blocked");
        std::fs::write(&dir.0, "a file where the folder should be").unwrap();
        let err = save_pairing(&dir.0, &made_up(&["192.0.2.1"]).encode()).unwrap_err();
        assert_eq!(err, CANNOT_SAVE);
        let _ = std::fs::remove_file(&dir.0);
    }

    #[test]
    fn options_have_the_documented_defaults() {
        assert_eq!(fps(0), 60);
        assert_eq!(fps(-5), 60);
        assert_eq!(fps(30), 30);
        assert_eq!(fps(1_000_000), u16::MAX);
        assert_eq!(bitrate_kbps(0), 0);
        assert_eq!(bitrate_kbps(-1), 0);
        assert_eq!(bitrate_kbps(20_000), 20_000);
    }

    #[test]
    fn candidates_skip_the_relay_and_repeats() {
        let mut pairing = made_up(&[
            "192.0.2.1",
            &format!("192.0.2.1/{DEFAULT_PORT}"),
            "192.0.2.2/5000",
        ]);
        pairing.set_relay(Some("wss://192.0.2.7/relay")).unwrap();
        let want: Vec<SocketAddr> = [
            format!("192.0.2.1:{DEFAULT_PORT}"),
            "192.0.2.2:5000".to_string(),
        ]
        .iter()
        .map(|a| a.parse().unwrap())
        .collect();
        assert_eq!(candidates(&pairing), want);
    }

    #[test]
    fn remembered_addresses_keep_the_pairings_relay() {
        let key = Key::from_bytes([7; 32]);
        let learned = vec!["192.0.2.9/45800".to_string()];
        let p = remembered(&key, &learned, Some("wss://192.0.2.7/relay"));
        assert_eq!(p.addresses().collect::<Vec<_>>(), vec!["192.0.2.9/45800"]);
        assert_eq!(p.relay().as_deref(), Some("wss://192.0.2.7/relay"));
        let p = remembered(&key, &learned, None);
        assert_eq!(p.relay(), None);
        assert_eq!(p.addrs, learned);
    }

    #[test]
    fn input_values_are_held_to_their_range() {
        assert_eq!(abs_coord(-1), 0);
        assert_eq!(abs_coord(32768), 32768);
        assert_eq!(abs_coord(70_000), 65535);
        assert_eq!(rel_amount(-40_000), i16::MIN);
        assert_eq!(rel_amount(40_000), i16::MAX);
        assert_eq!(rel_amount(-120), -120);
    }

    #[test]
    fn lines_are_cut_at_their_end() {
        let mut s = LineSplitter::default();
        assert_eq!(s.push(b"[   1.000] one\n[   1.0"), vec!["[   1.000] one"]);
        assert_eq!(s.push(b"01] two\r\nthree"), vec!["[   1.001] two"]);
        assert_eq!(s.finish().as_deref(), Some("three"));
        assert_eq!(s.finish(), None);
        assert_eq!(s.push(b"\n\n"), vec!["", ""]);
        assert_eq!(s.push(b"caf\xc3"), Vec::<String>::new());
        assert_eq!(s.push(b"\xa9 \xff\n"), vec!["caf\u{e9} \u{fffd}"]);
    }

    #[test]
    fn a_very_long_line_comes_in_pieces() {
        let mut s = LineSplitter::default();
        let long = vec![b'x'; MAX_LINE * 2 + 10];
        let lines = s.push(&long);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l.len() == MAX_LINE));
        assert_eq!(s.push(b"\n"), vec!["x".repeat(10)]);
    }

    #[test]
    fn handles_start_at_1_and_are_never_given_twice() {
        let mut r = Registry::new();
        let a = r.insert("a");
        let b = r.reserve();
        let c = r.insert("c");
        assert_eq!((a, b, c), (1, 2, 3));
        assert_eq!(r.get(a), Some(&"a"));
        assert_eq!(r.get(b), None);
        assert_eq!(r.get(0), None);
        assert_eq!(r.remove(a), Some("a"));
        assert_eq!(r.remove(a), None);
        assert_eq!(r.get(a), None);
        assert_eq!(r.get(c), Some(&"c"));
        assert_eq!(r.insert("d"), 4);
    }

    #[test]
    fn states_come_in_order_and_ended_is_last() {
        let mut g = Gate::new();
        assert!(!g.reconnecting(), "nothing to reconnect yet");
        assert!(g.connecting());
        assert!(!g.connecting(), "once");
        assert_eq!(g.heal(), None);
        assert!(g.connected(true));
        assert!(!g.connecting());
        assert!(g.reconnecting());
        assert!(!g.reconnecting(), "once per loss");
        assert_eq!(g.heal(), Some(true));
        assert_eq!(g.heal(), None);
        assert!(g.reconnecting());
        assert!(g.connected(false));
        assert!(g.open());
        assert!(g.ended());
        assert!(!g.open());
        assert!(!g.ended(), "exactly once");
        assert!(!g.connected(false));
        assert!(!g.reconnecting());
        assert!(!g.connecting());
        assert_eq!(g.heal(), None);
    }

    #[test]
    fn a_run_stopped_before_connecting_still_ends() {
        let mut g = Gate::new();
        assert!(g.ended());
        assert!(!g.connecting());
    }

    #[test]
    fn a_quiet_network_thread_is_stalled_after_the_threshold() {
        assert!(!stalled(1000, 900, 300));
        assert!(stalled(1300, 1000, 300));
        assert!(!stalled(900, 1000, 300), "a beat after now is not a stall");
    }

    #[test]
    fn connected_details_name_no_address() {
        assert_eq!(connected_detail(false), "direct");
        assert_eq!(connected_detail(true), "through the relay");
    }

    #[test]
    fn a_keyframe_is_asked_for_at_most_twice_a_second() {
        let mut k = KeyframeLimiter::new();
        assert!(k.answer(true, 0), "a decoded frame asks nothing");
        assert!(!k.answer(false, 1000), "the first failure asks");
        assert!(k.answer(false, 1001), "held back");
        assert!(k.answer(false, 1499), "held back");
        assert!(k.answer(true, 1600));
        assert!(!k.answer(false, 1600), "500 ms or more after the last ask");
        assert!(
            k.answer(false, 2099),
            "the window starts at the last ask passed on"
        );
        assert!(!k.answer(false, 2100));
        assert!(k.answer(false, 50), "a clock going back holds back");
    }

    #[test]
    fn a_forgotten_pairing_is_not_written_back() {
        let dir = TempDir::new("remember");
        let pairing = made_up(&["192.0.2.1/45800"]);
        save_pairing(&dir.0, &pairing.encode()).unwrap();
        let learned = remembered(&pairing.key, &["192.0.2.9/45800".to_string()], None);
        assert!(save_remembered(&dir.0, &learned).unwrap());
        let host = host_path(&dir.0);
        assert_eq!(Pairing::load(&host).unwrap().addrs, learned.addrs);
        assert!(!remember_tmp(&host).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&host).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        forget_pairing(&dir.0).unwrap();
        assert!(!save_remembered(&dir.0, &learned).unwrap());
        assert!(!pairing_saved(&dir.0), "the forgotten pairing came back");
        assert!(std::fs::read_dir(&dir.0).unwrap().next().is_none());
    }

    #[test]
    fn remembering_has_its_own_temporary_file_and_forget_removes_it() {
        let dir = TempDir::new("leftover");
        let host = host_path(&dir.0);
        assert_ne!(remember_tmp(&host), host.with_extension("tmp"));
        save_pairing(&dir.0, &made_up(&["192.0.2.1"]).encode()).unwrap();
        std::fs::write(remember_tmp(&host), "half a save").unwrap();
        std::fs::write(host.with_extension("tmp"), "half a save").unwrap();
        forget_pairing(&dir.0).unwrap();
        assert!(std::fs::read_dir(&dir.0).unwrap().next().is_none());
    }
}
