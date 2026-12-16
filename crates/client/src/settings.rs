//! The window client's remembered settings: `settings.txt` in the config
//! folder, next to the remembered host. One `key = value` per line. Only the
//! menu writes it, and only the keys it changed: lines it does not know are
//! kept as they are. An option on the command line wins for that run and
//! leaves the file alone. With no file, every setting is the client's
//! default, so the sessions are the same as without the menu.

use crate::keymap::Mode;
use hyperspace_proto::{log, wire, Codec};
use std::collections::VecDeque;
use std::path::PathBuf;

pub const FILE_NAME: &str = "settings.txt";

/// The first line of a file the menu creates.
const HEADER: &str = "# hyperspace-client settings, written by the menu (Ctrl+Option+Cmd+M).\n";

/// What calls the menu up, besides Ctrl+Option+Cmd+M which always does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    /// Escape twice in quick succession.
    DoubleEscape,
    /// Ctrl+Option+Cmd+M only.
    Off,
}

/// A remembered setting, by its name in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Bitrate,
    Fps,
    Codec,
    Keys,
    Clipboard,
    Fullscreen,
    TitleStats,
    MenuShortcut,
    MenuPosition,
}

impl Key {
    pub const ALL: [Key; 9] = [
        Key::Bitrate,
        Key::Fps,
        Key::Codec,
        Key::Keys,
        Key::Clipboard,
        Key::Fullscreen,
        Key::TitleStats,
        Key::MenuShortcut,
        Key::MenuPosition,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Key::Bitrate => "bitrate",
            Key::Fps => "fps",
            Key::Codec => "codec",
            Key::Keys => "keys",
            Key::Clipboard => "clipboard",
            Key::Fullscreen => "fullscreen",
            Key::TitleStats => "title_stats",
            Key::MenuShortcut => "menu_shortcut",
            Key::MenuPosition => "menu_position",
        }
    }

    /// Part of the session: in use, and saved, only once the PC takes it.
    pub fn in_session(self) -> bool {
        matches!(self, Key::Bitrate | Key::Fps | Key::Codec | Key::Clipboard)
    }
}

/// The remembered settings. The defaults are the client's behaviour without
/// a settings file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prefs {
    /// Kbit/s; 0: the host picks.
    pub bitrate_kbps: u32,
    /// 0: the display's refresh rate.
    pub fps: u16,
    /// The codecs offered to the host (a wire mask).
    pub codecs: u8,
    pub key_mode: Mode,
    pub clipboard: bool,
    pub fullscreen: bool,
    /// The statistics in the title bar.
    pub title_stats: bool,
    pub shortcut: Shortcut,
    /// Where the menu sits: fractions (0 to 1) of the room the window leaves
    /// it, across and down.
    pub position: (f32, f32),
}

impl Default for Prefs {
    fn default() -> Prefs {
        Prefs {
            bitrate_kbps: 0,
            fps: 0,
            codecs: wire::CODEC_MASK_ALL,
            key_mode: Mode::CmdAsWin,
            clipboard: true,
            fullscreen: false,
            title_stats: true,
            shortcut: Shortcut::DoubleEscape,
            position: (0.5, 0.0),
        }
    }
}

fn on_off(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}

/// Kbit/s as Mbit/s, with no trailing zeros: 20000 is "20", 12500 "12.5".
pub fn mbit_text(kbps: u32) -> String {
    if kbps.is_multiple_of(1000) {
        (kbps / 1000).to_string()
    } else {
        format!("{}", kbps as f64 / 1000.0)
    }
}

/// The name of a codec mask; the mask of a name.
pub fn codec_name(mask: u8) -> &'static str {
    if mask == Codec::Hevc.mask() {
        "hevc"
    } else if mask == Codec::H264.mask() {
        "h264"
    } else {
        "auto"
    }
}

fn codec_mask(name: &str) -> Option<u8> {
    match name {
        "auto" => Some(wire::CODEC_MASK_ALL),
        "hevc" | "h265" => Some(Codec::Hevc.mask()),
        "h264" | "avc" => Some(Codec::H264.mask()),
        _ => None,
    }
}

