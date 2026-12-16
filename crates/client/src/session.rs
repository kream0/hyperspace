//! Platform-independent client session: encrypted handshake, receive loop,
//! loss repair, clock sync, bitrate control and the input sender, and the
//! reconnects when a relay is configured.

use crate::relay::Relay;
use hyperspace_bridge::{clause, plain_error, Status};
use hyperspace_proto::clip::{self, Setting, Share};
use hyperspace_proto::clock::{now_us, ClockSync};
use hyperspace_proto::cursor::CursorShape;
use hyperspace_proto::frag::{Action, Frame, Reassembler};
use hyperspace_proto::input::{InputEvent, InputQueue};
use hyperspace_proto::pairing::{is_local, resolve_addr};
use hyperspace_proto::rate::{RateControl, Sample};
use hyperspace_proto::secure::{self, Initiator, Key, DATA_OVERHEAD};
use hyperspace_proto::wire::{self, bye, pt, Hello, Packet, Welcome, FRAG_HEADER_LEN};
use hyperspace_proto::{log, rendezvous, DEFAULT_PORT};
use std::cell::RefCell;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const HOST_TIMEOUT: Duration = Duration::from_secs(5);
const PING_INTERVAL_US: u64 = 200_000;
/// The longest the receive loop sleeps in the socket, and the period of the
/// clipboard's pending acks.
const IDLE_WAIT_US: u64 = 20_000;
/// The head start the host's direct addresses get before the relay joins the
/// race: on a network where UDP gets through, the direct path wins.
const RELAY_JOIN_AFTER: Duration = Duration::from_millis(600);
/// Waits between reconnect attempts: doubling from the first to the last.
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(5);
/// Connect attempts after a session is lost, before giving up.
const RETRY_ATTEMPTS: u32 = 3;
/// A session that lasted this long resets the wait between attempts.
const STABLE_SESSION: Duration = Duration::from_secs(10);
/// The error of a connect that ended because the client was asked to stop.
pub const STOPPED: &str = "stopped";

#[derive(Clone, Debug)]
pub struct Options {
    pub key: Key,
    /// Addresses to try, all at once.
    pub candidates: Vec<SocketAddr>,
    /// Look the host's current address up if the known ones do not answer.
    pub lookup: bool,
    pub timeout: Duration,
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub codecs: u8,
    pub max_datagram: u16,
    /// Testing: end the first session this long after it starts, without a
    /// goodbye, as if it were lost (with a relay set, a new connect follows).
    pub cut_first_session: Option<Duration>,
    /// The clipboard shared in each session, when the host shares it too.
    pub clipboard: Setting,
    /// Testing, headless only: send the test paste ([`TEST_PASTE_ENV`]).
    pub test_paste: bool,
    /// Offer the microphone in the HELLO (`feature::MIC`). The host says in
    /// its WELCOME whether it takes it; the caller sends the packets.
    pub mic: bool,
}

/// An established, encrypted path to the host.
pub struct Link {
    sock: UdpSocket,
    secure: secure::Session,
}

thread_local! {
    static WIRE: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

impl Link {
    /// Encrypt and send one packet.
    pub fn send(&self, plain: &[u8]) {
        WIRE.with(|w| {
            let mut w = w.borrow_mut();
            self.secure.seal(plain, &mut w);
            let _ = self.sock.send(&w);
        });
    }
}

pub struct Connection {
    pub link: Arc<Link>,
    pub welcome: Welcome,
    /// The address that answered.
    pub peer: SocketAddr,
    /// Addresses learned from the lookup service during this connect (to be saved).
    pub learned: Vec<String>,
    /// The session goes through the relay.
    pub relayed: bool,
    /// The relay's count of hosts when this session started: a rise means
    /// the host restarted or was replaced, and the session is gone.
    pub hosts_seen: u64,
}

impl Connection {
    /// How the session reaches the host, for the log.
    pub fn path(&self) -> String {
        if self.relayed {
            "through the relay".to_string()
        } else {
            format!("directly at {}", self.peer)
        }
    }
}

enum Via {
    Direct(usize),
    Relay,
}

/// The host's answer to the handshake, if `data` is one.
fn answer(init: &mut Initiator, data: &[u8]) -> Result<Option<secure::Session>, String> {
    let Some((session, payload)) = init.finish(data) else { return Ok(None) };
    match payload.first() {
        Some(&wire::ACCEPT_OK) => Ok(Some(session)),
        Some(&wire::ACCEPT_VERSION_MISMATCH) => Err(bye::describe(bye::VERSION_MISMATCH).into()),
        _ => Err("the host sent an invalid answer".into()),
    }
}

fn make_socket(host: SocketAddr) -> std::io::Result<UdpSocket> {
    let any = if host.is_ipv4() { IpAddr::from(Ipv4Addr::UNSPECIFIED) } else { IpAddr::from(Ipv6Addr::UNSPECIFIED) };
    socket_to(host, any)
}

/// The session's end of the relay link: bound to loopback in the family of
/// the link's address and connected to it, so the system drops datagrams
/// from any other program on this machine, and ours go to the link only.
pub fn relay_socket(link: SocketAddr) -> std::io::Result<UdpSocket> {
    if !link.ip().is_loopback() {
        return Err(std::io::Error::new(ErrorKind::InvalidInput, format!("{link} is not a loopback address")));
    }
    let lo = if link.is_ipv4() { IpAddr::from(Ipv4Addr::LOCALHOST) } else { IpAddr::from(Ipv6Addr::LOCALHOST) };
    socket_to(link, lo)
}

/// A non-blocking UDP socket bound to `local` (any port) and connected to `host`.
fn socket_to(host: SocketAddr, local: IpAddr) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::for_address(host), Type::DGRAM, Some(Protocol::UDP))?;
    // Room for a burst of keyframe datagrams while the decode thread is busy.
    for size in [8 << 20, 4 << 20, 1 << 20, 256 << 10] {
        if s.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    s.bind(&SocketAddr::new(local, 0).into())?;
    s.connect(&host.into())?;
    s.set_nonblocking(true)?;
    Ok(s.into())
}

/// Network interfaces whose names mark them as tunnels (VPNs, security clients).
fn is_tunnel(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["utun", "tun", "tap", "ppp", "ipsec", "wg", "zt", "tailscale", "gpd"].iter().any(|p| n.starts_with(p))
}

/// Best explanation this machine can give for an address staying silent.
fn why_unreachable(sock: &UdpSocket, addr: SocketAddr, relay_set: bool) -> String {
    let ifaces = if_addrs::get_if_addrs().unwrap_or_default();
    // Which of our interfaces would carry traffic to it.
    let via = sock.local_addr().ok().and_then(|l| ifaces.iter().find(|i| i.ip() == l.ip()));
    let tunnel = via.filter(|i| is_tunnel(&i.name));
    if is_local(addr.ip()) {
        let same_subnet = |i: &if_addrs::Interface| match (&i.addr, addr.ip()) {
            (if_addrs::IfAddr::V4(a), std::net::IpAddr::V4(t)) => {
                let mask = u32::from(a.netmask);
                mask != 0 && u32::from(a.ip) & mask == u32::from(t) & mask && !a.ip.is_loopback()
            }
            _ => false,
        };
        if addr.ip().is_loopback() || ifaces.iter().any(same_subnet) {
            "on this network, but silent - is the host running, and does its firewall allow hyperspace-host?".into()
        } else {
            "a private address, only reachable from the host's own network (expected when you are elsewhere)".into()
        }
    } else if let Some(t) = tunnel {
        through_tunnel(&t.name, relay_set)
    } else {
        format!(
            "the host's public address - its router must forward UDP {} to the PC (the host log says whether it does), \
             and this network must allow outgoing UDP",
            addr.port()
        )
    }
}

/// Why a public address stays silent when the traffic to it leaves through
/// a tunnel interface (`iface`). Without a relay, it points to one.
fn through_tunnel(iface: &str, relay_set: bool) -> String {
    let advice = if relay_set {
        "if the relay is blocked as well, this network does not allow the session; its administrators decide what \
         it lets through"
    } else {
        "the host's relay (--relay URL) carries the session over HTTPS instead"
    };
    format!(
        "traffic to this public address leaves through {iface} - a VPN or security client - which commonly blocks \
         direct UDP like this; {advice}"
    )
}

/// The hello these options send.
pub fn hello_of(opts: &Options) -> Hello {
    Hello {
        nonce: 0,
        codecs: opts.codecs,
        fps: opts.fps,
        bitrate_kbps: opts.bitrate_kbps,
        max_datagram: opts.max_datagram,
        features: Some(opts.clipboard.features() | if opts.mic { wire::feature::MIC } else { 0 }),
    }
}

/// Connect: authenticate with the pairing key over whichever address answers
/// first, then wait for the host to start its stream. With a relay, its link
/// starts at once and joins the race after the direct addresses' head start
/// (at once if there is no direct address, or if the relay carried the last
/// session); if the host answers directly, the link closes.
pub fn connect(opts: &Options, relay: Option<&mut Relay>, stop: &AtomicBool) -> Result<Connection, String> {
    try_connect(opts, relay, stop).map_err(Failed::text)
}

/// The window's first [`connect`]. If the host refuses the hello (it cannot
/// start a stream with these settings) and `fallback` is given, the connect
/// goes once more with it: the same hello without the saved settings. The
/// flag says the session runs on the fallback.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn connect_at_launch(
    opts: &Options,
    fallback: Option<&Options>,
    mut relay: Option<&mut Relay>,
    stop: &AtomicBool,
) -> Result<(Connection, bool), String> {
    match (try_connect(opts, relay.as_deref_mut(), stop), fallback) {
        (Ok(conn), _) => Ok((conn, false)),
        (Err(Failed::Refused(e)), Some(fallback)) => {
            log!("{e}");
            log!("connecting again without the saved settings");
            try_connect(fallback, relay, stop).map(|conn| (conn, true)).map_err(Failed::text)
        }
        (Err(e), _) => Err(e.text()),
    }
}

/// Why a connect failed.
#[derive(Debug, PartialEq, Eq)]
enum Failed {
    /// The host could not start a stream for this hello (a host held to one
    /// codec answers so when the hello offers only the other).
    Refused(String),
    /// Anything else: no answer, a network error, another goodbye.
    Other(String),
}

impl Failed {
    fn text(self) -> String {
        match self {
            Failed::Refused(s) | Failed::Other(s) => s,
        }
    }
}

impl From<String> for Failed {
    fn from(s: String) -> Failed {
        Failed::Other(s)
    }
}

impl From<&str> for Failed {
    fn from(s: &str) -> Failed {
        Failed::Other(s.into())
    }
}

/// The host's goodbye while it sets up the stream, as a connect error.
fn refusal(reason: u8) -> Failed {
    let text = format!("host refused the connection: {}", bye::describe(reason));
    if reason == bye::INIT_FAILED {
        Failed::Refused(text)
    } else {
        Failed::Other(text)
    }
}

