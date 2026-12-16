//! Datagram layouts. All integers little-endian. First byte is the packet type.

use std::fmt;

use crate::input::InputEvent;

pub const MAGIC: [u8; 4] = *b"HYSP";
pub const PROTOCOL_VERSION: u16 = 2;

/// Largest UDP payload we ever send on a local network. 1400 fits a 1500 MTU
/// with room to spare; lower it with `--packet-size` if needed.
pub const DEFAULT_DATAGRAM: usize = 1400;
/// Largest UDP payload sent across the internet: fits the IPv6 minimum MTU
/// (1280), so it survives PPPoE, tunnels and mobile networks unfragmented.
pub const WAN_DATAGRAM: usize = 1232;
pub const MIN_DATAGRAM: usize = 576;
pub const MAX_DATAGRAM: usize = 8192;

pub mod pt {
    pub const HELLO: u8 = 1;
    pub const WELCOME: u8 = 2;
    pub const VIDEO: u8 = 3;
    pub const CURSOR: u8 = 4;
    pub const INPUT: u8 = 5;
    pub const INPUT_ACK: u8 = 6;
    pub const NACK: u8 = 7;
    pub const REQ_KEYFRAME: u8 = 8;
    pub const PING: u8 = 9;
    pub const PONG: u8 = 10;
    pub const BYE: u8 = 11;
    pub const STATUS: u8 = 12;
    pub const REQ_WELCOME: u8 = 13;
    pub const SET_BITRATE: u8 = 14;
    /// From 0.4.0, sent only to a peer whose HELLO / WELCOME turned the
    /// clipboard on.
    pub const CLIP: u8 = 15;
    pub const CLIP_ACK: u8 = 16;
    /// Microphone audio, client to host only, and only in a session whose
    /// HELLO offered [`super::feature::MIC`] and whose WELCOME granted it.
    pub const MIC: u8 = 17;
}

/// Bits of the features byte that 0.4.0 added at the end of HELLO (the
/// client's) and WELCOME (the host's). A side before 0.4.0 sends no such
/// byte and ignores it when it receives one; bits not listed here are
/// ignored, kept for later.
pub mod feature {
    /// Clipboard sharing is on. The session shares the clipboard only when
    /// both sides set it.
    pub const CLIPBOARD: u8 = 1;
    /// Microphone: in a HELLO, the client can send its microphone; in a
    /// WELCOME, the host will play it (the host sets it only for a client
    /// that offered it). The client sends MIC packets only when both are
    /// set; with the bit not offered, nothing on the wire changes.
    pub const MIC: u8 = 2;
}

/// The format byte of a MIC packet. A host ignores a format it does not
/// know, so a codec can be added later.
pub mod mic_format {
    /// Signed 16-bit little-endian PCM, mono, 48 kHz.
    pub const PCM16: u8 = 0;
}

/// Bits of the flags byte of a MIC packet; bits not listed here are
/// ignored, kept for later.
pub mod mic_flag {
    /// The last packet of a burst: sent when the user switched the
    /// microphone off, when the session is ending, or after a failed
    /// capture restart. Never sent at a pause in speech: the client sends
    /// silence then. The host closes its playback 300 ms
    /// after it; the recording default goes back 3 s after the last MIC
    /// packet, with or without this flag.
    pub const LAST: u8 = 1;
}

pub mod bye {
    pub const QUIT: u8 = 0;
    pub const REPLACED: u8 = 1;
    pub const INIT_FAILED: u8 = 2;
    pub const TIMEOUT: u8 = 3;
    pub const UNKNOWN_SESSION: u8 = 4;
    pub const VERSION_MISMATCH: u8 = 5;
    pub const STREAM_ENDED: u8 = 6;

    pub fn describe(reason: u8) -> &'static str {
        match reason {
            QUIT => "peer quit",
            REPLACED => "another client connected",
            INIT_FAILED => "host failed to start capture/encoder (see host log)",
            TIMEOUT => "timed out",
            UNKNOWN_SESSION => "host does not know this session (restarted?)",
            VERSION_MISMATCH => "protocol version mismatch - update both sides",
            STREAM_ENDED => "stream ended",
            _ => "unknown reason",
        }
    }
}

/// Frame flags carried in [`FragHeader::flags`].
pub const FLAG_KEYFRAME: u8 = 1;

/// Bits of the flag byte at the end of STATUS. A host before 0.3.2 sends no
/// such byte, which reads as all bits clear; bits not listed here are
/// ignored, kept for later.
pub mod status_flag {
    /// A window on the host refuses the remote keyboard and mouse.
    pub const INPUT_BLOCKED: u8 = 1;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    H264 = 1,
    Hevc = 2,
}

impl Codec {
    pub fn from_u8(v: u8) -> Option<Codec> {
        match v {
            1 => Some(Codec::H264),
            2 => Some(Codec::Hevc),
            _ => None,
        }
    }
    pub fn mask(self) -> u8 {
        self as u8
    }
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
        }
    }
}

