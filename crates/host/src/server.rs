//! UDP session server: encrypted handshake, retransmits, input, liveness.
//!
//! One client at a time; a newly authenticated client replaces the current
//! session. The capture/encode pipeline only runs while a client is connected
//! and pushes packets straight onto the socket from its own thread - the
//! server thread handles everything that flows the other way.
//!
//! Nothing is ever sent in response to a packet that does not authenticate
//! with the pairing key, so to anyone else the port is indistinguishable
//! from a closed one.

use crate::focus::{self, FocusWatch};
use crate::inject::{new_injector, Injector};
use crate::mic::{self, MicSession};
use crate::pipeline::{self, Config, Control, Sink, StreamInfo, StreamRequest};
use hyperspace_proto::clip::{self, Arrival, Incoming, Setting, Share};
use hyperspace_proto::clock::now_us;
use hyperspace_proto::cursor::CursorShape;
use hyperspace_proto::frag::Fragmenter;
use hyperspace_proto::input::{InputEvent, InputReceiver};
use hyperspace_proto::pairing::is_local;
use hyperspace_proto::secure::{self, Responder, DATA_OVERHEAD, PT_DATA, PT_INIT};
use hyperspace_proto::wire::{self, bye, pt, Hello, Packet, FLAG_KEYFRAME, FRAG_HEADER_LEN};
use hyperspace_bridge::{plain_error, RelayedPeers};
use hyperspace_proto::{annexb, log, Codec};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Set (by the console control handler) to make the server say goodbye to its
/// client, release held keys and return.
pub static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Outer packet type of the host's own reachability probe (see `reach`).
pub const PT_PROBE: u8 = 0x83;
/// Token of the probe currently in flight (0 = none) and whether it arrived.
pub static PROBE_TOKEN: AtomicU64 = AtomicU64::new(0);
pub static PROBE_SEEN: AtomicBool = AtomicBool::new(false);

/// Frames kept for NACK retransmission.
const STORE_FRAMES: usize = 48;
const SESSION_TIMEOUT: Duration = Duration::from_secs(5);
const STATUS_INTERVAL: Duration = Duration::from_millis(200);
const STATS_INTERVAL: Duration = Duration::from_secs(5);
/// Handshakes answered but not yet confirmed by an encrypted packet.
const MAX_PENDING: usize = 8;
const PENDING_TTL: Duration = Duration::from_secs(10);
/// The socket's read timeout with nothing due sooner: how often the loop
/// does its housekeeping when no packet comes.
const READ_TIMEOUT: Duration = Duration::from_millis(20);
/// How often the clipboard's pending ack goes out.
const CLIP_TICK_US: u64 = 20_000;
/// The longest a paste on the PC waits for the copy coming from the client.
/// A paste whose copy is not estimated to be here by then is not held at
/// all: a hold that runs out only delays the old copy. One copy gets one
/// such hold: once a hold for it ends on time limit or queue full, no paste
/// waits for it again.
const PASTE_HOLD_US: u64 = clip::PASTE_HOLD_US;
/// The lines one copy's paste chords get, held or not. A paste key held
/// down repeats, so past this one line says the rest are not logged.
const PASTE_LINES: u32 = 8;
/// The most input events held behind a paste: a 1000 Hz mouse moving for
/// the whole hold sends 1000, so this is room to spare. Past it the hold
/// ends early.
const PASTE_HOLD_CAP: usize = 4096;
/// How often a hold whose copy is complete checks the clipboard has it.
const PASTE_SETTLE_POLL_US: u64 = 2_000;

thread_local! {
    static WIRE: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

struct Stored {
    id: u32,
    flags: u8,
    ts_us: u64,
    data: Vec<u8>,
}

#[derive(Default)]
struct VideoTx {
    frag: Fragmenter,
    wire: Vec<u8>,
    next_id: u32,
    store: VecDeque<Stored>,
    dump: Option<std::fs::File>,
}

#[derive(Default)]
struct CursorTx {
    frag: Fragmenter,
    wire: Vec<u8>,
    serial: u32,
    visible: bool,
    msg: Vec<u8>,
    last_sent_us: u64,
}

#[derive(Default)]
struct Stats {
    frames: AtomicU64,
    keyframes: AtomicU64,
    bytes: AtomicU64,
    retransmits: AtomicU64,
    /// Keyframe requests from the client.
    keyframe_requests: AtomicU64,
    /// Requests to resend video fragments (each one resends one or more of
    /// the `retransmits`)...
    resend_requests: AtomicU64,
    /// ...and those for a frame no longer kept, answered with a keyframe.
    too_old: AtomicU64,
    /// Sum / max of capture -> packets-on-the-wire time.
    latency_sum_us: AtomicU64,
    latency_max_us: AtomicU64,
}

/// Keyframes sent, and what the client asked for to repair the stream: the
/// 5-second line shows them with their rise, the line that closes the
/// session their totals.
#[derive(Clone, Copy, Default)]
struct Repairs {
    keyframes: u64,
    keyframe_requests: u64,
    resend_requests: u64,
    too_old: u64,
}

impl Repairs {
    fn now(st: &Stats) -> Repairs {
        let n = |count: &AtomicU64| count.load(Ordering::Relaxed);
        Repairs {
            keyframes: n(&st.keyframes),
            keyframe_requests: n(&st.keyframe_requests),
            resend_requests: n(&st.resend_requests),
            too_old: n(&st.too_old),
        }
    }

    /// Each count for the session so far, with its rise since `last` (the
    /// previous line) in parentheses, so that a jump in retransmits can be
    /// matched to the keyframes and requests around it.
    fn text(&self, last: &Repairs) -> String {
        let rise = |now: u64, then: u64| now.saturating_sub(then);
        format!(
            "{} keyframes (+{}), {} keyframe requests (+{}), {} resend requests (+{}), {} too old to resend (+{})",
            self.keyframes,
            rise(self.keyframes, last.keyframes),
            self.keyframe_requests,
            rise(self.keyframe_requests, last.keyframe_requests),
            self.resend_requests,
            rise(self.resend_requests, last.resend_requests),
            self.too_old,
            rise(self.too_old, last.too_old)
        )
    }
}

/// The line that closes a session: what it sent, then the repair totals (the
/// keyframes beside the frames), without the rises of the 5-second line.
/// `blocked_events` of the input events (keys, clicks, wheel turns) went to
/// a window with higher rights, which Windows keeps them from. `clip`: the
/// clipboard's totals, when the session shared it; `mic`: the microphone's,
/// when the host took it.
fn ended_line(
    session: u32,
    secs: f64,
    st: &Stats,
    input_events: u64,
    blocked_events: u64,
    clip: Option<&str>,
    mic: Option<&str>,
) -> String {
    let n = |count: &AtomicU64| count.load(Ordering::Relaxed);
    let r = Repairs::now(st);
    let input = focus::input_events_text(input_events, blocked_events);
    let clip = clip.map(|t| format!("; clipboard: {t}")).unwrap_or_default();
    let mic = mic.map(|t| format!("; mic: {t}")).unwrap_or_default();
    format!(
        "session {session} ended after {secs:.1}s: {} frames ({} keyframes), {:.1} MB, {} retransmits, \
         {input}, {} keyframe requests, {} resend requests, {} too old to resend{clip}{mic}",
        n(&st.frames),
        r.keyframes,
        n(&st.bytes) as f64 / 1e6,
        n(&st.retransmits),
        r.keyframe_requests,
        r.resend_requests,
        r.too_old
    )
}

/// Per-session state shared with the pipeline thread.
pub struct Shared {
    sock: Arc<UdpSocket>,
    /// The client's current address; follows it if it roams.
    addr: RwLock<SocketAddr>,
    secure: secure::Session,
    session: u32,
    chunk: usize,
    /// The features byte for the WELCOME: None for a client older than
    /// 0.4.0, whose HELLO had none.
    features: Option<u8>,
    welcome: Mutex<Option<Vec<u8>>>,
    info: Mutex<Option<StreamInfo>>,
    video: Mutex<VideoTx>,
    cursor: Mutex<CursorTx>,
    stats: Stats,
    /// The session's `FocusWatch::input_blocked`, as of the last input or
    /// status tick, for every STATUS: the pipeline thread sends one too.
    input_blocked: AtomicBool,
}

impl Shared {
    fn addr(&self) -> SocketAddr {
        *self.addr.read().unwrap()
    }

    /// Encrypt and send one control packet.
    fn send(&self, plain: &[u8]) {
        WIRE.with(|w| {
            let mut w = w.borrow_mut();
            self.secure.seal(plain, &mut w);
            let _ = self.sock.send_to(&w, self.addr());
        });
    }

    /// STATUS for the cursor as `c` holds it, and whether input is refused.
    fn status(&self, c: &CursorTx) -> [u8; 7] {
        wire::status(c.serial, c.visible, self.input_blocked.load(Ordering::Relaxed))
    }

    fn send_cursor_shape(&self, c: &mut CursorTx) {
        if c.msg.is_empty() {
            return;
        }
        let addr = self.addr();
        let CursorTx { frag, wire, serial, msg, .. } = c;
        frag.send_all(pt::CURSOR, FLAG_KEYFRAME, *serial, 0, msg, self.chunk, |d| {
            self.secure.seal(d, wire);
            let _ = self.sock.send_to(wire, addr);
        });
        c.last_sent_us = now_us();
    }

    /// Resend fragments; false if the frame is no longer available.
    fn retransmit(&self, n: &wire::Nack<'_>) -> bool {
        let addr = self.addr();
        match n.kind {
            pt::VIDEO => {
                let mut v = self.video.lock().unwrap();
                let VideoTx { frag, wire, store, .. } = &mut *v;
                let mut send = |d: &[u8]| {
                    self.secure.seal(d, wire);
                    let _ = self.sock.send_to(wire, addr);
                    self.stats.retransmits.fetch_add(1, Ordering::Relaxed);
                };
                let Some(first) = store.front().map(|s| s.id) else { return false };
                let Some(s) = store.get(n.frame_id.wrapping_sub(first) as usize) else { return false };
                if n.whole_frame() {
                    frag.send_all(pt::VIDEO, s.flags, s.id, s.ts_us, &s.data, self.chunk, send);
                } else {
                    for idx in n.frags() {
                        frag.send_one(pt::VIDEO, s.flags, s.id, s.ts_us, &s.data, self.chunk, idx as usize, &mut send);
                    }
                }
                true
            }
            pt::CURSOR => {
                let mut c = self.cursor.lock().unwrap();
                if n.frame_id == c.serial && !c.msg.is_empty() {
                    let CursorTx { frag, wire, serial, msg, .. } = &mut *c;
                    let mut send = |d: &[u8]| {
                        self.secure.seal(d, wire);
                        let _ = self.sock.send_to(wire, addr);
                    };
                    if n.whole_frame() {
                        frag.send_all(pt::CURSOR, FLAG_KEYFRAME, *serial, 0, msg, self.chunk, send);
                    } else {
                        for idx in n.frags() {
                            frag.send_one(pt::CURSOR, FLAG_KEYFRAME, *serial, 0, msg, self.chunk, idx as usize, &mut send);
                        }
                    }
                }
                true
            }
            _ => true,
        }
    }
}

impl Sink for Shared {
    fn started(&self, info: &StreamInfo) {
        let w = wire::welcome(&wire::Welcome {
            nonce: 0,
            session: self.session,
            codec: info.codec,
            width: info.width as u16,
            height: info.height as u16,
            fps: info.fps as u16,
            bitrate_kbps: info.bitrate_kbps,
            max_bitrate_kbps: info.max_bitrate_kbps,
            chunk: self.chunk as u16,
            features: self.features,
        });
        self.send(&w);
        *self.info.lock().unwrap() = Some(*info);
        *self.welcome.lock().unwrap() = Some(w);
        log!(
            "stream started: {}x{} @ {} fps, {}, {:.1} Mbit/s",
            info.width,
            info.height,
            info.fps,
            info.codec.name(),
            info.bitrate_kbps as f64 / 1000.0
        );
    }

    fn frame(&self, data: &[u8], keyframe: bool, ts_us: u64) {
        if data.is_empty() {
            return;
        }
        let addr = self.addr();
        let mut v = self.video.lock().unwrap();
        let id = v.next_id;
        v.next_id = id.wrapping_add(1);
        let flags = if keyframe { FLAG_KEYFRAME } else { 0 };
        let VideoTx { frag, wire, store, dump, .. } = &mut *v;
        frag.send_all(pt::VIDEO, flags, id, ts_us, data, self.chunk, |d| {
            self.secure.seal(d, wire);
            let _ = self.sock.send_to(wire, addr);
        });
        let lat = now_us().saturating_sub(ts_us);
        self.stats.latency_sum_us.fetch_add(lat, Ordering::Relaxed);
        self.stats.latency_max_us.fetch_max(lat, Ordering::Relaxed);
        self.stats.frames.fetch_add(1, Ordering::Relaxed);
        self.stats.keyframes.fetch_add(keyframe as u64, Ordering::Relaxed);
        self.stats.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);

        let mut buf = if store.len() >= STORE_FRAMES { store.pop_front().unwrap().data } else { Vec::new() };
        buf.clear();
        buf.extend_from_slice(data);
        store.push_back(Stored { id, flags, ts_us, data: buf });

        if let Some(f) = dump {
            let codec = self.info.lock().unwrap().map(|i| i.codec).unwrap_or(Codec::H264);
            write_dump(f, codec, data);
        }
    }

    fn cursor(&self, shape: Option<&CursorShape>, visible: bool) {
        let mut c = self.cursor.lock().unwrap();
        if let Some(shape) = shape {
            c.serial = c.serial.wrapping_add(1).max(1);
            c.msg = shape.encode();
            self.send_cursor_shape(&mut c);
        }
        if c.visible != visible || shape.is_some() {
            c.visible = visible;
            self.send(&self.status(&c));
        }
    }
}

