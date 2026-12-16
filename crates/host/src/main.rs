//! hyperspace-host: streams this machine's desktop to a hyperspace client and
//! applies the client's keyboard/mouse input.

mod clipboard;
mod file_source;
mod focus;
mod inject;
mod mic;
mod pipeline;
mod reach;
mod server;
#[cfg_attr(not(windows), allow(dead_code))]
mod vdisplay_policy;
#[cfg(windows)]
mod win;
#[cfg_attr(not(windows), allow(dead_code))]
mod yuv;

use hyperspace_proto::{log, wire, Codec, DEFAULT_PORT};
use pipeline::{Config, EncoderPref, SourceKind};
use vdisplay_policy::VirtualDisplayMode;
use hyperspace_proto::pairing::{config_dir, Pairing};
use hyperspace_bridge::{plain_error, HostBridge, RelayUrl};
use hyperspace_proto::relay::RoomKey;
use hyperspace_proto::secure::Key;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

const HELP: &str = "\
hyperspace-host - low-latency remote desktop host

USAGE:
    hyperspace-host [OPTIONS]

OPTIONS:
    --port <N>            UDP port to listen on [default: 45800]
    --bind <ADDR:PORT>    Listen on one address only [default: all, IPv4 and IPv6]
    --public-host <NAME>  DNS name that points at this PC (e.g. a dynamic-DNS name);
                          added to the pairing string
    --no-upnp             Do not ask the router to forward the port
    --no-dht              Do not publish this host's address for roaming clients
    --new-key             Replace the pairing key (every client must pair again)
    --config-dir <DIR>    Where the key and pairing string are kept
    --relay <URL|off>     Also take clients through the relay at URL (wss://...), for
                          clients that cannot reach this PC over UDP; remembered until
                          --relay off
    --relay-id            Print this host's relay id (the relay's operator adds it to the
                          relay's allow list), then exit
    --relay-check <URL>   Check that a relay answers at URL (DNS, TCP, TLS, WebSocket),
                          then exit
    --display <N>         Display to capture, see --list [default: primary]
    --virtual-display <auto|off>  With no monitor connected, stream a virtual display
                          (needs the Parsec Virtual Display Driver) [default: auto]
    --codec <h264|hevc>   Force a codec [default: hevc if both sides support it]
    --encoder <auto|hw|sw>  Encoder selection [default: auto = hardware, else software]
    --bitrate <MBIT>      Video bitrate; overrides the client's request
    --max-fps <N>         Cap the frame rate regardless of the client's request
    --packet-size <N>     Max UDP payload on the LAN [default: 1400; 1232 is used across the internet]
    --view-only           Ignore remote keyboard/mouse (and share no clipboard)
    --no-clipboard        Do not share the clipboard with the client
    --mic <auto|off>      Play the client's microphone into a virtual microphone on this PC,
                          when the client sends it [default: auto]
    --mic-device <NAME>   The virtual microphone played into [default: Steam Streaming Microphone]
    --mic-default <switch|keep>  While the client's microphone is on, make the virtual microphone
                          the recording default, and put it back after [default: switch]
    --once                Exit when the first session ends
    --dump <FILE>         Also write the encoded stream to FILE (Annex B)
    --file <FILE>         Stream an Annex B .h264/.h265 file instead of the desktop
    --file-size <WxH>     Picture size announced for --file [default: 1280x720]
    --list                List displays and encoders, then exit
    --mic-setup           Show the virtual microphone (--mic-device), enable its recording side
                          if it is disabled and set its two volumes to 0 dB, then exit (Windows)
    --self-test [N]       Capture+encode N frames locally (no network), then exit
    -h, --help            Show this help
    -V, --version         Show version
";

enum Mode {
    Serve,
    List,
    SelfTest(u32),
    RelayId,
    RelayCheck(String),
    MicSetup,
}

/// What `--relay` asked for.
enum RelayArg {
    /// No flag: use the saved setting, if any.
    Unset,
    Off,
    Set(RelayUrl),
}

struct Extra {
    upnp: bool,
    dht: bool,
    public_host: Option<String>,
    new_key: bool,
    config_dir: PathBuf,
    relay: RelayArg,
    no_clipboard: bool,
    mic: mic::Options,
}

fn parse_args() -> Result<(Config, Mode, Extra), String> {
    parse_args_from(std::env::args().skip(1))
}

fn parse_args_from(args: impl Iterator<Item = String>) -> Result<(Config, Mode, Extra), String> {
    let mut extra = Extra {
        upnp: true,
        dht: true,
        public_host: None,
        new_key: false,
        config_dir: config_dir(),
        relay: RelayArg::Unset,
        no_clipboard: false,
        mic: mic::Options::default(),
    };
    let mut cfg = Config {
        bind: None,
        port: DEFAULT_PORT,
        key: Key::from_bytes([0; 32]),
        source: SourceKind::Desktop,
        display: usize::MAX,
        virtual_display: VirtualDisplayMode::Auto,
        codec: None,
        encoder: EncoderPref::Auto,
        bitrate_kbps: 0,
        max_fps: 0,
        packet_size: wire::DEFAULT_DATAGRAM,
        dump: None,
        once: false,
        view_only: false,
        file_size: (1280, 720),
    };
    let mut mode = Mode::Serve;
    let mut args = args.peekable();
    while let Some(a) = args.next() {
        let mut val = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("hyperspace-host {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--port" => {
                cfg.port = val("--port")?.parse().map_err(|_| "invalid --port")?;
                if let Some(b) = cfg.bind.as_mut() {
                    b.set_port(cfg.port);
                }
            }
            "--bind" => {
                let addr: SocketAddr = val("--bind")?.parse().map_err(|_| "invalid --bind (expected ADDR:PORT)")?;
                cfg.port = addr.port();
                cfg.bind = Some(addr);
            }
            "--public-host" => extra.public_host = Some(val("--public-host")?),
            "--no-upnp" => extra.upnp = false,
            "--no-dht" => extra.dht = false,
            "--new-key" => extra.new_key = true,
            "--config-dir" => extra.config_dir = val("--config-dir")?.into(),
            "--relay" => {
                let v = val("--relay")?;
                extra.relay = if v.eq_ignore_ascii_case("off") {
                    RelayArg::Off
                } else {
                    RelayArg::Set(RelayUrl::parse(&v).map_err(|e| format!("invalid --relay: {e}"))?)
                };
            }
            "--relay-id" => mode = Mode::RelayId,
            "--relay-check" => mode = Mode::RelayCheck(val("--relay-check")?),
            "--display" => cfg.display = val("--display")?.parse().map_err(|_| "invalid --display")?,
            "--virtual-display" => cfg.virtual_display = VirtualDisplayMode::parse(&val("--virtual-display")?)?,
            "--codec" => {
                cfg.codec = Some(match val("--codec")?.as_str() {
                    "h264" | "avc" => Codec::H264,
                    "hevc" | "h265" => Codec::Hevc,
                    other => return Err(format!("unknown codec '{other}'")),
                })
            }
            "--encoder" => {
                cfg.encoder = match val("--encoder")?.as_str() {
                    "auto" => EncoderPref::Auto,
                    "hw" | "hardware" => EncoderPref::Hardware,
                    "sw" | "software" => EncoderPref::Software,
                    other => return Err(format!("unknown encoder '{other}'")),
                }
            }
            "--bitrate" => {
                let m: f64 = val("--bitrate")?.parse().map_err(|_| "invalid --bitrate")?;
                if !(0.1..=1000.0).contains(&m) {
                    return Err("--bitrate is in Mbit/s (0.1 - 1000)".into());
                }
                cfg.bitrate_kbps = (m * 1000.0) as u32;
            }
            "--max-fps" => cfg.max_fps = val("--max-fps")?.parse().map_err(|_| "invalid --max-fps")?,
            "--packet-size" => {
                let n: usize = val("--packet-size")?.parse().map_err(|_| "invalid --packet-size")?;
                if !(wire::MIN_DATAGRAM..=wire::MAX_DATAGRAM).contains(&n) {
                    return Err(format!("--packet-size must be {}..={}", wire::MIN_DATAGRAM, wire::MAX_DATAGRAM));
                }
                cfg.packet_size = n;
            }
            "--view-only" => cfg.view_only = true,
            "--no-clipboard" => extra.no_clipboard = true,
            "--mic" => {
                extra.mic.on = match val("--mic")?.to_ascii_lowercase().as_str() {
                    "auto" => true,
                    "off" => false,
                    other => return Err(format!("--mic is auto or off, not '{other}'")),
                }
            }
            "--mic-device" => {
                let name = val("--mic-device")?;
                if name.trim().is_empty() {
                    return Err("--mic-device needs a device name".into());
                }
                extra.mic.device = name;
            }
            "--mic-default" => {
                extra.mic.switch_default = match val("--mic-default")?.to_ascii_lowercase().as_str() {
                    "switch" => true,
                    "keep" => false,
                    other => return Err(format!("--mic-default is switch or keep, not '{other}'")),
                }
            }
            "--once" => cfg.once = true,
            "--dump" => cfg.dump = Some(val("--dump")?.into()),
            "--file" => cfg.source = SourceKind::File(val("--file")?.into()),
            "--file-size" => {
                let v = val("--file-size")?;
                let (w, h) = v.split_once('x').ok_or("--file-size expects WxH")?;
                cfg.file_size = (w.parse().map_err(|_| "invalid width")?, h.parse().map_err(|_| "invalid height")?);
            }
            "--list" => mode = Mode::List,
            "--mic-setup" => mode = Mode::MicSetup,
            "--self-test" => {
                let n = match args.peek().and_then(|s| s.parse::<u32>().ok()) {
                    Some(n) => {
                        args.next();
                        n
                    }
                    None => 120,
                };
                mode = Mode::SelfTest(n);
            }
            other => return Err(format!("unknown option '{other}' (try --help)")),
        }
    }
    Ok((cfg, mode, extra))
}

fn main() {
    let (cfg, mode, extra) = match parse_args() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let result = match mode {
        Mode::Serve => serve(cfg, extra),
        Mode::List => list(),
        Mode::SelfTest(n) => self_test(cfg, n),
        Mode::RelayId => relay_id(&extra),
        Mode::RelayCheck(url) => relay_check(&url),
        Mode::MicSetup => mic_setup(&extra),
    };
    #[cfg(windows)]
    win::finish_restores();
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

/// Load the pairing key, creating it on first run: only when host.key is not
/// there (nor its folder). A key file the host cannot read, or that holds no
/// key, stops it and is left as it is: a new key written over it would leave
/// every paired client unable to connect, with no word why.
fn load_key(extra: &Extra) -> Result<Key, String> {
    let path = extra.config_dir.join("host.key");
    if !extra.new_key {
        match Pairing::load(&path) {
            Ok(p) => return Ok(p.key),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(unusable_key(&path, &e)),
        }
    }
    let key = Key::generate();
    Pairing { key: key.clone(), addrs: Vec::new() }
        .save(&path)
        .map_err(|e| format!("cannot store the pairing key in {}: {}", path.display(), plain_error(&e)))?;
    log!("generated a new pairing key ({})", path.display());
    Ok(key)
}

/// Why the host stops on a key file it cannot use, and the one way back that
/// works however the host was started. It names the kind of problem only and
/// never quotes the file: a damaged key file can still hold most of the key.
fn unusable_key(path: &std::path::Path, e: &std::io::Error) -> String {
    const WAY_BACK: &str =
        "To make a new key, move or delete that file and start the host again; every paired client must then pair again.";
    // A file the host could not read may hold a good key (a lock that
    // passes, rights that can be fixed): say so before the way that costs
    // every client a new pairing.
    const MAY_BE_FINE: &str = "The key itself may be fine: try starting the host again first.";
    if e.kind() == std::io::ErrorKind::InvalidData {
        format!("the pairing key in {} is damaged. {WAY_BACK}", path.display())
    } else {
        format!(
            "cannot read the pairing key in {}. {MAY_BE_FINE} {WAY_BACK} Reason: {}",
            path.display(),
            plain_error(e)
        )
    }
}

/// `--relay-check`: needs no key and touches no file.
fn relay_check(url: &str) -> Result<(), String> {
    let line = hyperspace_bridge::check(url)?;
    println!("{line}");
    Ok(())
}

/// `--relay-id`: the id the relay's operator adds to its allow list. It is
/// derived from the pairing key but does not reveal it.
fn relay_id(extra: &Extra) -> Result<(), String> {
    if extra.new_key {
        return Err("--relay-id cannot be combined with --new-key".into());
    }
    let key = load_key(extra)?;
    println!("{}", RoomKey::derive(&key).id().hex());
    eprintln!("(give this relay id to the operator of the relay; it changes only with --new-key)");
    Ok(())
}

/// The relay to use: from `--relay` (and saved for the next runs), else the
/// saved setting. There is no default relay.
fn relay_setting(extra: &Extra) -> Option<RelayUrl> {
    let path = extra.config_dir.join("relay.txt");
    match &extra.relay {
        RelayArg::Set(url) => {
            let saved = std::fs::create_dir_all(&extra.config_dir).and_then(|_| std::fs::write(&path, format!("{url}\n")));
            match saved {
                Ok(()) => log!("relay setting saved to {} (--relay off removes it)", path.display()),
                Err(e) => log!(
                    "cannot save the relay setting to {}, using it for this run only: {}",
                    path.display(),
                    plain_error(&e)
                ),
            }
            Some(url.clone())
        }
        RelayArg::Off => {
            match std::fs::remove_file(&path) {
                Ok(()) => log!("relay setting removed: clients connect over UDP only"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => log!("cannot remove {}, not using a relay for this run: {}", path.display(), plain_error(&e)),
            }
            None
        }
        RelayArg::Unset => match std::fs::read_to_string(&path) {
            Ok(text) if text.trim().is_empty() => None,
            Ok(text) => match RelayUrl::parse(text.trim()) {
                Ok(url) => Some(url),
                Err(e) => {
                    log!("ignoring the relay setting in {}: {e}", path.display());
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                log!("cannot read {}, not using a relay: {}", path.display(), plain_error(&e));
                None
            }
        },
    }
}

/// Where the relay bridge sends its clients' datagrams: the server's own
/// address, or loopback when the server listens on every address.
fn relay_target(local: SocketAddr) -> SocketAddr {
    let port = local.port();
    let can_bind = |ip: IpAddr| std::net::UdpSocket::bind(SocketAddr::new(ip, 0)).is_ok();
    match local.ip() {
        ip if !ip.is_unspecified() => local,
        // A dual-stack socket takes both; ::1 also reaches a v6-only one.
        IpAddr::V6(_) if can_bind(Ipv6Addr::LOCALHOST.into()) => SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
        _ => SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
    }
}

/// Binds the server's socket, then takes the relay setting: a run that fails
/// to start saves nothing.
fn start_server(
    cfg: &Config,
    extra: &Extra,
    clipboard: hyperspace_proto::clip::Setting,
    mic: mic::Setting,
) -> Result<(server::Server, Option<RelayUrl>), String> {
    let server = server::Server::new(cfg.clone(), clipboard, mic)?;
    log!(
        "hyperspace-host {} listening on udp {}",
        env!("CARGO_PKG_VERSION"),
        server.local_addr().map(|a| a.to_string()).unwrap_or_else(|| cfg.port.to_string())
    );
    let relay = relay_setting(extra);
    Ok((server, relay))
}

/// True while serve() still has goodbyes to send: the BYE to a client, the
/// release of held keys, the close of the relay link and the withdrawal of
/// the router's mappings. When the console window is closed, Windows ends
/// the process as soon as the console handler returns, so the handler waits
/// for this to clear.
static SERVING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Holds SERVING up until it is dropped, which also covers serve()'s early
/// returns.
struct Serving(&'static std::sync::atomic::AtomicBool);

impl Serving {
    fn start() -> Serving {
        Serving::hold(&SERVING)
    }

    /// The same for any flag: a test holds one of its own.
    fn hold(flag: &'static std::sync::atomic::AtomicBool) -> Serving {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        Serving(flag)
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// serve()'s last goodbyes, in this order: the relay link closes, the reach
/// thread withdraws the router's mappings, and only then does `serving`
/// clear its flag, so a console being closed ends the process after all of
/// them.
fn wind_down<B>(bridge: Option<B>, reach: std::thread::JoinHandle<()>, serving: Serving) {
    drop(bridge);
    let _ = reach.join();
    drop(serving);
}

/// Waits until `flag` is false, for at most `limit`. True if it cleared in
/// time.
#[cfg(any(windows, test))]
fn wait_while(flag: &std::sync::atomic::AtomicBool, limit: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if !flag.load(std::sync::atomic::Ordering::SeqCst) {
            return true;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep((deadline - now).min(std::time::Duration::from_millis(10)));
    }
}

fn serve(mut cfg: Config, extra: Extra) -> Result<(), String> {
    let serving = Serving::start();
    #[cfg(windows)]
    {
        win::process_setup();
        // Whether the remote mouse and keyboard can reach windows that run
        // as administrator. Nothing to say when no input is applied.
        if !cfg.view_only {
            win::input::report_elevation();
        }
    }
    // Recording defaults an earlier run switched and could not put back.
    #[cfg(windows)]
    win::mic::put_back_leftover(&extra.config_dir);
    cfg.key = load_key(&extra)?;
    let clipboard = clipboard::setting(extra.no_clipboard, cfg.view_only);
    let mic = mic::setting(&extra.mic, cfg.view_only, &extra.config_dir);
    let (mut server, relay) = start_server(&cfg, &extra, clipboard, mic)?;
    let local = server.local_addr();
    // Kept until the server stops: dropping it closes the relay link.
    let mut bridge = None;
    if let Some(url) = &relay {
        log!("relay: {url} (relay id {})", RoomKey::derive(&cfg.key).id().hex());
        let target = relay_target(local.unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, cfg.port))));
        match HostBridge::start(&url.to_string(), &cfg.key, target, server.relayed_peers()) {
            Ok(b) => bridge = Some(b),
            // The bridge's errors already say "cannot start the relay link".
            Err(e) => log!("relay: {e}"),
        }
    }
    let reach = {
        let opts = reach::Options {
            key: cfg.key.clone(),
            port: cfg.port,
            upnp: extra.upnp,
            dht: extra.dht,
            public_host: extra.public_host,
            config_dir: extra.config_dir,
            relay: relay.as_ref().map(|u| u.to_string()),
        };
        std::thread::Builder::new().name("reach".into()).spawn(move || reach::run(opts)).map_err(|e| plain_error(&e))?
    };
    let result = server.run();
    // Let the reach thread withdraw the router's port mapping.
    server::SHUTDOWN.store(true, std::sync::atomic::Ordering::Relaxed);
    // The client has its BYE: close the relay link and wait for the router's
    // mappings to be withdrawn before a closing console may end the process.
    wind_down(bridge, reach, serving);
    result
}

/// `--mic-setup`: starts no session, opens no socket, reads no key.
fn mic_setup(extra: &Extra) -> Result<(), String> {
    #[cfg(windows)]
    {
        win::mic::setup(&extra.mic.device)
    }
    #[cfg(not(windows))]
    {
        let _ = extra;
        Err("--mic-setup is for Windows: this host has no virtual microphone".into())
    }
}

fn list() -> Result<(), String> {
    #[cfg(windows)]
    {
        win::list()
    }
    #[cfg(not(windows))]
    {
        println!("desktop capture is only available on Windows; this build can serve --file streams");
        Ok(())
    }
}

/// Run the pipeline without a network: proves capture + encode work on this
/// machine and reports timing.
fn self_test(cfg: Config, frames: u32) -> Result<(), String> {
    use hyperspace_proto::annexb;
    use pipeline::{Control, Sink, StreamInfo, StreamRequest};
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct TestSink {
        info: Mutex<Option<StreamInfo>>,
        frames: AtomicU32,
        keyframes: AtomicU32,
        bad: AtomicU32,
        bytes: AtomicU64,
        lat_sum: AtomicU64,
        lat_max: AtomicU64,
        cursors: AtomicU32,
        dump: Mutex<Option<std::fs::File>>,
    }
    impl Sink for TestSink {
        fn started(&self, info: &StreamInfo) {
            log!("pipeline ready: {info:?}");
            *self.info.lock().unwrap() = Some(*info);
        }
        fn frame(&self, data: &[u8], keyframe: bool, ts_us: u64) {
            let codec = self.info.lock().unwrap().expect("frame before started").codec;
            let au = annexb::inspect(codec, data);
            let n = self.frames.fetch_add(1, Ordering::Relaxed);
            // Every frame needs slices; keyframes must be flagged and self-contained.
            let ok = au.slices > 0 && au.keyframe == keyframe && (!keyframe || au.has_param_sets) && (n > 0 || keyframe);
            if !ok {
                self.bad.fetch_add(1, Ordering::Relaxed);
                log!("frame {n}: unexpected structure {au:?} (flagged keyframe: {keyframe})");
            }
            self.keyframes.fetch_add(keyframe as u32, Ordering::Relaxed);
            self.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
            let lat = hyperspace_proto::clock::now_us().saturating_sub(ts_us);
            self.lat_sum.fetch_add(lat, Ordering::Relaxed);
            self.lat_max.fetch_max(lat, Ordering::Relaxed);
            if let Some(f) = self.dump.lock().unwrap().as_mut() {
                server::write_dump(f, codec, data);
            }
        }
        fn cursor(&self, shape: Option<&hyperspace_proto::cursor::CursorShape>, visible: bool) {
            if let Some(s) = shape {
                log!("cursor shape {}x{} hot ({}, {}) visible {visible}", s.width, s.height, s.hot_x, s.hot_y);
                self.cursors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[cfg(windows)]
    win::process_setup();
    let sink = Arc::new(TestSink::default());
    if let Some(p) = &cfg.dump {
        *sink.dump.lock().unwrap() =
            Some(std::fs::File::create(p).map_err(|e| format!("{}: {}", p.display(), plain_error(&e)))?);
    }
    let ctl = Arc::new(Control::default());
    let req = StreamRequest { codecs: wire::CODEC_MASK_ALL, fps: 60, bitrate_kbps: 0, wan: false };
    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| pipeline::run(&cfg, req, ctl.clone(), sink.clone()));
        let start = std::time::Instant::now();
        let mut last_kf = start;
        while !worker.is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(10));
            // A static desktop produces no frames; forced keyframes keep the
            // encoder busy and exercise the IDR-on-demand path.
            if last_kf.elapsed().as_millis() >= 150 {
                last_kf = std::time::Instant::now();
                ctl.keyframe.store(true, Ordering::Relaxed);
            }
            if sink.frames.load(Ordering::Relaxed) >= frames || start.elapsed().as_secs() >= 30 {
                ctl.stop.store(true, Ordering::Relaxed);
            }
        }
        worker.join().unwrap_or(Err("pipeline panicked".into()))
    });
    let n = sink.frames.load(Ordering::Relaxed);
    let bad = sink.bad.load(Ordering::Relaxed);
    log!(
        "self-test: {n} frames ({} keyframes, {bad} malformed), {} bytes, capture->encoded avg {:.2} ms max {:.2} ms, {} cursor shapes",
        sink.keyframes.load(Ordering::Relaxed),
        sink.bytes.load(Ordering::Relaxed),
        sink.lat_sum.load(Ordering::Relaxed) as f64 / n.max(1) as f64 / 1000.0,
        sink.lat_max.load(Ordering::Relaxed) as f64 / 1000.0,
        sink.cursors.load(Ordering::Relaxed)
    );
    result?;
    if n == 0 {
        return Err("no frames were produced".into());
    }
    if bad != 0 {
        return Err(format!("{bad} frames had an unexpected bitstream structure"));
    }
    println!("SELF-TEST OK");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperspace_proto::clip::Setting;

    #[test]
    fn a_closing_console_waits_for_the_goodbyes_and_no_longer() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        // Cleared while waiting: the wait ends then, well before its limit.
        let busy = Arc::new(AtomicBool::new(true));
        let clear = {
            let busy = busy.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                busy.store(false, Ordering::SeqCst);
            })
        };
        let start = Instant::now();
        assert!(wait_while(&busy, Duration::from_secs(3)));
        assert!(start.elapsed() < Duration::from_secs(2), "waited {:?}", start.elapsed());
        clear.join().unwrap();

        // Never cleared: the wait gives up at its limit.
        let stuck = AtomicBool::new(true);
        let start = Instant::now();
        assert!(!wait_while(&stuck, Duration::from_millis(100)));
        let took = start.elapsed();
        assert!(took >= Duration::from_millis(100) && took < Duration::from_secs(2), "waited {took:?}");

        // Already clear: no wait at all.
        assert!(wait_while(&AtomicBool::new(false), Duration::ZERO));
    }

    #[test]
    fn serving_holds_until_it_is_dropped() {
        use std::sync::atomic::Ordering;
        // No test runs serve(), so nothing else touches SERVING.
        let serving = Serving::start();
        assert!(SERVING.load(Ordering::SeqCst));
        drop(serving);
        assert!(!SERVING.load(Ordering::SeqCst));
    }

    #[test]
    fn serving_clears_only_once_the_router_mappings_are_withdrawn() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        // A flag of this test's own, so the test above keeps SERVING to itself.
        static FLAG: AtomicBool = AtomicBool::new(false);
        static HELD_WHILE_WITHDRAWING: AtomicBool = AtomicBool::new(false);
        let serving = Serving::hold(&FLAG);
        // Stands in for the reach thread, still busy with the router when
        // serve() winds down.
        let reach = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            HELD_WHILE_WITHDRAWING.store(FLAG.load(Ordering::SeqCst), Ordering::SeqCst);
        });
        wind_down(None::<()>, reach, serving);
        assert!(HELD_WHILE_WITHDRAWING.load(Ordering::SeqCst), "the flag cleared before the mappings were withdrawn");
        assert!(!FLAG.load(Ordering::SeqCst));
    }

    fn extra(dir: &std::path::Path, relay: RelayArg) -> Extra {
        Extra {
            upnp: false,
            dht: false,
            public_host: None,
            new_key: false,
            config_dir: dir.to_path_buf(),
            relay,
            no_clipboard: false,
            mic: mic::Options::default(),
        }
    }

    /// A directory of this test's own, not created yet.
    fn temp_dir(test: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("hyperspace-host-{test}-{}-{nanos}", std::process::id()))
    }

    fn listening_on(bind: SocketAddr) -> Config {
        Config {
            bind: Some(bind),
            port: bind.port(),
            key: Key::generate(),
            source: SourceKind::Desktop,
            display: usize::MAX,
            virtual_display: VirtualDisplayMode::Auto,
            codec: None,
            encoder: EncoderPref::Auto,
            bitrate_kbps: 0,
            max_fps: 0,
            packet_size: wire::DEFAULT_DATAGRAM,
            dump: None,
            once: false,
            view_only: false,
            file_size: (1280, 720),
        }
    }

    fn parse(args: &[&str]) -> Result<Config, String> {
        parse_args_from(args.iter().map(|s| s.to_string())).map(|(cfg, _, _)| cfg)
    }

    #[test]
    fn the_virtual_display_is_on_unless_turned_off() {
        assert_eq!(parse(&[]).unwrap().virtual_display, VirtualDisplayMode::Auto);
        assert_eq!(parse(&["--virtual-display", "auto"]).unwrap().virtual_display, VirtualDisplayMode::Auto);
        assert_eq!(parse(&["--virtual-display", "off"]).unwrap().virtual_display, VirtualDisplayMode::Off);
        assert_eq!(
            parse(&["--port", "45821", "--virtual-display", "OFF", "--once"]).unwrap().virtual_display,
            VirtualDisplayMode::Off
        );
        assert!(parse(&["--virtual-display", "on"]).unwrap_err().contains("auto or off"));
        assert_eq!(parse(&["--virtual-display"]).unwrap_err(), "--virtual-display needs a value");
        assert!(HELP.contains("--virtual-display <auto|off>"));
    }

    fn parse_mic(args: &[&str]) -> Result<mic::Options, String> {
        parse_args_from(args.iter().map(|s| s.to_string())).map(|(_, _, extra)| extra.mic)
    }

    #[test]
    fn the_microphone_is_taken_unless_turned_off() {
        let default = mic::Options { on: true, device: mic::DEFAULT_DEVICE.into(), switch_default: true };
        assert_eq!(parse_mic(&[]).unwrap(), default);
        assert_eq!(parse_mic(&["--mic", "auto"]).unwrap(), default);
        assert_eq!(parse_mic(&["--mic", "OFF"]).unwrap(), mic::Options { on: false, ..default.clone() });
        assert_eq!(
            parse_mic(&["--mic-device", "Other Mic", "--mic-default", "keep"]).unwrap(),
            mic::Options { device: "Other Mic".into(), switch_default: false, ..default.clone() }
        );
        assert_eq!(parse_mic(&["--mic-default", "switch"]).unwrap(), default);
        assert_eq!(parse_mic(&["--mic", "on"]).unwrap_err(), "--mic is auto or off, not 'on'");
        assert_eq!(parse_mic(&["--mic-default", "set"]).unwrap_err(), "--mic-default is switch or keep, not 'set'");
        assert_eq!(parse_mic(&["--mic-device", " "]).unwrap_err(), "--mic-device needs a device name");
        assert_eq!(parse_mic(&["--mic"]).unwrap_err(), "--mic needs a value");
        for flag in ["--mic <auto|off>", "--mic-device <NAME>", "--mic-default <switch|keep>", "--mic-setup"] {
            assert!(HELP.contains(flag), "{flag}");
        }
    }

    #[test]
    fn mic_setup_without_the_device_changes_nothing_and_writes_nothing() {
        let dir = temp_dir("mic-setup");
        std::fs::create_dir_all(&dir).unwrap();
        let args = ["--mic-setup", "--mic-device", "no such device (test)", "--config-dir"];
        let args = args.iter().map(|s| s.to_string()).chain(Some(dir.display().to_string()));
        let (_, mode, extra) = parse_args_from(args).unwrap();
        assert!(matches!(mode, Mode::MicSetup));
        let e = mic_setup(&extra).unwrap_err();
        // A PC with no sound service at all (a CI machine) cannot list them.
        #[cfg(windows)]
        assert!(
            e == "no sound device named 'no such device (test)' on this PC" || e.starts_with("the sound devices cannot be"),
            "{e}"
        );
        #[cfg(not(windows))]
        assert!(e.contains("for Windows"), "{e}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "--mic-setup wrote into the config folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_host_that_cannot_bind_saves_no_relay_setting() {
        let dir = temp_dir("bind");
        let file = dir.join("relay.txt");
        let url = RelayUrl::parse("wss://relay.example").unwrap();
        let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = taken.local_addr().unwrap();
        let off = mic::Setting::Off("--mic off");
        let e = start_server(&listening_on(addr), &extra(&dir, RelayArg::Set(url.clone())), Setting::Unavailable, off)
            .err()
            .expect("the port is taken");
        assert!(e.starts_with(&format!("cannot bind UDP port {}: ", addr.port())), "{e}");
        assert!(!e.contains("os error"), "{e}");
        assert!(!file.exists(), "{e}");
        // The same run on a free port saves it.
        let (server, relay) =
            start_server(
                &listening_on("127.0.0.1:0".parse().unwrap()),
                &extra(&dir, RelayArg::Set(url)),
                Setting::Unavailable,
                mic::Setting::Off("--mic off"),
            )
                .unwrap();
        assert!(server.local_addr().is_some_and(|a| a.port() != 0));
        assert_eq!(relay.map(|u| u.to_string()).as_deref(), Some("wss://relay.example/v1"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "wss://relay.example/v1\n");
        drop((server, taken));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_relay_setting_is_kept_until_turned_off() {
        let dir = temp_dir("setting");
        let file = dir.join("relay.txt");
        let url = RelayUrl::parse("wss://relay.example").unwrap();
        let setting = |relay: RelayArg| relay_setting(&extra(&dir, relay)).map(|u| u.to_string());

        // No flag and nothing saved: no relay (there is no default one).
        assert_eq!(setting(RelayArg::Unset), None);
        // --relay saves it (creating the directory) and later runs use it.
        assert_eq!(setting(RelayArg::Set(url.clone())).as_deref(), Some("wss://relay.example/v1"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "wss://relay.example/v1\n");
        assert_eq!(setting(RelayArg::Unset).as_deref(), Some("wss://relay.example/v1"));
        // --relay off removes it, and saying it again is fine.
        assert_eq!(setting(RelayArg::Off), None);
        assert!(!file.exists());
        assert_eq!(setting(RelayArg::Off), None);
        assert_eq!(setting(RelayArg::Unset), None);
        // A file edited by hand: read leniently, ignored if invalid.
        std::fs::write(&file, "  WSS://Relay.Example:8443/hs \r\n").unwrap();
        assert_eq!(setting(RelayArg::Unset).as_deref(), Some("wss://relay.example:8443/hs"));
        std::fs::write(&file, "https://relay.example\n").unwrap();
        assert_eq!(setting(RelayArg::Unset), None);
        std::fs::write(&file, "\n").unwrap();
        assert_eq!(setting(RelayArg::Unset), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn key_extra(dir: &std::path::Path, new_key: bool) -> Extra {
        Extra { new_key, ..extra(dir, RelayArg::Unset) }
    }

    const WAY_BACK: &str =
        "To make a new key, move or delete that file and start the host again; every paired client must then pair again.";

    #[test]
    fn a_key_is_made_only_when_there_is_none() {
        // No folder yet (a first run), then a folder without the file.
        for make_folder in [false, true] {
            let dir = temp_dir("key-missing");
            if make_folder {
                std::fs::create_dir_all(&dir).unwrap();
            }
            let path = dir.join("host.key");
            let key = load_key(&key_extra(&dir, false)).unwrap();
            assert_eq!(Pairing::load(&path).unwrap().key, key, "folder made first: {make_folder}");
            assert!(!dir.join("host.tmp").exists());
            // The next start uses it.
            assert_eq!(load_key(&key_extra(&dir, false)).unwrap(), key, "folder made first: {make_folder}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_damaged_key_file_stops_the_host_and_is_left_as_it_was() {
        let dir = temp_dir("key-damaged");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("host.key");
        // What is left of a key, then bytes that are not UTF-8.
        let damaged: &[u8] = b"hs1.left-of-a-key\xff\xfe\n";
        std::fs::write(&path, damaged).unwrap();
        let e = load_key(&key_extra(&dir, false)).unwrap_err();
        assert_eq!(e, format!("the pairing key in {} is damaged. {WAY_BACK}", path.display()));
        assert!(!e.contains("hs1") && !e.contains("left-of-a-key"), "{e}");
        assert_eq!(std::fs::read(&path).unwrap(), damaged);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "something besides host.key was written");
        // Text that is not a key: the same.
        std::fs::write(&path, "hs1.left-of-a-key\n").unwrap();
        assert_eq!(load_key(&key_extra(&dir, false)).unwrap_err(), e);
        assert_eq!(std::fs::read(&path).unwrap(), b"hs1.left-of-a-key\n");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "something besides host.key was written");
        // --new-key still replaces it, as asked.
        let key = load_key(&key_extra(&dir, true)).unwrap();
        assert_eq!(Pairing::load(&path).unwrap().key, key);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The other read errors, the same way on every OS: permission tests
    /// prove nothing on an elevated Windows runner.
    #[test]
    fn a_folder_in_place_of_the_key_file_stops_the_host() {
        let dir = temp_dir("key-folder");
        let path = dir.join("host.key");
        std::fs::create_dir_all(&path).unwrap();
        let e = load_key(&key_extra(&dir, false)).unwrap_err();
        let start = format!(
            "cannot read the pairing key in {}. The key itself may be fine: try starting the host again first. {WAY_BACK} Reason: ",
            path.display()
        );
        assert!(e.starts_with(&start) && e.len() > start.len(), "{e}");
        assert!(!e.contains("os error"), "{e}");
        assert!(path.is_dir());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "something besides host.key was written");
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0, "something was written in the folder named host.key");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_key_replaces_a_good_key() {
        let dir = temp_dir("key-new");
        let old = load_key(&key_extra(&dir, false)).unwrap();
        let new = load_key(&key_extra(&dir, true)).unwrap();
        assert_ne!(new, old);
        assert_eq!(Pairing::load(&dir.join("host.key")).unwrap().key, new);
        assert_eq!(load_key(&key_extra(&dir, false)).unwrap(), new);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_relay_bridge_sends_to_the_server() {
        let any_v4: SocketAddr = "0.0.0.0:45800".parse().unwrap();
        assert_eq!(relay_target(any_v4), "127.0.0.1:45800".parse().unwrap());
        let any_v6 = relay_target("[::]:45800".parse().unwrap());
        assert!(any_v6.ip().is_loopback() && any_v6.port() == 45800, "{any_v6}");
        let one: SocketAddr = "192.0.2.10:45801".parse().unwrap();
        assert_eq!(relay_target(one), one);
    }
}