pub const CODEC_MASK_ALL: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hello {
    pub nonce: u32,
    /// Bitmask of [`Codec::mask`] the client can decode.
    pub codecs: u8,
    /// Requested frame rate cap (0 = host default).
    pub fps: u16,
    /// Requested bitrate (0 = host default).
    pub bitrate_kbps: u32,
    /// Largest datagram the client wants to receive (0 = host default).
    pub max_datagram: u16,
    /// [`feature`] bits; None from a client before 0.4.0, which sends none.
    pub features: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Welcome {
    pub nonce: u32,
    pub session: u32,
    pub codec: Codec,
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub bitrate_kbps: u32,
    /// Ceiling for bitrate requests made with SET_BITRATE.
    pub max_bitrate_kbps: u32,
    /// Fragment payload size used for every non-final fragment.
    pub chunk: u16,
    /// [`feature`] bits; None from a host before 0.4.0. A host sends them
    /// only to a client whose HELLO had them.
    pub features: Option<u8>,
}

/// Header of a CLIP datagram: type, transfer id, chunk index, payload
/// length, chunk size.
pub const CLIP_HEADER_LEN: usize = 15;
/// A CLIP_ACK datagram.
pub const CLIP_ACK_LEN: usize = 30;

/// One chunk of a clipboard transfer. Every chunk but the last carries
/// exactly `chunk_size` bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct ClipChunk<'a> {
    /// Transfer id, increasing per session and direction; never 0.
    pub id: u32,
    pub index: u32,
    /// Length of the whole transfer payload.
    pub total: u32,
    pub chunk_size: u16,
    pub data: &'a [u8],
}

/// Never the copied bytes: a panic message or a debug line (of the chunk,
/// or of a `Packet::Clip` holding it) shows their length only.
impl fmt::Debug for ClipChunk<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipChunk")
            .field("id", &self.id)
            .field("index", &self.index)
            .field("total", &self.total)
            .field("chunk_size", &self.chunk_size)
            .field("data_len", &self.data.len())
            .finish()
    }
}

/// Acknowledgement of a clipboard transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipAck {
    pub id: u32,
    /// Every chunk below this index is held (the count of the in-order
    /// prefix).
    pub cum: u32,
    /// The chunk that triggered this ack; `u32::MAX` for a periodic ack.
    pub latest: u32,
    /// Bit k: chunk `cum + 1 + k` is held.
    pub bits: u128,
    /// The receiver will not take this transfer (it is over the size cap).
    pub refused: bool,
}

/// Header of a MIC datagram: type, start, format, flags.
pub const MIC_HEADER_LEN: usize = 7;

/// A run of microphone audio (see [`crate::mic`] for the sender's cutter).
#[derive(Clone, PartialEq, Eq)]
pub struct MicChunk<'a> {
    /// Position in the session's microphone stream of the first sample: the
    /// count of samples sent before it. It wraps at 2^32 (24.8 hours at 48
    /// kHz); compare positions with wrapping arithmetic.
    pub start: u32,
    /// [`mic_format`]; a packet in a format the receiver does not know is
    /// ignored.
    pub format: u8,
    /// [`mic_flag::LAST`]: the burst ends after this packet.
    pub last: bool,
    /// The samples; for [`mic_format::PCM16`] a whole number of them, at
    /// most [`MAX_PACKET_SAMPLES`] (the parser refuses an odd length and a
    /// longer packet). May be empty on a LAST packet.
    ///
    /// [`MAX_PACKET_SAMPLES`]: crate::mic::MAX_PACKET_SAMPLES
    pub data: &'a [u8],
}

impl MicChunk<'_> {
    /// The samples of a [`mic_format::PCM16`] packet; None for another
    /// format.
    pub fn pcm16(&self) -> Option<impl Iterator<Item = i16> + '_> {
        (self.format == mic_format::PCM16)
            .then(|| self.data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])))
    }

    /// The number of samples of a [`mic_format::PCM16`] packet; 0 for
    /// another format.
    pub fn pcm16_len(&self) -> usize {
        if self.format == mic_format::PCM16 {
            self.data.len() / 2
        } else {
            0
        }
    }
}

/// Never the audio: a panic message or a debug line (of the chunk, or of a
/// `Packet::Mic` holding it) shows its length only.
impl fmt::Debug for MicChunk<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MicChunk")
            .field("start", &self.start)
            .field("format", &self.format)
            .field("last", &self.last)
            .field("data_len", &self.data.len())
            .finish()
    }
}

/// Header of VIDEO / CURSOR fragments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FragHeader {
    pub kind: u8,
    pub flags: u8,
    pub frag_idx: u16,
    pub frame_id: u32,
    pub frame_len: u32,
    /// Sender's monotonic clock at capture time.
    pub ts_us: u64,
}

pub const FRAG_HEADER_LEN: usize = 20;

impl FragHeader {
    #[inline]
    pub fn write(&self, out: &mut [u8]) {
        out[0] = self.kind;
        out[1] = self.flags;
        out[2..4].copy_from_slice(&self.frag_idx.to_le_bytes());
        out[4..8].copy_from_slice(&self.frame_id.to_le_bytes());
        out[8..12].copy_from_slice(&self.frame_len.to_le_bytes());
        out[12..20].copy_from_slice(&self.ts_us.to_le_bytes());
    }