/// Append an access unit to an Annex B dump, delimiting it with an AUD so the
/// file can be replayed with `--file` (and played by ffplay/VLC).
pub fn write_dump(f: &mut std::fs::File, codec: Codec, au: &[u8]) {
    if !annexb::inspect(codec, au).has_aud {
        let _ = f.write_all(annexb::aud(codec));
    }
    let _ = f.write_all(au);
}

/// A handshake we answered; becomes the session once the client proves it
/// holds the session keys (which a replayed first message cannot).
struct Pending {
    init: Vec<u8>,
    resp: Vec<u8>,
    secure: secure::Session,
    hello: Hello,
    created: Instant,
}

struct Session {
    shared: Arc<Shared>,
    ctl: Arc<Control>,
    thread: Option<JoinHandle<Result<(), String>>>,
    /// The handshake that created this session, to answer retransmissions.
    init: Vec<u8>,
    resp: Vec<u8>,
    started_at: Instant,
    /// Whether the client is across the internet or comes through the relay,
    /// as of its latest address.
    wan: bool,
    last_rx: Instant,
    last_status: Instant,
    last_stats: Instant,
    last_frames: u64,
    last_bytes: u64,
    /// The repairs in the last 5-second line, for the rise in the next one.
    last_repairs: Repairs,
    input_rx: InputReceiver,
    injector: Box<dyn Injector>,
    /// Whether the window in front on the PC lets that input land.
    focus: FocusWatch,
    applied_rect: Option<(i32, i32, i32, i32)>,
    client_cursor_serial: u32,
    /// The session's clipboard, when both sides share it.
    clip: Option<Share>,
    /// The stream has started, so the client has its WELCOME: copies made on
    /// this side are sent from then on.
    streaming: bool,
    /// When the clipboard's pending ack next goes out.
    next_clip_tick: u64,
    /// A paste waiting for the copy the client is sending.
    hold: PasteHold,
    /// The client's microphone, when the host took it.
    mic: Option<MicSession>,
}

pub struct Server {
    cfg: Config,
    sock: Arc<UdpSocket>,
    session: Option<Session>,
    pending: Vec<Pending>,
    next_session_id: u32,
    plain: Vec<u8>,
    /// Loopback addresses of clients that come through the relay.
    relayed: RelayedPeers,
    /// The clipboard this host shares, for every session.
    clipboard: Setting,
    /// The microphone this host takes, for every session.
    mic: mic::Setting,
    /// The socket's read timeout as last set.
    read_timeout: Duration,
}

/// Bind the listening socket. With no explicit address this is one
/// dual-stack socket serving IPv4 and IPv6.
pub fn bind_socket(bind: Option<SocketAddr>, port: u16) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let make = |addr: SocketAddr, dual: bool| -> std::io::Result<UdpSocket> {
        let s = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
        if dual {
            s.set_only_v6(false)?;
        }
        // Big buffers: a keyframe is a burst of a few hundred datagrams.
        for size in [8 << 20, 2 << 20, 512 << 10] {
            if s.set_send_buffer_size(size).is_ok() {
                break;
            }
        }
        let _ = s.set_recv_buffer_size(1 << 20);
        s.bind(&addr.into())?;
        Ok(s.into())
    };
    match bind {
        Some(addr) => make(addr, false),
        None => make(SocketAddr::from(([0u16; 8], port)), true).or_else(|_| make(SocketAddr::from(([0u8; 4], port)), false)),
    }
}

/// Whether a client at `from` is across the internet. One through the relay
/// (`relayed`: `from` is one of [`RelayedPeers`]) is, though its datagrams
/// come from a loopback socket of the relay bridge.
fn is_wan(from: SocketAddr, relayed: bool) -> bool {
    relayed || !is_local(from.ip())
}

/// The session's client, so far across the internet or not (`was_wan`),
/// moved to `from`: the line saying so, and the new value of `wan` if the
/// move took it between the local network and the internet.
fn roamed(from: SocketAddr, relayed: bool, was_wan: bool) -> (String, Option<bool>) {
    let via = if relayed { " (through the relay)" } else { "" };
    let wan = is_wan(from, relayed);
    (format!("client moved to {}{via}", pretty(from)), (wan != was_wan).then_some(wan))
}