/// [`connect`], telling the host's refusal of this hello apart.
fn try_connect(opts: &Options, mut relay: Option<&mut Relay>, stop: &AtomicBool) -> Result<Connection, Failed> {
    let hello = wire::hello(&hello_of(opts));
    let mut init = Initiator::new(&opts.key, &hello);
    let mut socks: Vec<(UdpSocket, SocketAddr)> = Vec::new();
    let add = |socks: &mut Vec<(UdpSocket, SocketAddr)>, addr: SocketAddr| {
        if socks.iter().all(|(_, a)| *a != addr) {
            // A family this machine has no route for simply fails here.
            if let Ok(s) = make_socket(addr) {
                socks.push((s, addr));
            }
        }
    };
    for &c in &opts.candidates {
        add(&mut socks, c);
    }
    let list = |socks: &[(UdpSocket, SocketAddr)]| socks.iter().map(|(_, a)| a.to_string()).collect::<Vec<_>>().join(", ");

    // The relay's end on this machine: a loopback address that stands for
    // the host, reached through the link's one socket.
    let mut relay_sock: Option<(UdpSocket, SocketAddr)> = relay.as_deref_mut().and_then(Relay::start);
    let relay_line = |relay: Option<&Relay>| relay.map(|r| format!("\n  relay {}: {}", r.url(), r.diagnose())).unwrap_or_default();
    if socks.is_empty() && !opts.lookup && relay_sock.is_none() {
        return Err(format!("no usable address for the host{}", relay_line(relay.as_deref())).into());
    }
    let mut relay_joined = relay_sock.is_some() && (socks.is_empty() || relay.as_deref().is_some_and(Relay::won_last));
    let relay_url = relay.as_deref().map(|r| r.url().to_string()).unwrap_or_default();
    match (socks.is_empty(), relay_sock.is_some()) {
        (true, false) => log!("connecting to the host (looking up its address) ..."),
        (false, false) => log!("connecting to {} ...", list(&socks)),
        (true, true) => log!("connecting to the host through the relay at {relay_url} ..."),
        (false, true) if relay_joined => log!("connecting to {} and through the relay at {relay_url} ...", list(&socks)),
        (false, true) => log!("connecting to {} (then through the relay at {relay_url} too) ...", list(&socks)),
    }

    let (tx, rx) = mpsc::channel::<Option<Vec<String>>>();
    let mut lookup_started = false;
    let mut lookup_done = !opts.lookup;
    let mut learned: Vec<String> = Vec::new();
    let start = Instant::now();
    let mut last_send: Option<Instant> = None;
    let mut relay_hosts = relay.as_deref().map_or(0, Relay::hosts_seen);
    let mut buf = [0u8; 2048];
    let (session, via) = 'handshake: loop {
        if stop.load(Ordering::Relaxed) {
            // Nothing to say goodbye to yet: an unfinished handshake just
            // expires at the host.
            return Err(STOPPED.into());
        }
        if !relay_joined && relay_sock.is_some() && (socks.is_empty() || start.elapsed() >= RELAY_JOIN_AFTER) {
            relay_joined = true;
            last_send = None;
            log!("no direct answer yet: trying through the relay too");
        }
        if relay_joined {
            // The host just came online at the relay: knock at once.
            let seen = relay.as_deref().map_or(0, Relay::hosts_seen);
            if seen != relay_hosts {
                relay_hosts = seen;
                last_send = None;
            }
        }
        // Nothing left to wait for: no address, the lookup is over, and the
        // relay (if any) failed in a way waiting will not fix.
        let gave_up = socks.is_empty()
            && lookup_done
            && (relay_sock.is_none() || relay.as_deref().is_none_or(Relay::failed));
        if start.elapsed() > opts.timeout || gave_up {
            let mut tried = String::new();
            for (s, addr) in &socks {
                tried += &format!("\n  {addr}: {}", why_unreachable(s, *addr, relay.is_some()));
            }
            tried += &relay_line(relay.as_deref());
            let mut msg = if tried.is_empty() {
                "the host's address is unknown and the lookup found nothing - is hyperspace-host running?".to_string()
            } else {
                format!(
                    "no answer from the host. Addresses tried:{tried}\nAlso check that hyperspace-host is running and \
                     that this is the pairing string it printed."
                )
            };
            if cfg!(target_os = "macos") {
                msg += "\nOn macOS, System Settings > Privacy & Security > Local Network must allow the terminal you launched this from.";
            }
            return Err(msg.into());
        }
        if last_send.is_none_or(|t| t.elapsed() >= Duration::from_millis(250)) {
            last_send = Some(Instant::now());
            for (s, _) in &socks {
                let _ = s.send(init.packet());
            }
            if let Some((s, _)) = relay_sock.as_ref().filter(|_| relay_joined) {
                let _ = s.send(init.packet());
            }
        }
        // On the host's own network the answer arrives within milliseconds;
        // only bother the lookup service when nothing came back.
        if opts.lookup && !lookup_started && (socks.is_empty() || start.elapsed() > Duration::from_millis(700)) {
            lookup_started = true;
            let (tx, key) = (tx.clone(), opts.key.clone());
            std::thread::spawn(move || {
                let found = rendezvous::connect().ok().and_then(|dht| rendezvous::resolve(&dht, &key));
                let _ = tx.send(found);
            });
        }
        if let Ok(found) = rx.try_recv() {
            lookup_done = true;
            if let Some(addrs) = found {
                let before = socks.len();
                for a in &addrs {
                    for sa in resolve_addr(a, DEFAULT_PORT) {
                        add(&mut socks, sa);
                    }
                }
                if socks.len() > before {
                    log!("found the host's current addresses: {}", addrs.join(", "));
                    last_send = None;
                }
                learned = addrs;
            }
        }
        for (i, (s, _)) in socks.iter().enumerate() {
            // Errors (ICMP unreachable, no route) just mean "not this address".
            if let Ok(n) = s.recv(&mut buf) {
                if let Some(session) = answer(&mut init, &buf[..n])? {
                    break 'handshake (session, Via::Direct(i));
                }
            }
        }
        if let Some((s, _)) = relay_sock.as_ref().filter(|_| relay_joined) {
            // A few at a time: the link's socket outlives sessions, and the
            // last one's datagrams may still trickle in.
            for _ in 0..64 {
                let Ok(n) = s.recv(&mut buf) else { break };
                if let Some(session) = answer(&mut init, &buf[..n])? {
                    break 'handshake (session, Via::Relay);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    };

    let (sock, peer, relayed) = match via {
        Via::Direct(i) => {
            let (sock, peer) = socks.swap_remove(i);
            (sock, peer, false)
        }
        Via::Relay => {
            let (sock, peer) = relay_sock.take().ok_or("the relay link closed")?;
            (sock, peer, true)
        }
    };
    drop(relay_sock);
    let mut hosts_seen = 0;
    match relay.as_deref_mut() {
        Some(r) if relayed => {
            r.won();
            hosts_seen = r.hosts_seen();
            log!("authenticated with the host through the relay ({})", r.url());
        }
        r => {
            if let Some(r) = r {
                r.stop();
            }
            log!("authenticated with {peer}{}", if is_local(peer.ip()) { "" } else { " (over the internet)" });
        }
    }
    sock.set_nonblocking(false).map_err(|e| e.to_string())?;
    sock.set_read_timeout(Some(Duration::from_millis(100))).map_err(|e| e.to_string())?;
    let link = Link { sock, secure: session };

    // Our first encrypted packet proves to the host that we hold the session
    // keys; it then starts capturing and tells us about the stream.
    let mut plain = Vec::new();
    let start = Instant::now();
    let mut last_req: Option<Instant> = None;
    while start.elapsed() < opts.timeout {
        if stop.load(Ordering::Relaxed) {
            // Once a request has gone out, the host has most likely made us
            // its session: end it, as a stop mid-session does. Before that,
            // the host holds only a handshake, which expires by itself, and a
            // goodbye would start a session only to end it.
            if last_req.is_some() {
                for _ in 0..3 {
                    link.send(&wire::bye(bye::QUIT));
                }
                if relayed {
                    // Queued on the relay link: give it a moment to carry them.
                    std::thread::sleep(hyperspace_bridge::GOODBYE_PAUSE);
                }
            }
            return Err(STOPPED.into());
        }
        // On a timer, not once per datagram: stray ones (the last session's,
        // on the relay link) must not set off a burst. Shorter than the
        // 100 ms read timeout, so a quiet link still asks every 100 ms.
        if last_req.is_none_or(|t| t.elapsed() >= Duration::from_millis(80)) {
            last_req = Some(Instant::now());
            link.send(&wire::req_welcome());
        }
        let n = match link.sock.recv(&mut buf) {
            Ok(n) => n,
            Err(_) => continue,
        };
        match link.secure.open(&buf[..n], &mut plain).and_then(wire::parse) {
            Some(Packet::Welcome(w)) => {
                if (w.chunk as usize) < 64 || w.width == 0 || w.height == 0 {
                    return Err("host sent an invalid WELCOME".into());
                }
                return Ok(Connection { link: Arc::new(link), welcome: w, peer, learned, relayed, hosts_seen });
            }
            Some(Packet::Bye(reason)) => return Err(refusal(reason)),
            _ => {}
        }
    }
    Err("the host accepted the connection but never started the stream (see the host log)".into())
}

/// Sends input with redundancy until acked. Shared between the UI thread
/// (events) and the network thread (acks, resends).
pub struct InputTx {
    state: Mutex<InputState>,
}

struct InputState {
    link: Arc<Link>,
    q: InputQueue,
    buf: Vec<u8>,
    last_send_us: u64,
}

impl InputTx {
    pub fn new(link: Arc<Link>) -> InputTx {
        InputTx {
            state: Mutex::new(InputState { link, q: InputQueue::default(), buf: Vec::with_capacity(1500), last_send_us: 0 }),
        }
    }

    /// A new session replaced the last: send on its link, from a fresh queue
    /// (the new session numbers input from the start). Input typed while the
    /// client was connecting again went out on the old link, and the host
    /// dropped it: on purpose. Never carry it over, since clicks replayed
    /// late on the new session would do worse than none.
    pub fn set_link(&self, link: Arc<Link>) {
        let mut s = self.state.lock().unwrap();
        s.link = link;
        s.q = InputQueue::default();
        s.last_send_us = 0;
    }

    /// Queue an event and put it on the wire immediately.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn send(&self, ev: InputEvent) {
        let mut s = self.state.lock().unwrap();
        s.q.push(ev);
        Self::flush(&mut s);
    }

    /// Queue several events and send them in one datagram.
    pub fn send_all(&self, evs: &[InputEvent]) {
        if evs.is_empty() {
            return;
        }
        let mut s = self.state.lock().unwrap();
        for ev in evs {
            s.q.push(*ev);
        }
        Self::flush(&mut s);
    }

    fn flush(s: &mut InputState) {
        let InputState { link, q, buf, last_send_us } = s;
        if q.encode(buf) {
            link.send(buf);
            *last_send_us = now_us();
        }
    }

    pub fn on_ack(&self, seq: u32) {
        self.state.lock().unwrap().q.ack(seq);
    }

    /// Resend unacked events if the last datagram is older than `after_us`.
    pub fn resend_if_stale(&self, now: u64, after_us: u64) {
        let mut s = self.state.lock().unwrap();
        if s.q.has_unacked() && now.saturating_sub(s.last_send_us) >= after_us {
            Self::flush(&mut s);
        }
    }

    pub fn has_unacked(&self) -> bool {
        self.state.lock().unwrap().q.has_unacked()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub fps: f64,
    pub mbps: f64,
    /// Host capture -> frame handed back by the handler (decoded + presented), ms.
    pub latency_ms: Option<f64>,
    /// Time spent inside the handler (decode + render), ms.
    pub handler_ms: f64,
    pub rtt_ms: Option<f64>,
    pub frames_dropped: u64,
    pub nacks: u64,
    pub keyframe_requests: u64,
    /// Video fragments that arrived twice, or after their frame was
    /// delivered or given up on: each one is bandwidth spent for nothing.
    pub duplicate_frags: u64,
    /// The session goes through the relay.
    pub relayed: bool,
}

impl Stats {
    pub fn summary(&self) -> String {
        let mut s = format!("{:.0} fps  {:.1} Mbit/s", self.fps, self.mbps);
        if let Some(l) = self.latency_ms {
            s += &format!("  latency {:.1} ms", l);
        }
        if let Some(r) = self.rtt_ms {
            s += &format!("  rtt {:.1} ms", r);
        }
        s += &format!("  decode+present {:.1} ms", self.handler_ms);
        if self.frames_dropped != 0 || self.nacks != 0 {
            s += &format!("  dropped {}  nacks {}", self.frames_dropped, self.nacks);
        }
        if self.duplicate_frags != 0 {
            s += &format!("  duplicates {}", self.duplicate_frags);
        }
        if self.relayed {
            s += "  via relay";
        }
        s
    }
}

/// Test hook, set by the end-to-end test only, and acted on by a headless
/// client only (the Mac app must never press keys on the PC for a test):
/// once the first chunk of the process's first copy has gone out, the
/// client presses Ctrl+V and then taps Shift, as someone pasting on the PC
/// straight after copying here would. The host holds that paste until the
/// copy is in, or says why not.
pub const TEST_PASTE_ENV: &str = "HYPERSPACE_TEST_PASTE";
static TEST_PASTE_SENT: AtomicBool = AtomicBool::new(false);
/// The keys the hook sends (set 1 scancodes): Ctrl down, V down and up,
/// Ctrl up, then Shift down and up, which the paste must not overtake.
const TEST_PASTE_KEYS: [InputEvent; 6] = [
    InputEvent::Key { scancode: 0x1d, down: true },
    InputEvent::Key { scancode: 0x2f, down: true },
    InputEvent::Key { scancode: 0x2f, down: false },
    InputEvent::Key { scancode: 0x1d, down: false },
    InputEvent::Key { scancode: 0x2a, down: true },
    InputEvent::Key { scancode: 0x2a, down: false },
];

/// Whether this session still has the test paste to send: `wanted` is
/// [`Options::test_paste`].
fn test_paste_armed(wanted: bool) -> bool {
    wanted && !TEST_PASTE_SENT.load(Ordering::Relaxed)
}

/// Whether the plain packet `p` is a copy's first chunk.
fn first_chunk(p: &[u8]) -> bool {
    matches!(wire::parse(p), Some(Packet::Clip(c)) if c.index == 0)
}

/// Sends the test paste, once per process.
fn test_paste(input: &InputTx) {
    if !TEST_PASTE_SENT.swap(true, Ordering::Relaxed) {
        log!("test: Ctrl+V sent after the first chunk of a copy");
        input.send_all(&TEST_PASTE_KEYS);
    }
}

/// The client log line for a change in `Handler::input_blocked`.
pub fn input_blocked_line(blocked: bool) -> &'static str {
    if blocked {
        "the PC is refusing the remote mouse and keyboard: a window there runs as administrator; start \
         hyperspace-host as administrator on the PC"
    } else {
        "the PC accepts the remote mouse and keyboard again"
    }
}

/// Passes STATUS's input flag on to the handler when it differs from `last`.
fn input_flag(handler: &mut dyn Handler, last: &mut bool, blocked: bool) {
    if blocked != *last {
        *last = blocked;
        handler.input_blocked(blocked);
    }
}

/// A session ended: whether the next one's host refuses input is not known,
/// so a refusal the handler heard of is taken down without a word, and the
/// next session starts from not refused.
fn input_flag_session_ended(handler: &mut dyn Handler, last: &mut bool) {
    if std::mem::take(last) {
        handler.input_blocked_reset();
    }
}

/// Receives the stream. Called on the network thread.
pub trait Handler {
    /// Decode and present. Return false if the decoder needs a keyframe to continue.
    fn video_frame(&mut self, frame: &Frame) -> bool;
    fn cursor_shape(&mut self, shape: CursorShape);
    fn cursor_visible(&mut self, visible: bool);
    /// Whether a window on the PC refuses the remote mouse and keyboard, as
    /// the host's STATUS says (a host before 0.3.2 never says so). Called
    /// only when it changes. Each session starts from false: one that ends
    /// while refused calls `input_blocked_reset` instead.
    fn input_blocked(&mut self, blocked: bool);
    /// The session ended while input was refused. Take any notice down, but
    /// without saying input is accepted again: that is not known, only that
    /// the next session's host has not said yet.
    fn input_blocked_reset(&mut self);
    fn stats(&mut self, stats: &Stats);
    /// Called once per loop iteration (at least every 20 ms), frames or not.
    fn idle(&mut self) {}
    /// A new session replaced the last one (after a reconnect): the stream
    /// starts over with a keyframe.
    fn new_session(&mut self, _welcome: &Welcome, _relayed: bool) {}
    /// A change the window asks of the session, polled with `idle` until None.
    fn control(&mut self) -> Option<Control> {
        None
    }
    /// A change needs a new session: the reconnect starts now.
    fn retuning(&mut self) {}
    /// The next `n` changes taken from `control`, in the order taken, are in
    /// use: live in this session, or carried by a new session that is up.
    fn changes_applied(&mut self, _n: usize) {}
    /// The next `n` changes taken from `control` did not take, and the next
    /// connect goes back to the settings from before them. `refused`: the
    /// host refused the session that carried them; else no host answered,
    /// connect after connect.
    fn changes_refused(&mut self, _n: usize, _refused: bool) {}
}

/// A setting changed while a session runs (from the menu of the macOS window).
#[derive(Clone, Debug)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum Control {
    /// Video bitrate in kbit/s, 0 to leave it to the host. Live when the
    /// session allows it (see [`bitrate_plan`]), otherwise by a new session.
    Bitrate(u32),
    /// The rest is part of the hello, so it takes a new session.
    Fps(u16),
    Codecs(u8),
    Clipboard(Setting),
}

impl Control {
    /// Records the change in the options every later connect uses.
    pub fn apply(&self, opts: &mut Options) {
        match self {
            Control::Bitrate(k) => opts.bitrate_kbps = *k,
            Control::Fps(f) => opts.fps = *f,
            Control::Codecs(c) => opts.codecs = *c,
            Control::Clipboard(s) => opts.clipboard = s.clone(),
        }
    }
}

/// How a bitrate asked during a session reaches the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitratePlan {
    /// SET_BITRATE to `start`, with rate control up to `max` from there.
    Live { start: u32, max: u32 },
    /// Above this session's ceiling, or back to the host's choice after
    /// asking for a figure: only a new hello can ask for it.
    Reconnect,
    /// The host has no ceiling and takes no SET_BITRATE (an old host).
    Fixed,
}