impl Prefs {
    /// Takes one setting from `from`.
    pub fn set_from(&mut self, from: &Prefs, key: Key) {
        match key {
            Key::Bitrate => self.bitrate_kbps = from.bitrate_kbps,
            Key::Fps => self.fps = from.fps,
            Key::Codec => self.codecs = from.codecs,
            Key::Keys => self.key_mode = from.key_mode,
            Key::Clipboard => self.clipboard = from.clipboard,
            Key::Fullscreen => self.fullscreen = from.fullscreen,
            Key::TitleStats => self.title_stats = from.title_stats,
            Key::MenuShortcut => self.shortcut = from.shortcut,
            Key::MenuPosition => self.position = from.position,
        }
    }

    /// These settings with those the hello carries taken from `from`.
    pub fn with_session_of(mut self, from: &Prefs) -> Prefs {
        for key in Key::ALL.into_iter().filter(|k| k.in_session()) {
            self.set_from(from, key);
        }
        self
    }

    /// A setting as the file writes it.
    pub fn value(&self, key: Key) -> String {
        match key {
            Key::Bitrate if self.bitrate_kbps == 0 => "auto".into(),
            Key::Bitrate => mbit_text(self.bitrate_kbps),
            Key::Fps if self.fps == 0 => "display".into(),
            Key::Fps => self.fps.to_string(),
            Key::Codec => codec_name(self.codecs).into(),
            Key::Keys => match self.key_mode {
                Mode::CmdAsWin => "win",
                Mode::CmdAsCtrl => "ctrl",
                Mode::CmdAsAlt => "alt",
            }
            .into(),
            Key::Clipboard => on_off(self.clipboard).into(),
            Key::Fullscreen => on_off(self.fullscreen).into(),
            Key::TitleStats => on_off(self.title_stats).into(),
            Key::MenuShortcut => match self.shortcut {
                Shortcut::DoubleEscape => "double-escape",
                Shortcut::Off => "off",
            }
            .into(),
            Key::MenuPosition => format!("{:.3} {:.3}", self.position.0, self.position.1),
        }
    }

    /// Takes a setting from the file; None leaves it as it was.
    fn read(&mut self, key: Key, v: &str) -> Option<()> {
        let on = || match v {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        };
        match key {
            Key::Bitrate if v == "auto" => self.bitrate_kbps = 0,
            Key::Bitrate => {
                // The range --bitrate takes.
                let m: f64 = v.parse().ok().filter(|m| (0.1..=1000.0).contains(m))?;
                self.bitrate_kbps = (m * 1000.0).round() as u32;
            }
            Key::Fps if v == "display" => self.fps = 0,
            Key::Fps => self.fps = v.parse().ok().filter(|f| (1..=480).contains(f))?,
            Key::Codec => self.codecs = codec_mask(v)?,
            Key::Keys => {
                self.key_mode = match v {
                    "win" => Mode::CmdAsWin,
                    "ctrl" => Mode::CmdAsCtrl,
                    "alt" => Mode::CmdAsAlt,
                    _ => return None,
                }
            }
            Key::Clipboard => self.clipboard = on()?,
            Key::Fullscreen => self.fullscreen = on()?,
            Key::TitleStats => self.title_stats = on()?,
            Key::MenuShortcut => {
                self.shortcut = match v {
                    "double-escape" => Shortcut::DoubleEscape,
                    "off" => Shortcut::Off,
                    _ => return None,
                }
            }
            Key::MenuPosition => {
                let mut it = v.split_whitespace().map(|f| f.parse::<f32>().ok().filter(|f| (0.0..=1.0).contains(f)));
                let (x, y) = (it.next()??, it.next()??);
                if it.next().is_some() {
                    return None;
                }
                self.position = (x, y);
            }
        }
        Some(())
    }
}

/// A line's key and value, if it has the `key = value` form.
fn entry(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.starts_with('#') {
        return None;
    }
    let (k, v) = line.split_once('=')?;
    Some((k.trim(), v.trim()))
}

fn known(name: &str) -> Option<Key> {
    Key::ALL.into_iter().find(|k| k.name() == name)
}

/// The settings in a file's text, and the keys whose value was not
/// understood (they keep their default; the last good line of a key wins).
pub fn parse(text: &str) -> (Prefs, Vec<&'static str>) {
    let mut p = Prefs::default();
    let mut bad = Vec::new();
    for (k, v) in text.lines().filter_map(entry) {
        if let Some(key) = known(k) {
            if p.read(key, v).is_none() && !bad.contains(&key.name()) {
                bad.push(key.name());
            }
        }
    }
    (p, bad)
}