impl Server {
    pub fn new(cfg: Config, clipboard: Setting, mic: mic::Setting) -> Result<Server, String> {
        let sock =
            bind_socket(cfg.bind, cfg.port).map_err(|e| format!("cannot bind UDP port {}: {}", cfg.port, plain_error(&e)))?;
        sock.set_read_timeout(Some(READ_TIMEOUT)).map_err(|e| plain_error(&e))?;
        Ok(Server {
            cfg,
            sock: Arc::new(sock),
            session: None,
            pending: Vec::new(),
            next_session_id: 1,
            plain: Vec::new(),
            relayed: RelayedPeers::new(),
            clipboard,
            mic,
            read_timeout: READ_TIMEOUT,
        })
    }

    /// The set the relay bridge fills with the addresses its clients come
    /// from; the server treats those clients as being on the internet.
    pub fn relayed_peers(&self) -> RelayedPeers {
        self.relayed.clone()
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.sock.local_addr().ok()
    }

    /// Serve until shut down (or, with `--once`, until the first session ends).
    pub fn run(&mut self) -> Result<(), String> {
        let mut buf = vec![0u8; 65536];
        let mut had_session = false;
        loop {
            match self.sock.recv_from(&mut buf) {
                Ok((n, from)) => self.handle(&buf[..n], from),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                // Windows reports ICMP port-unreachable for earlier sends as a recv error.
                Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
                Err(e) => return Err(format!("socket error: {}", plain_error(&e))),
            }
            if SHUTDOWN.load(Ordering::Relaxed) {
                log!("shutting down");
                self.end_session(Some(bye::QUIT));
                return Ok(());
            }
            self.housekeeping();
            self.clipboard_turn();
            had_session |= self.session.is_some();
            if self.cfg.once && had_session && self.session.is_none() {
                return Ok(());
            }
        }
    }