/// `asked` is what this session's hello asked for, `want` the new bitrate
/// (0 for the host's choice, in both).
pub fn bitrate_plan(asked: u32, w: &Welcome, want: u32) -> BitratePlan {
    if w.max_bitrate_kbps == 0 {
        BitratePlan::Fixed
    } else if want == asked {
        // What this session started with.
        BitratePlan::Live { start: w.bitrate_kbps, max: w.max_bitrate_kbps }
    } else if want != 0 && want <= w.max_bitrate_kbps {
        BitratePlan::Live { start: want, max: want }
    } else {
        BitratePlan::Reconnect
    }
}

/// The window's changes during one session.
#[derive(Default)]
struct Changes {
    /// In use already: bitrates this session took live (or a host that keeps
    /// its own took no notice of).
    live: Vec<Control>,
    /// For the next hello: the first change this session cannot carry, and
    /// every change after it.
    retune: Vec<Control>,
}

/// Takes the window's waiting changes into `changes`. Until one needs a new
/// session, a bitrate goes to the host now: the last one's `(start, max)` is
/// returned to send. `asked` is what this session's hello asked for.
fn take_changes(handler: &mut dyn Handler, asked: u32, w: &Welcome, changes: &mut Changes) -> Option<(u32, u32)> {
    let (mut send, mut live) = (None, 0);
    while let Some(c) = handler.control() {
        let plan = match &c {
            _ if !changes.retune.is_empty() => BitratePlan::Reconnect,
            Control::Bitrate(k) => bitrate_plan(asked, w, *k),
            _ => BitratePlan::Reconnect,
        };
        match plan {
            BitratePlan::Live { start, max } => {
                log!("bitrate set in the menu: asking the host for {:.1} Mbit/s", start as f64 / 1000.0);
                send = Some((start, max));
            }
            BitratePlan::Fixed => log!("bitrate set in the menu: this host keeps its own"),
            BitratePlan::Reconnect => {
                changes.retune.push(c);
                continue;
            }
        }
        changes.live.push(c);
        live += 1;
    }
    if live > 0 {
        handler.changes_applied(live);
    }
    send
}

/// A session ended: what it took live holds from now on. Returns the options
/// to go back to if the host refuses the rest, which go into `opts` for the
/// next hello, and how many changes that is.
fn settle(changes: &mut Changes, opts: &mut Options) -> (Options, usize) {
    for c in changes.live.drain(..) {
        c.apply(opts);
    }
    let before = opts.clone();
    let pending = changes.retune.len();
    for c in changes.retune.drain(..) {
        c.apply(opts);
    }
    (before, pending)
}

/// Takes the window's waiting changes into `opts` before a connect, so its
/// hello carries them all; they join the `pending` ones. The failed connects
/// (`attempts`) count from the last of them: the host never saw the changes
/// in those before, so they are not the changes' failures.
fn take_controls(handler: &mut dyn Handler, opts: &mut Options, pending: &mut usize, attempts: &mut u32) {
    while let Some(c) = handler.control() {
        c.apply(opts);
        *pending += 1;
        *attempts = 0;
    }
}

/// What follows a failed connect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// Try the same options again.
    Retry,
    /// Go back to the options from before the window's changes.
    FallBack,
    /// The session is over.
    GiveUp,
}

/// `refused`: the host turned this hello down. `changed`: the options carry
/// changes no session ran with yet. `attempts`: the failures so far.
fn after_failure(refused: bool, changed: bool, attempts: u32) -> Next {
    if changed && (refused || attempts >= RETRY_ATTEMPTS) {
        Next::FallBack
    } else if attempts >= RETRY_ATTEMPTS {
        Next::GiveUp
    } else {
        Next::Retry
    }
}