/// The file's text with these keys set to their values in `p`. A key's
/// first line is replaced and its later ones dropped; a key not in the file
/// is added at the end. Every other line stays as it is.
pub fn rewrite(text: &str, p: &Prefs, keys: &[Key]) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    if text.trim().is_empty() {
        out.push_str(HEADER);
    }
    let mut done: Vec<Key> = Vec::new();
    let mut put = |out: &mut String, key: Key| {
        if !done.contains(&key) {
            done.push(key);
            out.push_str(&format!("{} = {}\n", key.name(), p.value(key)));
        }
    };
    for line in text.lines() {
        match entry(line).and_then(|(k, _)| known(k)).filter(|k| keys.contains(k)) {
            Some(key) => put(&mut out, key),
            None if text.trim().is_empty() => {}
            None => {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    for &key in keys {
        put(&mut out, key);
    }
    out
}

/// The settings file.
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(path: PathBuf) -> Store {
        Store { path }
    }

    fn text(&self) -> std::io::Result<String> {
        match std::fs::read(&self.path) {
            Ok(b) => Ok(String::from_utf8_lossy(&b).into_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(e),
        }
    }

    /// The saved settings; the defaults when there is no file. A value that
    /// cannot be read is skipped, naming only its key.
    pub fn load(&self) -> Prefs {
        match self.text() {
            Ok(text) => {
                let (p, bad) = parse(&text);
                for key in bad {
                    log!("settings: ignoring the value of '{key}' in {}", self.path.display());
                }
                p
            }
            Err(e) => {
                log!("settings: cannot read {}: {e}", self.path.display());
                Prefs::default()
            }
        }
    }

    /// Saves these keys of `p`; the file's other lines stay as they are. The
    /// new file replaces the old one whole (written aside, then renamed).
    pub fn save(&self, p: &Prefs, keys: &[Key]) -> Result<(), String> {
        let fail = |e: std::io::Error| format!("cannot save {}: {e}", self.path.display());
        let text = rewrite(&self.text().map_err(fail)?, p, keys);
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(fail)?;
        }
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, text).map_err(fail)?;
        std::fs::rename(&tmp, &self.path).map_err(fail)
    }
}

/// The settings an option on the command line gave: they win for that run,
/// and the menu does not change them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pinned(Vec<(Key, &'static str)>);

impl Pinned {
    pub fn pin(&mut self, key: Key, option: &'static str) {
        self.0.retain(|(k, _)| *k != key);
        self.0.push((key, option));
    }

    /// The option that set this key for the run, if one did.
    pub fn by(&self, key: Key) -> Option<&'static str> {
        self.0.iter().find(|(k, _)| *k == key).map(|(_, o)| *o)
    }
}

/// The session's settings the menu sent and the session has not taken yet,
/// in the order sent. Only what the session takes is saved: a change the PC
/// refuses goes back, and never reaches the file.
pub struct Unconfirmed {
    /// The settings in use.
    confirmed: Prefs,
    /// Each change sent, with the menu's settings when it went.
    sent: VecDeque<(Key, Prefs)>,
}

impl Unconfirmed {
    pub fn new(in_use: Prefs) -> Unconfirmed {
        Unconfirmed { confirmed: in_use, sent: VecDeque::new() }
    }

    /// The settings in use: what to save, and what a refused change goes
    /// back to.
    pub fn confirmed(&self) -> &Prefs {
        &self.confirmed
    }

    /// A change of `key` went to the session; `menu` is the menu's settings.
    pub fn sent(&mut self, key: Key, menu: &Prefs) {
        self.sent.push_back((key, *menu));
    }

    /// A change of `key` the session did not need (it runs that way already).
    /// With a change of the same key still on its way, this one rides with
    /// it and false is returned; otherwise it is in use now: true, save it.
    pub fn unsent(&mut self, key: Key, menu: &Prefs) -> bool {
        match self.sent.iter_mut().rev().find(|(k, _)| *k == key) {
            Some((_, p)) => {
                p.set_from(menu, key);
                false
            }
            None => {
                self.confirmed.set_from(menu, key);
                true
            }
        }
    }