    fn handle(&mut self, buf: &[u8], from: SocketAddr) {
        match buf.first() {
            Some(&PT_INIT) => self.on_init(buf, from),
            Some(&PT_DATA) => self.on_data(buf, from),
            // Our own probe came back in through the router: note it, answer nothing.
            Some(&PT_PROBE) if buf.len() == 9 => {
                let token = u64::from_le_bytes(buf[1..9].try_into().unwrap());
                if token != 0 && token == PROBE_TOKEN.load(Ordering::Relaxed) {
                    PROBE_SEEN.store(true, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }

    /// First handshake message. Answered only if it was made with our key.
    fn on_init(&mut self, buf: &[u8], from: SocketAddr) {
        // Retransmissions get the same answer again.
        if let Some(s) = self.session.as_ref().filter(|s| s.init == buf) {
            let _ = self.sock.send_to(&s.resp, from);
            return;
        }
        if let Some(p) = self.pending.iter().find(|p| p.init == buf) {
            let _ = self.sock.send_to(&p.resp, from);
            return;
        }
        let Some((responder, payload)) = Responder::accept(&self.cfg.key, buf) else { return };
        let hello = match wire::parse(&payload) {
            Some(Packet::Hello(h)) => h,
            _ => {
                if wire::is_version_mismatch(&payload) {
                    log!("{from}: client speaks a different protocol version; update both sides");
                    let (_, resp) = responder.finish(&wire::accept(wire::ACCEPT_VERSION_MISMATCH));
                    let _ = self.sock.send_to(&resp, from);
                }
                return;
            }
        };
        let (secure, resp) = responder.finish(&wire::accept(wire::ACCEPT_OK));
        let _ = self.sock.send_to(&resp, from);
        if self.pending.len() >= MAX_PENDING {
            self.pending.remove(0);
        }
        self.pending.push(Pending { init: buf.to_vec(), resp, secure, hello, created: Instant::now() });
    }

    fn on_data(&mut self, buf: &[u8], from: SocketAddr) {
        let mut plain = std::mem::take(&mut self.plain);
        if let Some(s) = self.session.as_mut() {
            if open_exact(&s.shared.secure, buf, &mut plain) {
                if s.shared.addr() != from {
                    // Authenticated packets from a new address: the client moved networks.
                    let (moved, flipped) = roamed(from, self.relayed.contains(from), s.wan);
                    log!("{moved}");
                    *s.shared.addr.write().unwrap() = from;
                    if let Some(wan) = flipped {
                        // The packet size and the start bitrate were set for
                        // the old path. The size cannot change mid-session (the
                        // client reassembles with it) and the relay carries
                        // any size; the client's rate control moves the
                        // bitrate.
                        s.wan = wan;
                        log!(
                            "the client is now {}; this session keeps {}-byte packets",
                            if wan { "across the internet" } else { "on the local network" },
                            s.shared.chunk + DATA_OVERHEAD + FRAG_HEADER_LEN
                        );
                    }
                }
                self.on_packet(&plain);
                self.plain = plain;
                return;
            }
        }
        if let Some(i) = self.pending.iter().position(|p| open_exact(&p.secure, buf, &mut plain)) {
            let p = self.pending.remove(i);
            self.pending.clear();
            self.commit(p, from);
            self.on_packet(&plain);
        }
        self.plain = plain;
    }

    /// A decrypted packet from the session's client.
    fn on_packet(&mut self, plain: &[u8]) {
        let Some(s) = self.session.as_mut() else { return };
        let Some(pkt) = wire::parse(plain) else { return };
        s.last_rx = Instant::now();
        match pkt {
            Packet::Input(evs) => {
                // Cheap, and follows display mode changes mid-session.
                let rect = s.shared.info.lock().unwrap().and_then(|i| i.desktop_rect);
                if rect != s.applied_rect {
                    if let Some(r) = rect {
                        s.injector.set_desktop_rect(r);
                    }
                    s.applied_rect = rect;
                }
                // A paste while a copy from the client is arriving waits
                // for it (clipboard_turn lets it go).
                let now = now_us();
                let incoming = s.clip.as_ref().and_then(|c| c.incoming(now, clip::CLIENT_RATE_BPS));
                let (focus, injector) = (&mut s.focus, &mut s.injector);
                let mut land = |ev: InputEvent| deliver(&mut *focus, &mut **injector, ev);
                for (seq, ev) in evs.iter() {
                    if s.input_rx.accept(seq) {
                        for line in s.hold.offer(ev, incoming, now, &mut land) {
                            log!("{line}");
                        }
                    }
                }
                s.shared.input_blocked.store(s.focus.input_blocked(), Ordering::Relaxed);
                s.shared.send(&wire::input_ack(s.input_rx.last()));
            }
            Packet::Nack(n) => {
                let st = &s.shared.stats;
                if n.kind == pt::VIDEO {
                    st.resend_requests.fetch_add(1, Ordering::Relaxed);
                }
                if !s.shared.retransmit(&n) {
                    st.too_old.fetch_add(1, Ordering::Relaxed);
                    s.ctl.keyframe.store(true, Ordering::Relaxed);
                }
            }
            Packet::RequestKeyframe => {
                s.shared.stats.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                s.ctl.keyframe.store(true, Ordering::Relaxed);
            }
            Packet::RequestWelcome => {
                if let Some(w) = s.shared.welcome.lock().unwrap().as_ref() {
                    s.shared.send(w);
                }
            }
            Packet::SetBitrate(kbps) => {
                if let Some(info) = *s.shared.info.lock().unwrap() {
                    if info.max_bitrate_kbps != 0 {
                        let kbps = kbps.clamp(500.min(info.max_bitrate_kbps), info.max_bitrate_kbps);
                        s.ctl.bitrate_kbps.store(kbps, Ordering::Relaxed);
                    }
                }
            }
            Packet::Clip(c) => {
                if let Some(share) = s.clip.as_mut() {
                    let shared = &s.shared;
                    share.on_chunk(&c, now_us(), &mut |p: &[u8]| shared.send(p));
                }
            }
            Packet::ClipAck(a) => {
                if let Some(share) = s.clip.as_mut() {
                    let shared = &s.shared;
                    share.on_ack(&a, now_us(), &mut |p: &[u8]| shared.send(p));
                }
            }
            Packet::Mic(m) => {
                if let Some(mic) = s.mic.as_mut() {
                    for line in mic.packet(&m, Instant::now()) {
                        log!("{line}");
                    }
                }
            }
            Packet::Ping { id, t_us, cursor_serial } => {
                s.client_cursor_serial = cursor_serial;
                s.shared.send(&wire::pong(id, t_us, now_us()));
            }
            Packet::Bye(reason) => {
                log!("client {} disconnected: {}", pretty(s.shared.addr()), bye::describe(reason));
                self.end_session(None);
            }
            _ => {}
        }
    }

    /// The client proved it holds the session keys: make it the session.
    fn commit(&mut self, p: Pending, from: SocketAddr) {
        if let Some(s) = &self.session {
            log!("new client {} replaces {}", pretty(from), pretty(s.shared.addr()));
            self.end_session(Some(bye::REPLACED));
        }
        let h = p.hello;
        let relayed = self.relayed.contains(from);
        let wan = is_wan(from, relayed);
        let mut datagram = self.cfg.packet_size;
        if wan {
            datagram = datagram.min(wire::WAN_DATAGRAM);
        }
        if h.max_datagram != 0 {
            datagram = datagram.min(h.max_datagram as usize);
        }
        let datagram = datagram.clamp(wire::MIN_DATAGRAM, wire::MAX_DATAGRAM);
        let dump = self.cfg.dump.as_ref().and_then(|p| match std::fs::File::create(p) {
            Ok(f) => Some(f),
            Err(e) => {
                log!("cannot create dump file {}: {}", p.display(), plain_error(&e));
                None
            }
        });
        // The one check that grants the microphone: the WELCOME says
        // whether the host takes it. Nothing is opened before it plays.
        let (mic_device, mic_line) = self.mic.negotiate(h.features);
        let mic_bit = if mic_device.is_some() { wire::feature::MIC } else { 0 };
        let shared = Arc::new(Shared {
            sock: self.sock.clone(),
            addr: RwLock::new(from),
            secure: p.secure,
            session: self.next_session_id,
            chunk: datagram - DATA_OVERHEAD - FRAG_HEADER_LEN,
            features: h.features.map(|_| self.clipboard.features() | mic_bit),
            welcome: Mutex::new(None),
            info: Mutex::new(None),
            video: Mutex::new(VideoTx { dump, ..Default::default() }),
            cursor: Mutex::new(CursorTx { visible: true, ..Default::default() }),
            stats: Stats::default(),
            input_blocked: AtomicBool::new(false),
        });
        self.next_session_id += 1;
        let ctl = Arc::new(Control::default());
        let req = StreamRequest { codecs: h.codecs, fps: h.fps as u32, bitrate_kbps: h.bitrate_kbps, wan };
        log!(
            "client {} connected{} (fps {}, bitrate {}, codecs {:#b})",
            pretty(from),
            if relayed {
                " through the relay"
            } else if wan {
                " over the internet"
            } else {
                ""
            },
            if h.fps == 0 { "auto".to_string() } else { h.fps.to_string() },
            if h.bitrate_kbps == 0 { "auto".to_string() } else { format!("{} kbit/s", h.bitrate_kbps) },
            h.codecs
        );
        let clip = match self.clipboard.negotiate(h.features, "client") {
            Ok(backend) => Some(Share::start(backend, datagram, clip::HOST_RATE_BPS, now_us())),
            Err(line) => {
                log!("{line}");
                None
            }
        };
        if let Some(line) = mic_line {
            log!("{line}");
        }
        let thread = {
            let (cfg, ctl, shared) = (self.cfg.clone(), ctl.clone(), shared.clone());
            std::thread::Builder::new()
                .name("pipeline".into())
                .spawn(move || pipeline::run(&cfg, req, ctl, shared))
                .expect("spawn pipeline thread")
        };
        let now = Instant::now();
        self.session = Some(Session {
            shared,
            ctl,
            thread: Some(thread),
            init: p.init,
            resp: p.resp,
            started_at: now,
            wan,
            last_rx: now,
            last_status: now,
            last_stats: now,
            last_frames: 0,
            last_bytes: 0,
            last_repairs: Repairs::default(),
            input_rx: InputReceiver::default(),
            injector: new_injector(self.cfg.view_only),
            focus: focus::session_watch(self.cfg.view_only),
            applied_rect: None,
            client_cursor_serial: 0,
            clip,
            streaming: false,
            next_clip_tick: 0,
            hold: PasteHold::default(),
            mic: mic_device.map(MicSession::new),
        });
    }

    /// The clipboard's turn after every packet or timeout: a send
    /// opportunity, the pending ack every CLIP_TICK_US, and a read timeout
    /// short enough for whatever is due next.
    fn clipboard_turn(&mut self) {
        let mut timeout = READ_TIMEOUT;
        if let Some(s) = self.session.as_mut() {
            if let Some(share) = s.clip.as_mut() {
                let now = now_us();
                let (focus, injector) = (&mut s.focus, &mut s.injector);
                let was_held = s.hold.held.is_some();
                let lines = s.hold.check(
                    |id| share.arrival(id),
                    share.settled(),
                    now,
                    &mut |ev: InputEvent| deliver(&mut *focus, &mut **injector, ev),
                );
                for line in lines {
                    log!("{line}");
                }
                if was_held && s.hold.held.is_none() {
                    s.shared.input_blocked.store(s.focus.input_blocked(), Ordering::Relaxed);
                }
                if !s.streaming && s.shared.info.lock().unwrap().is_some() {
                    s.streaming = true;
                }
                let shared = &s.shared;
                let mut send = |p: &[u8]| shared.send(p);
                if s.streaming {
                    share.poll(now, &mut send);
                }
                if now >= s.next_clip_tick {
                    s.next_clip_tick = now + CLIP_TICK_US;
                    share.tick(&mut send);
                }
                let mut due = share.next_due(now).map_or(s.next_clip_tick, |d| d.min(s.next_clip_tick));
                if let Some(d) = s.hold.next_due(now) {
                    due = due.min(d);
                }
                timeout = Duration::from_micros(due.saturating_sub(now).clamp(1_000, READ_TIMEOUT.as_micros() as u64));
            }
        }
        if timeout != self.read_timeout && self.sock.set_read_timeout(Some(timeout)).is_ok() {
            self.read_timeout = timeout;
        }
    }

    fn housekeeping(&mut self) {
        self.pending.retain(|p| p.created.elapsed() < PENDING_TTL);
        let Some(s) = self.session.as_mut() else { return };
        let now = Instant::now();

        if s.thread.as_ref().is_some_and(|t| t.is_finished()) {
            let welcomed = s.shared.welcome.lock().unwrap().is_some();
            match s.thread.take().unwrap().join() {
                Ok(Ok(())) => log!("pipeline stopped"),
                Ok(Err(e)) => log!("pipeline failed: {e}"),
                Err(_) => log!("pipeline thread panicked"),
            }
            self.end_session(Some(if welcomed { bye::STREAM_ENDED } else { bye::INIT_FAILED }));
            return;
        }
        if now.duration_since(s.last_rx) > SESSION_TIMEOUT {
            log!("client {} timed out", pretty(s.shared.addr()));
            self.end_session(Some(bye::TIMEOUT));
            return;
        }
        if let Some(mic) = s.mic.as_mut() {
            for line in mic.tick(now) {
                log!("{line}");
            }
        }
        if now.duration_since(s.last_status) >= STATUS_INTERVAL {
            s.last_status = now;
            // Between events too: a refused window may have gone, or
            // another taken its place, with no input since.
            if let Some(line) = s.focus.refresh() {
                log!("{line}");
            }
            s.shared.input_blocked.store(s.focus.input_blocked(), Ordering::Relaxed);
            let mut c = s.shared.cursor.lock().unwrap();
            s.shared.send(&s.shared.status(&c));
            // Cursor shapes are the one host->client message that must arrive.
            if c.serial != 0 && s.client_cursor_serial != c.serial && now_us().saturating_sub(c.last_sent_us) > 250_000 {
                s.shared.send_cursor_shape(&mut c);
            }
        }
        if now.duration_since(s.last_stats) >= STATS_INTERVAL {
            let dt = now.duration_since(s.last_stats).as_secs_f64();
            s.last_stats = now;
            let st = &s.shared.stats;
            let frames = st.frames.load(Ordering::Relaxed);
            let bytes = st.bytes.load(Ordering::Relaxed);
            let df = frames - s.last_frames;
            let db = bytes - s.last_bytes;
            s.last_frames = frames;
            s.last_bytes = bytes;
            let sum = st.latency_sum_us.swap(0, Ordering::Relaxed);
            let max = st.latency_max_us.swap(0, Ordering::Relaxed);
            if df > 0 {
                let repairs = Repairs::now(st);
                log!(
                    "{:.1} fps, {:.2} Mbit/s, capture->wire avg {:.2} ms max {:.2} ms, {} retransmits, {}",
                    df as f64 / dt,
                    db as f64 * 8.0 / dt / 1e6,
                    sum as f64 / df as f64 / 1000.0,
                    max as f64 / 1000.0,
                    st.retransmits.load(Ordering::Relaxed),
                    repairs.text(&s.last_repairs)
                );
                s.last_repairs = repairs;
            }
        }
    }

    /// Tear the session down. `notify` sends a BYE with that reason first.
    fn end_session(&mut self, notify: Option<u8>) {
        let Some(mut s) = self.session.take() else { return };
        s.ctl.stop.store(true, Ordering::Relaxed);
        if let Some(reason) = notify {
            for _ in 0..3 {
                s.shared.send(&wire::bye(reason));
            }
        }
        for line in s.hold.end(now_us()) {
            log!("{line}");
        }
        // Never leave a key or button held down on the host.
        s.injector.release_all();
        // Nor the microphone playing, nor the recording default switched.
        let mic = s.mic.as_mut().map(|m| m.end(Instant::now())).map(|(lines, totals)| {
            for line in lines {
                log!("{line}");
            }
            totals
        });
        if let Some(t) = s.thread.take() {
            match t.join() {
                Ok(Err(e)) => log!("pipeline failed: {e}"),
                Err(_) => log!("pipeline thread panicked"),
                Ok(Ok(())) => {}
            }
        }
        log!(
            "{}",
            ended_line(
                s.shared.session,
                s.started_at.elapsed().as_secs_f64(),
                &s.shared.stats,
                s.injector.injected(),
                s.focus.blocked_events(),
                s.clip.as_ref().map(|c| c.totals()).as_deref(),
                mic.as_deref()
            )
        );
        // Dropping the session's Share ends its clipboard.
    }
}

/// Decrypt `buf` into `plain`, cut to the plaintext. `open` leaves room for
/// the tag after it, and a CLIP chunk's data runs to the end of the packet,
/// so `on_packet` must not see that room.
fn open_exact(secure: &secure::Session, buf: &[u8], plain: &mut Vec<u8>) -> bool {
    let Some(n) = secure.open(buf, plain).map(<[u8]>::len) else { return false };
    plain.truncate(n);
    true
}

/// Input on its way to the PC: the focus watch sees it, then it lands.
fn deliver(focus: &mut FocusWatch, injector: &mut dyn Injector, ev: InputEvent) {
    if let Some(line) = focus.on_input(&ev) {
        log!("{line}");
    }
    injector.inject(ev);
}

/// Scancodes (set 1, 0x100 = extended) a paste is made of.
const SC_V: u16 = 0x2f;
const SC_INSERT: u16 = 0x152;
const MOD_CTRL: u8 = 0b0000_0011;
const MOD_SHIFT: u8 = 0b0000_1100;
const MOD_WIN: u8 = 0b0011_0000;

/// The bit a modifier key has in [`PasteHold::mods`] (0: not a modifier).
fn modifier_bit(scancode: u16) -> u8 {
    match scancode {
        0x1d => 0b01,         // left Ctrl
        0x11d => 0b10,        // right Ctrl
        0x2a => 0b0100,       // left Shift
        0x36 => 0b1000,       // right Shift
        0x15b => 0b01_0000,   // left Windows key
        0x15c => 0b10_0000,   // right Windows key
        _ => 0,
    }
}

/// A paste chord. Chords are matched by scancode, the key's place on the
/// keyboard, not by the letter it types: with a PC layout that moves V
/// (Dvorak puts it where US QWERTY has the full stop), Ctrl+V is not seen
/// as a paste and never held, and Ctrl with the key at QWERTY V's place
/// is held as if it were one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Chord {
    CtrlV,
    ShiftInsert,
    WinV,
}

impl Chord {
    /// Its name in log lines, the only key data a line carries.
    fn class(self) -> &'static str {
        match self {
            Chord::CtrlV => "ctrl-v",
            Chord::ShiftInsert => "shift-insert",
            Chord::WinV => "win-v",
        }
    }
}

/// A paste chord in the hold on, for its line when the hold ends.
struct Seen {
    chord: Chord,
    /// When it came (us).
    at: u64,
    /// The copy's bytes still to come then, and the time they were
    /// estimated to take (us).
    left: u64,
    est_us: u64,
}

impl Seen {
    fn line(&self, what: &str) -> String {
        format!(
            "clipboard: paste ({}) during a copy: {what}, {} bytes left, estimated {} ms",
            self.chord.class(),
            self.left,
            // Rounded up: a chord not held was estimated past the limit.
            self.est_us.saturating_add(999) / 1000
        )
    }
}

/// Says a copy's paste chords past [`PASTE_LINES`] get no line.
const NOT_LOGGED: &str = "clipboard: further paste chords during that copy are not logged";

/// Holds a paste on the PC while the copy the client sends is still
/// arriving, so that the paste gets the new copy, not the one before. A
/// paste chord (Ctrl+V, Win+V, Shift+Insert) seen during a transfer from
/// the client waits, and every input event after it waits behind it, in
/// order. They go to the PC when the copy is on the clipboard, a newer
/// copy replaces it, it arrives damaged, a second passes, or the queue is
/// full. A chord whose copy is estimated to need more than that second is
/// not held, nor is one during a copy that had a hold that ended on time
/// limit or queue full. Input acks are not affected: an event is acked when
/// it arrives, held or not. Each chord seen during a transfer gets one
/// line, up to [`PASTE_LINES`] per copy, except during a copy that had such
/// a hold: one line for that copy.
#[derive(Default)]
struct PasteHold {
    /// Modifier keys down, as the client's key events say, in order.
    mods: u8,
    /// The transfer waited for, and when the hold began (us).
    held: Option<(u32, u64)>,
    queue: VecDeque<InputEvent>,
    /// The hold's chords that get a line.
    chords: Vec<Seen>,
    /// A chord of the hold went past [`PASTE_LINES`].
    cut: bool,
    /// The copy whose chords were counted last, and how many there were.
    counted: Option<(u32, u32)>,
    /// The copy that had a hold that ended on time limit or queue full, and
    /// whether a chord during it since got its line. A copy gets one such
    /// hold, whichever of the two ended it: a backend that never says
    /// settled, an estimate still at the pace on a slow path, or a copy
    /// whose last chunks trickle in would otherwise hold each chord again,
    /// for up to a second each time.
    waited: Option<(u32, bool)>,
}

impl PasteHold {
    /// One new input event from the client. It goes to `out` at once,
    /// unless a hold is on or it is a paste chord while `incoming` names a
    /// copy under way that should be here within [`PASTE_HOLD_US`] and that
    /// had no hold that ended on time limit or queue full yet.
    /// Returns the lines to log: a chord not held, or the hold's lines when
    /// the queue filled up.
    fn offer(&mut self, ev: InputEvent, incoming: Option<Incoming>, now: u64, out: &mut dyn FnMut(InputEvent)) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(chord) = self.track(&ev) {
            // The copy this chord comes during: the one held for, else the
            // one coming in.
            if let Some(id) = self.held.map(|(id, _)| id).or(incoming.map(|i| i.id)) {
                let (left, est_us) = incoming.map_or((0, 0), |i| (i.left, i.est_us));
                let seen = Seen { chord, at: now, left, est_us };
                if self.held.is_none() {
                    if let Some((w, logged)) = self.waited.as_mut() {
                        if *w == id {
                            // This copy had its hold.
                            out(ev);
                            if !std::mem::replace(logged, true) {
                                lines.push(seen.line("not held (already waited for this copy)"));
                            }
                            return lines;
                        }
                    }
                }
                let n = self.count(id);
                if self.held.is_none() && est_us > PASTE_HOLD_US {
                    // It would run out before the copy is here.
                    out(ev);
                    if n <= PASTE_LINES {
                        lines.push(seen.line("not held"));
                    } else if n == PASTE_LINES + 1 {
                        lines.push(NOT_LOGGED.to_string());
                    }
                    return lines;
                }
                if self.held.is_none() {
                    self.held = Some((id, now));
                }
                if n <= PASTE_LINES {
                    self.chords.push(seen);
                } else if n == PASTE_LINES + 1 {
                    self.cut = true;
                }
            }
        }
        if self.held.is_none() {
            out(ev);
            return lines;
        }
        self.queue.push_back(ev);
        if self.queue.len() >= PASTE_HOLD_CAP {
            if let Some((id, _)) = self.held {
                self.waited = Some((id, false));
            }
            lines.extend(self.release("queue full", now, out));
        }
        lines
    }

    /// Counts a chord during copy `id`: its number in that copy, from 1.
    fn count(&mut self, id: u32) -> u32 {
        let n = match self.counted {
            Some((c, n)) if c == id => n + 1,
            _ => 1,
        };
        self.counted = Some((id, n));
        n
    }

    /// Follows the modifier keys; the paste chord `ev` makes, if any.
    fn track(&mut self, ev: &InputEvent) -> Option<Chord> {
        let InputEvent::Key { scancode, down } = *ev else { return None };
        let bit = modifier_bit(scancode);
        if down {
            self.mods |= bit;
        } else {
            self.mods &= !bit;
            return None;
        }
        match scancode {
            SC_V if self.mods & MOD_CTRL != 0 => Some(Chord::CtrlV),
            SC_V if self.mods & MOD_WIN != 0 => Some(Chord::WinV),
            SC_INSERT if self.mods & MOD_SHIFT != 0 => Some(Chord::ShiftInsert),
            _ => None,
        }
    }

    /// Ends the hold if its copy is on the clipboard (`settled`), will not
    /// come, or time is up: the held events go to `out`, in order. Returns
    /// the hold's lines.
    fn check(
        &mut self,
        arrival: impl Fn(u32) -> Arrival,
        settled: bool,
        now: u64,
        out: &mut dyn FnMut(InputEvent),
    ) -> Vec<String> {
        let Some((id, since)) = self.held else { return Vec::new() };
        let why = match arrival(id) {
            Arrival::Arrived if settled => "the copy arrived",
            Arrival::Damaged => "the copy arrived damaged",
            Arrival::Replaced => "a newer copy replaced it",
            _ if now.saturating_sub(since) >= PASTE_HOLD_US => {
                self.waited = Some((id, false));
                "time limit"
            }
            _ => return Vec::new(),
        };
        self.release(why, now, out)
    }

    /// When `check` must run next: None when nothing is held.
    fn next_due(&self, now: u64) -> Option<u64> {
        let (_, since) = self.held?;
        Some((since + PASTE_HOLD_US).min(now + PASTE_SETTLE_POLL_US))
    }

    fn release(&mut self, why: &str, now: u64, out: &mut dyn FnMut(InputEvent)) -> Vec<String> {
        if self.held.take().is_none() {
            return Vec::new();
        }
        let n = self.queue.len();
        for ev in self.queue.drain(..) {
            out(ev);
        }
        self.lines(&format!("{why}, {n} input events"), now)
    }

    /// The session ended with a paste held: its events are dropped, and the
    /// session's release of every key and button lifts what went before.
    fn end(&mut self, now: u64) -> Vec<String> {
        if self.held.take().is_none() {
            return Vec::new();
        }
        let n = self.queue.len();
        self.queue.clear();
        self.lines(&format!("the session ended, {n} input events dropped"), now)
    }

    /// One line per chord of the hold that just ended.
    fn lines(&mut self, what: &str, now: u64) -> Vec<String> {
        let mut lines: Vec<String> = self
            .chords
            .drain(..)
            .map(|s| {
                let ms = now.saturating_sub(s.at) / 1000;
                s.line(&format!("held {ms} ms ({what})"))
            })
            .collect();
        if std::mem::take(&mut self.cut) {
            lines.push(NOT_LOGGED.to_string());
        }
        lines
    }
}

/// Address for log lines (IPv4 peers on the dual-stack socket shown as IPv4).
fn pretty(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clipboard_ticks_every_20_ms() {
        // The receiver's pending ack goes out at least this often, and the
        // sender's retransmit timers (first 300 ms, floor 150 ms) rely on it.
        assert_eq!(CLIP_TICK_US, 20_000);
        assert_eq!(READ_TIMEOUT, Duration::from_millis(20));
        assert_eq!(PASTE_HOLD_US, 1_000_000);
        assert_eq!(PASTE_HOLD_CAP, 4096);
    }

    fn key(scancode: u16, down: bool) -> InputEvent {
        InputEvent::Key { scancode, down }
    }

    const CTRL: u16 = 0x1d;
    const RCTRL: u16 = 0x11d;
    const SHIFT: u16 = 0x2a;
    const WIN: u16 = 0x15b;

    /// Copy 3 on its way: 50000 bytes to come in about 200 ms.
    const SOON: Option<Incoming> = Some(Incoming { id: 3, left: 50_000, est_us: 200_000 });

    /// Offers `evs` at `now`; what goes through lands in `out`.
    fn offer_all(h: &mut PasteHold, evs: &[InputEvent], incoming: Option<Incoming>, now: u64, out: &mut Vec<InputEvent>) -> Vec<String> {
        let mut lines = Vec::new();
        for &ev in evs {
            lines.extend(h.offer(ev, incoming, now, &mut |e: InputEvent| out.push(e)));
        }
        lines
    }

    fn check(h: &mut PasteHold, a: Arrival, settled: bool, now: u64, out: &mut Vec<InputEvent>) -> Vec<String> {
        h.check(
            |id| {
                assert_eq!(id, 3);
                a
            },
            settled,
            now,
            &mut |e: InputEvent| out.push(e),
        )
    }

    #[test]
    fn a_paste_waits_for_the_copy_in_order() {
        let mut h = PasteHold::default();
        let mut out = Vec::new();
        let t0 = 5_000_000;
        let mouse = InputEvent::MouseAbs { x: 100, y: 200 };
        assert!(offer_all(&mut h, &[key(CTRL, true)], SOON, t0, &mut out).is_empty());
        assert_eq!(out, vec![key(CTRL, true)]);
        // Ctrl+V while copy 3 arrives: it and everything after it wait.
        let after = [key(SC_V, true), mouse, key(SC_V, false), key(CTRL, false), key(0x1e, true)];
        assert!(offer_all(&mut h, &after, SOON, t0, &mut out).is_empty());
        assert_eq!(out.len(), 1);
        assert_eq!(h.next_due(t0), Some(t0 + PASTE_SETTLE_POLL_US));
        assert!(check(&mut h, Arrival::Arriving, true, t0 + 100_000, &mut out).is_empty());
        // Complete, but not on the clipboard yet: still waiting.
        assert!(check(&mut h, Arrival::Arrived, false, t0 + 200_000, &mut out).is_empty());
        assert_eq!(out.len(), 1);
        let lines = check(&mut h, Arrival::Arrived, true, t0 + 250_000, &mut out);
        assert_eq!(
            lines,
            ["clipboard: paste (ctrl-v) during a copy: held 250 ms (the copy arrived, 5 input events), 50000 bytes left, estimated 200 ms"]
        );
        let mut all = vec![key(CTRL, true)];
        all.extend(after);
        assert_eq!(out, all, "the same events, in the same order");
        // Nothing held now: the next event goes straight through.
        assert_eq!(h.next_due(t0 + 250_000), None);
        assert!(offer_all(&mut h, &[key(0x30, true)], SOON, t0, &mut out).is_empty());
        assert_eq!(out.last(), Some(&key(0x30, true)));
        assert!(check(&mut h, Arrival::Arrived, true, t0 + 300_000, &mut out).is_empty());
    }

    #[test]
    fn each_paste_chord_starts_a_hold_and_other_keys_do_not() {
        // Not a paste: V alone, Shift+V, Alt+V, Ctrl+C, Insert alone,
        // Ctrl+Insert, and V after its modifier went up.
        let not_paste = [
            vec![key(SC_V, true)],
            vec![key(SHIFT, true), key(SC_V, true)],
            vec![key(0x38, true), key(SC_V, true)],
            vec![key(CTRL, true), key(0x2e, true)],
            vec![key(SC_INSERT, true)],
            vec![key(CTRL, true), key(SC_INSERT, true)],
            vec![key(CTRL, true), key(CTRL, false), key(SC_V, true)],
            vec![key(WIN, true), key(WIN, false), key(SC_V, true)],
            vec![key(CTRL, true), key(SC_V, false)],
        ];
        for evs in not_paste {
            let mut h = PasteHold::default();
            let mut out = Vec::new();
            assert!(offer_all(&mut h, &evs, SOON, 0, &mut out).is_empty());
            assert_eq!(out, evs, "{evs:?}");
            assert_eq!(h.next_due(0), None, "{evs:?}");
        }
        // A paste: Ctrl+V (either Ctrl), Win+V (either Windows key),
        // Shift+Insert (either Shift), and Ctrl+Shift+V. The line names the
        // chord's class and no other key.
        let paste = [
            (vec![key(CTRL, true), key(SC_V, true)], "ctrl-v"),
            (vec![key(RCTRL, true), key(SC_V, true)], "ctrl-v"),
            (vec![key(WIN, true), key(SC_V, true)], "win-v"),
            (vec![key(0x15c, true), key(SC_V, true)], "win-v"),
            (vec![key(SHIFT, true), key(SC_INSERT, true)], "shift-insert"),
            (vec![key(0x36, true), key(SC_INSERT, true)], "shift-insert"),
            (vec![key(CTRL, true), key(SHIFT, true), key(SC_V, true)], "ctrl-v"),
            (vec![key(WIN, true), key(CTRL, true), key(SC_V, true)], "ctrl-v"),
        ];
        for (evs, class) in paste {
            let mut h = PasteHold::default();
            let mut out = Vec::new();
            assert!(offer_all(&mut h, &evs, SOON, 0, &mut out).is_empty());
            assert_eq!(out, evs[..evs.len() - 1], "{evs:?}");
            assert!(h.next_due(0).is_some(), "{evs:?}");
            let lines = h.end(20_000);
            assert_eq!(
                lines,
                [format!(
                    "clipboard: paste ({class}) during a copy: held 20 ms (the session ended, 1 input events dropped), 50000 bytes left, estimated 200 ms"
                )],
                "{evs:?}"
            );
        }
    }

    #[test]
    fn without_a_copy_arriving_a_paste_is_never_held() {
        // Clipboard off, or a client older than 0.4.0, or nothing arriving:
        // no transfer to wait for, and no line.
        let mut h = PasteHold::default();
        let mut out = Vec::new();
        let evs = [key(CTRL, true), key(SC_V, true), key(SC_V, false), key(CTRL, false)];
        assert!(offer_all(&mut h, &evs, None, 0, &mut out).is_empty());
        assert_eq!(out, evs);
        assert_eq!(h.next_due(0), None);
        assert!(h.end(0).is_empty());
    }

    #[test]
    fn a_paste_whose_copy_cannot_be_here_within_the_limit_is_not_held() {
        // Estimated past the limit: the chord goes through at once, with
        // a line, since a hold that runs out only delays the old copy.
        let mut h = PasteHold::default();
        let mut out = Vec::new();
        let late = Some(Incoming { id: 3, left: 5_000_000, est_us: PASTE_HOLD_US + 1 });
        let evs = [key(CTRL, true), key(SC_V, true), key(SC_V, false), key(CTRL, false)];
        let lines = offer_all(&mut h, &evs, late, 0, &mut out);
        assert_eq!(lines, ["clipboard: paste (ctrl-v) during a copy: not held, 5000000 bytes left, estimated 1001 ms"]);
        assert_eq!(out, evs);
        assert_eq!(h.next_due(0), None);
        // Right at the limit, it is held.
        let mut h = PasteHold::default();
        let mut out = Vec::new();
        let just = Some(Incoming { id: 3, left: 1_000_000, est_us: PASTE_HOLD_US });
        assert!(offer_all(&mut h, &evs, just, 0, &mut out).is_empty());
        assert_eq!(out, evs[..1]);
        assert_eq!(h.next_due(0), Some(PASTE_SETTLE_POLL_US));
        // Here in full but not on the clipboard yet: held until it is.
        let mut h = PasteHold::default();
        let mut out = Vec::new();
        let unwritten = Some(Incoming { id: 3, left: 0, est_us: 0 });
        assert!(offer_all(&mut h, &evs, unwritten, 0, &mut out).is_empty());
        assert!(check(&mut h, Arrival::Arrived, false, 3_000, &mut out).is_empty());
        assert_eq!(
            check(&mut h, Arrival::Arrived, true, 8_000, &mut out),
            ["clipboard: paste (ctrl-v) during a copy: held 8 ms (the copy arrived, 3 input events), 0 bytes left, estimated 0 ms"]
        );
        assert_eq!(out, evs);
    }

    #[test]
    fn each_paste_chord_during_a_copy_gets_one_line_up_to_a_limit() {
        let repeat = |n: usize| {
            let mut evs = vec![key(CTRL, true)];
            evs.extend((0..n).map(|_| key(SC_V, true)));
            evs
        };
        // Not held: one line each, PASTE_LINES of them, then one more
        // saying the rest are not logged.
        let mut h = PasteHold::default();
        let mut out = Vec::new();
        let late = Some(Incoming { id: 3, left: 9_000_000, est_us: 9_000_000 });
        let lines = offer_all(&mut h, &repeat(PASTE_LINES as usize + 5), late, 0, &mut out);
        assert_eq!(lines.len(), PASTE_LINES as usize + 1);
        assert!(lines[..PASTE_LINES as usize].iter().all(|l| l.ends_with("not held, 9000000 bytes left, estimated 9000 ms")));
        assert_eq!(lines.last().map(String::as_str), Some(NOT_LOGGED));
        assert_eq!(out.len(), PASTE_LINES as usize + 6);
        // A newer copy counts again.
        let later = Some(Incoming { id: 4, left: 9_000_000, est_us: 9_000_000 });
        assert_eq!(offer_all(&mut h, &[key(SC_V, true)], later, 0, &mut out).len(), 1);
        // Held: each chord's line gives the time it waited, at the end.
        let mut h = PasteHold::default();
        let mut out = Vec::new();
        assert!(offer_all(&mut h, &repeat(1), SOON, 0, &mut out).is_empty());
        assert!(offer_all(&mut h, &[key(SC_V, false), key(SC_V, true)], SOON, 100_000, &mut out).is_empty());
        let lines = check(&mut h, Arrival::Arrived, true, 300_000, &mut out);
        let held = |ms: u32| {
            format!("clipboard: paste (ctrl-v) during a copy: held {ms} ms (the copy arrived, 3 input events), 50000 bytes left, estimated 200 ms")
        };
        assert_eq!(lines, [held(300), held(200)]);
        // Held past the limit of lines: the rest are not logged.
        let mut h = PasteHold::default();
        let mut out = Vec::new();
        assert!(offer_all(&mut h, &repeat(PASTE_LINES as usize + 3), SOON, 0, &mut out).is_empty());
        let lines = check(&mut h, Arrival::Replaced, false, 40_000, &mut out);
        assert_eq!(lines.len(), PASTE_LINES as usize + 1);
        assert_eq!(lines.last().map(String::as_str), Some(NOT_LOGGED));
        assert_eq!(out.len(), PASTE_LINES as usize + 4);
    }

    #[test]
    fn a_hold_ends_at_the_time_limit_a_newer_copy_or_a_damaged_one() {
        let t0 = 1_000;
        let start = |h: &mut PasteHold, out: &mut Vec<InputEvent>| {
            offer_all(h, &[key(CTRL, true), key(SC_V, true), key(SC_V, false)], SOON, t0, out);
        };
        let mut h = PasteHold::default();
        let mut out = Vec::new();
        start(&mut h, &mut out);
        assert_eq!(h.next_due(t0 + 999_000), Some(t0 + PASTE_HOLD_US));
        assert!(check(&mut h, Arrival::Arriving, true, t0 + PASTE_HOLD_US - 1, &mut out).is_empty());
        // Complete but never on the clipboard: the limit still ends it.
        assert_eq!(
            check(&mut h, Arrival::Arrived, false, t0 + PASTE_HOLD_US, &mut out),
            ["clipboard: paste (ctrl-v) during a copy: held 1000 ms (time limit, 2 input events), 50000 bytes left, estimated 200 ms"]
        );
        assert_eq!(out, vec![key(CTRL, true), key(SC_V, true), key(SC_V, false)]);
        for (a, why) in [(Arrival::Replaced, "a newer copy replaced it"), (Arrival::Damaged, "the copy arrived damaged")] {
            let mut h = PasteHold::default();
            let mut out = Vec::new();
            start(&mut h, &mut out);
            let lines = check(&mut h, a, false, t0 + 40_000, &mut out);
            assert_eq!(
                lines,
                [format!("clipboard: paste (ctrl-v) during a copy: held 40 ms ({why}, 2 input events), 50000 bytes left, estimated 200 ms")]
            );
            assert_eq!(out.len(), 3);
        }
    }

    #[test]
    fn an_unwritten_copy_gets_one_hold() {
        // Two paste chords during one copy that both reach the limit: the
        // first waits the full second, the second goes straight through,
        // with one line for the copy. Copy 3 still coming, then copy 3 here
        // in full but never on the clipboard.
        let unwritten = Some(Incoming { id: 3, left: 0, est_us: 0 });
        for (incoming, a, tail) in [
            (SOON, Arrival::Arriving, "50000 bytes left, estimated 200 ms"),
            (unwritten, Arrival::Arrived, "0 bytes left, estimated 0 ms"),
        ] {
            let mut h = PasteHold::default();
            let mut out = Vec::new();
            let t0 = 1_000;
            let chord = [key(CTRL, true), key(SC_V, true), key(SC_V, false), key(CTRL, false)];
            assert!(offer_all(&mut h, &chord, incoming, t0, &mut out).is_empty());
            assert_eq!(out, chord[..1], "{a:?}");
            assert!(check(&mut h, a, false, t0 + PASTE_HOLD_US - 1, &mut out).is_empty());
            assert_eq!(
                check(&mut h, a, false, t0 + PASTE_HOLD_US, &mut out),
                [format!("clipboard: paste (ctrl-v) during a copy: held 1000 ms (time limit, 3 input events), {tail}")]
            );
            assert_eq!(out, chord, "{a:?}");
            // The second chord: through at once, and the copy's one line.
            let t1 = t0 + PASTE_HOLD_US + 50_000;
            assert_eq!(
                offer_all(&mut h, &chord, incoming, t1, &mut out),
                [format!("clipboard: paste (ctrl-v) during a copy: not held (already waited for this copy), {tail}")]
            );
            assert_eq!(out.len(), 8, "{a:?}");
            assert_eq!(h.next_due(t1), None);
            assert!(check(&mut h, a, false, t1 + PASTE_HOLD_US, &mut out).is_empty());
            // A third: through too, with no line.
            assert!(offer_all(&mut h, &chord, incoming, t1 + 100_000, &mut out).is_empty());
            assert_eq!(out.len(), 12, "{a:?}");
            // A newer copy gets its own hold.
            let next = Some(Incoming { id: 4, left: 50_000, est_us: 200_000 });
            assert!(offer_all(&mut h, &chord, next, t1 + 200_000, &mut out).is_empty());
            assert_eq!(out.len(), 13, "{a:?}");
            assert!(h.next_due(t1 + 200_000).is_some());
        }
    }

    #[test]
    fn a_full_queue_ends_the_hold_early() {
        let mut h = PasteHold::default();
        let mut out = Vec::new();
        offer_all(&mut h, &[key(CTRL, true), key(SC_V, true)], SOON, 0, &mut out);
        let moves: Vec<InputEvent> = (0..PASTE_HOLD_CAP as i16 - 2).map(|i| InputEvent::MouseRel { dx: i, dy: 1 }).collect();
        assert!(offer_all(&mut h, &moves, SOON, 10_000, &mut out).is_empty());
        assert_eq!(out.len(), 1);
        let last = InputEvent::Wheel { dx: 0, dy: 120 };
        let lines = offer_all(&mut h, &[last], SOON, 30_000, &mut out);
        assert_eq!(
            lines,
            [format!(
                "clipboard: paste (ctrl-v) during a copy: held 30 ms (queue full, {PASTE_HOLD_CAP} input events), 50000 bytes left, estimated 200 ms"
            )]
        );
        assert_eq!(out.len(), 1 + PASTE_HOLD_CAP);
        assert_eq!(out[1], key(SC_V, true));
        assert_eq!(out[2..out.len() - 1], moves[..]);
        assert_eq!(out.last(), Some(&last));
        assert_eq!(h.next_due(30_000), None);
        // That was the copy's one hold: the next chord during it goes
        // straight through, with the copy's one line.
        let lines = offer_all(&mut h, &[key(SC_V, false), key(SC_V, true)], SOON, 40_000, &mut out);
        assert_eq!(
            lines,
            ["clipboard: paste (ctrl-v) during a copy: not held (already waited for this copy), 50000 bytes left, estimated 200 ms"]
        );
        assert_eq!(out.len(), 3 + PASTE_HOLD_CAP);
        assert_eq!(out.last(), Some(&key(SC_V, true)));
        assert_eq!(h.next_due(40_000), None);
        // A newer copy still gets its own hold.
        let next = Some(Incoming { id: 4, left: 50_000, est_us: 200_000 });
        assert!(offer_all(&mut h, &[key(SC_V, false), key(SC_V, true)], next, 50_000, &mut out).is_empty());
        assert_eq!(out.len(), 4 + PASTE_HOLD_CAP);
        assert!(h.next_due(50_000).is_some());
    }

    #[test]
    fn a_session_end_drops_a_held_paste() {
        let mut h = PasteHold::default();
        let mut out = Vec::new();
        offer_all(&mut h, &[key(SHIFT, true), key(SC_INSERT, true), key(SC_INSERT, false)], SOON, 0, &mut out);
        assert_eq!(
            h.end(70_000),
            ["clipboard: paste (shift-insert) during a copy: held 70 ms (the session ended, 2 input events dropped), 50000 bytes left, estimated 200 ms"]
        );
        assert_eq!(out, vec![key(SHIFT, true)]);
        assert_eq!(h.next_due(70_000), None);
    }

    #[test]
    fn a_clip_chunk_from_the_client_keeps_its_exact_length() {
        // `open` leaves the tag's room after the plaintext; a CLIP chunk's
        // data runs to the end of the packet, so that room must not reach it.
        let key = secure::Key::generate();
        let mut init = secure::Initiator::new(&key, b"hello");
        let (resp, _) = Responder::accept(&key, init.packet()).unwrap();
        let (host, packet) = resp.finish(b"welcome");
        let (client, _) = init.finish(&packet).unwrap();
        let data: Vec<u8> = (0..600u32).map(|i| i as u8).collect();
        let mut plain = Vec::new();
        wire::clip(&mut plain, &wire::ClipChunk { id: 1, index: 0, total: 600, chunk_size: 600, data: &data });
        let mut sealed = Vec::new();
        client.seal(&plain, &mut sealed);
        let mut opened = vec![0xAA; 3];
        assert!(open_exact(&host, &sealed, &mut opened));
        assert_eq!(opened, plain);
        match wire::parse(&opened) {
            Some(Packet::Clip(c)) => assert_eq!(c.data, &data[..]),
            _ => panic!("not a CLIP chunk"),
        }
        // A packet that does not authenticate is refused.
        let last = sealed.len() - 1;
        sealed[last] ^= 1;
        assert!(!open_exact(&host, &sealed, &mut opened));
    }

    #[test]
    fn the_five_second_line_shows_repairs_so_far_and_their_rise() {
        let st = Stats::default();
        let add = |count: &AtomicU64, n: u64| count.fetch_add(n, Ordering::Relaxed);
        // A session's first line: its first keyframe, asked for.
        add(&st.keyframes, 1);
        add(&st.keyframe_requests, 1);
        let first = Repairs::now(&st);
        assert_eq!(
            first.text(&Repairs::default()),
            "1 keyframes (+1), 1 keyframe requests (+1), 0 resend requests (+0), 0 too old to resend (+0)"
        );
        // Then 350 resend requests, one of them for a frame no longer kept,
        // which was answered with a keyframe.
        add(&st.resend_requests, 350);
        add(&st.too_old, 1);
        add(&st.keyframes, 1);
        let second = Repairs::now(&st);
        assert_eq!(
            second.text(&first),
            "2 keyframes (+1), 1 keyframe requests (+0), 350 resend requests (+350), 1 too old to resend (+1)"
        );
        // Nothing new: the totals stay, the rises are 0.
        assert_eq!(
            Repairs::now(&st).text(&second),
            "2 keyframes (+0), 1 keyframe requests (+0), 350 resend requests (+0), 1 too old to resend (+0)"
        );
    }

    #[test]
    fn the_session_ended_line_shows_the_repair_totals() {
        let st = Stats::default();
        let add = |count: &AtomicU64, n: u64| count.fetch_add(n, Ordering::Relaxed);
        add(&st.frames, 369);
        add(&st.keyframes, 14);
        add(&st.bytes, 4_210_000);
        add(&st.retransmits, 84);
        add(&st.keyframe_requests, 13);
        add(&st.resend_requests, 350);
        add(&st.too_old, 1);
        // Totals only: the session is over, there is no rise to show.
        assert_eq!(
            ended_line(3, 12.34, &st, 52, 0, None, None),
            "session 3 ended after 12.3s: 369 frames (14 keyframes), 4.2 MB, 84 retransmits, 52 input events, \
             13 keyframe requests, 350 resend requests, 1 too old to resend"
        );
        // Input that went to a window with higher rights, and so did not
        // land: said beside the count.
        assert_eq!(
            ended_line(3, 12.34, &st, 52, 40, None, None),
            "session 3 ended after 12.3s: 369 frames (14 keyframes), 4.2 MB, 84 retransmits, 52 input events \
             (40 refused by a window with higher rights), 13 keyframe requests, 350 resend requests, \
             1 too old to resend"
        );
        // A session that shared the clipboard: its totals, numbers only.
        assert_eq!(
            ended_line(3, 12.34, &st, 52, 0, Some("1 sent (3145728 bytes), 2 received (1500 bytes), 7 chunks resent"), None),
            "session 3 ended after 12.3s: 369 frames (14 keyframes), 4.2 MB, 84 retransmits, 52 input events, \
             13 keyframe requests, 350 resend requests, 1 too old to resend; \
             clipboard: 1 sent (3145728 bytes), 2 received (1500 bytes), 7 chunks resent"
        );
        // A session whose microphone the host took: its totals, counts only.
        assert_eq!(
            ended_line(3, 12.34, &st, 52, 0, None, Some("2 bursts, 310 packets, 1 late, 0 gaps")),
            "session 3 ended after 12.3s: 369 frames (14 keyframes), 4.2 MB, 84 retransmits, 52 input events, \
             13 keyframe requests, 350 resend requests, 1 too old to resend; \
             mic: 2 bursts, 310 packets, 1 late, 0 gaps"
        );
    }

    #[test]
    fn a_client_is_on_the_internet_unless_its_address_is_local() {
        for a in ["192.0.2.7:45800", "[2001:db8::7]:45800", "[::ffff:192.0.2.7]:45800"] {
            assert!(is_wan(a.parse().unwrap(), false), "{a}");
            assert!(is_wan(a.parse().unwrap(), true), "{a}");
        }
        for a in ["127.0.0.1:50000", "192.168.1.20:45800", "10.0.0.2:45800", "[::1]:50000", "[fe80::1]:45800", "[::ffff:192.168.1.20]:45800"] {
            assert!(!is_wan(a.parse().unwrap(), false), "{a}");
        }
        // Through the relay, from a loopback socket of the relay bridge.
        for a in ["127.0.0.1:50000", "[::1]:50000", "[::ffff:127.0.0.1]:50000"] {
            assert!(is_wan(a.parse().unwrap(), true), "{a}");
        }
    }

    #[test]
    fn a_client_that_moves_to_or_from_the_relay_changes_path() {
        let at = |a: &str| -> SocketAddr { a.parse().unwrap() };
        let line = |a: &str| a.to_string();
        // From the local network to the relay, and back.
        assert_eq!(
            roamed(at("127.0.0.1:50000"), true, false),
            (line("client moved to 127.0.0.1:50000 (through the relay)"), Some(true))
        );
        assert_eq!(roamed(at("192.168.1.20:45801"), false, true), (line("client moved to 192.168.1.20:45801"), Some(false)));
        // From the internet to the relay, or to a new socket of the relay
        // bridge after a new relay link: still across the internet.
        assert_eq!(
            roamed(at("[::ffff:127.0.0.1]:50001"), true, true),
            (line("client moved to 127.0.0.1:50001 (through the relay)"), None)
        );
        // From the relay to a direct path across the internet.
        assert_eq!(roamed(at("192.0.2.7:45800"), false, true), (line("client moved to 192.0.2.7:45800"), None));
        // Directly, from the local network to the internet and between two
        // local addresses.
        assert_eq!(roamed(at("[2001:db8::7]:45800"), false, false).1, Some(true));
        assert_eq!(roamed(at("10.0.0.2:45800"), false, false).1, None);
        // A loopback address that is not one of the relay bridge's is local.
        assert_eq!(roamed(at("127.0.0.1:50002"), false, true).1, Some(false));
    }
}
