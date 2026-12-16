//! hyperspace-client: shows a hyperspace host's desktop and forwards input.

mod clipboard;
mod headless;
// The window that reads keys is macOS only; the rest of keymap builds
// everywhere for its tests.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod keymap;
#[cfg(target_os = "macos")]
mod mac;
// The window's menu, apart from AppKit, so its tests run everywhere.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod menu;
// The microphone's way to the host, apart from the macOS capture, so its
// tests run everywhere.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod mic;
mod relay;
mod session;
// The window client reads and writes it; the tests check it everywhere.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod settings;

use hyperspace_proto::pairing::{config_dir, resolve_addr, Pairing};
use hyperspace_proto::secure::Key;
use hyperspace_proto::{wire, Codec, DEFAULT_PORT};
use std::net::SocketAddr;
use std::path::PathBuf;

const HELP: &str = "\
hyperspace-client - low-latency remote desktop client

USAGE:
    hyperspace-client pair <PAIRING-STRING>   Remember a host (once; the host prints the string)
    hyperspace-client [OPTIONS]               Connect to the remembered host (same network or another one)
    hyperspace-client <HOST[:PORT]> [OPTIONS] Connect to the remembered host at this address

OPTIONS:
    --fps <N>             Frame rate to request [default: this display's refresh rate]
    --bitrate <MBIT>      Video bitrate to request [default: host picks from resolution]
    --codec <h264|hevc>   Only accept this codec [default: either, host prefers hevc]
    --packet-size <N>     Largest UDP payload to receive [default: host decides]
    --no-lookup           Only try the addresses already known for the host
    --connect-timeout <S> Give up connecting after S seconds [default: 15]
    --relay <URL|off>     Also connect through this relay (wss://...) when the host's
                          addresses do not answer; remembered. `off`: never [default:
                          the remembered setting, else the relay in the pairing string]
    --relay-check <URL>   Check that this relay can be reached from here, then exit
    --config-dir <DIR>    Where the remembered host is kept
    --fullscreen          Start in fullscreen
    --cmd-as-ctrl         Send the Command keys as Ctrl instead of the Windows keys
    --cmd-as-alt          Send both Command keys as the left Alt key and the Option
                          keys as the Windows keys (not with --cmd-as-ctrl)
    --no-clipboard        Do not share the clipboard with the host
    --stats               Print stream statistics every second
    --headless            No window: receive and validate the stream only
    --frames <N>          Exit after N frames (testing)
    --test-input          Headless: send a few synthetic input events
    --test-keyframes      Headless: request a keyframe every 150 ms
    --mic-tone <HZ>       Headless: send a test tone as the microphone, in bursts
    -h, --help            Show this help
    -V, --version         Show version

SHORTCUTS (macOS window):
    Ctrl+Option+Cmd+Q     Disconnect and quit
    Ctrl+Option+Cmd+F     Toggle fullscreen
    Ctrl+Option+Cmd+S     Toggle the statistics overlay in the title bar
    Ctrl+Option+Cmd+M     Open or close the settings menu
    Escape twice          Show the menu button (both presses still reach the PC)

The macOS window's menu keeps its settings in settings.txt in the config
directory. An option above wins over the saved setting for that run only.
";

#[derive(Clone, Debug)]
pub struct Args {
    pub key: Key,
    /// Addresses to try for the host.
    pub candidates: Vec<SocketAddr>,
    /// Allow looking up the host's current address.
    pub lookup: bool,
    pub connect_timeout: std::time::Duration,
    pub host_name: String,
    /// Where the remembered host is stored.
    pub saved_path: PathBuf,
    /// Where the window client's settings are remembered (see `settings`).
    pub settings_path: PathBuf,
    /// The settings an option gave for this run.
    pub pinned: settings::Pinned,
    /// 0 = auto.
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub codecs: u8,
    pub max_datagram: u16,
    pub fullscreen: bool,
    /// What the Command and Option keys send (--cmd-as-ctrl, --cmd-as-alt).
    pub key_mode: keymap::Mode,
    pub no_clipboard: bool,
    /// The clipboard setting of the menu (on unless turned off there).
    pub clipboard: bool,
    pub stats: bool,
    pub headless: bool,
    pub frames: Option<u64>,
    pub test_input: bool,
    pub test_keyframes: bool,
    pub test_reconnect: bool,
    /// The test paste's variable is set (session::TEST_PASTE_ENV); only a
    /// headless client acts on it.
    pub test_paste: bool,
    /// Headless: the test tone sent as the microphone (--mic-tone), in Hz.
    pub mic_tone: Option<u32>,
    /// The relay to fall back on (canonical address), if any.
    pub relay: Option<String>,
    /// The relay entry of the saved pairing string, kept when it is updated.
    pub pairing_relay: Option<String>,
}

/// The --mic-tone frequency: an audible one, in whole Hz.
fn mic_tone(v: &str) -> Result<u32, String> {
    match v.parse() {
        Ok(hz @ 20..=20_000) => Ok(hz),
        _ => Err("--mic-tone is a frequency in Hz (20 to 20000)".to_string()),
    }
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Option<Args>, String> {
    let mut positional: Vec<String> = Vec::new();
    let mut dir = config_dir();
    let mut a = Args::defaults();
    a.test_paste = std::env::var_os(session::TEST_PASTE_ENV).is_some_and(|v| !v.is_empty());
    let mut relay_arg = relay::RelayArg::Unset;
    let mut relay_check: Option<String> = None;
    while let Some(arg) = args.next() {
        let mut val = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("hyperspace-client {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--fps" => {
                a.fps = val("--fps")?.parse().map_err(|_| "invalid --fps")?;
                if !(1..=480).contains(&a.fps) {
                    return Err("--fps must be 1..=480".into());
                }
                a.pinned.pin(settings::Key::Fps, "--fps");
            }
            "--bitrate" => {
                let m: f64 = val("--bitrate")?.parse().map_err(|_| "invalid --bitrate")?;
                if !(0.1..=1000.0).contains(&m) {
                    return Err("--bitrate is in Mbit/s (0.1 - 1000)".into());
                }
                a.bitrate_kbps = (m * 1000.0) as u32;
                a.pinned.pin(settings::Key::Bitrate, "--bitrate");
            }
            "--codec" => {
                a.codecs = match val("--codec")?.as_str() {
                    "h264" | "avc" => Codec::H264.mask(),
                    "hevc" | "h265" => Codec::Hevc.mask(),
                    other => return Err(format!("unknown codec '{other}'")),
                };
                a.pinned.pin(settings::Key::Codec, "--codec");
            }
            "--packet-size" => {
                let n: usize = val("--packet-size")?.parse().map_err(|_| "invalid --packet-size")?;
                if !(wire::MIN_DATAGRAM..=wire::MAX_DATAGRAM).contains(&n) {
                    return Err(format!("--packet-size must be {}..={}", wire::MIN_DATAGRAM, wire::MAX_DATAGRAM));
                }
                a.max_datagram = n as u16;
            }
            "--no-lookup" => a.lookup = false,
            "--connect-timeout" => {
                let secs: f64 = val("--connect-timeout")?.parse().map_err(|_| "invalid --connect-timeout")?;
                a.connect_timeout = std::time::Duration::from_secs_f64(secs.clamp(0.5, 600.0));
            }
            "--config-dir" => dir = val("--config-dir")?.into(),
            "--fullscreen" => {
                a.fullscreen = true;
                a.pinned.pin(settings::Key::Fullscreen, "--fullscreen");
            }
            "--cmd-as-ctrl" => {
                a.key_mode = a.key_mode.with(keymap::Mode::CmdAsCtrl)?;
                a.pinned.pin(settings::Key::Keys, "--cmd-as-ctrl");
            }
            "--cmd-as-alt" => {
                a.key_mode = a.key_mode.with(keymap::Mode::CmdAsAlt)?;
                a.pinned.pin(settings::Key::Keys, "--cmd-as-alt");
            }
            "--no-clipboard" => {
                a.no_clipboard = true;
                a.pinned.pin(settings::Key::Clipboard, "--no-clipboard");
            }
            "--stats" => a.stats = true,
            "--headless" => a.headless = true,
            "--frames" => a.frames = Some(val("--frames")?.parse().map_err(|_| "invalid --frames")?),
            "--test-input" => a.test_input = true,
            "--test-keyframes" => a.test_keyframes = true,
            "--mic-tone" => a.mic_tone = Some(mic_tone(&val("--mic-tone")?)?),
            // Not in the help: e2e only. Ends the first session 2 s in
            // without a goodbye, so the client connects again (with a relay).
            "--test-reconnect" => a.test_reconnect = true,
            "--relay" => relay_arg = relay::RelayArg::parse(&val("--relay")?)?,
            "--relay-check" => relay_check = Some(val("--relay-check")?),
            s if s.starts_with('-') => return Err(format!("unknown option '{s}' (try --help)")),
            s => positional.push(s.to_string()),
        }
    }
    if let Some(url) = relay_check {
        // Needs no pairing: run it before looking for one.
        match hyperspace_bridge::check(&url) {
            Ok(line) => {
                println!("{line}");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }
    let relay_path = dir.join("relay.txt");
    a.saved_path = dir.join("host.txt");
    a.settings_path = dir.join(settings::FILE_NAME);
    // Whatever is wrong with host.txt, there is no paired host, as before:
    // pairing again writes over it.
    let saved = Pairing::load(&a.saved_path).ok();
    let save = |p: &Pairing| p.save(&a.saved_path).map_err(|e| format!("cannot save to {}: {e}", a.saved_path.display()));

    let pos: Vec<&str> = positional.iter().map(String::as_str).collect();
    let pairing = match pos.as_slice() {
        ["pair", s] => {
            let p = Pairing::parse(s).ok_or("that is not a pairing string (it starts with 'hs1.')")?;
            save(&p)?;
            if relay_arg != relay::RelayArg::Unset {
                relay::setting(&relay_arg, &relay_path, None);
            }
            println!("Paired. Run `hyperspace-client` to connect.");
            return Ok(None);
        }
        ["pair", ..] => return Err("usage: hyperspace-client pair <PAIRING-STRING>".into()),
        [] => saved.ok_or(
            "no host is paired yet.\nRun hyperspace-host on the PC, then: hyperspace-client pair <the string it prints>",
        )?,
        [s] if Pairing::looks_like(s) => {
            let p = Pairing::parse(s).ok_or("invalid pairing string")?;
            save(&p)?;
            p
        }
        [host] => {
            // An explicit address, authenticated with the remembered key
            // (and its relay, if the remembered pairing names one).
            let saved = saved.ok_or("no host is paired yet: run `hyperspace-client pair <PAIRING-STRING>` first")?;
            a.lookup = false;
            let mut p = Pairing { key: saved.key.clone(), addrs: vec![host.to_string()] };
            p.set_relay(saved.relay().as_deref())?;
            p
        }
        _ => return Err("too many arguments (try --help)".into()),
    };
    a.key = pairing.key.clone();
    for entry in pairing.addresses() {
        for addr in resolve_addr(entry, DEFAULT_PORT) {
            if !a.candidates.contains(&addr) {
                a.candidates.push(addr);
            }
        }
    }
    a.pairing_relay = relay::from_pairing(&pairing);
    a.relay = relay::setting(&relay_arg, &relay_path, a.pairing_relay.as_deref());
    if a.candidates.is_empty() && !a.lookup && a.relay.is_none() {
        return Err(format!("cannot resolve '{}'", pairing.addresses().collect::<Vec<_>>().join(", ")));
    }
    a.host_name = pairing.addresses().next().unwrap_or("host").replace('/', ":");
    Ok(Some(a))
}

impl Args {
    /// Before the command line is read.
    fn defaults() -> Args {
        Args {
            key: Key::from_bytes([0; 32]),
            candidates: Vec::new(),
            lookup: true,
            connect_timeout: std::time::Duration::from_secs(15),
            host_name: String::new(),
            saved_path: PathBuf::new(),
            settings_path: PathBuf::new(),
            pinned: settings::Pinned::default(),
            fps: 0,
            bitrate_kbps: 0,
            codecs: wire::CODEC_MASK_ALL,
            max_datagram: 0,
            fullscreen: false,
            key_mode: keymap::Mode::CmdAsWin,
            no_clipboard: false,
            clipboard: true,
            stats: false,
            headless: !cfg!(target_os = "macos"),
            frames: None,
            test_input: false,
            test_keyframes: false,
            test_reconnect: false,
            test_paste: false,
            mic_tone: None,
            relay: None,
            pairing_relay: None,
        }
    }

    pub fn session_options(&self, fps: u16) -> session::Options {
        session::Options {
            key: self.key.clone(),
            candidates: self.candidates.clone(),
            lookup: self.lookup,
            timeout: self.connect_timeout,
            fps,
            bitrate_kbps: self.bitrate_kbps,
            codecs: self.codecs,
            max_datagram: self.max_datagram,
            // Headless only: the Mac app builds its options here too, and
            // must never drop its session for a test.
            cut_first_session: (self.headless && self.test_reconnect)
                .then_some(std::time::Duration::from_secs(2)),
            clipboard: clipboard::chosen(self.no_clipboard, self.clipboard),
            // Headless only too: the Mac app must never press keys on the
            // PC for a test.
            test_paste: self.headless && self.test_paste,
            // The window offers the microphone in every hello: one bit, and
            // the host's welcome says at once whether its menu can send it.
            // Nothing is sent before the switch is on. Headless, only the
            // test tone offers it.
            mic: !self.headless || self.mic_tone.is_some(),
        }
    }

    /// The window client's settings for this run: the remembered ones,
    /// except those an option gave.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn apply(&mut self, p: &settings::Prefs) {
        use settings::Key;
        let free = |key| self.pinned.by(key).is_none();
        let (bitrate, fps, codec, keys, clip, full) =
            (free(Key::Bitrate), free(Key::Fps), free(Key::Codec), free(Key::Keys), free(Key::Clipboard), free(Key::Fullscreen));
        if bitrate {
            self.bitrate_kbps = p.bitrate_kbps;
        }
        if fps {
            self.fps = p.fps;
        }
        if codec {
            self.codecs = p.codecs;
        }
        if keys {
            self.key_mode = p.key_mode;
        }
        if clip {
            self.clipboard = p.clipboard;
        }
        if full {
            self.fullscreen = p.fullscreen;
        }
    }

    /// The settings this run uses, as the menu shows them: those `apply`
    /// set or an option gave, and the saved ones for the rest.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn in_use(&self, saved: &settings::Prefs) -> settings::Prefs {
        settings::Prefs {
            bitrate_kbps: self.bitrate_kbps,
            fps: self.fps,
            codecs: self.codecs,
            key_mode: self.key_mode,
            clipboard: self.clipboard && !self.no_clipboard,
            fullscreen: self.fullscreen,
            ..*saved
        }
    }

    /// The relay link for the sessions, if a relay is set.
    pub fn relay_link(&self) -> Option<relay::Relay> {
        self.relay.clone().map(|url| relay::Relay::new(url, self.key.clone()))
    }

    /// Remember addresses the lookup service returned, so the next connect is direct.
    pub fn remember(&self, conn: &session::Connection) {
        if conn.learned.is_empty() {
            return;
        }
        // The pairing's relay entry stays (the --relay setting has its own file).
        let p = remembered(&self.key, &conn.learned, self.pairing_relay.as_deref());
        if let Err(e) = p.save(&self.saved_path) {
            hyperspace_proto::log!("could not update {}: {e}", self.saved_path.display());
        }
    }
}

/// The pairing to save after a lookup: the addresses it found, and the relay
/// the pairing named, if any.
fn remembered(key: &Key, learned: &[String], relay: Option<&str>) -> Pairing {
    let mut p = Pairing { key: key.clone(), addrs: learned.to_vec() };
    if relay.is_some() {
        if let Err(e) = p.set_relay(relay) {
            hyperspace_proto::log!("not keeping the pairing's relay: {e}");
        }
    }
    p
}

fn main() {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(Some(a)) => a,
        Ok(None) => return,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let code = if args.headless {
        headless::run(&args)
    } else {
        #[cfg(target_os = "macos")]
        {
            mac::run(&args)
        }
        #[cfg(not(target_os = "macos"))]
        {
            unreachable!("headless is forced on this platform")
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reconnect_test_flag_never_reaches_the_window() {
        let mut a = Args::defaults();
        a.test_reconnect = true;
        a.headless = false;
        assert_eq!(a.session_options(60).cut_first_session, None);
        a.headless = true;
        assert_eq!(a.session_options(60).cut_first_session, Some(std::time::Duration::from_secs(2)));
        a.test_reconnect = false;
        assert_eq!(a.session_options(60).cut_first_session, None);
    }

    #[test]
    fn the_test_paste_never_reaches_the_window() {
        let mut a = Args::defaults();
        assert!(!a.session_options(60).test_paste);
        a.test_paste = true;
        a.headless = false;
        assert!(!a.session_options(60).test_paste);
        a.headless = true;
        assert!(a.session_options(60).test_paste);
    }

    /// The window offers the microphone in every hello; headless, only the
    /// test tone does.
    #[test]
    fn the_mic_is_offered_by_the_window_and_the_headless_test_tone() {
        let mut a = Args::defaults();
        a.headless = false;
        assert!(a.session_options(60).mic);
        a.headless = true;
        assert!(!a.session_options(60).mic);
        a.mic_tone = Some(1000);
        assert!(a.session_options(60).mic);
    }

    #[test]
    fn the_mic_tone_is_an_audible_frequency() {
        let dir = scratch_dir("mic-tone");
        let p = Pairing { key: Key::from_bytes([8; 32]), addrs: vec!["192.0.2.10/45800".into()] };
        p.save(&dir.join("host.txt")).unwrap();
        let d = dir.to_str().unwrap();
        let tone = |v: &str| parse(&["--config-dir", d, "--mic-tone", v]).map(|a| a.and_then(|a| a.mic_tone));
        assert_eq!(tone("1000"), Ok(Some(1000)));
        assert_eq!(tone("20"), Ok(Some(20)));
        assert_eq!(tone("20000"), Ok(Some(20_000)));
        let refused = Err("--mic-tone is a frequency in Hz (20 to 20000)".to_string());
        for v in ["19", "20001", "0", "-5", "440.5", "loud", ""] {
            assert_eq!(tone(v), refused, "{v:?}");
        }
        assert_eq!(parse(&["--config-dir", d, "--mic-tone"]).err().as_deref(), Some("--mic-tone needs a value"));
        assert_eq!(parse(&["--config-dir", d]).map(|a| a.and_then(|a| a.mic_tone)), Ok(None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_clipboard_reaches_the_sessions() {
        let mut a = Args::defaults();
        assert!(!matches!(a.session_options(60).clipboard, hyperspace_proto::clip::Setting::Off(_)));
        a.no_clipboard = true;
        assert_eq!(format!("{:?}", a.session_options(60).clipboard), "Off(--no-clipboard)");
    }

    /// What `pair` does with a host.txt it cannot use: the load finds no
    /// host, and the save writes over the file. The pair command itself
    /// reads the process arguments, so scripts/e2e.sh runs it for real.
    #[test]
    fn pairing_again_replaces_a_damaged_saved_host() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("hyperspace-client-damaged-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.txt");
        std::fs::write(&path, b"hs1.left-of-a-pairing\xff\xfe\n").unwrap();
        assert!(Pairing::load(&path).ok().is_none());
        let p = Pairing { key: Key::from_bytes([5; 32]), addrs: vec!["192.0.2.7/45800".into()] };
        p.save(&path).unwrap();
        assert_eq!(Pairing::load(&path).unwrap(), p);
        assert!(!dir.join("host.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remembered_addresses_keep_the_relay() {
        let key = Key::from_bytes([3; 32]);
        let learned = vec!["192.0.2.7/45800".to_string(), "2001:db8::7/45800".to_string()];
        let p = remembered(&key, &learned, Some("wss://relay.example/v1"));
        assert_eq!(p.relay().as_deref(), Some("wss://relay.example/v1"));
        assert_eq!(p.addresses().collect::<Vec<_>>(), ["192.0.2.7/45800", "2001:db8::7/45800"]);
        assert_eq!(p.key, key);
        // Through the pairing string and back, as it is saved.
        let back = Pairing::parse(&p.encode()).unwrap();
        assert_eq!(back.relay().as_deref(), Some("wss://relay.example/v1"));
        assert_eq!(back.addresses().count(), 2);

        // No relay in the pairing: none appears.
        let p = remembered(&key, &learned, None);
        assert_eq!(p.relay(), None);
        assert_eq!(p.addrs, learned);

        // A relay entry among the learned addresses is not doubled.
        let mut with_relay = learned.clone();
        with_relay.push("relay=wss://relay.example/v1".into());
        let p = remembered(&key, &with_relay, Some("wss://relay.example/v1"));
        assert_eq!(p.addrs.iter().filter(|a| a.starts_with("relay=")).count(), 1);
        assert_eq!(p.addresses().count(), 2);
    }

    fn parse(list: &[&str]) -> Result<Option<Args>, String> {
        parse_args(list.iter().map(|s| s.to_string()))
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("hyperspace-client-{name}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn cmd_as_alt_and_cmd_as_ctrl_are_refused_together() {
        let refused = Some("--cmd-as-alt and --cmd-as-ctrl cannot be used together");
        for flags in [["--cmd-as-alt", "--cmd-as-ctrl"], ["--cmd-as-ctrl", "--cmd-as-alt"]] {
            assert_eq!(parse(&flags).err().as_deref(), refused, "{flags:?}");
        }
        // Refused while the options are read: a pairing on the same line is
        // not saved.
        let dir = scratch_dir("keys-refused");
        let d = dir.to_str().unwrap();
        let s = Pairing { key: Key::from_bytes([6; 32]), addrs: vec!["192.0.2.8/45800".into()] }.encode();
        for flags in [["--cmd-as-alt", "--cmd-as-ctrl"], ["--cmd-as-ctrl", "--cmd-as-alt"]] {
            let mut list = vec!["--config-dir", d, "pair", s.as_str()];
            list.extend(flags);
            assert_eq!(parse(&list).err().as_deref(), refused, "{flags:?}");
            assert!(!dir.exists(), "{flags:?}");
        }
    }

    #[test]
    fn each_keyboard_option_alone_is_accepted() {
        let dir = scratch_dir("keys");
        let p = Pairing { key: Key::from_bytes([7; 32]), addrs: vec!["192.0.2.9/45800".into()] };
        p.save(&dir.join("host.txt")).unwrap();
        let d = dir.to_str().unwrap();
        let mode_of = |flags: &[&str]| {
            let mut list = vec!["--config-dir", d];
            list.extend_from_slice(flags);
            parse(&list).map(|a| a.map(|a| a.key_mode))
        };
        assert_eq!(mode_of(&[]), Ok(Some(keymap::Mode::CmdAsWin)));
        assert_eq!(mode_of(&["--cmd-as-ctrl"]), Ok(Some(keymap::Mode::CmdAsCtrl)));
        assert_eq!(mode_of(&["--cmd-as-alt"]), Ok(Some(keymap::Mode::CmdAsAlt)));
        // The same option twice, as before.
        assert_eq!(mode_of(&["--cmd-as-ctrl", "--cmd-as-ctrl"]), Ok(Some(keymap::Mode::CmdAsCtrl)));
        assert_eq!(mode_of(&["--cmd-as-alt", "--cmd-as-alt"]), Ok(Some(keymap::Mode::CmdAsAlt)));
        // Nothing about the keys is saved: the folder holds the pairing only.
        let names: Vec<String> =
            std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["host.txt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the hello carries, from the session options.
    fn hello_fields(a: &Args) -> (u16, u32, u8, u16, String) {
        let o = a.session_options(60);
        (o.fps, o.bitrate_kbps, o.codecs, o.max_datagram, format!("{:?}", o.clipboard))
    }

    #[test]
    fn no_settings_file_leaves_the_sessions_as_they_were() {
        let before = Args::defaults();
        let mut a = Args::defaults();
        a.apply(&settings::parse("").0);
        assert_eq!(hello_fields(&a), hello_fields(&before));
        assert_eq!(hello_fields(&a), (60, 0, wire::CODEC_MASK_ALL, 0, hello_fields(&before).4));
        assert!(!matches!(a.session_options(60).clipboard, hyperspace_proto::clip::Setting::Off(_)));
        assert_eq!((a.key_mode, a.fullscreen), (keymap::Mode::CmdAsWin, false));
    }

    /// The window's hello with no option and no settings file is 0.5.1's
    /// with one more bit: the microphone offered in its features byte.
    #[test]
    fn the_window_s_hello_is_0_5_1_s_and_the_mic_bit() {
        let mut a = Args::defaults();
        a.headless = false;
        a.apply(&settings::parse("").0);
        let mut o = a.session_options(60);
        let now = wire::hello(&session::hello_of(&o));
        o.mic = false;
        let then = wire::hello(&session::hello_of(&o));
        assert_eq!(now.len(), then.len());
        let differ: Vec<u8> = now.iter().zip(&then).filter(|(x, y)| x != y).map(|(x, y)| x ^ y).collect();
        assert_eq!(differ, [wire::feature::MIC]);
        assert_eq!(session::hello_of(&o).features, Some(o.clipboard.features()));
    }

    #[test]
    fn options_win_over_the_settings_for_the_run() {
        let dir = scratch_dir("pinned");
        let p = Pairing { key: Key::from_bytes([8; 32]), addrs: vec!["192.0.2.10/45800".into()] };
        p.save(&dir.join("host.txt")).unwrap();
        let d = dir.to_str().unwrap();
        let saved = settings::parse(
            "bitrate = 40\nfps = 30\ncodec = h264\nkeys = alt\nclipboard = off\nfullscreen = on\n",
        )
        .0;

        // No options: the saved settings.
        let mut a = parse(&["--config-dir", d]).unwrap().unwrap();
        assert_eq!(a.settings_path, dir.join(settings::FILE_NAME));
        a.apply(&saved);
        assert_eq!((a.bitrate_kbps, a.fps, a.codecs, a.key_mode), (40_000, 30, Codec::H264.mask(), keymap::Mode::CmdAsAlt));
        assert!(a.fullscreen);
        assert_eq!(format!("{:?}", a.session_options(30).clipboard), "Off(set in the menu)");

        // Every option: the options.
        let mut a = parse(&[
            "--config-dir", d, "--bitrate", "5", "--fps", "120", "--codec", "hevc", "--cmd-as-ctrl", "--no-clipboard",
            "--fullscreen",
        ])
        .unwrap()
        .unwrap();
        let unsaved = settings::parse("fullscreen = off\nclipboard = on\n").0;
        a.apply(&saved);
        a.apply(&unsaved);
        assert_eq!((a.bitrate_kbps, a.fps, a.codecs, a.key_mode), (5_000, 120, Codec::Hevc.mask(), keymap::Mode::CmdAsCtrl));
        assert!(a.fullscreen);
        assert_eq!(format!("{:?}", a.session_options(120).clipboard), "Off(--no-clipboard)");
        assert_eq!(a.pinned.by(settings::Key::Keys), Some("--cmd-as-ctrl"));
        assert_eq!(a.pinned.by(settings::Key::TitleStats), None);
        // The menu shows what the run uses: the options, and the saved rest.
        let saved = settings::parse("title_stats = off\nmenu_position = 0.25 1\n").0;
        let shown = a.in_use(&saved);
        assert_eq!((shown.bitrate_kbps, shown.fps, shown.codecs), (5_000, 120, Codec::Hevc.mask()));
        assert_eq!((shown.key_mode, shown.clipboard, shown.fullscreen), (keymap::Mode::CmdAsCtrl, false, true));
        assert_eq!((shown.title_stats, shown.position), (false, (0.25, 1.0)));

        // Reading the options never writes the settings file.
        let names: Vec<String> =
            std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["host.txt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