    /// The next `n` changes sent are in use: the keys to save.
    pub fn applied(&mut self, n: usize) -> Vec<Key> {
        let mut keys = Vec::new();
        for (key, p) in self.take(n) {
            self.confirmed.set_from(&p, key);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    }

    /// The next `n` changes sent were refused: the keys the menu puts back to
    /// [`confirmed`](Self::confirmed). A key changed again since keeps its
    /// newer value, still on its way.
    pub fn refused(&mut self, n: usize) -> Vec<Key> {
        let mut keys = Vec::new();
        for (key, _) in self.take(n) {
            if !keys.contains(&key) && self.sent.iter().all(|(k, _)| *k != key) {
                keys.push(key);
            }
        }
        keys
    }

    fn take(&mut self, n: usize) -> Vec<(Key, Prefs)> {
        self.sent.drain(..n.min(self.sent.len())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_file_is_the_defaults() {
        assert_eq!(parse(""), (Prefs::default(), vec![]));
        let p = Prefs::default();
        assert_eq!((p.bitrate_kbps, p.fps, p.codecs, p.key_mode), (0, 0, wire::CODEC_MASK_ALL, Mode::CmdAsWin));
        assert!(p.clipboard && !p.fullscreen && p.title_stats);
        assert_eq!(p.shortcut, Shortcut::DoubleEscape);
    }

    #[test]
    fn a_launch_without_the_saved_settings_keeps_those_the_hello_does_not_carry() {
        let saved = Prefs {
            bitrate_kbps: 12_500,
            fps: 120,
            codecs: Codec::Hevc.mask(),
            key_mode: Mode::CmdAsAlt,
            clipboard: false,
            fullscreen: true,
            title_stats: false,
            shortcut: Shortcut::Off,
            position: (0.25, 1.0),
        };
        let d = Prefs::default();
        let p = saved.with_session_of(&d);
        assert_eq!((p.bitrate_kbps, p.fps, p.codecs, p.clipboard), (d.bitrate_kbps, d.fps, d.codecs, d.clipboard));
        assert_eq!(Prefs { bitrate_kbps: 12_500, fps: 120, codecs: Codec::Hevc.mask(), clipboard: false, ..p }, saved);
    }

    #[test]
    fn every_key_reads_back_what_it_writes() {
        let p = Prefs {
            bitrate_kbps: 12_500,
            fps: 120,
            codecs: Codec::H264.mask(),
            key_mode: Mode::CmdAsAlt,
            clipboard: false,
            fullscreen: true,
            title_stats: false,
            shortcut: Shortcut::Off,
            position: (0.25, 1.0),
        };
        let text = rewrite("", &p, &Key::ALL);
        assert!(text.starts_with('#'));
        assert_eq!(parse(&text), (p, vec![]));
        // The defaults too.
        let d = Prefs::default();
        assert_eq!(parse(&rewrite("", &d, &Key::ALL)), (d, vec![]));
        for (key, value) in Key::ALL.iter().zip([
            "12.5",
            "120",
            "h264",
            "alt",
            "off",
            "on",
            "off",
            "off",
            "0.250 1.000",
        ]) {
            assert_eq!(p.value(*key), value, "{key:?}");
        }
    }

    #[test]
    fn values_are_read_as_the_options_take_them() {
        let one = |line: &str| parse(line);
        assert_eq!(one("bitrate = 20").0.bitrate_kbps, 20_000);
        assert_eq!(one("bitrate=0.1").0.bitrate_kbps, 100);
        assert_eq!(one("  bitrate =  1000  ").0.bitrate_kbps, 1_000_000);
        assert_eq!(one("bitrate = auto").0.bitrate_kbps, 0);
        assert_eq!(one("fps = 1").0.fps, 1);
        assert_eq!(one("fps = 480").0.fps, 480);
        assert_eq!(one("fps = display").0.fps, 0);
        assert_eq!(one("codec = hevc").0.codecs, Codec::Hevc.mask());
        assert_eq!(one("codec = avc").0.codecs, Codec::H264.mask());
        assert_eq!(one("codec = auto").0.codecs, wire::CODEC_MASK_ALL);
        assert_eq!(one("keys = ctrl").0.key_mode, Mode::CmdAsCtrl);
        assert_eq!(one("menu_shortcut = off").0.shortcut, Shortcut::Off);
        assert_eq!(one("menu_position = 0 0.5").0.position, (0.0, 0.5));
    }

    #[test]
    fn a_bad_value_is_skipped_and_named_by_its_key_only() {
        for line in [
            "bitrate = 0.05",
            "bitrate = 1001",
            "bitrate = fast",
            "bitrate =",
            "fps = 0",
            "fps = 481",
            "fps = -60",
            "codec = vp9",
            "keys = cmd",
            "clipboard = yes",
            "fullscreen = 1",
            "title_stats = ON",
            "menu_shortcut = escape",
            "menu_position = 0.5",
            "menu_position = 0.5 0.5 0.5",
            "menu_position = 1.5 0",
            "menu_position = 0 NaN",
        ] {
            let (p, bad) = parse(line);
            assert_eq!(p, Prefs::default(), "{line}");
            let key = line.split('=').next().unwrap().trim();
            assert_eq!(bad, [key], "{line}");
        }
        // A bad line does not undo a good one before it; the last good line wins.
        let (p, bad) = parse("fps = 30\nfps = fast\nbitrate = 5\nbitrate = 40\n");
        assert_eq!((p.fps, p.bitrate_kbps), (30, 40_000));
        assert_eq!(bad, ["fps"]);
        // Each bad key is named once.
        assert_eq!(parse("fps = a\nfps = b\n").1, ["fps"]);
    }

    #[test]
    fn unknown_lines_and_comments_are_ignored_and_kept() {
        let text = "# mine\nmicrophone = on\nfuture_thing: 3\n\nfps = 30\n#fps = 120\n";
        let (p, bad) = parse(text);
        assert_eq!(p.fps, 30);
        assert!(bad.is_empty());
        let p = Prefs { fps: 60, bitrate_kbps: 40_000, ..Prefs::default() };
        assert_eq!(
            rewrite(text, &p, &[Key::Fps, Key::Bitrate]),
            "# mine\nmicrophone = on\nfuture_thing: 3\n\nfps = 60\n#fps = 120\nbitrate = 40\n"
        );
    }

    #[test]
    fn only_the_changed_keys_are_written() {
        // The file says fps 30; the run's settings say 120 (from --fps, say).
        // Saving the bitrate leaves the file's fps alone.
        let p = Prefs { fps: 120, bitrate_kbps: 5_000, ..Prefs::default() };
        assert_eq!(rewrite("fps = 30\n", &p, &[Key::Bitrate]), "fps = 30\nbitrate = 5\n");
        // A key given twice: the first line is replaced, the later ones dropped.
        assert_eq!(rewrite("fps=30\ncodec = h264\nfps = 50\n", &p, &[Key::Fps]), "fps = 120\ncodec = h264\n");
        // No keys: the text is unchanged (a last line without its newline gets one).
        assert_eq!(rewrite("codec = hevc", &p, &[]), "codec = hevc\n");
    }

    #[test]
    fn mbit_text_drops_trailing_zeros() {
        assert_eq!(mbit_text(5_000), "5");
        assert_eq!(mbit_text(80_000), "80");
        assert_eq!(mbit_text(12_500), "12.5");
        assert_eq!(mbit_text(100), "0.1");
    }

    #[test]
    fn pinned_settings_name_their_option() {
        let mut pins = Pinned::default();
        assert_eq!(pins.by(Key::Fps), None);
        pins.pin(Key::Fps, "--fps");
        pins.pin(Key::Keys, "--cmd-as-ctrl");
        pins.pin(Key::Keys, "--cmd-as-alt");
        assert_eq!(pins.by(Key::Fps), Some("--fps"));
        assert_eq!(pins.by(Key::Keys), Some("--cmd-as-alt"));
        assert_eq!(pins.by(Key::Bitrate), None);
    }

    fn scratch(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("hyperspace-settings-{name}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn the_store_saves_beside_the_other_files_and_reads_back() {
        let dir = scratch("store");
        let store = Store::new(dir.join(FILE_NAME));
        // No folder, no file: the defaults, and nothing is created.
        assert_eq!(store.load(), Prefs::default());
        assert!(!dir.exists());
        let p = Prefs { codecs: Codec::Hevc.mask(), clipboard: false, ..Prefs::default() };
        store.save(&p, &[Key::Codec]).unwrap();
        assert_eq!(store.load(), Prefs { codecs: Codec::Hevc.mask(), ..Prefs::default() });
        store.save(&p, &[Key::Clipboard]).unwrap();
        assert_eq!(store.load(), p);
        let names: Vec<String> =
            std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, [FILE_NAME]);
        // A file that is not text: what can be read is, and saving replaces it.
        std::fs::write(dir.join(FILE_NAME), b"fps = 50\n\xff\xfe\n").unwrap();
        assert_eq!(store.load().fps, 50);
        store.save(&p, &[Key::Fps]).unwrap();
        assert_eq!(store.load().fps, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_setting_copies_over_and_only_it() {
        let from = Prefs {
            bitrate_kbps: 12_500,
            fps: 120,
            codecs: Codec::H264.mask(),
            key_mode: Mode::CmdAsAlt,
            clipboard: false,
            fullscreen: true,
            title_stats: false,
            shortcut: Shortcut::Off,
            position: (0.25, 0.75),
        };
        for key in Key::ALL {
            let mut p = Prefs::default();
            p.set_from(&from, key);
            for other in Key::ALL {
                let want = if other == key { &from } else { &Prefs::default() };
                assert_eq!(p.value(other), want.value(other), "{} from {}", other.name(), key.name());
            }
        }
        let session: Vec<Key> = Key::ALL.into_iter().filter(|k| k.in_session()).collect();
        assert_eq!(session, [Key::Bitrate, Key::Fps, Key::Codec, Key::Clipboard]);
    }

    #[test]
    fn a_change_is_saved_once_the_session_takes_it() {
        let mut u = Unconfirmed::new(Prefs::default());
        let h264 = Prefs { codecs: Codec::H264.mask(), ..Prefs::default() };
        u.sent(Key::Codec, &h264);
        let both = Prefs { fps: 30, ..h264 };
        u.sent(Key::Fps, &both);
        // Nothing in use yet.
        assert_eq!(*u.confirmed(), Prefs::default());
        assert_eq!(u.applied(1), [Key::Codec]);
        assert_eq!(*u.confirmed(), h264);
        assert_eq!(u.applied(1), [Key::Fps]);
        assert_eq!(*u.confirmed(), both);
        // Nothing more on its way.
        assert!(u.applied(1).is_empty());
        assert!(u.refused(1).is_empty());
    }

    #[test]
    fn a_refused_change_goes_back_unless_changed_again() {
        let mut u = Unconfirmed::new(Prefs::default());
        let h264 = Prefs { codecs: Codec::H264.mask(), ..Prefs::default() };
        let hevc = Prefs { codecs: Codec::Hevc.mask(), ..Prefs::default() };
        u.sent(Key::Codec, &h264);
        u.sent(Key::Clipboard, &Prefs { clipboard: false, ..h264 });
        u.sent(Key::Codec, &hevc);
        // The first two were refused: the clipboard goes back, the codec
        // waits for its newer change.
        assert_eq!(u.refused(2), [Key::Clipboard]);
        assert_eq!(*u.confirmed(), Prefs::default());
        assert_eq!(u.applied(1), [Key::Codec]);
        assert_eq!(u.confirmed().codecs, Codec::Hevc.mask());
        // The same key twice in one refusal: named once.
        u.sent(Key::Fps, &Prefs { fps: 30, ..hevc });
        u.sent(Key::Fps, &Prefs { fps: 60, ..hevc });
        assert_eq!(u.refused(2), [Key::Fps]);
        assert_eq!(u.confirmed().fps, 0);
    }

    #[test]
    fn a_change_the_session_needs_not_hear_rides_with_one_on_its_way() {
        let mut u = Unconfirmed::new(Prefs::default());
        // Nothing on its way: in use at once.
        assert!(u.unsent(Key::Fps, &Prefs { fps: 60, ..Prefs::default() }));
        assert_eq!(u.confirmed().fps, 60);
        // 30 goes out; back to 60 needs no word of its own, but waits for it.
        u.sent(Key::Fps, &Prefs { fps: 30, ..Prefs::default() });
        u.sent(Key::Fps, &Prefs { fps: 120, ..Prefs::default() });
        assert!(!u.unsent(Key::Fps, &Prefs { fps: 0, ..Prefs::default() }));
        assert_eq!(u.applied(2), [Key::Fps]);
        assert_eq!(u.confirmed().fps, 0);
        // Refused instead, it all goes back.
        u.sent(Key::Fps, &Prefs { fps: 30, ..Prefs::default() });
        assert!(!u.unsent(Key::Fps, &Prefs { fps: 60, ..Prefs::default() }));
        assert_eq!(u.refused(1), [Key::Fps]);
        assert_eq!(u.confirmed().fps, 0);
    }
}