    #[inline]
    pub fn read(b: &[u8]) -> Option<(FragHeader, &[u8])> {
        if b.len() < FRAG_HEADER_LEN {
            return None;
        }
        Some((
            FragHeader {
                kind: b[0],
                flags: b[1],
                frag_idx: u16::from_le_bytes([b[2], b[3]]),
                frame_id: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                frame_len: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
                ts_us: u64::from_le_bytes(b[12..20].try_into().unwrap()),
            },
            &b[FRAG_HEADER_LEN..],
        ))
    }
}

/// NACK list: `frags.is_empty()` means "the whole frame".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nack<'a> {
    pub kind: u8,
    pub frame_id: u32,
    raw: &'a [u8],
}

impl<'a> Nack<'a> {
    pub fn whole_frame(&self) -> bool {
        self.raw.is_empty()
    }
    pub fn frags(&self) -> impl Iterator<Item = u16> + 'a {
        self.raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]]))
    }
}

/// Raw view over the events of an INPUT packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputEvents<'a> {
    raw: &'a [u8],
}

pub const INPUT_EVENT_LEN: usize = 9;

impl<'a> InputEvents<'a> {
    pub fn iter(&self) -> impl Iterator<Item = (u32, InputEvent)> + 'a {
        self.raw.chunks_exact(INPUT_EVENT_LEN).filter_map(|c| {
            let seq = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            InputEvent::decode(c[4], [c[5], c[6], c[7], c[8]]).map(|e| (seq, e))
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Packet<'a> {
    Hello(Hello),
    Welcome(Welcome),
    Frag(FragHeader, &'a [u8]),
    Input(InputEvents<'a>),
    InputAck(u32),
    Nack(Nack<'a>),
    RequestKeyframe,
    Ping { id: u32, t_us: u64, cursor_serial: u32 },
    Pong { id: u32, t_us: u64, peer_t_us: u64 },
    Bye(u8),
    Status { cursor_serial: u32, cursor_visible: bool, input_blocked: bool },
    RequestWelcome,
    SetBitrate(u32),
    Clip(ClipChunk<'a>),
    ClipAck(ClipAck),
    Mic(MicChunk<'a>),
}

struct R<'a>(&'a [u8]);

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }
    fn magic(&mut self) -> Option<()> {
        (self.take(4)? == MAGIC).then_some(())
    }
}

/// Outcome of parsing a HELLO/WELCOME whose magic matched but whose version
/// did not; lets each side answer with a clear error instead of silence.
pub fn is_version_mismatch(buf: &[u8]) -> bool {
    buf.len() >= 7
        && (buf[0] == pt::HELLO || buf[0] == pt::WELCOME)
        && buf[1..5] == MAGIC
        && u16::from_le_bytes([buf[5], buf[6]]) != PROTOCOL_VERSION
}

pub fn parse(buf: &[u8]) -> Option<Packet<'_>> {
    let ty = *buf.first()?;
    let mut r = R(&buf[1..]);
    Some(match ty {
        pt::VIDEO | pt::CURSOR => {
            let (h, payload) = FragHeader::read(buf)?;
            Packet::Frag(h, payload)
        }
        pt::INPUT => {
            let n = r.u8()? as usize;
            Packet::Input(InputEvents { raw: r.take(n * INPUT_EVENT_LEN)? })
        }
        pt::INPUT_ACK => Packet::InputAck(r.u32()?),
        pt::NACK => {
            let kind = r.u8()?;
            let frame_id = r.u32()?;
            let n = r.u16()? as usize;
            Packet::Nack(Nack { kind, frame_id, raw: r.take(n * 2)? })
        }
        pt::REQ_KEYFRAME => Packet::RequestKeyframe,
        pt::PING => Packet::Ping { id: r.u32()?, t_us: r.u64()?, cursor_serial: r.u32()? },
        pt::PONG => Packet::Pong { id: r.u32()?, t_us: r.u64()?, peer_t_us: r.u64()? },
        pt::BYE => Packet::Bye(r.u8()?),
        pt::STATUS => Packet::Status {
            cursor_serial: r.u32()?,
            cursor_visible: r.u8()? != 0,
            // Absent from a host before 0.3.2: not blocked.
            input_blocked: r.u8().unwrap_or(0) & status_flag::INPUT_BLOCKED != 0,
        },
        pt::REQ_WELCOME => Packet::RequestWelcome,
        pt::SET_BITRATE => Packet::SetBitrate(r.u32()?),
        pt::CLIP => Packet::Clip(ClipChunk {
            id: r.u32()?,
            index: r.u32()?,
            total: r.u32()?,
            chunk_size: r.u16()?,
            data: r.0,
        }),
        pt::CLIP_ACK => Packet::ClipAck(ClipAck {
            id: r.u32()?,
            cum: r.u32()?,
            latest: r.u32()?,
            bits: u128::from_le_bytes(r.take(16)?.try_into().unwrap()),
            // Bits other than bit 0 are ignored, kept for later.
            refused: r.u8()? & 1 != 0,
        }),
        pt::MIC => {
            let start = r.u32()?;
            let format = r.u8()?;
            // Bits other than LAST are ignored, kept for later.
            let last = r.u8()? & mic_flag::LAST != 0;
            // A whole number of samples, no more than a sender ever puts
            // in one packet.
            if format == mic_format::PCM16
                && (r.0.len() % 2 != 0 || r.0.len() > crate::mic::MAX_PACKET_SAMPLES * 2)
            {
                return None;
            }
            Packet::Mic(MicChunk { start, format, last, data: r.0 })
        }
        pt::HELLO => {
            r.magic()?;
            if r.u16()? != PROTOCOL_VERSION {
                return None;
            }
            Packet::Hello(Hello {
                nonce: r.u32()?,
                codecs: r.u8()?,
                fps: r.u16()?,
                bitrate_kbps: r.u32()?,
                max_datagram: r.u16()?,
                // Absent from a client before 0.4.0.
                features: r.u8(),
            })
        }
        pt::WELCOME => {
            r.magic()?;
            if r.u16()? != PROTOCOL_VERSION {
                return None;
            }
            Packet::Welcome(Welcome {
                nonce: r.u32()?,
                session: r.u32()?,
                codec: Codec::from_u8(r.u8()?)?,
                width: r.u16()?,
                height: r.u16()?,
                fps: r.u16()?,
                bitrate_kbps: r.u32()?,
                max_bitrate_kbps: r.u32()?,
                chunk: r.u16()?,
                // Absent from a host before 0.4.0.
                features: r.u8(),
            })
        }
        _ => return None,
    })
}

// ---- encoders -------------------------------------------------------------

pub fn hello(h: &Hello) -> Vec<u8> {
    let mut v = Vec::with_capacity(24);
    v.push(pt::HELLO);
    v.extend_from_slice(&MAGIC);
    v.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    v.extend_from_slice(&h.nonce.to_le_bytes());
    v.push(h.codecs);
    v.extend_from_slice(&h.fps.to_le_bytes());
    v.extend_from_slice(&h.bitrate_kbps.to_le_bytes());
    v.extend_from_slice(&h.max_datagram.to_le_bytes());
    if let Some(f) = h.features {
        v.push(f);
    }
    v
}

pub fn welcome(w: &Welcome) -> Vec<u8> {
    let mut v = Vec::with_capacity(32);
    v.push(pt::WELCOME);
    v.extend_from_slice(&MAGIC);
    v.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    v.extend_from_slice(&w.nonce.to_le_bytes());
    v.extend_from_slice(&w.session.to_le_bytes());
    v.push(w.codec as u8);
    v.extend_from_slice(&w.width.to_le_bytes());
    v.extend_from_slice(&w.height.to_le_bytes());
    v.extend_from_slice(&w.fps.to_le_bytes());
    v.extend_from_slice(&w.bitrate_kbps.to_le_bytes());
    v.extend_from_slice(&w.max_bitrate_kbps.to_le_bytes());
    v.extend_from_slice(&w.chunk.to_le_bytes());
    if let Some(f) = w.features {
        v.push(f);
    }
    v
}

pub fn input_ack(seq: u32) -> [u8; 5] {
    let mut b = [pt::INPUT_ACK, 0, 0, 0, 0];
    b[1..].copy_from_slice(&seq.to_le_bytes());
    b
}

/// Append an INPUT packet with the given events to `out` (cleared first).
pub fn input<'e>(out: &mut Vec<u8>, events: impl Iterator<Item = &'e (u32, InputEvent)>) {
    out.clear();
    out.push(pt::INPUT);
    out.push(0);
    let mut n = 0u8;
    for (seq, ev) in events {
        if n == u8::MAX {
            break;
        }
        let (kind, payload) = ev.encode();
        out.extend_from_slice(&seq.to_le_bytes());
        out.push(kind);
        out.extend_from_slice(&payload);
        n += 1;
    }
    out[1] = n;
}

/// `frags` empty = request the whole frame.
pub fn nack(out: &mut Vec<u8>, kind: u8, frame_id: u32, frags: &[u16]) {
    out.clear();
    out.push(pt::NACK);
    out.push(kind);
    out.extend_from_slice(&frame_id.to_le_bytes());
    out.extend_from_slice(&(frags.len() as u16).to_le_bytes());
    for f in frags {
        out.extend_from_slice(&f.to_le_bytes());
    }
}

pub fn req_keyframe() -> [u8; 1] {
    [pt::REQ_KEYFRAME]
}

pub fn ping(id: u32, t_us: u64, cursor_serial: u32) -> [u8; 17] {
    let mut b = [0u8; 17];
    b[0] = pt::PING;
    b[1..5].copy_from_slice(&id.to_le_bytes());
    b[5..13].copy_from_slice(&t_us.to_le_bytes());
    b[13..17].copy_from_slice(&cursor_serial.to_le_bytes());
    b
}

pub fn pong(id: u32, t_us: u64, peer_t_us: u64) -> [u8; 21] {
    let mut b = [0u8; 21];
    b[0] = pt::PONG;
    b[1..5].copy_from_slice(&id.to_le_bytes());
    b[5..13].copy_from_slice(&t_us.to_le_bytes());
    b[13..21].copy_from_slice(&peer_t_us.to_le_bytes());
    b
}

pub fn req_welcome() -> [u8; 1] {
    [pt::REQ_WELCOME]
}

/// Write a CLIP datagram to `out` (cleared first).
pub fn clip(out: &mut Vec<u8>, c: &ClipChunk) {
    out.clear();
    out.push(pt::CLIP);
    out.extend_from_slice(&c.id.to_le_bytes());
    out.extend_from_slice(&c.index.to_le_bytes());
    out.extend_from_slice(&c.total.to_le_bytes());
    out.extend_from_slice(&c.chunk_size.to_le_bytes());
    out.extend_from_slice(c.data);
}

pub fn clip_ack(a: &ClipAck) -> [u8; CLIP_ACK_LEN] {
    let mut b = [0u8; CLIP_ACK_LEN];
    b[0] = pt::CLIP_ACK;
    b[1..5].copy_from_slice(&a.id.to_le_bytes());
    b[5..9].copy_from_slice(&a.cum.to_le_bytes());
    b[9..13].copy_from_slice(&a.latest.to_le_bytes());
    b[13..29].copy_from_slice(&a.bits.to_le_bytes());
    b[29] = a.refused as u8;
    b
}

/// Write the header of a MIC datagram to `out` (cleared first); the
/// samples follow it.
pub fn mic_header(out: &mut Vec<u8>, start: u32, format: u8, last: bool) {
    out.clear();
    out.push(pt::MIC);
    out.extend_from_slice(&start.to_le_bytes());
    out.push(format);
    out.push(if last { mic_flag::LAST } else { 0 });
}

/// Write a MIC datagram to `out` (cleared first).
pub fn mic(out: &mut Vec<u8>, m: &MicChunk) {
    mic_header(out, m.start, m.format, m.last);
    out.extend_from_slice(m.data);
}

pub fn set_bitrate(kbps: u32) -> [u8; 5] {
    let mut b = [pt::SET_BITRATE, 0, 0, 0, 0];
    b[1..].copy_from_slice(&kbps.to_le_bytes());
    b
}

/// Payload of the host's handshake answer.
pub const ACCEPT_OK: u8 = 0;
pub const ACCEPT_VERSION_MISMATCH: u8 = 1;

pub fn accept(status: u8) -> [u8; 3] {
    let v = PROTOCOL_VERSION.to_le_bytes();
    [status, v[0], v[1]]
}

pub fn bye(reason: u8) -> [u8; 2] {
    [pt::BYE, reason]
}

/// The first six bytes are what hosts before 0.3.2 send, and all a client
/// before 0.3.2 reads (it ignores what follows); the seventh holds the
/// `status_flag` bits.
pub fn status(cursor_serial: u32, cursor_visible: bool, input_blocked: bool) -> [u8; 7] {
    let mut b = [0u8; 7];
    b[0] = pt::STATUS;
    b[1..5].copy_from_slice(&cursor_serial.to_le_bytes());
    b[5] = cursor_visible as u8;
    b[6] = if input_blocked { status_flag::INPUT_BLOCKED } else { 0 };
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_roundtrip() {
        let h = Hello { nonce: 0xdeadbeef, codecs: 3, fps: 120, bitrate_kbps: 30000, max_datagram: 1400, features: Some(1) };
        assert_eq!(parse(&hello(&h)), Some(Packet::Hello(h)));
        for features in [None, Some(0), Some(0xff)] {
            let h = Hello { features, ..h };
            assert_eq!(parse(&hello(&h)), Some(Packet::Hello(h)));
        }
        let w = Welcome {
            nonce: 7,
            session: 9,
            codec: Codec::Hevc,
            width: 3840,
            height: 2160,
            fps: 120,
            bitrate_kbps: 50000,
            max_bitrate_kbps: 70000,
            chunk: 1380,
            features: Some(1),
        };
        assert_eq!(parse(&welcome(&w)), Some(Packet::Welcome(w)));
        for features in [None, Some(0), Some(0xff)] {
            let w = Welcome { features, ..w };
            assert_eq!(parse(&welcome(&w)), Some(Packet::Welcome(w)));
        }
    }

    #[test]
    fn version_mismatch_detected() {
        let mut b = hello(&Hello { nonce: 1, codecs: 1, fps: 0, bitrate_kbps: 0, max_datagram: 0, features: Some(1) });
        b[5] = 99;
        assert_eq!(parse(&b), None);
        assert!(is_version_mismatch(&b));
    }

    #[test]
    fn control_roundtrip() {
        assert_eq!(parse(&ping(3, 44, 5)), Some(Packet::Ping { id: 3, t_us: 44, cursor_serial: 5 }));
        assert_eq!(parse(&pong(3, 44, 55)), Some(Packet::Pong { id: 3, t_us: 44, peer_t_us: 55 }));
        assert_eq!(parse(&bye(1)), Some(Packet::Bye(1)));
        assert_eq!(
            parse(&status(8, true, false)),
            Some(Packet::Status { cursor_serial: 8, cursor_visible: true, input_blocked: false })
        );
        assert_eq!(parse(&input_ack(77)), Some(Packet::InputAck(77)));
        assert_eq!(parse(&req_keyframe()), Some(Packet::RequestKeyframe));
        assert_eq!(parse(&req_welcome()), Some(Packet::RequestWelcome));
        assert_eq!(parse(&set_bitrate(12345)), Some(Packet::SetBitrate(12345)));
        let mut v = Vec::new();
        nack(&mut v, pt::VIDEO, 12, &[1, 5, 9]);
        match parse(&v) {
            Some(Packet::Nack(n)) => {
                assert_eq!(n.frame_id, 12);
                assert_eq!(n.frags().collect::<Vec<_>>(), vec![1, 5, 9]);
            }
            other => panic!("{other:?}"),
        }
    }

    /// STATUS as hosts 0.3.0 and 0.3.1 send it.
    fn status_before_flags(cursor_serial: u32, cursor_visible: bool) -> [u8; 6] {
        let mut b = [0u8; 6];
        b[0] = pt::STATUS;
        b[1..5].copy_from_slice(&cursor_serial.to_le_bytes());
        b[5] = cursor_visible as u8;
        b
    }

    /// STATUS as clients 0.3.0 and 0.3.1 read it: the fields they know, and
    /// nothing after them.
    fn read_before_flags(b: &[u8]) -> Option<(u32, bool)> {
        let mut r = R(b.get(1..)?);
        (b[0] == pt::STATUS).then_some(())?;
        Some((r.u32()?, r.u8()? != 0))
    }

    #[test]
    fn status_adds_a_flag_byte_that_older_clients_skip_and_older_hosts_lack() {
        for (serial, visible) in [(0, false), (8, true), (0x1234_5678, true), (u32::MAX, false)] {
            let old = status_before_flags(serial, visible);
            for blocked in [false, true] {
                let new = status(serial, visible, blocked);
                // The new encoding cut to the old length is the old one.
                assert_eq!(new[..6], old, "{serial} {visible} {blocked}");
                assert_eq!(new[6], blocked as u8);
                // An older client reads the same values from it.
                assert_eq!(read_before_flags(&new), Some((serial, visible)));
                // Flag 1 round-trips.
                assert_eq!(
                    parse(&new),
                    Some(Packet::Status { cursor_serial: serial, cursor_visible: visible, input_blocked: blocked })
                );
            }
            // An older host's STATUS has no flag byte: not blocked.
            assert_eq!(
                parse(&old),
                Some(Packet::Status { cursor_serial: serial, cursor_visible: visible, input_blocked: false })
            );
        }
    }

    #[test]
    fn status_flag_bits_other_than_input_blocked_are_ignored() {
        let mut b = status(8, true, false).to_vec();
        for (flags, blocked) in [(0x00, false), (0x01, true), (0xfe, false), (0xff, true), (0x80, false), (0x03, true)] {
            b[6] = flags;
            assert_eq!(
                parse(&b),
                Some(Packet::Status { cursor_serial: 8, cursor_visible: true, input_blocked: blocked }),
                "{flags:#04x}"
            );
        }
        // Bytes after the flags, from a later host, are ignored too.
        b[6] = 0x01;
        b.extend_from_slice(&[0xff, 0x00, 0x42]);
        assert_eq!(parse(&b), Some(Packet::Status { cursor_serial: 8, cursor_visible: true, input_blocked: true }));
        // Shorter than the old layout: still rejected.
        assert_eq!(parse(&b[..5]), None);
    }

    /// HELLO and WELCOME exactly as 0.3.3 sends them.
    const HELLO_033: [u8; 20] = [
        1, b'H', b'Y', b'S', b'P', 2, 0, // type, magic, version
        1, 2, 3, 4, // nonce
        3, // codecs
        60, 0, // fps
        0x20, 0x4e, 0, 0, // 20000 kbit/s
        0xd0, 0x04, // max datagram 1232
    ];
    const WELCOME_033: [u8; 32] = [
        2, b'H', b'Y', b'S', b'P', 2, 0, // type, magic, version
        1, 2, 3, 4, // nonce
        9, 0, 0, 0, // session
        2, // hevc
        0x80, 0x07, 0x38, 0x04, // 1920 x 1080
        60, 0, // fps
        0x20, 0x4e, 0, 0, // 20000 kbit/s
        0x40, 0x9c, 0, 0, // max 40000 kbit/s
        0xa3, 0x04, // chunk 1187
    ];

    /// What a 0.3.3 HELLO parser reads: its fields, and nothing after them.
    fn read_hello_033(b: &[u8]) -> Option<(u32, u8, u16, u32, u16)> {
        let mut r = R(b.get(1..)?);
        (b[0] == pt::HELLO).then_some(())?;
        r.magic()?;
        (r.u16()? == PROTOCOL_VERSION).then_some(())?;
        Some((r.u32()?, r.u8()?, r.u16()?, r.u32()?, r.u16()?))
    }

    #[test]
    fn handshake_adds_a_features_byte_that_older_peers_skip_and_lack() {
        let h = Hello { nonce: 0x0403_0201, codecs: 3, fps: 60, bitrate_kbps: 20000, max_datagram: 1232, features: None };
        // A 0.3.3 client's HELLO: clipboard off.
        assert_eq!(parse(&HELLO_033), Some(Packet::Hello(h)));
        // Without features the encoding is the 0.3.3 one, byte for byte.
        assert_eq!(hello(&h), HELLO_033);
        // With them it is that, plus one byte a 0.3.3 host never reads.
        let new = hello(&Hello { features: Some(feature::CLIPBOARD), ..h });
        assert_eq!(new[..20], HELLO_033);
        assert_eq!(new[20..], [feature::CLIPBOARD]);
        assert_eq!(read_hello_033(&new), read_hello_033(&HELLO_033));
        assert!(read_hello_033(&new).is_some());
        assert!(!is_version_mismatch(&new));

        let w = Welcome {
            nonce: 0x0403_0201,
            session: 9,
            codec: Codec::Hevc,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20000,
            max_bitrate_kbps: 40000,
            chunk: 1187,
            features: None,
        };
        // A 0.3.3 host's WELCOME: clipboard off.
        assert_eq!(parse(&WELCOME_033), Some(Packet::Welcome(w)));
        assert_eq!(welcome(&w), WELCOME_033);
        let new = welcome(&Welcome { features: Some(0), ..w });
        assert_eq!(new[..32], WELCOME_033);
        assert_eq!(new[32..], [0]);
        assert_eq!(parse(&new), Some(Packet::Welcome(Welcome { features: Some(0), ..w })));
        // Cut inside the old fields: still rejected.
        assert_eq!(parse(&HELLO_033[..19]), None);
        assert_eq!(parse(&WELCOME_033[..31]), None);
    }

    #[test]
    fn clip_and_clip_ack_round_trip() {
        let data: Vec<u8> = (0..1192u32).map(|i| (i * 7) as u8).collect();
        let c = ClipChunk { id: 3, index: 0x0102_0304, total: 0x00a0_0000, chunk_size: 1192, data: &data };
        let mut v = Vec::new();
        clip(&mut v, &c);
        assert_eq!(v.len(), CLIP_HEADER_LEN + data.len());
        assert_eq!(v[0], pt::CLIP);
        assert_eq!(parse(&v), Some(Packet::Clip(c.clone())));
        // An empty final chunk and a short header.
        let empty = ClipChunk { data: &[], ..c };
        clip(&mut v, &empty);
        assert_eq!(v.len(), CLIP_HEADER_LEN);
        assert_eq!(parse(&v), Some(Packet::Clip(empty)));
        assert_eq!(parse(&v[..CLIP_HEADER_LEN - 1]), None);

        for a in [
            ClipAck { id: 1, cum: 0, latest: 0, bits: 0, refused: false },
            ClipAck { id: u32::MAX, cum: 77, latest: u32::MAX, bits: u128::MAX, refused: true },
            ClipAck { id: 9, cum: 5, latest: 6, bits: 1 | (1 << 127), refused: false },
        ] {
            let b = clip_ack(&a);
            assert_eq!(b[0], pt::CLIP_ACK);
            assert_eq!(parse(&b), Some(Packet::ClipAck(a)));
            assert_eq!(parse(&b[..CLIP_ACK_LEN - 1]), None);
            // Flag bits other than refused, and bytes after, are ignored.
            let mut later = b.to_vec();
            later[29] |= 0xfe;
            later.extend_from_slice(&[1, 2, 3]);
            assert_eq!(parse(&later), Some(Packet::ClipAck(a)));
        }
        // Types past MIC are still unknown.
        assert_eq!(parse(&[18, 0, 0, 0, 0, 0, 0, 0]), None);
    }

    #[test]
    fn mic_round_trip_and_layout() {
        let data: Vec<u8> = (0..960u32).map(|i| (i * 7) as u8).collect();
        let m = MicChunk { start: 0x0102_0304, format: mic_format::PCM16, last: false, data: &data };
        let mut v = Vec::new();
        mic(&mut v, &m);
        assert_eq!(v.len(), MIC_HEADER_LEN + data.len());
        assert_eq!(v[..MIC_HEADER_LEN], [pt::MIC, 4, 3, 2, 1, 0, 0]);
        assert_eq!(parse(&v), Some(Packet::Mic(m.clone())));
        let Some(Packet::Mic(p)) = parse(&v) else { panic!() };
        assert_eq!(p.pcm16_len(), 480);
        let samples: Vec<i16> = p.pcm16().unwrap().collect();
        assert_eq!(samples[0], i16::from_le_bytes([data[0], data[1]]));
        assert_eq!(samples[479], i16::from_le_bytes([data[958], data[959]]));

        // The end of a burst, with no samples left.
        let end = MicChunk { start: u32::MAX, last: true, data: &[], ..m };
        mic(&mut v, &end);
        assert_eq!(v, [pt::MIC, 0xff, 0xff, 0xff, 0xff, 0, mic_flag::LAST]);
        assert_eq!(parse(&v), Some(Packet::Mic(end.clone())));
        // A short header.
        assert_eq!(parse(&v[..MIC_HEADER_LEN - 1]), None);
        // Flag bits other than LAST are ignored.
        v[6] = 0xfe;
        assert_eq!(parse(&v), Some(Packet::Mic(MicChunk { last: false, ..end.clone() })));
        v[6] = 0xff;
        assert_eq!(parse(&v), Some(Packet::Mic(end)));

        // PCM16 carries a whole number of samples.
        mic(&mut v, &MicChunk { data: &data[..5], ..m });
        assert_eq!(parse(&v), None);
        // And no more than 480 of them: 960 bytes parse, 962 do not.
        let long: Vec<u8> = (0..962u32).map(|i| i as u8).collect();
        mic(&mut v, &MicChunk { data: &long[..960], ..m });
        assert!(matches!(parse(&v), Some(Packet::Mic(p)) if p.pcm16_len() == crate::mic::MAX_PACKET_SAMPLES));
        mic(&mut v, &MicChunk { data: &long, ..m });
        assert_eq!(v.len(), MIC_HEADER_LEN + 962);
        assert_eq!(parse(&v), None);
        // A format this side does not know is not held to it.
        mic(&mut v, &MicChunk { format: 1, data: &long, ..m });
        assert!(matches!(parse(&v), Some(Packet::Mic(p)) if p.data.len() == 962));
        // A format this side does not know parses, with its bytes as they
        // are, and has no PCM16 samples.
        let later = MicChunk { format: 1, data: &data[..5], ..m };
        mic(&mut v, &later);
        let Some(Packet::Mic(p)) = parse(&v) else { panic!() };
        assert_eq!(p, later);
        assert!(p.pcm16().is_none());
        assert_eq!(p.pcm16_len(), 0);
    }

    #[test]
    fn the_mic_bit_is_its_own_and_old_readers_take_it_as_any_feature_byte() {
        assert_eq!(feature::MIC & feature::CLIPBOARD, 0);
        let both = feature::CLIPBOARD | feature::MIC;
        let h = Hello {
            nonce: 0x0403_0201,
            codecs: 3,
            fps: 60,
            bitrate_kbps: 20000,
            max_datagram: 1232,
            features: Some(both),
        };
        // Still the one features byte after the 0.3.3 fields.
        let new = hello(&h);
        assert_eq!(new[..20], HELLO_033);
        assert_eq!(new[20..], [both]);
        assert_eq!(read_hello_033(&new), read_hello_033(&HELLO_033));
        assert_eq!(parse(&new), Some(Packet::Hello(h)));
        let w = Welcome {
            nonce: 0x0403_0201,
            session: 9,
            codec: Codec::Hevc,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20000,
            max_bitrate_kbps: 40000,
            chunk: 1187,
            features: Some(both),
        };
        let new = welcome(&w);
        assert_eq!(new[..32], WELCOME_033);
        assert_eq!(new[32..], [both]);
        assert_eq!(parse(&new), Some(Packet::Welcome(w)));
    }

    #[test]
    fn mic_debug_shows_the_length_never_the_samples() {
        // Every byte 200 or more, as in the clipboard test below.
        let data: Vec<u8> = (0..600u32).map(|i| 200 + (i * 13 % 56) as u8).collect();
        let m = MicChunk { start: 7, format: mic_format::PCM16, last: true, data: &data };
        let mut v = Vec::new();
        mic(&mut v, &m);
        let parsed = parse(&v).unwrap();
        for shown in [format!("{m:?}"), format!("{parsed:?}"), format!("{m:#?}"), format!("{:?}", Some(&parsed))] {
            assert!(shown.contains("MicChunk"), "{shown}");
            assert!(shown.contains("data_len: 600"), "{shown}");
            assert!(shown.contains("start: 7"), "{shown}");
            let nums: Vec<u32> = shown
                .split(|ch: char| !ch.is_ascii_digit())
                .filter_map(|t| t.parse().ok())
                .collect();
            assert!(!nums.iter().any(|&n| (200..256).contains(&n)), "{shown}");
            for k in (0..data.len() - 2).step_by(31) {
                let hex: String = data[k..k + 2].iter().map(|x| format!("{x:02x}")).collect();
                assert!(!shown.to_ascii_lowercase().contains(&hex), "hex bytes at {k} in {shown}");
            }
        }
    }

    #[test]
    fn clip_debug_shows_the_length_never_the_bytes() {
        // Every byte 200 or more, so no run of them can match the id, the
        // index or a length printed next to them.
        let data: Vec<u8> = (0..600u32).map(|i| 200 + (i * 13 % 56) as u8).collect();
        let c = ClipChunk { id: 7, index: 3, total: 9000, chunk_size: 600, data: &data };
        let mut v = Vec::new();
        clip(&mut v, &c);
        let parsed = parse(&v).unwrap();
        let dec = |b: &[u8]| b.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(", ");
        let hex = |b: &[u8], upper: bool| {
            b.iter().map(|x| if upper { format!("{x:02X}") } else { format!("{x:02x}") }).collect::<String>()
        };
        for shown in [format!("{c:?}"), format!("{parsed:?}"), format!("{c:#?}"), format!("{:?}", Some(&parsed))] {
            assert!(shown.contains("ClipChunk"), "{shown}");
            assert!(shown.contains("data_len: 600"), "{shown}");
            assert!(shown.contains("id: 7"), "{shown}");
            for k in (0..data.len() - 4).step_by(37) {
                let w = &data[k..k + 4];
                assert!(!shown.contains(&dec(w)), "decimal bytes at {k} in {shown}");
                assert!(!shown.contains(&hex(w, false)), "hex bytes at {k} in {shown}");
                assert!(!shown.contains(&hex(w, true)), "hex bytes at {k} in {shown}");
            }
            // No run of three numbers of 200 or more, in any rendering.
            let nums: Vec<u32> = shown
                .split(|ch: char| !ch.is_ascii_digit())
                .filter_map(|t| t.parse().ok())
                .collect();
            assert!(!nums.windows(3).any(|w| w.iter().all(|&n| (200..256).contains(&n))), "{shown}");
        }
    }

    #[test]
    fn truncated_packets_rejected() {
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[pt::PING, 1, 2]), None);
        assert_eq!(parse(&[pt::INPUT, 2, 0, 0]), None);
        assert_eq!(parse(&[pt::VIDEO; 5]), None);
    }
}