/// The window's changes are going back: tells it about the `taken` ones, and
/// any still waiting (made while they were on their way), which go back too.
/// `refused`: the host refused them, as opposed to never answering.
fn refuse_changes(handler: &mut dyn Handler, taken: usize, refused: bool) {
    let mut n = taken;
    while handler.control().is_some() {
        n += 1;
    }
    handler.changes_refused(n, refused);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exit {
    /// We were asked to stop (window closed, frame budget reached).
    Local,
    /// A setting changed that only a new session can carry: connect again at
    /// once, without a goodbye (the new session replaces this one).
    Retune,
    /// The host said goodbye.
    Host(u8),
    HostTimeout,
    /// Through the relay: the host restarted, or another took its place.
    NewHost,
    /// Through the relay: the host closed this client's connection.
    RelayClosed,
    Error(String),
}

impl Exit {
    pub fn describe(&self) -> String {
        match self {
            Exit::Local => "disconnected".into(),
            Exit::Retune => "the settings changed".into(),
            Exit::Host(r) => format!("host closed the session: {}", bye::describe(*r)),
            Exit::HostTimeout => "lost contact with the host".into(),
            Exit::NewHost => "the host reconnected to the relay (restarted or replaced)".into(),
            Exit::RelayClosed => "the host closed the connection through the relay".into(),
            Exit::Error(e) => e.clone(),
        }
    }
}

/// A failure of the session's socket, without the OS error number (it
/// differs from one OS to the next) or a closing period, as the reason of a
/// longer line.
fn network_error(e: &std::io::Error) -> String {
    format!("network error: {}", clause(&plain_error(e)))
}

/// The video and cursor reassemblers of a new session, relayed or not. A
/// session keeps its path: a switch between direct and relay is a new
/// connect, so a new session with new reassemblers.
fn reassemblers(chunk: usize, relayed: bool, now: u64) -> (Reassembler, Reassembler) {
    let mut video = Reassembler::new(pt::VIDEO, chunk, now);
    let mut cursor = Reassembler::new(pt::CURSOR, chunk, now);
    video.set_relayed(relayed);
    cursor.set_relayed(relayed);
    (video, cursor)
}

/// An interval that carried fewer bits of video than this (100 kbit in about
/// a second) gives the bitrate control no mean delay. On a still screen the
/// host's hardware encoder sends a few near-empty frames a second, and one of
/// them arrives about 100 ms late, when the host re-sends its last image:
/// among so few frames that one alone can lift the mean past the queue limit,
/// with the path idle. Only the mean is left out: the interval's minimum
/// delay still feeds the base, and its losses and repairs still count.
const DELAY_GATE_BITS: u64 = 100_000;

/// Whether an interval that carried `bits` of video keeps its mean delay
/// from the bitrate control.
fn delay_gated(bits: u64) -> bool {
    bits < DELAY_GATE_BITS
}

/// What the receive loop counted over one stats interval, for the bitrate
/// control.
#[derive(Clone, Copy, Debug)]
struct IntervalCounts {
    frames: u64,
    /// Bits of the frames delivered: the stats line's Mbit/s before it is
    /// divided by the interval's length.
    bits: u64,
    /// Sum, minimum and number of the raw delays (first fragment's arrival
    /// less capture, on the local clock) of the frames whose capture stamp
    /// the clock sync could convert.
    delay_sum_us: u64,
    delay_min_us: u64,
    delay_n: u64,
    /// Frames lost for good, and repair requests sent, in the interval.
    dropped: u64,
    nacks: u64,
    rtt_us: u64,
}

/// One interval as the bitrate control gets it, with what the rate trace
/// prints of it.
#[derive(Clone, Copy, Debug)]
struct IntervalSample {
    sample: Sample,
    /// The interval carried fewer than `DELAY_GATE_BITS`, so `sample` has no
    /// mean delay.
    gated: bool,
    bits: u64,
    /// The mean raw delay, gated or not; None if no frame had one.
    raw_mean_us: Option<u64>,
}

/// The sample 0.3.2 gave `RateControl::update`, less its mean delay if the
/// interval is gated.
fn interval_sample(c: &IntervalCounts) -> IntervalSample {
    let gated = delay_gated(c.bits);
    let raw_mean_us = (c.delay_n > 0).then(|| c.delay_sum_us / c.delay_n);
    IntervalSample {
        sample: Sample {
            frames: c.frames,
            delay_avg_us: if gated { None } else { raw_mean_us },
            delay_min_us: (c.delay_n > 0).then_some(c.delay_min_us),
            dropped: c.dropped,
            nacks: c.nacks,
            rtt_us: c.rtt_us,
        },
        gated,
        bits: c.bits,
        raw_mean_us,
    }
}

/// The bitrate trace is on when HYPERSPACE_LOG_RATE is exactly "1".
fn rate_trace_enabled(value: Option<&str>) -> bool {
    value == Some("1")
}

/// The trace line of a frame whose raw delay fed the interval's: when its
/// first fragment arrived (µs since the session began), its id, its size,
/// the gap from the previous frame's capture stamp on the host clock (None
/// for the session's first frame, printed `none`), and its raw delay.
fn rate_frame_line(t_us: u64, id: u32, bytes: usize, dts_us: Option<i64>, raw_us: u64) -> String {
    let dts = dts_us.map_or_else(|| "none".to_string(), |d| d.to_string());
    format!("rate f t={t_us} id={id} bytes={bytes} dts={dts} raw={raw_us}")
}

/// The trace line of an interval's close, `t_us` after the session began.
/// `mean` and `min` print `none` when no frame had a raw delay; `mean` is
/// printed whether or not the gate left it out.
fn rate_interval_line(t_us: u64, iv: &IntervalSample) -> String {
    let or_none = |v: Option<u64>| v.map_or_else(|| "none".to_string(), |v| v.to_string());
    let s = &iv.sample;
    format!(
        "rate i t={t_us} frames={} kbit={} mean={} min={} dropped={} nacks={} rtt={} gated={}",
        s.frames,
        iv.bits / 1000,
        or_none(iv.raw_mean_us),
        or_none(s.delay_min_us),
        s.dropped,
        s.nacks,
        s.rtt_us,
        u8::from(iv.gated)
    )
}

/// Run until `stop` is set, the host goes away, or the socket fails. Sends BYE
/// on the way out when the exit is ours. `keyframe_every_us` periodically asks
/// the host for a keyframe, and `cut_after` ends the session without a
/// goodbye (testing only). `clipboard` is shared when the host shares its
/// own; the session's totals are logged at the end.
/// `opts` are the options this session connected with; the window's changes
/// during it go to `changes` (see [`take_changes`]).
#[allow(clippy::too_many_arguments)]
fn receive_loop(
    conn: &Connection,
    opts: &Options,
    input: &InputTx,
    stop: &AtomicBool,
    handler: &mut dyn Handler,
    keyframe_every_us: Option<u64>,
    cut_after: Option<Duration>,
    mut relay: Option<&mut Relay>,
    input_blocked: &mut bool,
    changes: &mut Changes,
) -> Exit {
    let (clipboard, paste_wanted) = (&opts.clipboard, opts.test_paste);
    let cut_at = cut_after.map(|d| Instant::now() + d);
    let link = &*conn.link;
    let sock = &link.sock;
    let chunk = conn.welcome.chunk as usize;
    let mut rate = RateControl::new(conn.welcome.bitrate_kbps, conn.welcome.max_bitrate_kbps);
    let mut plain_buf = Vec::new();
    let (mut prev_dropped, mut prev_nacks) = (0u64, 0u64);
    let (mut st_delay_sum, mut st_delay_min, mut st_delay_n) = (0u64, u64::MAX, 0u64);
    let trace_rate = rate_trace_enabled(std::env::var("HYPERSPACE_LOG_RATE").ok().as_deref());
    // The previous frame's capture stamp, for the trace.
    let mut prev_ts: Option<u64> = None;
    let start = now_us();
    let (mut video, mut cursor) = reassemblers(chunk, conn.relayed, start);
    let mut cursor_serial = 0u32;
    let mut cursor_visible = true;
    let mut clock = ClockSync::default();
    let mut buf = vec![0u8; wire::MAX_DATAGRAM + FRAG_HEADER_LEN + DATA_OVERHEAD + 64];
    let mut out = Vec::with_capacity(1500);
    let mut ping_id = 0u32;
    let mut last_ping = 0u64;
    let mut last_forced_kf = start;
    let mut last_rx = Instant::now();
    let mut timeout_ms = 0u64;
    // Chunks go out at or below the session's datagram, which the chunk the
    // host chose for video gives back.
    let datagram = chunk + DATA_OVERHEAD + FRAG_HEADER_LEN;
    let mut share = match clipboard.negotiate(conn.welcome.features, "host") {
        Ok(backend) => Some(Share::start(backend, datagram, clip::CLIENT_RATE_BPS, start)),
        Err(line) => {
            log!("{line}");
            None
        }
    };
    let mut next_clip_tick = start + IDLE_WAIT_US;
    let mut paste_armed = share.is_some() && test_paste_armed(paste_wanted);

    // Per-interval stats.
    let mut st_start = start;
    let mut st_frames = 0u64;
    let mut st_bytes = 0u64;
    let mut st_lat_sum = 0u64;
    let mut st_lat_n = 0u64;
    let mut st_handler_sum = 0u64;

    let exit = loop {
        if stop.load(Ordering::Relaxed) {
            break Exit::Local;
        }
        // A host the relay reports anew has no session with us (one atomic load).
        if conn.relayed && relay.as_deref().is_some_and(|r| r.hosts_seen() > conn.hosts_seen) {
            break Exit::NewHost;
        }
        // Wake quickly while repairs or input acks are pending, and when the
        // clipboard next has something to send; otherwise idle.
        let mut want_ms = if video.busy() || cursor.busy() || input.has_unacked() { 1 } else { IDLE_WAIT_US / 1000 };
        if let Some(share) = share.as_ref() {
            let now = now_us();
            let due = share.next_due(now).map_or(next_clip_tick, |d| d.min(next_clip_tick));
            want_ms = want_ms.min((due.saturating_sub(now) / 1000).max(1));
        }
        if want_ms != timeout_ms {
            timeout_ms = want_ms;
            let _ = sock.set_read_timeout(Some(Duration::from_millis(want_ms)));
        }
        match sock.recv(&mut buf) {
            Ok(n) => {
                // Anything that does not authenticate is ignored outright.
                let plain: &[u8] = link.secure.open(&buf[..n], &mut plain_buf).unwrap_or(&[]);
                if !plain.is_empty() {
                    last_rx = Instant::now();
                }
                match wire::parse(plain) {
                    Some(Packet::Frag(h, payload)) if h.kind == pt::VIDEO => {
                        video.push(&h, payload, now_us());
                        while let Some(frame) = video.pop() {
                            let t0 = now_us();
                            let ok = handler.video_frame(&frame);
                            let t1 = now_us();
                            st_frames += 1;
                            st_bytes += frame.data.len() as u64;
                            st_handler_sum += t1 - t0;
                            let dts = prev_ts.map(|p| frame.ts_us.wrapping_sub(p) as i64);
                            prev_ts = Some(frame.ts_us);
                            if let Some(cap_local) = clock.peer_to_local(frame.ts_us) {
                                let lat = t1.saturating_sub(cap_local);
                                st_lat_sum += lat;
                                st_lat_n += 1;
                                let delay = frame.first_rx_us.saturating_sub(cap_local);
                                st_delay_sum += delay;
                                st_delay_min = st_delay_min.min(delay);
                                st_delay_n += 1;
                                if trace_rate {
                                    let t = frame.first_rx_us.saturating_sub(start);
                                    log!("{}", rate_frame_line(t, frame.id, frame.data.len(), dts, delay));
                                }
                            }
                            video.recycle(frame.data);
                            if !ok {
                                video.force_keyframe(t1);
                                link.send(&wire::req_keyframe());
                            }
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                    }
                    Some(Packet::Frag(h, payload)) if h.kind == pt::CURSOR => {
                        cursor.push(&h, payload, now_us());
                        while let Some(msg) = cursor.pop() {
                            if let Some(shape) = CursorShape::decode(&msg.data) {
                                cursor_serial = msg.id;
                                handler.cursor_shape(shape);
                            }
                            cursor.recycle(msg.data);
                        }
                    }
                    Some(Packet::InputAck(seq)) => input.on_ack(seq),
                    Some(Packet::Pong { id: _, t_us, peer_t_us }) => {
                        clock.add_sample(t_us, peer_t_us, now_us());
                        if let Some(rtt) = clock.rtt_us() {
                            video.set_rtt_us(rtt);
                            cursor.set_rtt_us(rtt);
                        }
                    }
                    Some(Packet::Status { cursor_serial: _, cursor_visible: v, input_blocked: b }) => {
                        if v != cursor_visible {
                            cursor_visible = v;
                            handler.cursor_visible(v);
                        }
                        input_flag(handler, input_blocked, b);
                    }
                    Some(Packet::Clip(c)) => {
                        if let Some(share) = share.as_mut() {
                            share.on_chunk(&c, now_us(), &mut |p: &[u8]| link.send(p));
                        }
                    }
                    Some(Packet::ClipAck(a)) => {
                        if let Some(share) = share.as_mut() {
                            let mut first = false;
                            share.on_ack(&a, now_us(), &mut |p: &[u8]| {
                                first |= paste_armed && first_chunk(p);
                                link.send(p)
                            });
                            if first {
                                paste_armed = false;
                                test_paste(input);
                            }
                        }
                    }
                    Some(Packet::Bye(reason)) => break Exit::Host(reason),
                    _ => {}
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset) => {
                // The host's port is closed: it exited without saying goodbye.
                if last_rx.elapsed() > Duration::from_millis(500) {
                    break Exit::HostTimeout;
                }
            }
            Err(e) => break Exit::Error(network_error(&e)),
        }

        handler.idle();
        if let Some((start, max)) = take_changes(handler, opts.bitrate_kbps, &conn.welcome, changes) {
            rate = RateControl::new(start, max);
            link.send(&wire::set_bitrate(start));
        }
        if !changes.retune.is_empty() {
            break Exit::Retune;
        }

        let now = now_us();
        video.poll(now, |a| match a {
            Action::Nack { frame_id, frags } => {
                wire::nack(&mut out, pt::VIDEO, frame_id, frags);
                link.send(&out);
            }
            Action::RequestKeyframe => {
                link.send(&wire::req_keyframe());
            }
        });
        cursor.poll(now, |a| {
            if let Action::Nack { frame_id, frags } = a {
                wire::nack(&mut out, pt::CURSOR, frame_id, frags);
                link.send(&out);
            }
        });
        if let Some(share) = share.as_mut() {
            let mut first = false;
            let mut send = |p: &[u8]| {
                first |= paste_armed && first_chunk(p);
                link.send(p)
            };
            share.poll(now, &mut send);
            if now >= next_clip_tick {
                next_clip_tick = now + IDLE_WAIT_US;
                share.tick(&mut send);
            }
            if first {
                paste_armed = false;
                test_paste(input);
            }
        }

        let rtt = clock.rtt_us().unwrap_or(5_000);
        input.resend_if_stale(now, (rtt + rtt / 2).clamp(4_000, 100_000));

        // Ping fast at first so the clock offset settles, then relax.
        let ping_every = if now - start < 1_000_000 { 50_000 } else { PING_INTERVAL_US };
        if now.saturating_sub(last_ping) >= ping_every {
            last_ping = now;
            ping_id = ping_id.wrapping_add(1);
            link.send(&wire::ping(ping_id, now, cursor_serial));
        }

        // Test hook: a static desktop produces no frames; periodic keyframe
        // requests keep the stream flowing and exercise the IDR path.
        if let Some(every) = keyframe_every_us {
            if now - last_forced_kf >= every {
                last_forced_kf = now;
                link.send(&wire::req_keyframe());
            }
        }

        if last_rx.elapsed() > HOST_TIMEOUT {
            break Exit::HostTimeout;
        }
        if cut_at.is_some_and(|t| Instant::now() >= t) {
            break Exit::Error("test: dropped the session without a goodbye (--test-reconnect)".into());
        }

        if now - st_start >= 1_000_000 {
            let dt = (now - st_start) as f64 / 1e6;
            let ms = |us: u64, n: u64| us as f64 / n as f64 / 1000.0;
            handler.stats(&Stats {
                fps: st_frames as f64 / dt,
                mbps: st_bytes as f64 * 8.0 / dt / 1e6,
                latency_ms: (st_lat_n > 0).then(|| ms(st_lat_sum, st_lat_n)),
                handler_ms: if st_frames > 0 { ms(st_handler_sum, st_frames) } else { 0.0 },
                rtt_ms: clock.rtt_us().map(|r| r as f64 / 1000.0),
                frames_dropped: video.stats.frames_dropped,
                nacks: video.stats.nacks_sent,
                keyframe_requests: video.stats.keyframe_requests,
                duplicate_frags: video.stats.duplicate_frags,
                relayed: conn.relayed,
            });
            // Ask the host for less (or more) if the path changed.
            let iv = interval_sample(&IntervalCounts {
                frames: st_frames,
                bits: st_bytes * 8,
                delay_sum_us: st_delay_sum,
                delay_min_us: st_delay_min,
                delay_n: st_delay_n,
                dropped: video.stats.frames_dropped - prev_dropped,
                nacks: video.stats.nacks_sent - prev_nacks,
                rtt_us: clock.rtt_us().unwrap_or(5_000),
            });
            if trace_rate {
                log!("{}", rate_interval_line(now.saturating_sub(start), &iv));
            }
            prev_dropped = video.stats.frames_dropped;
            prev_nacks = video.stats.nacks_sent;
            (st_delay_sum, st_delay_min, st_delay_n) = (0, u64::MAX, 0);
            if let Some(kbps) = rate.update(&iv.sample) {
                log!("network conditions changed: asking the host for {:.1} Mbit/s", kbps as f64 / 1000.0);
                link.send(&wire::set_bitrate(kbps));
            }
            st_start = now;
            st_frames = 0;
            st_bytes = 0;
            st_lat_sum = 0;
            st_lat_n = 0;
            st_handler_sum = 0;
            if let Some(r) = relay.as_deref_mut() {
                r.tick();
                if conn.relayed && r.status() == Some(Status::ClosedByHost) {
                    break Exit::RelayClosed;
                }
            }
        }
    };

    if let Some(share) = share.take() {
        log!("clipboard: {}", share.totals());
    }
    if exit == Exit::Local {
        for _ in 0..3 {
            link.send(&wire::bye(bye::QUIT));
        }
    }
    exit
}

/// Worth connecting again (with a relay configured): the session was lost,
/// not ended. Never after the host said goodbye or replaced this client.
fn retryable(exit: &Exit) -> bool {
    match exit {
        Exit::HostTimeout | Exit::NewHost | Exit::RelayClosed | Exit::Error(_) => true,
        Exit::Host(reason) => matches!(*reason, bye::TIMEOUT | bye::UNKNOWN_SESSION),
        // A retune connects again by itself, relay or not.
        Exit::Local | Exit::Retune => false,
    }
}

/// 75 to 125 % of `d`, so clients cut at the same moment do not all come back
/// at the same moment. The clock's low bits are random enough for that.
fn jittered(d: Duration) -> Duration {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |t| t.subsec_nanos());
    d.mul_f64(0.75 + f64::from(nanos % 1000) / 2000.0)
}

/// Sleeps `d` unless `stop` is set first; false if it was.
fn wait_unless_stopped(d: Duration, stop: &AtomicBool) -> bool {
    let until = Instant::now() + d;
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

/// A retune left `conn`'s session running at the host for the next one to
/// replace; with no next one, it gets the goodbye a window closing sends.
fn retune_goodbye(conn: &Connection) -> Exit {
    for _ in 0..3 {
        conn.link.send(&wire::bye(bye::QUIT));
    }
    if conn.relayed {
        std::thread::sleep(hyperspace_bridge::GOODBYE_PAUSE);
    }
    Exit::Local
}

/// Runs sessions until one ends for good. With a relay configured, a lost
/// session (silence, a new host at the relay, the host closing the relayed
/// connection) is followed by a new connect, racing the direct addresses and
/// the relay again, with a growing wait between attempts. `on_connect` sees
/// each new connection; the handler hears about it through `new_session`.
/// A setting the handler changes (see [`Handler::control`]) holds for every
/// later connect; one the hello carries is followed by a connect at once,
/// relay or not. Changes made meanwhile join that connect's hello. If the
/// host refuses it, or no connect with the changes succeeds, the next one
/// goes back to the settings from before them; the handler hears which
/// changes took and which did not.
#[allow(clippy::too_many_arguments)]
pub fn run_sessions(
    opts: &Options,
    mut conn: Connection,
    input: &InputTx,
    stop: &AtomicBool,
    handler: &mut dyn Handler,
    keyframe_every_us: Option<u64>,
    mut relay: Option<&mut Relay>,
    on_connect: &mut dyn FnMut(&Connection),
) -> Exit {
    let mut opts = opts.clone();
    let mut wait = RETRY_FIRST;
    let mut cut = opts.cut_first_session;
    // What the handler last heard in this session, about refused input.
    let mut input_blocked = false;
    let mut changes = Changes::default();
    loop {
        let began = Instant::now();
        let exit = receive_loop(
            &conn,
            &opts,
            input,
            stop,
            handler,
            keyframe_every_us,
            cut.take(),
            relay.as_deref_mut(),
            &mut input_blocked,
            &mut changes,
        );
        let (before, mut pending) = settle(&mut changes, &mut opts);
        input_flag_session_ended(handler, &mut input_blocked);
        let retune = exit == Exit::Retune;
        if retune {
            if stop.load(Ordering::Relaxed) {
                return retune_goodbye(&conn);
            }
            wait = RETRY_FIRST;
            handler.retuning();
            log!("{}: connecting again", exit.describe());
        } else if relay.is_none() || stop.load(Ordering::Relaxed) || !retryable(&exit) {
            if exit == Exit::Local && conn.relayed {
                // The goodbyes are queued on the relay link: give it a moment
                // to carry them before it closes.
                std::thread::sleep(hyperspace_bridge::GOODBYE_PAUSE);
            }
            return exit;
        } else {
            if began.elapsed() >= STABLE_SESSION {
                wait = RETRY_FIRST;
            }
            log!("{}; connecting again", clause(&exit.describe()));
        }
        let mut attempts = 0;
        // A retune's first connect does not wait.
        let mut at_once = retune;
        // Back on the settings from before the changes: no more until a
        // session is up with them.
        let mut fallen_back = false;
        let next = loop {
            if !std::mem::take(&mut at_once) {
                if !wait_unless_stopped(jittered(wait), stop) {
                    break Err(Exit::Local);
                }
                wait = (wait * 2).min(RETRY_MAX);
            }
            if !fallen_back {
                // Made while this connect was on its way: one hello for all.
                take_controls(handler, &mut opts, &mut pending, &mut attempts);
            }
            let e = match try_connect(&opts, relay.as_deref_mut(), stop) {
                Ok(c) => break Ok(c),
                Err(_) if stop.load(Ordering::Relaxed) => break Err(Exit::Local),
                Err(e) => e,
            };
            attempts += 1;
            let refused = matches!(e, Failed::Refused(_));
            match after_failure(refused, pending > 0, attempts) {
                Next::Retry => {
                    log!("{}", e.text());
                    log!("connecting again");
                }
                Next::GiveUp => break Err(Exit::Error(e.text())),
                Next::FallBack => {
                    log!("{}", e.text());
                    log!("connecting again with the settings from before the change");
                    refuse_changes(handler, std::mem::take(&mut pending), refused);
                    opts = before.clone();
                    (fallen_back, attempts, at_once, wait) = (true, 0, true, RETRY_FIRST);
                }
            }
        };
        conn = match next {
            Ok(c) => c,
            Err(exit) => {
                if retune {
                    retune_goodbye(&conn);
                }
                return exit;
            }
        };
        if pending > 0 {
            handler.changes_applied(pending);
        }
        on_connect(&conn);
        input.set_link(conn.link.clone());
        handler.new_session(&conn.welcome, conn.relayed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_paste_follows_a_copys_first_chunk_and_is_a_ctrl_v_then_shift() {
        let data = [0u8; 16];
        let c = wire::ClipChunk { id: 1, index: 0, total: 32, chunk_size: 16, data: &data };
        let mut v = Vec::new();
        wire::clip(&mut v, &c);
        assert!(first_chunk(&v));
        wire::clip(&mut v, &wire::ClipChunk { index: 1, ..c });
        assert!(!first_chunk(&v));
        let ack = wire::ClipAck { id: 1, cum: 0, latest: 0, bits: 0, refused: false };
        assert!(!first_chunk(&wire::clip_ack(&ack)));
        assert!(!first_chunk(&[]));
        // Ctrl+V pressed and let go, then Shift: every key down comes up.
        let key = |sc: u16, down: bool| InputEvent::Key { scancode: sc, down };
        assert_eq!(
            TEST_PASTE_KEYS,
            [key(0x1d, true), key(0x2f, true), key(0x2f, false), key(0x1d, false), key(0x2a, true), key(0x2a, false)]
        );
    }

    #[test]
    fn a_blocking_tunnel_points_to_the_relay_when_none_is_set() {
        let without = through_tunnel("utun4", false);
        assert_eq!(
            without,
            "traffic to this public address leaves through utun4 - a VPN or security client - which commonly blocks \
             direct UDP like this; the host's relay (--relay URL) carries the session over HTTPS instead"
        );
        let with = through_tunnel("utun4", true);
        assert_eq!(
            with,
            "traffic to this public address leaves through utun4 - a VPN or security client - which commonly blocks \
             direct UDP like this; if the relay is blocked as well, this network does not allow the session; its \
             administrators decide what it lets through"
        );
        for line in [&without, &with] {
            assert!(!line.contains("e.g."), "{line}");
            assert!(!line.contains('\n'), "{line}");
        }
    }

    #[test]
    fn only_lost_sessions_are_retried() {
        for exit in [Exit::HostTimeout, Exit::NewHost, Exit::RelayClosed, Exit::Error("network error: x".into())] {
            assert!(retryable(&exit), "{exit:?}");
        }
        assert!(retryable(&Exit::Host(bye::TIMEOUT)));
        assert!(retryable(&Exit::Host(bye::UNKNOWN_SESSION)));
        // The host said goodbye, another client took over, or we stopped. A
        // retune is not a retry: it connects again by itself.
        for exit in
            [Exit::Local, Exit::Retune, Exit::Host(bye::QUIT), Exit::Host(bye::REPLACED), Exit::Host(bye::STREAM_ENDED)]
        {
            assert!(!retryable(&exit), "{exit:?}");
        }
    }

    fn welcome(start: u32, max: u32) -> Welcome {
        Welcome {
            nonce: 1,
            session: 2,
            codec: wire::Codec::Hevc,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: start,
            max_bitrate_kbps: max,
            chunk: 1200,
            features: Some(0),
        }
    }

    #[test]
    fn a_bitrate_under_the_ceiling_goes_out_live() {
        use BitratePlan::*;
        // The host's own choice: 10 Mbit/s to start, up to 40.
        let w = welcome(10_000, 40_000);
        assert_eq!(bitrate_plan(0, &w, 20_000), Live { start: 20_000, max: 20_000 });
        assert_eq!(bitrate_plan(0, &w, 40_000), Live { start: 40_000, max: 40_000 });
        // Back to the host's choice: the session's own start and ceiling.
        assert_eq!(bitrate_plan(0, &w, 0), Live { start: 10_000, max: 40_000 });
        // Above the ceiling only a new hello can ask.
        assert_eq!(bitrate_plan(0, &w, 80_000), Reconnect);
    }

    #[test]
    fn leaving_an_asked_bitrate_for_auto_takes_a_new_session() {
        use BitratePlan::*;
        // The hello asked for 20: the host gave 20 to 20.
        let w = welcome(20_000, 20_000);
        assert_eq!(bitrate_plan(20_000, &w, 0), Reconnect);
        assert_eq!(bitrate_plan(20_000, &w, 5_000), Live { start: 5_000, max: 5_000 });
        assert_eq!(bitrate_plan(20_000, &w, 20_000), Live { start: 20_000, max: 20_000 });
        assert_eq!(bitrate_plan(20_000, &w, 40_000), Reconnect);
    }

    #[test]
    fn a_host_held_bitrate_is_not_asked_again() {
        use BitratePlan::*;
        // The hello asked for 80 and the PC keeps its own 30: a new session
        // would get 30 again.
        let w = welcome(30_000, 30_000);
        assert_eq!(bitrate_plan(80_000, &w, 80_000), Live { start: 30_000, max: 30_000 });
        // A host with no ceiling takes no change at all.
        assert_eq!(bitrate_plan(0, &welcome(8_000, 0), 20_000), Fixed);
        assert_eq!(bitrate_plan(0, &welcome(8_000, 0), 0), Fixed);
    }

    fn options() -> Options {
        Options {
            key: Key::from_bytes([7; 32]),
            candidates: vec![],
            lookup: false,
            timeout: Duration::from_secs(1),
            fps: 0,
            bitrate_kbps: 0,
            codecs: 3,
            max_datagram: 1200,
            cut_first_session: None,
            clipboard: Setting::Unavailable,
            test_paste: false,
            mic: false,
        }
    }

    /// The window's side: changes waiting to be taken, and what it heard.
    #[derive(Default)]
    struct Window {
        waiting: std::collections::VecDeque<Control>,
        applied: Vec<usize>,
        refused: Vec<(usize, bool)>,
    }

    impl Window {
        fn with(changes: impl IntoIterator<Item = Control>) -> Window {
            Window { waiting: changes.into_iter().collect(), ..Window::default() }
        }
    }

    impl Handler for Window {
        fn video_frame(&mut self, _: &Frame) -> bool {
            true
        }
        fn cursor_shape(&mut self, _: CursorShape) {}
        fn cursor_visible(&mut self, _: bool) {}
        fn input_blocked(&mut self, _: bool) {}
        fn input_blocked_reset(&mut self) {}
        fn stats(&mut self, _: &Stats) {}
        fn control(&mut self) -> Option<Control> {
            self.waiting.pop_front()
        }
        fn changes_applied(&mut self, n: usize) {
            self.applied.push(n);
        }
        fn changes_refused(&mut self, n: usize, refused: bool) {
            self.refused.push((n, refused));
        }
    }

    fn names(changes: &[Control]) -> Vec<String> {
        changes.iter().map(|c| format!("{c:?}")).collect()
    }

    #[test]
    fn bitrates_go_live_until_a_change_needs_a_new_session() {
        use Control::*;
        let w = welcome(10_000, 40_000);
        let mut h = Window::with([Bitrate(20_000), Bitrate(30_000), Fps(30), Bitrate(5_000)]);
        let mut changes = Changes::default();
        // The last live one goes to the host; the bitrate after the frame
        // rate waits with it for the new hello, in order.
        assert_eq!(take_changes(&mut h, 0, &w, &mut changes), Some((30_000, 30_000)));
        assert_eq!(names(&changes.live), names(&[Bitrate(20_000), Bitrate(30_000)]));
        assert_eq!(names(&changes.retune), names(&[Fps(30), Bitrate(5_000)]));
        assert_eq!(h.applied, [2]);
        // Taken before the session ends: it waits too.
        h.waiting.push_back(Bitrate(10_000));
        assert_eq!(take_changes(&mut h, 0, &w, &mut changes), None);
        assert_eq!(changes.retune.len(), 3);
        assert_eq!(h.applied, [2]);
        // Nothing waiting: nothing to hear.
        let mut changes = Changes::default();
        assert_eq!(take_changes(&mut h, 0, &w, &mut changes), None);
        assert_eq!(h.applied, [2]);
    }

    #[test]
    fn a_host_that_keeps_its_bitrate_takes_the_change_as_in_use() {
        let mut h = Window::with([Control::Bitrate(20_000)]);
        let mut changes = Changes::default();
        assert_eq!(take_changes(&mut h, 0, &welcome(8_000, 0), &mut changes), None);
        assert_eq!((changes.live.len(), changes.retune.len()), (1, 0));
        assert_eq!(h.applied, [1]);
    }

    #[test]
    fn a_refused_change_goes_back_to_what_the_session_had() {
        use Control::*;
        let mut opts = options();
        let mut changes = Changes { live: vec![Bitrate(20_000)], retune: vec![Codecs(1), Fps(30)] };
        let (before, pending) = settle(&mut changes, &mut opts);
        // The live bitrate holds either way; the rest only if the host takes it.
        assert_eq!((before.bitrate_kbps, before.codecs, before.fps), (20_000, 3, 0));
        assert_eq!((opts.bitrate_kbps, opts.codecs, opts.fps), (20_000, 1, 30));
        assert_eq!(pending, 2);
        assert!(changes.live.is_empty() && changes.retune.is_empty());
    }

    #[test]
    fn changes_made_during_a_connect_join_its_hello() {
        use Control::*;
        let mut opts = options();
        let mut h = Window::with([Codecs(2), Fps(30)]);
        let (mut pending, mut attempts) = (1, 2);
        take_controls(&mut h, &mut opts, &mut pending, &mut attempts);
        assert_eq!((opts.codecs, opts.fps), (2, 30));
        assert_eq!((pending, attempts), (3, 0));
        assert!(h.waiting.is_empty());
        attempts = 1;
        take_controls(&mut h, &mut opts, &mut pending, &mut attempts);
        assert_eq!((pending, attempts), (3, 1));
    }

    #[test]
    fn a_change_made_while_connecting_again_gets_its_own_tries() {
        use Next::*;
        let (mut opts, mut pending, mut attempts) = (options(), 0, 0);
        let mut h = Window::default();
        // As in `run_sessions`: one connect, the changes taken first; back
        // to the old settings, the window is told why.
        let mut fail = |h: &mut Window, refused: bool| {
            take_controls(h, &mut opts, &mut pending, &mut attempts);
            attempts += 1;
            let next = after_failure(refused, pending > 0, attempts);
            if next == FallBack {
                refuse_changes(h, std::mem::take(&mut pending), refused);
            }
            next
        };
        // The link is lost; the PC does not answer, twice.
        assert_eq!(fail(&mut h, false), Retry);
        assert_eq!(fail(&mut h, false), Retry);
        // A change made then: the PC never saw it, so it is not put back
        // after the next failure, but after as many as any connect gets,
        // and not as refused.
        h.waiting.push_back(Control::Fps(30));
        for _ in 1..RETRY_ATTEMPTS {
            assert_eq!(fail(&mut h, false), Retry);
        }
        assert!(h.refused.is_empty());
        assert_eq!(fail(&mut h, false), FallBack);
        assert_eq!(h.refused, [(1, false)]);
        // A refusal puts it back at once, whatever came before, as refused.
        let (mut opts, mut pending, mut attempts) = (options(), 0, 0);
        let mut h = Window::default();
        let mut fail = |h: &mut Window, refused: bool| {
            take_controls(h, &mut opts, &mut pending, &mut attempts);
            attempts += 1;
            let next = after_failure(refused, pending > 0, attempts);
            if next == FallBack {
                refuse_changes(h, std::mem::take(&mut pending), refused);
            }
            next
        };
        assert_eq!(fail(&mut h, false), Retry);
        assert_eq!(fail(&mut h, false), Retry);
        h.waiting.push_back(Control::Codecs(1));
        assert_eq!(fail(&mut h, true), FallBack);
        assert_eq!(h.refused, [(1, true)]);
    }

    #[test]
    fn a_failed_connect_with_changes_goes_back_to_the_old_settings() {
        use Next::*;
        // The host turned the new hello down: back at once.
        assert_eq!(after_failure(true, true, 1), FallBack);
        // No answer with the changes, attempt after attempt: back too.
        assert_eq!(after_failure(false, true, 1), Retry);
        assert_eq!(after_failure(false, true, RETRY_ATTEMPTS - 1), Retry);
        assert_eq!(after_failure(false, true, RETRY_ATTEMPTS), FallBack);
        // Nothing changed (or already back): as before the menu.
        assert_eq!(after_failure(true, false, 1), Retry);
        assert_eq!(after_failure(false, false, RETRY_ATTEMPTS - 1), Retry);
        assert_eq!(after_failure(true, false, RETRY_ATTEMPTS), GiveUp);
        assert_eq!(after_failure(false, false, RETRY_ATTEMPTS), GiveUp);
    }

    #[test]
    fn changes_still_waiting_go_back_with_the_refused_ones() {
        let mut h = Window::with([Control::Fps(30)]);
        refuse_changes(&mut h, 2, true);
        assert_eq!(h.refused, [(3, true)]);
        assert!(h.waiting.is_empty());
        let mut h = Window::with([Control::Fps(30)]);
        refuse_changes(&mut h, 1, false);
        assert_eq!(h.refused, [(2, false)]);
    }

    #[test]
    fn only_a_host_that_cannot_start_the_stream_refuses_the_change() {
        assert_eq!(
            refusal(bye::INIT_FAILED),
            Failed::Refused(format!("host refused the connection: {}", bye::describe(bye::INIT_FAILED)))
        );
        for reason in [bye::QUIT, bye::REPLACED, bye::VERSION_MISMATCH] {
            assert!(matches!(refusal(reason), Failed::Other(_)), "{reason}");
        }
        assert_eq!(Failed::from("stopped").text(), "stopped");
    }

    /// A host on the loopback: it answers each hello with the goodbye
    /// `answer` gives, or else with a welcome, and keeps every hello it saw.
    struct FakeHost {
        addr: SocketAddr,
        hellos: Arc<Mutex<Vec<Hello>>>,
        done: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeHost {
        fn start(answer: fn(&Hello) -> Option<u8>) -> FakeHost {
            let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            sock.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
            let addr = sock.local_addr().unwrap();
            let (hellos, done) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicBool::new(false)));
            let (key, seen, end) = (options().key, hellos.clone(), done.clone());
            let thread = std::thread::spawn(move || {
                // Each client socket's session, and the goodbye it gets.
                let mut peers: Vec<(SocketAddr, secure::Session, Option<u8>)> = Vec::new();
                let (mut buf, mut plain, mut out) = ([0u8; 2048], Vec::new(), Vec::new());
                while !end.load(Ordering::Relaxed) {
                    let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
                    if let Some((_, session, goodbye)) = peers.iter().find(|(p, ..)| *p == from) {
                        // A resent handshake does not open: only a request does.
                        if session.open(&buf[..n], &mut plain) == Some(&wire::req_welcome()[..]) {
                            let reply = match goodbye {
                                Some(reason) => wire::bye(*reason).to_vec(),
                                None => wire::welcome(&welcome(8_000, 40_000)),
                            };
                            session.seal(&reply, &mut out);
                            sock.send_to(&out, from).unwrap();
                        }
                        continue;
                    }
                    let Some((responder, payload)) = secure::Responder::accept(&key, &buf[..n]) else { continue };
                    let Some(Packet::Hello(hello)) = wire::parse(&payload) else { continue };
                    let (session, reply) = responder.finish(&wire::accept(wire::ACCEPT_OK));
                    sock.send_to(&reply, from).unwrap();
                    peers.push((from, session, answer(&hello)));
                    seen.lock().unwrap().push(hello);
                }
            });
            FakeHost { addr, hellos, done, thread: Some(thread) }
        }

        fn options(&self, codecs: u8) -> Options {
            Options { candidates: vec![self.addr], codecs, ..options() }
        }

        /// The codecs each hello offered, in order.
        fn offered(&self) -> Vec<u8> {
            self.hellos.lock().unwrap().iter().map(|h| h.codecs).collect()
        }
    }

    impl Drop for FakeHost {
        fn drop(&mut self) {
            self.done.store(true, Ordering::Relaxed);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// A host held to H.264: it cannot start a stream for a hello that
    /// offers only HEVC.
    fn h264_only(h: &Hello) -> Option<u8> {
        (h.codecs & wire::Codec::H264.mask() == 0).then_some(bye::INIT_FAILED)
    }

    #[test]
    fn a_saved_setting_the_host_refuses_at_launch_falls_back_to_the_defaults() {
        let (hevc, all, stop) = (wire::Codec::Hevc.mask(), wire::CODEC_MASK_ALL, AtomicBool::new(false));
        let host = FakeHost::start(h264_only);
        let (saved, defaults) = (host.options(hevc), host.options(all));
        let (conn, fell_back) = connect_at_launch(&saved, Some(&defaults), None, &stop).unwrap();
        assert!(fell_back);
        assert_eq!(conn.welcome, welcome(8_000, 40_000));
        assert_eq!(host.offered(), [hevc, all]);
        // A host that takes the saved settings: no second hello.
        let host = FakeHost::start(|_| None);
        let (saved, defaults) = (host.options(hevc), host.options(all));
        let (_, fell_back) = connect_at_launch(&saved, Some(&defaults), None, &stop).unwrap();
        assert!(!fell_back);
        assert_eq!(host.offered(), [hevc]);
    }

    #[test]
    fn only_a_refused_hello_with_saved_settings_goes_again_at_launch() {
        let (hevc, all, stop) = (wire::Codec::Hevc.mask(), wire::CODEC_MASK_ALL, AtomicBool::new(false));
        let refused = format!("host refused the connection: {}", bye::describe(bye::INIT_FAILED));
        // The saved settings are the defaults: nothing to fall back to.
        let host = FakeHost::start(h264_only);
        let err = connect_at_launch(&host.options(hevc), None, None, &stop).err();
        assert_eq!(err, Some(refused.clone()));
        assert_eq!(host.offered(), [hevc]);
        // Another goodbye says nothing about the settings: no second hello.
        let host = FakeHost::start(|_| Some(bye::VERSION_MISMATCH));
        let (saved, defaults) = (host.options(hevc), host.options(all));
        let err = connect_at_launch(&saved, Some(&defaults), None, &stop).err();
        assert_eq!(err, Some(format!("host refused the connection: {}", bye::describe(bye::VERSION_MISMATCH))));
        assert_eq!(host.offered(), [hevc]);
        // Refused with the defaults too: that refusal ends the launch.
        let host = FakeHost::start(|_| Some(bye::INIT_FAILED));
        let (saved, defaults) = (host.options(hevc), host.options(all));
        let err = connect_at_launch(&saved, Some(&defaults), None, &stop).err();
        assert_eq!(err, Some(refused));
        assert_eq!(host.offered(), [hevc, all]);
    }

    #[test]
    fn a_change_holds_for_later_connects() {
        let mut opts = options();
        let changes = [
            Control::Bitrate(20_000),
            Control::Fps(30),
            Control::Codecs(1),
            Control::Clipboard(Setting::Off("test")),
        ];
        for c in changes {
            c.apply(&mut opts);
        }
        assert_eq!((opts.bitrate_kbps, opts.fps, opts.codecs), (20_000, 30, 1));
        assert!(matches!(opts.clipboard, Setting::Off("test")));
    }

    #[test]
    fn network_errors_read_plainly() {
        use std::io::Error;
        assert_eq!(
            network_error(&Error::new(ErrorKind::Other, "Connection refused (os error 111)")),
            "network error: Connection refused"
        );
        // Windows ends its messages with a period: "...; connecting again"
        // never reads ".;".
        let windows = "An existing connection was forcibly closed by the remote host.";
        assert_eq!(
            network_error(&Error::new(ErrorKind::ConnectionReset, windows)),
            "network error: An existing connection was forcibly closed by the remote host"
        );
        for code in [1, 10054, 111] {
            let exit = Exit::Error(network_error(&Error::from_raw_os_error(code)));
            let line = format!("{}; connecting again", clause(&exit.describe()));
            assert!(!line.contains("os error") && !line.contains(".;"), "{line:?}");
        }
    }

    #[test]
    fn a_stray_answer_leaves_the_handshake_usable() {
        // A late answer to an earlier handshake (the last session's, on the
        // relay link), or a damaged answer, is ignored, and the real one still
        // completes the handshake. This relies on the noise library putting
        // its state back after a failed read.
        let key = Key::generate();
        let ok = wire::accept(wire::ACCEPT_OK);
        let earlier = Initiator::new(&key, b"earlier");
        let (r, _) = secure::Responder::accept(&key, earlier.packet()).unwrap();
        let (_, stale) = r.finish(&ok);
        let mut init = Initiator::new(&key, b"now");
        let (r, payload) = secure::Responder::accept(&key, init.packet()).unwrap();
        assert_eq!(payload, b"now");
        let (host, real) = r.finish(&ok);
        let mut damaged = real.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(matches!(answer(&mut init, &stale), Ok(None)));
        assert!(matches!(answer(&mut init, &damaged), Ok(None)));
        assert!(matches!(answer(&mut init, &real[..real.len() - 1]), Ok(None)));
        assert!(matches!(answer(&mut init, &[]), Ok(None)));
        let client = match answer(&mut init, &real) {
            Ok(Some(s)) => s,
            other => panic!("the real answer did not complete the handshake: {:?}", other.err()),
        };
        // Both ends hold the same keys.
        let (mut sealed, mut plain) = (Vec::new(), Vec::new());
        client.seal(b"ping", &mut sealed);
        assert_eq!(host.open(&sealed, &mut plain), Some(&b"ping"[..]));
        host.seal(b"pong", &mut sealed);
        assert_eq!(client.open(&sealed, &mut plain), Some(&b"pong"[..]));
    }

    #[test]
    fn retry_waits_are_jittered_within_bounds() {
        for _ in 0..100 {
            let d = jittered(Duration::from_secs(2));
            assert!(d >= Duration::from_millis(1500) && d <= Duration::from_millis(2500), "{d:?}");
        }
    }

    #[test]
    fn waiting_stops_early() {
        let stop = AtomicBool::new(true);
        let t = Instant::now();
        assert!(!wait_unless_stopped(Duration::from_secs(5), &stop));
        assert!(t.elapsed() < Duration::from_secs(1));
        stop.store(false, Ordering::Relaxed);
        assert!(wait_unless_stopped(Duration::from_millis(20), &stop));
    }

    #[test]
    fn stats_line_says_relay() {
        let mut s = Stats::default();
        assert!(!s.summary().contains("relay"));
        s.relayed = true;
        assert!(s.summary().ends_with("  via relay"));
    }

    #[test]
    fn stats_line_counts_duplicates() {
        let mut s = Stats::default();
        assert!(!s.summary().contains("duplicates"));
        s.duplicate_frags = 7;
        s.relayed = true;
        let line = s.summary();
        assert!(line.ends_with("  duplicates 7  via relay"), "{line}");
    }

    /// The ceiling the owner's PC announced in its Welcome, in kbit/s.
    const PC_CEILING_KBPS: u32 = 17_625;

    /// Interval `k` of a still screen as measured on the owner's PC over
    /// loopback: 300 to 1,000-byte frames 15 to 23 ms after capture, one of
    /// them about 100 ms after it, and with `resubmit` the frame the host
    /// re-sends after the late one, at the base delay again. No loss.
    fn still_interval(k: u64, resubmit: bool) -> IntervalCounts {
        let base = |j: u64| 15_000 + (k * 7 + j * 5) % 9 * 1_000;
        let late = 100_000 + (k * 3) % 5 * 1_000;
        let mut delays = vec![base(0), base(1), late];
        if resubmit {
            delays.push(base(2));
        }
        let n = delays.len() as u64;
        let bytes: u64 = (0..n).map(|j| 300 + (k * 131 + j * 277) % 701).sum();
        IntervalCounts {
            frames: n,
            bits: bytes * 8,
            delay_sum_us: delays.iter().sum(),
            delay_min_us: *delays.iter().min().unwrap(),
            delay_n: n,
            dropped: 0,
            nacks: 0,
            rtt_us: 300,
        }
    }

    #[test]
    fn a_still_screen_keeps_the_ceiling() {
        for resubmit in [false, true] {
            let mut rc = RateControl::new(PC_CEILING_KBPS, PC_CEILING_KBPS);
            for k in 0..70 {
                let iv = interval_sample(&still_interval(k, resubmit));
                assert!(iv.gated && iv.bits < 100_000, "{k}: {iv:?}");
                assert_eq!(iv.sample.delay_avg_us, None, "{k}");
                assert!(iv.raw_mean_us.is_some() && iv.sample.delay_min_us.is_some(), "{k}");
                assert_eq!(rc.update(&iv.sample), None, "resubmit {resubmit}, interval {k}");
                assert_eq!(rc.current_kbps(), PC_CEILING_KBPS, "resubmit {resubmit}, interval {k}");
            }
        }
    }

    #[test]
    fn the_same_still_screen_cuts_without_the_gate() {
        // What 0.3.2 fed: the same intervals with their mean delay.
        let ungated = |c: &IntervalCounts| {
            let iv = interval_sample(c);
            Sample { delay_avg_us: iv.raw_mean_us, ..iv.sample }
        };
        // Three frames: every interval cuts, down to the 1 Mbit/s floor.
        let mut rc = RateControl::new(PC_CEILING_KBPS, PC_CEILING_KBPS);
        assert_eq!(rc.update(&ungated(&still_interval(0, false))), Some(PC_CEILING_KBPS * 3 / 4));
        for k in 1..70 {
            rc.update(&ungated(&still_interval(k, false)));
        }
        assert_eq!(rc.current_kbps(), 1_000);
        // With the re-sent frame the mean sits nearer the limit, and it still
        // cuts.
        let mut rc = RateControl::new(PC_CEILING_KBPS, PC_CEILING_KBPS);
        let mut cuts = 0;
        for k in 0..70 {
            let before = rc.current_kbps();
            rc.update(&ungated(&still_interval(k, true)));
            cuts += u32::from(rc.current_kbps() < before);
        }
        assert!(cuts > 0 && rc.current_kbps() < PC_CEILING_KBPS, "{cuts} cuts, {} kbit/s", rc.current_kbps());
    }

    #[test]
    fn the_gate_opens_at_100_kbit() {
        assert!(delay_gated(0));
        assert!(delay_gated(99_999));
        assert!(!delay_gated(100_000));
        assert!(!delay_gated(100_001));
        // In bytes, as the receive loop counts them: 12,499 bytes are 99,992
        // bits, 12,500 bytes 100,000.
        assert!(delay_gated(12_499 * 8));
        assert!(!delay_gated(12_500 * 8));

        let mut c = still_interval(0, false);
        c.bits = 99_999;
        let iv = interval_sample(&c);
        assert!(iv.gated);
        assert_eq!(iv.sample.delay_avg_us, None);
        // The high-delay shape, ungated from 100,000 bits on: it cuts as in
        // 0.3.2.
        c.bits = 100_000;
        let iv = interval_sample(&c);
        assert!(!iv.gated);
        assert_eq!(iv.sample.delay_avg_us, Some(45_000));
        assert_eq!(iv.sample.delay_avg_us, iv.raw_mean_us);
        let mut rc = RateControl::new(PC_CEILING_KBPS, PC_CEILING_KBPS);
        assert_eq!(rc.update(&iv.sample), Some(PC_CEILING_KBPS * 3 / 4));
    }

    #[test]
    fn the_gate_changes_only_the_mean_delay() {
        let c = IntervalCounts {
            frames: 4,
            bits: 99_999,
            delay_sum_us: 160_000,
            delay_min_us: 17_000,
            delay_n: 4,
            dropped: 2,
            nacks: 5,
            rtt_us: 41_000,
        };
        for bits in [99_999, 100_000] {
            let iv = interval_sample(&IntervalCounts { bits, ..c });
            let s = iv.sample;
            assert_eq!(iv.gated, bits == 99_999);
            assert_eq!(s.delay_avg_us, if iv.gated { None } else { Some(40_000) });
            assert_eq!(iv.raw_mean_us, Some(40_000));
            assert_eq!((s.frames, s.delay_min_us, s.dropped, s.nacks, s.rtt_us), (4, Some(17_000), 2, 5, 41_000));
        }
        // No delay samples: no mean and no minimum, gated or not, as in 0.3.2.
        for bits in [0, 100_000] {
            let iv = interval_sample(&IntervalCounts { bits, delay_sum_us: 0, delay_min_us: u64::MAX, delay_n: 0, ..c });
            assert_eq!((iv.sample.delay_avg_us, iv.sample.delay_min_us, iv.raw_mean_us), (None, None, None));
        }
    }

    #[test]
    fn loss_still_cuts_in_a_gated_interval() {
        // A frame lost for good: a quarter less (rate.rs:215-216).
        let mut c = still_interval(0, false);
        c.dropped = 1;
        let iv = interval_sample(&c);
        assert!(iv.gated);
        let mut rc = RateControl::new(PC_CEILING_KBPS, PC_CEILING_KBPS);
        assert_eq!(rc.update(&iv.sample), Some(13_218));
        // Repairs for more than one frame in five: a tenth less
        // (rate.rs:218-220). One nack among three frames.
        let mut c = still_interval(0, false);
        c.nacks = 1;
        let iv = interval_sample(&c);
        assert!(iv.gated && iv.sample.nacks * 5 > iv.sample.frames);
        let mut rc = RateControl::new(PC_CEILING_KBPS, PC_CEILING_KBPS);
        assert_eq!(rc.update(&iv.sample), Some(15_862));
    }

    #[test]
    fn gated_intervals_climb_back_to_the_ceiling() {
        let mut rc = RateControl::new(PC_CEILING_KBPS, PC_CEILING_KBPS);
        let mut lost = still_interval(0, false);
        lost.dropped = 1;
        // 17,625 * 3 / 4 = 13,218 (rate.rs:216).
        assert_eq!(rc.update(&interval_sample(&lost).sample), Some(13_218));
        // Then clean, gated intervals. rate.rs:223-226: the third clean
        // interval in a row raises the target by a tenth plus 100 kbit/s,
        // and so does each one after it, up to the ceiling:
        // 13,218 * 11 / 10 + 100 = 14,639; 14,639 * 11 / 10 + 100 = 16,202;
        // 16,202 * 11 / 10 + 100 = 17,922, capped at 17,625. rate.rs:229-232
        // asks the host for each, as each moves more than 1/25.
        let expected = [
            (13_218, None),
            (13_218, None),
            (14_639, Some(14_639)),
            (16_202, Some(16_202)),
            (17_625, Some(17_625)),
        ];
        for (k, (kbps, asked)) in (1..).zip(expected) {
            let iv = interval_sample(&still_interval(k, false));
            assert!(iv.gated, "{k}");
            assert_eq!(rc.update(&iv.sample), asked, "interval {k}");
            assert_eq!(rc.current_kbps(), kbps, "interval {k}");
        }
        for k in 6..70 {
            assert_eq!(rc.update(&interval_sample(&still_interval(k, true)).sample), None, "interval {k}");
            assert_eq!(rc.current_kbps(), PC_CEILING_KBPS, "interval {k}");
        }
    }

    #[test]
    fn the_rate_trace_is_on_only_for_exactly_1() {
        assert!(rate_trace_enabled(Some("1")));
        for v in [None, Some(""), Some("0"), Some("true"), Some(" 1"), Some("1 "), Some("01")] {
            assert!(!rate_trace_enabled(v), "{v:?}");
        }
    }

    #[test]
    fn rate_trace_lines() {
        assert_eq!(
            rate_frame_line(2_345_678, 4_123, 873, Some(100_250), 118_400),
            "rate f t=2345678 id=4123 bytes=873 dts=100250 raw=118400"
        );
        assert_eq!(rate_frame_line(12, 0, 300, None, 15_000), "rate f t=12 id=0 bytes=300 dts=none raw=15000");
        assert_eq!(rate_frame_line(12, 7, 300, Some(-3), 0), "rate f t=12 id=7 bytes=300 dts=-3 raw=0");

        let c = IntervalCounts {
            frames: 3,
            bits: 99_999,
            delay_sum_us: 138_000,
            delay_min_us: 18_000,
            delay_n: 3,
            dropped: 0,
            nacks: 0,
            rtt_us: 412,
        };
        assert_eq!(
            rate_interval_line(3_000_125, &interval_sample(&c)),
            "rate i t=3000125 frames=3 kbit=99 mean=46000 min=18000 dropped=0 nacks=0 rtt=412 gated=1"
        );
        assert_eq!(
            rate_interval_line(3_000_125, &interval_sample(&IntervalCounts { bits: 100_000, dropped: 1, nacks: 4, ..c })),
            "rate i t=3000125 frames=3 kbit=100 mean=46000 min=18000 dropped=1 nacks=4 rtt=412 gated=0"
        );
        let empty = IntervalCounts { frames: 0, bits: 0, delay_sum_us: 0, delay_min_us: u64::MAX, delay_n: 0, ..c };
        assert_eq!(
            rate_interval_line(0, &interval_sample(&empty)),
            "rate i t=0 frames=0 kbit=0 mean=none min=none dropped=0 nacks=0 rtt=412 gated=1"
        );
        // kbit is the same interval's bits, truncated: 100 or more exactly
        // when the gate is open.
        for bits in [0, 999, 1_000, 99_000, 99_999, 100_000, 100_999, 101_000, 17_625_000] {
            let line = rate_interval_line(1, &interval_sample(&IntervalCounts { bits, ..c }));
            let kbit: u64 = line.split(" kbit=").nth(1).unwrap().split(' ').next().unwrap().parse().unwrap();
            assert_eq!(kbit, bits / 1000, "{line}");
            assert_eq!(kbit >= 100, line.ends_with(" gated=0"), "{line}");
            assert!(line.chars().all(|ch| ch.is_ascii_alphanumeric() || " =".contains(ch)), "{line}");
        }
    }

    #[test]
    fn a_relayed_session_makes_relayed_reassemblers() {
        use hyperspace_proto::frag::Fragmenter;
        // The first of two fragments, then 5 ms of silence: direct, the other
        // one is asked for; through the relay, not yet.
        for relayed in [false, true] {
            let (mut video, mut cursor) = reassemblers(100, relayed, 0);
            for (r, kind) in [(&mut video, pt::VIDEO), (&mut cursor, pt::CURSOR)] {
                let mut first = Vec::new();
                Fragmenter::default().send_all(kind, wire::FLAG_KEYFRAME, 0, 0, &[7u8; 150], 100, |d| {
                    if first.is_empty() {
                        first = d.to_vec();
                    }
                });
                let Some(Packet::Frag(h, payload)) = wire::parse(&first) else {
                    panic!("not a fragment");
                };
                r.push(&h, payload, 1000);
                let mut asks = 0;
                r.poll(6000, |_| asks += 1);
                assert_eq!(asks, if relayed { 0 } else { 1 }, "kind {kind}, relayed {relayed}");
            }
        }
    }

    /// What a handler heard about refused input.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Heard {
        /// `input_blocked`: the client logs `input_blocked_line` and the Mac
        /// shows the notice in its title, or takes it down.
        Blocked(bool),
        /// `input_blocked_reset`: the Mac takes the notice down; no line.
        Reset,
    }

    /// Hears only about refused input.
    #[derive(Default)]
    struct Flags(Vec<Heard>);

    impl Flags {
        /// The lines the client logged.
        fn lines(&self) -> Vec<&'static str> {
            self.0
                .iter()
                .filter_map(|h| match h {
                    Heard::Blocked(b) => Some(input_blocked_line(*b)),
                    Heard::Reset => None,
                })
                .collect()
        }

        /// Whether the Mac's title shows the notice.
        fn notice(&self) -> bool {
            self.0.last() == Some(&Heard::Blocked(true))
        }
    }

    impl Handler for Flags {
        fn video_frame(&mut self, _: &Frame) -> bool {
            true
        }
        fn cursor_shape(&mut self, _: CursorShape) {}
        fn cursor_visible(&mut self, _: bool) {}
        fn input_blocked(&mut self, blocked: bool) {
            self.0.push(Heard::Blocked(blocked));
        }
        fn input_blocked_reset(&mut self) {
            self.0.push(Heard::Reset);
        }
        fn stats(&mut self, _: &Stats) {}
    }

    #[test]
    fn the_handler_hears_of_refused_input_only_when_it_changes() {
        let mut h = Flags::default();
        let mut last = false;
        // A host before 0.3.2, or one that refuses nothing: never a word.
        for _ in 0..5 {
            input_flag(&mut h, &mut last, false);
        }
        assert!(h.0.is_empty());
        // Refused for a few ticks, then accepted, then refused again.
        for blocked in [true, true, true, false, false, true, true] {
            input_flag(&mut h, &mut last, blocked);
        }
        assert_eq!(h.0, [Heard::Blocked(true), Heard::Blocked(false), Heard::Blocked(true)]);
        assert!(h.notice());
        // A session that ends with nothing refused leaves nothing to take
        // down.
        let mut h = Flags::default();
        let mut last = false;
        input_flag(&mut h, &mut last, false);
        input_flag_session_ended(&mut h, &mut last);
        assert!(h.0.is_empty());
    }

    #[test]
    fn a_lost_session_takes_the_refused_notice_down_without_a_word() {
        let refusing = input_blocked_line(true);
        for next_refuses in [false, true] {
            let mut h = Flags::default();
            let mut last = false;
            // Refused, and said so.
            input_flag(&mut h, &mut last, true);
            input_flag(&mut h, &mut last, true);
            assert_eq!(h.lines(), [refusing]);
            assert!(h.notice());
            // The session is lost: the notice goes, with no line saying
            // input is accepted, and the next session starts from not
            // refused.
            input_flag_session_ended(&mut h, &mut last);
            assert!(!last);
            assert_eq!(h.0, [Heard::Blocked(true), Heard::Reset]);
            assert_eq!(h.lines(), [refusing]);
            assert!(!h.notice());
            // The new session's STATUS ticks: only a host that refuses too
            // brings the notice back, with the refusing line again.
            for _ in 0..5 {
                input_flag(&mut h, &mut last, next_refuses);
            }
            if next_refuses {
                assert_eq!(h.lines(), [refusing, refusing]);
                assert!(h.notice());
            } else {
                assert_eq!(h.lines(), [refusing]);
                assert!(!h.notice());
            }
        }
    }

    #[test]
    fn refused_input_lines() {
        assert_eq!(
            input_blocked_line(true),
            "the PC is refusing the remote mouse and keyboard: a window there runs as administrator; start \
             hyperspace-host as administrator on the PC"
        );
        assert_eq!(input_blocked_line(false), "the PC accepts the remote mouse and keyboard again");
    }
}
