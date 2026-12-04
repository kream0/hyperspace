//! Clipboard sharing over the session: the item list a copy becomes, the
//! CLIP / CLIP_ACK transfer state machines, and the seam a platform
//! clipboard plugs into.
//!
//! One copy is one transfer. Its items are encoded into one payload, cut
//! into chunks that each fit the session datagram, and sent paced and
//! windowed, so a transfer never builds a queue in front of the video: the
//! client cuts the video rate when its queue passes 25 ms. The receiver acks
//! cumulatively, with a bitmap of the 128 chunks after the first hole.
//!
//! [`Tx`] and [`Rx`] do no I/O: the caller passes the time in microseconds
//! and sends the packets they hand back, sealing each one when it is sent.
//! [`Share`] ties them to a [`Backend`] for one session. Logs name the type
//! and size of what moves, never its content.

use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::secure::DATA_OVERHEAD;
use crate::wire::{self, ClipAck, ClipChunk, CLIP_HEADER_LEN, MAX_DATAGRAM, MIN_DATAGRAM};

// ---- items ------------------------------------------------------------------

pub const KIND_TEXT: u8 = 1;
pub const KIND_PNG: u8 = 2;

/// Largest text item (UTF-8 bytes).
pub const TEXT_CAP: usize = 4 << 20;
/// Largest image item (PNG bytes).
pub const PNG_CAP: usize = 16 << 20;
/// Largest sum of item bytes in one transfer.
pub const ITEMS_CAP: usize = 20 << 20;
const ITEM_HEADER: usize = 5;
/// Largest payload a receiver accepts: both items at their caps.
pub const MAX_TOTAL: usize = ITEMS_CAP + 2 * ITEM_HEADER;

/// What a copy holds. Text is UTF-8 with LF line ends.
#[derive(Clone, PartialEq, Eq)]
pub enum Item {
    Text(String),
    Png(Vec<u8>),
}

impl Item {
    pub fn kind(&self) -> u8 {
        match self {
            Item::Text(_) => KIND_TEXT,
            Item::Png(_) => KIND_PNG,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        match self {
            Item::Text(t) => t.as_bytes(),
            Item::Png(p) => p,
        }
    }

    pub fn len(&self) -> usize {
        self.bytes().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn cap(&self) -> usize {
        match self {
            Item::Text(_) => TEXT_CAP,
            Item::Png(_) => PNG_CAP,
        }
    }

    /// Type and size, for logs: "text (12 bytes)", "image (PNG, 345 bytes)".
    pub fn describe(&self) -> String {
        match self {
            Item::Text(t) => format!("text ({} bytes)", t.len()),
            Item::Png(p) => format!("image (PNG, {} bytes)", p.len()),
        }
    }
}

/// Never the content: a panic message or a debug line shows type and size.
impl fmt::Debug for Item {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

/// "text (12 bytes) and image (PNG, 345 bytes)".
pub fn describe(items: &[Item]) -> String {
    items.iter().map(Item::describe).collect::<Vec<_>>().join(" and ")
}

/// The items that may be sent: the first of each kind, within its cap. The
/// rest come back as descriptions for the log.
pub fn within_caps(items: Vec<Item>) -> (Vec<Item>, Vec<String>) {
    let mut kept: Vec<Item> = Vec::new();
    let mut dropped = Vec::new();
    for item in items {
        if item.len() > item.cap() {
            dropped.push(format!("{} is over the {} MiB limit", item.describe(), item.cap() >> 20));
        } else if kept.iter().any(|k| k.kind() == item.kind()) {
            dropped.push(format!("{} is a second item of its type", item.describe()));
        } else {
            kept.push(item);
        }
    }
    (kept, dropped)
}

/// Payload of a transfer: per item, kind (u8), length (u32) and bytes.
pub fn encode(items: &[Item]) -> Vec<u8> {
    let mut v = Vec::with_capacity(items.iter().map(|i| ITEM_HEADER + i.len()).sum());
    for i in items {
        v.push(i.kind());
        v.extend_from_slice(&(i.len() as u32).to_le_bytes());
        v.extend_from_slice(i.bytes());
    }
    v
}

/// None when the payload is malformed: a cut item, an item over its cap, a
/// second item of a kind, or text that is not UTF-8. Kinds this version
/// does not know are skipped.
pub fn decode(mut b: &[u8]) -> Option<Vec<Item>> {
    let mut items: Vec<Item> = Vec::new();
    while !b.is_empty() {
        let head = b.get(..ITEM_HEADER)?;
        let kind = head[0];
        let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let end = ITEM_HEADER.checked_add(len)?;
        let data = b.get(ITEM_HEADER..end)?;
        b = &b[end..];
        let item = match kind {
            KIND_TEXT => Item::Text(String::from_utf8(data.to_vec()).ok()?),
            KIND_PNG => Item::Png(data.to_vec()),
            _ => continue,
        };
        if item.len() > item.cap() || items.iter().any(|k| k.kind() == item.kind()) {
            return None;
        }
        items.push(item);
    }
    Some(items)
}

// ---- transfer constants -------------------------------------------------------
//
// Modelled before they were written (scratchpad models clip040/model3.py,
// eval12.py and eval14.py: wake ticks, RTT, loss, jitter, and a path shared
// with video). The tests pin each value.

/// In-flight window, in chunks: start, floor, ceiling.
pub const START_WINDOW: u32 = 8;
pub const MIN_WINDOW: u32 = 2;
pub const MAX_WINDOW: u32 = 64;
/// Once per smoothed RTT: the window grows by one while the queueing delay
/// (smoothed RTT minus the smallest RTT of the transfer) is under the first
/// threshold, and halves when it is over the second. These are their
/// floors: see [`thresholds`].
pub const GROW_BELOW_US: u64 = 10_000;
pub const HALVE_ABOVE_US: u64 = 20_000;
/// Retransmit timeout: before the first RTT sample, then max(2 x smoothed
/// RTT, the floor), doubled on each expiry without progress, up to the cap.
pub const RTO_FIRST_US: u64 = 300_000;
pub const RTO_MIN_US: u64 = 150_000;
pub const RTO_MAX_US: u64 = 3_000_000;
const MAX_BACKOFF: u32 = 8;
/// A transfer with no acked chunk for this long is dropped.
pub const GIVE_UP_US: u64 = 15_000_000;
/// A chunk is lost once a chunk sent this many sends after it is acked.
pub const REORDER: u32 = 3;
/// Chunks the ack bitmap covers after its cumulative index; the sender never
/// runs further ahead than this.
pub const SPAN: u32 = 128;
/// The pacing bucket depth, in datagrams: what a sender woken every
/// millisecond sends at most at once, and what it may send after a pause.
pub const BURST: usize = 4;
/// While the sender is held back by the bucket alone, the bucket also holds
/// the tokens of the time since its last refill, up to this long: a sender
/// woken only on a coarse timer tick (15.6 ms on Windows) still reaches its
/// rate, in one burst per tick.
pub const COARSE_WAKE_US: u64 = 16_000;
/// The receiver acks every second new chunk, at once on a gap, a duplicate
/// or completion, and on its tick when a chunk is still unacked.
pub const ACK_EVERY: u32 = 2;
/// Chunk sizes a receiver accepts: what the smallest and the largest
/// session datagram carry.
pub const MIN_CHUNK: usize = MIN_DATAGRAM - DATA_OVERHEAD - CLIP_HEADER_LEN;
pub const MAX_CHUNK: usize = MAX_DATAGRAM - DATA_OVERHEAD - CLIP_HEADER_LEN;
/// Pacing, host to client and client to host: a fixed rate. The window
/// above yields to the video when the path queues.
pub const HOST_RATE_BPS: u64 = 8_000_000;
pub const CLIENT_RATE_BPS: u64 = 8_000_000;
/// `latest` of an ack sent on the receiver's tick, not on a chunk.
pub const NO_INDEX: u32 = u32::MAX;
/// Transfers the session end line describes one by one: the latest ones.
pub const LISTED_TRANSFERS: usize = 8;

/// The queueing delay thresholds (grow below, halve above) for a transfer
/// whose smallest RTT is `min_rtt` (us): a fifth and two fifths of
/// clamp(2 x `min_rtt`, 25 ms, 150 ms), the shape of the queue limit past
/// which the client cuts the video's bitrate (see `rate.rs`), and never
/// under [`GROW_BELOW_US`] and [`HALVE_ABOVE_US`]. On a long path whose
/// delay wanders, fixed 10 and 20 ms thresholds can read the wander as a
/// queue and hold the window at its floor (the old-vs-new test below runs
/// such a simulated path); these still halve before that limit.
pub fn thresholds(min_rtt: u64) -> (u64, u64) {
    let thr = min_rtt.saturating_mul(2).clamp(25_000, 150_000);
    ((thr / 5).max(GROW_BELOW_US), (2 * thr / 5).max(HALVE_ABOVE_US))
}

/// Chunk payload that fills a session datagram once sealed.
pub fn chunk_for(datagram: usize) -> usize {
    datagram.clamp(MIN_DATAGRAM, MAX_DATAGRAM) - DATA_OVERHEAD - CLIP_HEADER_LEN
}

// ---- sender -------------------------------------------------------------------

const UNSENT: u8 = 0;
const INFLIGHT: u8 = 1;
const LOST: u8 = 2;
const ACKED: u8 = 3;

/// Pacing tokens are kept in bit-microseconds: a datagram of `len` bytes
/// costs `len * 8 * 1e6`, and `rate` bits per second add `rate` per
/// microsecond, so no fraction is ever lost.
fn cost(len: usize) -> u64 {
    len as u64 * 8_000_000
}

struct Transfer {
    id: u32,
    payload: Vec<u8>,
    chunk: usize,
    n: u32,
    state: Vec<u8>,
    sent_at: Vec<u64>,
    tx: Vec<u32>,
    sends: Vec<u32>,
    next_new: u32,
    cum: u32,
    inflight: u32,
    tx_seq: u32,
    delivered_tx: u32,
    srtt: Option<u64>,
    min_rtt: u64,
    window: u32,
    next_adjust: u64,
    backoff: u32,
    last_progress: u64,
    desc: String,
    /// For the session end line: when it started, its RTT samples (us),
    /// its halvings, and its time at [`MIN_WINDOW`] (since when, if it is
    /// there now).
    started: u64,
    samples: Vec<u32>,
    halvings: u32,
    at_min_since: Option<u64>,
    at_min_us: u64,
}

impl Transfer {
    fn chunk_len(&self, j: u32) -> usize {
        (self.payload.len() - j as usize * self.chunk).min(self.chunk)
    }

    fn rto(&self) -> u64 {
        let base = match self.srtt {
            None => RTO_FIRST_US,
            Some(s) => (2 * s).max(RTO_MIN_US),
        };
        (base << self.backoff).min(RTO_MAX_US)
    }

    fn check_timers(&mut self, now: u64) {
        let rto = self.rto();
        let mut fired = false;
        for j in self.cum..self.next_new {
            let k = j as usize;
            if self.state[k] == INFLIGHT && now.saturating_sub(self.sent_at[k]) >= rto {
                self.state[k] = LOST;
                self.inflight -= 1;
                fired = true;
            }
        }
        if fired {
            self.backoff = (self.backoff + 1).min(MAX_BACKOFF);
        }
    }

    fn next_to_send(&self) -> Option<u32> {
        if self.inflight >= self.window {
            return None;
        }
        (self.cum..self.next_new)
            .find(|&j| self.state[j as usize] == LOST)
            .or_else(|| (self.next_new < self.n && self.next_new < self.cum + SPAN).then_some(self.next_new))
    }

    /// True when `j` was sent and had not been acked yet.
    fn mark(&mut self, j: u32) -> bool {
        let k = j as usize;
        if j >= self.next_new || self.state[k] == ACKED {
            return false;
        }
        if self.state[k] == INFLIGHT {
            self.inflight -= 1;
        }
        self.state[k] = ACKED;
        self.delivered_tx = self.delivered_tx.max(self.tx[k]);
        true
    }
}

/// What ended a transfer, with its type and size for the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TxEvent {
    Sent(String),
    GaveUp(String),
    Refused(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TxTotals {
    /// Transfers acked in full, and their payload bytes.
    pub sent: u32,
    pub bytes: u64,
    /// Chunks sent more than once.
    pub resent: u64,
}

/// How one transfer acked in full went: numbers only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferStats {
    pub bytes: u64,
    /// From its start to its last ack.
    pub us: u64,
    /// Smallest and median RTT sample (us); None without a sample.
    pub rtt: Option<(u32, u32)>,
    /// Share of its time with the window at [`MIN_WINDOW`], in percent.
    pub at_min_pct: u32,
    pub halvings: u32,
}

impl fmt::Display for TransferStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes in {} ms (", self.bytes, self.us / 1000)?;
        match self.rtt {
            Some((min, med)) => write!(f, "rtt min {} median {} ms", ms1(min as u64), ms1(med as u64))?,
            None => f.write_str("no rtt samples")?,
        }
        write!(f, ", {}% at window {MIN_WINDOW}, {} halvings)", self.at_min_pct, self.halvings)
    }
}

/// Microseconds as milliseconds with one decimal, rounded.
fn ms1(us: u64) -> String {
    let tenths = (us + 50) / 100;
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// Sending side of one session: the transfer in flight, newer copies
/// replacing it, and the pacing bucket.
pub struct Tx {
    next_id: u32,
    cur: Option<Transfer>,
    datagram: usize,
    rate_bps: u64,
    tokens: u64,
    last_refill: u64,
    /// The last pump stopped for want of tokens, with a chunk to send.
    limited: bool,
    thresholds: fn(u64) -> (u64, u64),
    buf: Vec<u8>,
    pub totals: TxTotals,
    /// The latest transfers acked in full, at most [`LISTED_TRANSFERS`],
    /// and how many before them are not listed.
    pub listed: Vec<TransferStats>,
    pub unlisted: u32,
}

impl Tx {
    /// `datagram` is the session datagram size; every CLIP sealed fits it.
    pub fn new(datagram: usize, rate_bps: u64, now: u64) -> Tx {
        let datagram = datagram.clamp(MIN_DATAGRAM, MAX_DATAGRAM);
        Tx {
            next_id: 0,
            cur: None,
            datagram,
            rate_bps: rate_bps.max(1),
            tokens: cost(BURST * datagram),
            last_refill: now,
            limited: false,
            thresholds,
            buf: Vec::with_capacity(datagram),
            totals: TxTotals::default(),
            listed: Vec::new(),
            unlisted: 0,
        }
    }

    /// The bucket depth at `now`: [`BURST`] datagrams, or, while the
    /// bucket alone holds the sender back, the tokens of the time since the
    /// last refill (up to [`COARSE_WAKE_US`]) plus one datagram, if more.
    /// After a pause (nothing to send, or the window full) it is [`BURST`]
    /// again: no burst builds up while the sender waits.
    fn depth(&self, now: u64) -> u64 {
        let base = cost(BURST * self.datagram);
        if !self.limited {
            return base;
        }
        let gap = now.saturating_sub(self.last_refill).min(COARSE_WAKE_US);
        base.max(self.rate_bps.saturating_mul(gap).saturating_add(cost(self.datagram)))
    }

    fn tokens_at(&self, now: u64) -> u64 {
        let add = self.rate_bps.saturating_mul(now.saturating_sub(self.last_refill));
        self.tokens.saturating_add(add).min(self.depth(now))
    }

    fn refill(&mut self, now: u64) {
        if now > self.last_refill {
            self.tokens = self.tokens_at(now);
            self.last_refill = now;
        }
    }

    /// The transfer in flight ended: the bucket is back to its plain depth
    /// at the next refill.
    fn ended(&mut self) -> Option<Transfer> {
        self.limited = false;
        self.cur.take()
    }

    /// A transfer is in flight.
    pub fn busy(&self) -> bool {
        self.cur.is_some()
    }

    /// Start sending `items`, replacing the transfer in flight, if any.
    /// Returns the new transfer id, or None when there is nothing to send
    /// or the items are not what [`within_caps`] lets through (an item over
    /// its cap, or a second item of a kind), which the receiver would
    /// refuse as damaged.
    pub fn start(&mut self, items: &[Item], now: u64) -> Option<u32> {
        let sendable = items
            .iter()
            .enumerate()
            .all(|(k, i)| i.len() <= i.cap() && items[..k].iter().all(|o| o.kind() != i.kind()));
        if !sendable {
            return None;
        }
        let payload = encode(items);
        if payload.is_empty() || payload.len() > MAX_TOTAL {
            return None;
        }
        let chunk = chunk_for(self.datagram);
        let n = payload.len().div_ceil(chunk);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.cur = Some(Transfer {
            id: self.next_id,
            payload,
            chunk,
            n: n as u32,
            state: vec![UNSENT; n],
            sent_at: vec![0; n],
            tx: vec![0; n],
            sends: vec![0; n],
            next_new: 0,
            cum: 0,
            inflight: 0,
            tx_seq: 0,
            delivered_tx: 0,
            srtt: None,
            min_rtt: u64::MAX,
            window: START_WINDOW,
            next_adjust: 0,
            backoff: 0,
            last_progress: now,
            desc: describe(items),
            started: now,
            samples: Vec::new(),
            halvings: 0,
            at_min_since: None,
            at_min_us: 0,
        });
        Some(self.next_id)
    }

    /// One send opportunity: fires due timers, then sends the chunks the
    /// window and the pacing bucket allow. Returns the event when the
    /// transfer was given up.
    pub fn pump(&mut self, now: u64, send: &mut dyn FnMut(&[u8])) -> Option<TxEvent> {
        self.refill(now);
        let Some(t) = self.cur.as_mut() else {
            self.limited = false;
            return None;
        };
        if now.saturating_sub(t.last_progress) >= GIVE_UP_US {
            let t = self.ended()?;
            return Some(TxEvent::GaveUp(t.desc));
        }
        t.check_timers(now);
        let mut limited = false;
        loop {
            let Some(j) = t.next_to_send() else { break };
            let k = j as usize;
            let len = t.chunk_len(j);
            let c = cost(len + CLIP_HEADER_LEN + DATA_OVERHEAD);
            if self.tokens < c {
                limited = true;
                break;
            }
            self.tokens -= c;
            if t.sends[k] > 0 {
                self.totals.resent += 1;
            }
            if j == t.next_new {
                t.next_new += 1;
            }
            t.state[k] = INFLIGHT;
            t.sent_at[k] = now;
            t.tx_seq += 1;
            t.tx[k] = t.tx_seq;
            t.sends[k] = t.sends[k].saturating_add(1);
            t.inflight += 1;
            let start = k * t.chunk;
            wire::clip(
                &mut self.buf,
                &ClipChunk {
                    id: t.id,
                    index: j,
                    total: t.payload.len() as u32,
                    chunk_size: t.chunk as u16,
                    data: &t.payload[start..start + len],
                },
            );
            send(&self.buf);
        }
        self.limited = limited;
        None
    }

    /// When [`Tx::pump`] next has something to do: a timer or the pacing
    /// bucket. None when idle.
    pub fn next_due(&self, now: u64) -> Option<u64> {
        let t = self.cur.as_ref()?;
        let mut due = t.last_progress + GIVE_UP_US;
        let rto = t.rto();
        for j in t.cum..t.next_new {
            let k = j as usize;
            if t.state[k] == INFLIGHT {
                due = due.min(t.sent_at[k] + rto);
            }
        }
        if let Some(j) = t.next_to_send() {
            let c = cost(t.chunk_len(j) + CLIP_HEADER_LEN + DATA_OVERHEAD);
            let tokens = self.tokens_at(now);
            due = due.min(if tokens >= c { now } else { now + (c - tokens).div_ceil(self.rate_bps) });
        }
        Some(due)
    }

    pub fn on_ack(&mut self, a: &ClipAck, now: u64) -> Option<TxEvent> {
        let t = self.cur.as_mut()?;
        if a.id != t.id {
            return None;
        }
        if a.refused {
            let t = self.ended()?;
            return Some(TxEvent::Refused(t.desc));
        }
        let latest_open = a.latest < t.next_new && t.state[a.latest as usize] != ACKED;
        let mut progress = false;
        for j in t.cum..a.cum.min(t.next_new) {
            progress |= t.mark(j);
        }
        for k in 0..SPAN {
            if (a.bits >> k) & 1 == 1 {
                let j = a.cum as u64 + 1 + k as u64;
                if j < t.n as u64 {
                    progress |= t.mark(j as u32);
                }
            }
        }
        while t.cum < t.n && t.state[t.cum as usize] == ACKED {
            t.cum += 1;
        }
        if progress {
            t.last_progress = now;
            t.backoff = 0;
        }
        // Karn: only a chunk sent once gives an RTT sample.
        if latest_open && t.state[a.latest as usize] == ACKED && t.sends[a.latest as usize] == 1 {
            let s = now.saturating_sub(t.sent_at[a.latest as usize]);
            t.srtt = Some(match t.srtt {
                None => s,
                Some(old) => (7 * old + s) / 8,
            });
            t.min_rtt = t.min_rtt.min(s);
            t.samples.push(s.min(u32::MAX as u64) as u32);
        }
        for j in t.cum..t.next_new {
            let k = j as usize;
            if t.state[k] == INFLIGHT && t.tx[k] + REORDER <= t.delivered_tx {
                t.state[k] = LOST;
                t.inflight -= 1;
            }
        }
        if let Some(s) = t.srtt {
            if now >= t.next_adjust {
                let q = s.saturating_sub(t.min_rtt);
                let (grow, halve) = (self.thresholds)(t.min_rtt);
                if q < grow {
                    t.window = (t.window + 1).min(MAX_WINDOW);
                } else if q > halve {
                    t.window = (t.window / 2).max(MIN_WINDOW);
                    t.halvings += 1;
                }
                t.next_adjust = now + s;
                match (t.window <= MIN_WINDOW, t.at_min_since) {
                    (true, None) => t.at_min_since = Some(now),
                    (false, Some(since)) => {
                        t.at_min_us += now - since;
                        t.at_min_since = None;
                    }
                    _ => {}
                }
            }
        }
        if t.cum == t.n {
            let t = self.ended()?;
            self.totals.sent += 1;
            self.totals.bytes += t.payload.len() as u64;
            self.record(&t, now);
            return Some(TxEvent::Sent(t.desc));
        }
        None
    }

    /// Keeps the numbers of transfer `t`, acked in full at `now`.
    fn record(&mut self, t: &Transfer, now: u64) {
        let us = now.saturating_sub(t.started);
        let at_min = t.at_min_us + t.at_min_since.map_or(0, |since| now.saturating_sub(since));
        let mut samples = t.samples.clone();
        samples.sort_unstable();
        let rtt = samples.first().map(|&min| (min, samples[(samples.len() - 1) / 2]));
        if self.listed.len() == LISTED_TRANSFERS {
            self.listed.remove(0);
            self.unlisted += 1;
        }
        self.listed.push(TransferStats {
            bytes: t.payload.len() as u64,
            us,
            rtt,
            at_min_pct: if us == 0 { 0 } else { (at_min.min(us) * 100 / us) as u32 },
            halvings: t.halvings,
        });
    }

    #[cfg(test)]
    fn window(&self) -> Option<u32> {
        self.cur.as_ref().map(|t| t.window)
    }

    #[cfg(test)]
    fn with_thresholds(mut self, f: fn(u64) -> (u64, u64)) -> Tx {
        self.thresholds = f;
        self
    }

    #[cfg(test)]
    fn srtt(&self) -> Option<u64> {
        self.cur.as_ref().and_then(|t| t.srtt)
    }
}

// ---- receiver -----------------------------------------------------------------

struct Partial {
    id: u32,
    total: usize,
    chunk: usize,
    n: u32,
    buf: Vec<u8>,
    have: Vec<u64>,
    got: u32,
    /// Payload bytes received so far.
    bytes: u64,
    cum: u32,
    unacked: u32,
}

impl Partial {
    fn has(&self, j: u32) -> bool {
        (self.have[(j / 64) as usize] >> (j % 64)) & 1 == 1
    }

    fn ack(&mut self, latest: u32) -> ClipAck {
        let mut bits = 0u128;
        for k in 0..SPAN {
            let j = self.cum as u64 + 1 + k as u64;
            if j < self.n as u64 && self.has(j as u32) {
                bits |= 1 << k;
            }
        }
        self.unacked = 0;
        ClipAck { id: self.id, cum: self.cum, latest, bits, refused: false }
    }
}

/// What one received chunk produced.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RxStep {
    /// Send it back now.
    pub ack: Option<ClipAck>,
    /// A transfer completed: its items.
    pub items: Option<Vec<Item>>,
    /// A transfer completed but its payload did not decode: its size.
    pub damaged: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RxTotals {
    /// Transfers received in full, and their payload bytes.
    pub received: u32,
    pub bytes: u64,
}

/// Receiving side of one session: at most one partial transfer, held at its
/// declared size, which is capped.
#[derive(Default)]
pub struct Rx {
    newest: u32,
    done: Option<(u32, u32)>,
    /// Whether the transfer in `done` decoded.
    done_ok: bool,
    cur: Option<Partial>,
    pub totals: RxTotals,
}

/// Where a transfer from the other side stands, once it has started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    /// Chunks are still missing.
    Arriving,
    /// Complete, and handed to the backend (or nothing in it was usable).
    Arrived,
    /// Complete, but it did not decode: dropped.
    Damaged,
    /// A newer transfer took its place before it completed.
    Replaced,
}

impl Rx {
    pub fn on_chunk(&mut self, c: &ClipChunk) -> RxStep {
        let mut step = RxStep::default();
        if c.id == 0 {
            return step;
        }
        if let Some((id, n)) = self.done {
            if id == c.id {
                step.ack = Some(ClipAck { id, cum: n, latest: c.index, bits: 0, refused: false });
                return step;
            }
        }
        if c.id < self.newest {
            return step;
        }
        // The chunk must make sense on its own before it may raise the
        // newest id, or replace or allocate a partial transfer.
        let total = c.total as usize;
        let chunk = c.chunk_size as usize;
        if total == 0 || !(MIN_CHUNK..=MAX_CHUNK).contains(&chunk) {
            return step;
        }
        let n = total.div_ceil(chunk);
        if c.index as usize >= n {
            return step;
        }
        let start = c.index as usize * chunk;
        let want = (total - start).min(chunk);
        if c.data.len() != want {
            return step;
        }
        if total > MAX_TOTAL {
            self.newest = c.id;
            self.cur = None;
            step.ack = Some(ClipAck { id: c.id, cum: 0, latest: c.index, bits: 0, refused: true });
            return step;
        }
        if c.id > self.newest {
            self.newest = c.id;
            self.cur = Some(Partial {
                id: c.id,
                total,
                chunk,
                n: n as u32,
                buf: vec![0; total],
                have: vec![0; n.div_ceil(64)],
                got: 0,
                bytes: 0,
                cum: 0,
                unacked: 0,
            });
        }
        let Some(p) = self.cur.as_mut() else { return step };
        if p.id != c.id || p.total != total || p.chunk != chunk {
            return step;
        }
        if p.has(c.index) {
            step.ack = Some(p.ack(c.index));
            return step;
        }
        p.buf[start..start + want].copy_from_slice(c.data);
        p.have[(c.index / 64) as usize] |= 1 << (c.index % 64);
        p.got += 1;
        p.bytes += want as u64;
        while p.cum < p.n && p.has(p.cum) {
            p.cum += 1;
        }
        if p.got == p.n {
            step.ack = Some(p.ack(c.index));
            let p = self.cur.take().expect("partial present");
            self.done = Some((p.id, p.n));
            let items = decode(&p.buf);
            self.done_ok = items.is_some();
            match items {
                Some(items) => {
                    // Received means something this side can put on its
                    // clipboard: a transfer of kinds a later version added,
                    // and nothing else, is not counted.
                    if !items.is_empty() {
                        self.totals.received += 1;
                        self.totals.bytes += total as u64;
                    }
                    step.items = Some(items);
                }
                None => step.damaged = Some(total),
            }
            return step;
        }
        p.unacked += 1;
        if c.index > p.cum || p.unacked >= ACK_EVERY {
            step.ack = Some(p.ack(c.index));
        }
        step
    }

    /// The periodic ack: due when a chunk is still unacked.
    pub fn tick(&mut self) -> Option<ClipAck> {
        let p = self.cur.as_mut()?;
        (p.unacked > 0).then(|| p.ack(NO_INDEX))
    }

    /// Bytes held for the partial transfer.
    pub fn held(&self) -> usize {
        self.cur.as_ref().map_or(0, |p| p.buf.len())
    }

    /// The transfer under way, if one is: some of its chunks are here.
    pub fn arriving(&self) -> Option<u32> {
        self.cur.as_ref().map(|p| p.id)
    }

    /// The transfer under way: its id, total size, chunks and payload bytes
    /// received so far.
    pub fn progress(&self) -> Option<(u32, u64, u32, u64)> {
        self.cur.as_ref().map(|p| (p.id, p.total as u64, p.got, p.bytes))
    }

    /// Where transfer `id`, seen arriving earlier, stands now.
    pub fn arrival(&self, id: u32) -> Arrival {
        if self.cur.as_ref().is_some_and(|p| p.id == id) {
            Arrival::Arriving
        } else if self.done.is_some_and(|(d, _)| d == id) {
            if self.done_ok {
                Arrival::Arrived
            } else {
                Arrival::Damaged
            }
        } else {
            Arrival::Replaced
        }
    }
}

// ---- backends -----------------------------------------------------------------

/// A clipboard the session reads copies from and writes received items to.
///
/// Every method is called from the network thread, which also carries the
/// video and the input, and must return at once. A platform backend keeps
/// the clipboard on its own thread (the Windows message-only window, the
/// AppKit main thread): reading and writing the clipboard, file I/O, image
/// conversion and hashing all happen there, and copies and items cross
/// through a slot locked only to move them. [`FileClipboard`], the test
/// seam, is the one exception: it reads and writes small files inline.
pub trait Backend: Send + Sync {
    /// The session's clipboard became active (both sides have it on). The
    /// host takes what the clipboard holds now as already seen: only copies
    /// made from now on are sent. The client sends its pending copy, if
    /// any.
    fn activate(&self);
    /// A local copy to send, if one is ready. Called at every send
    /// opportunity; polls are throttled by the backend.
    fn take_copy(&self) -> Option<Vec<Item>>;
    /// Put received items on the local clipboard, and remember the write so
    /// it is not sent back as a copy.
    fn apply(&self, items: Vec<Item>);
    /// The latest copy taken did not get across: its session ended, or the
    /// sender gave up on it, before the other side had all of it.
    /// Re-offer it at the next activate only if the clipboard has not
    /// changed since that take (a new copy, or an apply, changes it);
    /// otherwise forget it.
    fn undelivered(&self) {}
    /// False only while a write passed to apply is queued or in progress
    /// (a backend that writes later, on its own thread); true otherwise. A
    /// write that failed or was given up counts as settled. The host holds
    /// a paste while this is false (at most a second, and only within a
    /// second of the copy's arrival), polling this from the network
    /// thread: it must never block. Only the host polls it, so a client
    /// backend may keep this default even if it writes later.
    fn settled(&self) -> bool {
        true
    }
    /// The session ended.
    fn deactivate(&self);
}

/// This side's clipboard setting for its sessions.
#[derive(Clone)]
pub enum Setting {
    On(Arc<dyn Backend>),
    /// Turned off, with the option that did it.
    Off(&'static str),
    /// No clipboard on this system.
    Unavailable,
}

impl fmt::Debug for Setting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Setting::On(_) => f.write_str("On"),
            Setting::Off(why) => write!(f, "Off({why})"),
            Setting::Unavailable => f.write_str("Unavailable"),
        }
    }
}

impl Setting {
    /// The features byte this side sends.
    pub fn features(&self) -> u8 {
        match self {
            Setting::On(_) => wire::feature::CLIPBOARD,
            _ => 0,
        }
    }

    /// The backend when the session's clipboard is active, or the log line
    /// that says why not. `peer` is the other side's features byte (None:
    /// a version before 0.4.0); `peer_name` is "host" or "client".
    pub fn negotiate(&self, peer: Option<u8>, peer_name: &str) -> Result<Arc<dyn Backend>, String> {
        match (self, peer) {
            (Setting::Off(why), _) => Err(format!("clipboard: off ({why})")),
            (Setting::Unavailable, _) => Err("clipboard: not available".into()),
            (Setting::On(_), None) => Err(format!("clipboard: off (the {peer_name} is older than 0.4.0)")),
            (Setting::On(_), Some(f)) if f & wire::feature::CLIPBOARD == 0 => {
                Err(format!("clipboard: off (not shared by the {peer_name})"))
            }
            (Setting::On(b), Some(_)) => Ok(b.clone()),
        }
    }
}

// ---- one session ----------------------------------------------------------------

/// The longest the host holds a paste for the copy coming from the client.
/// A paste whose copy is not estimated to be here by then is not held at
/// all: a hold that runs out only delays the old copy. Nor is a paste held
/// for a copy whose last chunk came longer ago than this (its sender may
/// have stopped), or for one here in full longer ago than this and still
/// not on the clipboard.
pub const PASTE_HOLD_US: u64 = 1_000_000;
/// The rate a copy has arrived at counts for its estimate only once this
/// long and this many payload bytes have passed since its first chunk
/// here; before that, the pace does. A rate seen over a few chunks is
/// mostly noise: one short stall would make a small copy look slow.
pub const SEEN_RATE_AFTER_US: u64 = 100_000;
pub const SEEN_RATE_AFTER_BYTES: u64 = 16_384;

/// A copy from the other side that is not on the local clipboard yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Incoming {
    pub id: u32,
    /// Payload bytes still to come (0: all here, not written yet).
    pub left: u64,
    /// Estimated time until the last of them is here, in us.
    pub est_us: u64,
}

/// The clipboard of one session whose clipboard is active.
pub struct Share {
    backend: Arc<dyn Backend>,
    tx: Tx,
    rx: Rx,
    /// The transfer from the other side under way: its id, when its first
    /// chunk came, and the payload bytes here then.
    first: Option<(u32, u64, u64)>,
    /// When the transfer under way last gained a chunk.
    last_chunk_at: u64,
    /// When the latest transfer from the other side came in full (or
    /// damaged).
    done_at: u64,
}

impl Share {
    pub fn start(backend: Arc<dyn Backend>, datagram: usize, rate_bps: u64, now: u64) -> Share {
        backend.activate();
        crate::log!("clipboard: on");
        Share { backend, tx: Tx::new(datagram, rate_bps, now), rx: Rx::default(), first: None, last_chunk_at: 0, done_at: 0 }
    }

    fn report(&self, e: TxEvent) {
        match e {
            TxEvent::Sent(d) => crate::log!("clipboard: sent {d}"),
            TxEvent::GaveUp(d) => {
                crate::log!("clipboard: gave up sending {d}: no progress for 15 s");
                self.backend.undelivered();
            }
            TxEvent::Refused(d) => crate::log!("clipboard: the other side refused {d}"),
        }
    }

    /// A send opportunity: picks up a new local copy, then sends what the
    /// window and the pacing allow.
    pub fn poll(&mut self, now: u64, send: &mut dyn FnMut(&[u8])) {
        if let Some(items) = self.backend.take_copy() {
            let (items, dropped) = within_caps(items);
            for d in dropped {
                crate::log!("clipboard: not sent: {d}");
            }
            if !items.is_empty() {
                if self.tx.busy() {
                    crate::log!("clipboard: a newer copy replaces the one being sent");
                }
                self.tx.start(&items, now);
            }
        }
        if let Some(e) = self.tx.pump(now, send) {
            self.report(e);
        }
    }

    pub fn on_chunk(&mut self, c: &ClipChunk, now: u64, send: &mut dyn FnMut(&[u8])) {
        let was = self.rx.progress();
        let step = self.rx.on_chunk(c);
        if let Some((id, _, got, bytes)) = self.rx.progress() {
            if self.first.map_or(true, |(f, _, _)| f != id) {
                self.first = Some((id, now, bytes));
            }
            // A new chunk, not a duplicate, a stale or a malformed one.
            if was.map_or(true, |(w, _, g, _)| w != id || g != got) {
                self.last_chunk_at = now;
            }
        }
        if step.items.is_some() || step.damaged.is_some() {
            self.done_at = now;
        }
        if let Some(a) = step.ack {
            send(&wire::clip_ack(&a));
        }
        if let Some(items) = step.items {
            if items.is_empty() {
                crate::log!("clipboard: received nothing this version can use");
            } else {
                crate::log!("clipboard: received {}", describe(&items));
                self.backend.apply(items);
            }
        }
        if let Some(n) = step.damaged {
            crate::log!("clipboard: dropped a damaged transfer ({n} bytes)");
        }
    }

    pub fn on_ack(&mut self, a: &ClipAck, now: u64, send: &mut dyn FnMut(&[u8])) {
        if let Some(e) = self.tx.on_ack(a, now) {
            self.report(e);
        }
        if let Some(e) = self.tx.pump(now, send) {
            self.report(e);
        }
    }

    /// The periodic tick (at most 20 ms apart): the receiver's pending ack.
    pub fn tick(&mut self, send: &mut dyn FnMut(&[u8])) {
        if let Some(a) = self.rx.tick() {
            send(&wire::clip_ack(&a));
        }
    }

    /// When the sender next needs a send opportunity; None when idle.
    pub fn next_due(&self, now: u64) -> Option<u64> {
        self.tx.next_due(now)
    }

    /// The copy from the other side that is not on the local clipboard yet,
    /// if any: still arriving, its last chunk at most [`PASTE_HOLD_US`]
    /// ago, or here in full at most [`PASTE_HOLD_US`] ago and not written
    /// yet. The time left is estimated at `pace_bps` (the sender's pace)
    /// until [`SEEN_RATE_AFTER_US`] and [`SEEN_RATE_AFTER_BYTES`] have both
    /// passed since its first chunk here, then at the rate it has arrived
    /// at since that chunk, at most `pace_bps`.
    pub fn incoming(&self, now: u64, pace_bps: u64) -> Option<Incoming> {
        let Some((id, total, _, bytes)) = self.rx.progress() else {
            let recent = now.saturating_sub(self.done_at) <= PASTE_HOLD_US;
            return match self.rx.done {
                Some((id, _)) if self.rx.done_ok && recent && !self.backend.settled() => Some(Incoming { id, left: 0, est_us: 0 }),
                _ => None,
            };
        };
        if now.saturating_sub(self.last_chunk_at) > PASTE_HOLD_US {
            return None;
        }
        let mut rate = pace_bps.max(1);
        if let Some((f, at, before)) = self.first {
            let span = now.saturating_sub(at);
            let seen = bytes.saturating_sub(before);
            if f == id && span >= SEEN_RATE_AFTER_US && seen >= SEEN_RATE_AFTER_BYTES {
                rate = rate.min((seen.saturating_mul(8_000_000) / span).max(1));
            }
        }
        let left = total.saturating_sub(bytes);
        Some(Incoming { id, left, est_us: left.saturating_mul(8_000_000) / rate })
    }

    /// Where copy `id` from the other side stands.
    pub fn arrival(&self, id: u32) -> Arrival {
        self.rx.arrival(id)
    }

    /// Whether every copy received is on the local clipboard now.
    pub fn settled(&self) -> bool {
        self.backend.settled()
    }

    /// Numbers for the session end line, after "clipboard: ": the totals,
    /// then each transfer sent in full (the latest [`LISTED_TRANSFERS`]).
    pub fn totals(&self) -> String {
        let mut line = format!(
            "{} sent ({} bytes), {} received ({} bytes), {} chunks resent",
            self.tx.totals.sent, self.tx.totals.bytes, self.rx.totals.received, self.rx.totals.bytes, self.tx.totals.resent
        );
        if !self.tx.listed.is_empty() {
            let each: Vec<String> = self.tx.listed.iter().map(|t| t.to_string()).collect();
            line.push_str("; sent ");
            line.push_str(&each.join(", "));
            if self.tx.unlisted > 0 {
                line.push_str(&format!(", {} earlier not listed", self.tx.unlisted));
            }
        }
        line
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        // A transfer still in flight is the latest copy taken (a newer one
        // replaces it), cut off by the end of the session.
        if self.tx.busy() {
            self.backend.undelivered();
        }
        self.backend.deactivate();
    }
}

// ---- file test seam ------------------------------------------------------------

/// Environment variable that replaces the system clipboard with files in a
/// directory, on any system.
pub const TEST_ENV: &str = "HYPERSPACE_TEST_CLIPBOARD";

/// The test seam. A copy: the test writes `text` and/or `image.png` in the
/// directory, then writes a larger number to `seq` (atomically, by rename).
/// Received transfers are recorded in `received`, one line per item: the
/// transfer number, the kind, the size and the sha256 of the bytes. The
/// bytes themselves are never written: a real copy made during a manual
/// check must not land on disk.
///
/// Exempt from the [`Backend`] rule that every method returns at once: it
/// reads and hashes small files on the network thread. Only the test
/// variable [`TEST_ENV`] selects it, never normal use.
pub struct FileClipboard {
    dir: PathBuf,
    pending_copy: bool,
    st: Mutex<FileState>,
}

#[derive(Default)]
struct FileState {
    active: bool,
    last_seq: u64,
    last_poll: Option<Instant>,
    /// The sequence number of the latest copy taken, while it is still what
    /// the clipboard holds (an apply clears it).
    taken: Option<u64>,
    /// The copy `undelivered` named, for the next activate.
    redo: Option<u64>,
    /// Send the copy at `last_seq` again at the next take.
    reoffer: bool,
    transfers: u32,
    lines: String,
}

/// How often `take_copy` reads the sequence file.
const FILE_POLL: Duration = Duration::from_millis(50);

pub fn sha256_hex(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

impl FileClipboard {
    /// `pending_copy`: a copy made while no session is active is sent when
    /// one starts (the client). Otherwise only copies made during the
    /// session are sent (the host).
    pub fn new(dir: PathBuf, pending_copy: bool) -> FileClipboard {
        FileClipboard { dir, pending_copy, st: Mutex::new(FileState::default()) }
    }

    /// The seam named by [`TEST_ENV`], if set.
    pub fn from_env(pending_copy: bool) -> Option<Arc<FileClipboard>> {
        let dir = std::env::var_os(TEST_ENV).filter(|d| !d.is_empty())?;
        Some(Arc::new(FileClipboard::new(PathBuf::from(dir), pending_copy)))
    }

    fn read_seq(&self) -> Option<u64> {
        fs::read_to_string(self.dir.join("seq")).ok()?.trim().parse().ok()
    }

    fn read_items(&self) -> Vec<Item> {
        let mut items = Vec::new();
        if let Ok(b) = fs::read(self.dir.join("text")) {
            if let Ok(t) = String::from_utf8(b) {
                items.push(Item::Text(t));
            }
        }
        if let Ok(b) = fs::read(self.dir.join("image.png")) {
            items.push(Item::Png(b));
        }
        items
    }
}

impl Backend for FileClipboard {
    fn activate(&self) {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        st.active = true;
        st.last_poll = None;
        let seq = self.read_seq();
        // A copy the last session did not get across goes again only if
        // it is still the latest: the sequence has not moved since.
        st.reoffer = st.redo.take().is_some_and(|r| seq == Some(r));
        // Only a copy taken in this session can be cut off by its end.
        st.taken = None;
        if !self.pending_copy {
            st.last_seq = seq.unwrap_or(0);
        }
    }

    fn take_copy(&self) -> Option<Vec<Item>> {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if !st.active || st.last_poll.is_some_and(|t| t.elapsed() < FILE_POLL) {
            return None;
        }
        st.last_poll = Some(Instant::now());
        let seq = self.read_seq()?;
        let reoffer = std::mem::take(&mut st.reoffer);
        if seq == st.last_seq && !reoffer {
            return None;
        }
        st.last_seq = seq;
        let items = self.read_items();
        st.taken = (!items.is_empty()).then_some(seq);
        (!items.is_empty()).then_some(items)
    }

    fn apply(&self, items: Vec<Item>) {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        // The clipboard now holds what came in: the copy taken before it is
        // no longer there to re-offer.
        st.taken = None;
        st.redo = None;
        st.transfers += 1;
        let n = st.transfers;
        for i in &items {
            let kind = match i {
                Item::Text(_) => "text",
                Item::Png(_) => "png",
            };
            st.lines.push_str(&format!("{n} {kind} {} {}\n", i.len(), sha256_hex(i.bytes())));
        }
        let tmp = self.dir.join("received.tmp");
        if fs::write(&tmp, st.lines.as_bytes()).is_ok() {
            let _ = fs::rename(&tmp, self.dir.join("received"));
        }
    }

    fn undelivered(&self) {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        st.redo = st.taken;
    }

    fn deactivate(&self) {
        self.st.lock().unwrap_or_else(|e| e.into_inner()).active = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{parse, Packet};

    /// Deterministic generator for test data and channel decisions.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next() as u8).collect()
        }
        fn text(&mut self, n: usize) -> String {
            (0..n).map(|_| (b'a' + (self.next() % 26) as u8) as char).collect()
        }
        fn chance(&mut self, percent: u64) -> bool {
            self.next() % 100 < percent
        }
    }

    fn chunk_of(p: &[u8]) -> ClipChunk<'_> {
        match parse(p) {
            Some(Packet::Clip(c)) => c,
            other => panic!("not a CLIP: {:?}", other.map(|_| ())),
        }
    }

    fn ack_of(p: &[u8]) -> ClipAck {
        match parse(p) {
            Some(Packet::ClipAck(a)) => a,
            other => panic!("not a CLIP_ACK: {:?}", other.map(|_| ())),
        }
    }

    /// Everything one pump sends.
    fn pump(tx: &mut Tx, now: u64) -> (Vec<Vec<u8>>, Option<TxEvent>) {
        let mut out = Vec::new();
        let e = tx.pump(now, &mut |p: &[u8]| out.push(p.to_vec()));
        (out, e)
    }

    /// A test channel: one-way delay, and the percentage of packets lost,
    /// duplicated and held back, in both directions.
    #[derive(Clone, Copy)]
    struct Channel {
        owd: u64,
        loss: u64,
        dup: u64,
        reorder: u64,
        seed: u64,
    }

    const CLEAN: Channel = Channel { owd: 1_000, loss: 0, dup: 0, reorder: 0, seed: 1 };

    /// Runs a transfer over `ch`. Returns the items the receiver produced,
    /// the sender's events, the end time and the sender.
    fn run_channel(items: &[Item], datagram: usize, rate: u64, ch: Channel) -> (Vec<Vec<Item>>, Vec<TxEvent>, u64, Tx) {
        let mut rng = Rng(ch.seed);
        let mut tx = Tx::new(datagram, rate, 0);
        let mut rx = Rx::default();
        tx.start(items, 0).unwrap();
        // (arrival time, order, to receiver?, packet)
        let mut net: Vec<(u64, u64, bool, Vec<u8>)> = Vec::new();
        let mut order = 0u64;
        let mut got = Vec::new();
        let mut events = Vec::new();
        let mut now = 0u64;
        let mut push = |net: &mut Vec<(u64, u64, bool, Vec<u8>)>, rng: &mut Rng, now: u64, to_rx: bool, p: Vec<u8>| {
            if rng.chance(ch.loss) {
                return;
            }
            let extra = if rng.chance(ch.reorder) { ch.owd + 7_000 } else { 0 };
            order += 1;
            if rng.chance(ch.dup) {
                net.push((now + ch.owd + 3_000, order, to_rx, p.clone()));
            }
            net.push((now + ch.owd + extra, order, to_rx, p));
        };
        let mut next_tick = 20_000u64;
        while now < 120_000_000 {
            let (out, e) = pump(&mut tx, now);
            for p in out {
                assert!(p.len() + DATA_OVERHEAD <= datagram, "{} > {datagram}", p.len() + DATA_OVERHEAD);
                push(&mut net, &mut rng, now, true, p);
            }
            events.extend(e);
            if !tx.busy() {
                break;
            }
            // Next event: a packet arrival, the receiver tick or the sender.
            let mut t = next_tick.min(tx.next_due(now).unwrap_or(u64::MAX));
            if let Some(w) = net.iter().map(|w| w.0).min() {
                t = t.min(w);
            }
            now = t.max(now + 1);
            if now >= next_tick {
                if let Some(a) = rx.tick() {
                    push(&mut net, &mut rng, now, false, wire::clip_ack(&a).to_vec());
                }
                next_tick += 20_000;
            }
            net.sort_by_key(|w| (w.0, w.1));
            while net.first().is_some_and(|w| w.0 <= now) {
                let (_, _, to_rx, p) = net.remove(0);
                if to_rx {
                    let step = rx.on_chunk(&chunk_of(&p));
                    assert!(rx.held() <= MAX_TOTAL);
                    if let Some(a) = step.ack {
                        push(&mut net, &mut rng, now, false, wire::clip_ack(&a).to_vec());
                    }
                    got.extend(step.items);
                    assert_eq!(step.damaged, None);
                } else {
                    events.extend(tx.on_ack(&ack_of(&p), now));
                    let (out, e) = pump(&mut tx, now);
                    for p in out {
                        push(&mut net, &mut rng, now, true, p);
                    }
                    events.extend(e);
                }
            }
        }
        (got, events, now, tx)
    }

    #[test]
    fn items_round_trip_and_never_show_content() {
        let mut rng = Rng(11);
        let text = format!("marker-{}\nline two", rng.text(24));
        let png = rng.bytes(5000);
        let items = vec![Item::Text(text.clone()), Item::Png(png)];
        let enc = encode(&items);
        assert_eq!(enc.len(), 2 * ITEM_HEADER + text.len() + 5000);
        assert_eq!(decode(&enc), Some(items.clone()));
        let shown = format!("{items:?} {}", describe(&items));
        assert!(!shown.contains("marker-"), "{shown}");
        assert_eq!(describe(&items), format!("text ({} bytes) and image (PNG, 5000 bytes)", text.len()));
        // An unknown kind from a later version is skipped.
        let mut later = vec![9u8, 3, 0, 0, 0, 1, 2, 3];
        later.extend_from_slice(&enc);
        assert_eq!(decode(&later), Some(items));
        // Cut, doubled, not UTF-8: rejected.
        assert_eq!(decode(&enc[..enc.len() - 1]), None);
        assert_eq!(decode(&enc[..3]), None);
        let two = encode(&[Item::Png(vec![1]), Item::Png(vec![2])]);
        assert_eq!(decode(&two), None);
        assert_eq!(decode(&[KIND_TEXT, 2, 0, 0, 0, 0xff, 0xfe]), None);
        assert_eq!(decode(&[]), Some(vec![]));
    }

    #[test]
    fn caps_drop_items_over_their_limit() {
        let (kept, dropped) = within_caps(vec![Item::Text("a".repeat(TEXT_CAP)), Item::Png(vec![0; PNG_CAP])]);
        assert_eq!(kept.len(), 2);
        assert!(dropped.is_empty());
        assert_eq!(encode(&kept).len(), MAX_TOTAL);
        let (kept, dropped) = within_caps(vec![Item::Text("a".repeat(TEXT_CAP + 1)), Item::Png(vec![0; 10])]);
        assert_eq!(kept, vec![Item::Png(vec![0; 10])]);
        assert_eq!(dropped, vec![format!("text ({} bytes) is over the 4 MiB limit", TEXT_CAP + 1)]);
        let (kept, dropped) = within_caps(vec![Item::Png(vec![0; PNG_CAP + 1])]);
        assert!(kept.is_empty());
        assert_eq!(dropped, vec![format!("image (PNG, {} bytes) is over the 16 MiB limit", PNG_CAP + 1)]);
        let (kept, dropped) = within_caps(vec![Item::Text("x".into()), Item::Text("y".into())]);
        assert_eq!(kept, vec![Item::Text("x".into())]);
        assert_eq!(dropped.len(), 1);
        // Over-cap items in a payload are refused by the receiver's decode.
        let mut big = vec![KIND_TEXT];
        big.extend_from_slice(&((TEXT_CAP + 1) as u32).to_le_bytes());
        big.extend(std::iter::repeat(b'a').take(TEXT_CAP + 1));
        assert_eq!(decode(&big), None);
        // Nothing left: nothing to start.
        let mut tx = Tx::new(1232, 4_000_000, 0);
        assert_eq!(tx.start(&[], 0), None);
        assert!(!tx.busy());
        // Tx::start itself refuses what within_caps would drop, so no caller
        // can send a payload the receiver's decode refuses.
        assert_eq!(tx.start(&[Item::Text("a".repeat(TEXT_CAP + 1))], 0), None);
        assert_eq!(tx.start(&[Item::Png(vec![0; PNG_CAP + 1])], 0), None);
        assert_eq!(tx.start(&[Item::Text("x".into()), Item::Text("y".into())], 0), None);
        assert_eq!(tx.start(&[Item::Png(vec![1]), Item::Text("x".into()), Item::Png(vec![2])], 0), None);
        assert!(!tx.busy());
        let both = [Item::Text("a".repeat(TEXT_CAP)), Item::Png(vec![0; PNG_CAP])];
        assert_eq!(tx.start(&both, 0), Some(1));
        assert!(tx.busy());
    }

    #[test]
    fn chunks_fit_each_datagram_size_and_reassemble() {
        let mut rng = Rng(5);
        for datagram in [576usize, 1232, 1400] {
            let chunk = chunk_for(datagram);
            assert_eq!(chunk, datagram - 40);
            let items = vec![Item::Text(rng.text(3000)), Item::Png(rng.bytes(100_000))];
            let total = encode(&items).len();
            let (got, events, _, tx) = run_channel(&items, datagram, 8_000_000, CLEAN);
            assert_eq!(got, vec![items.clone()]);
            assert_eq!(events, vec![TxEvent::Sent(describe(&items))]);
            assert_eq!(tx.totals, TxTotals { sent: 1, bytes: total as u64, resent: 0 });
            // Every chunk but the last is exactly the chunk size.
            let mut t = Tx::new(datagram, u64::MAX / 16, 0);
            t.start(&items, 0);
            let mut sizes = Vec::new();
            let mut now = 0;
            let mut index = 0u32;
            while (index as usize) < total.div_ceil(chunk) {
                let (out, _) = pump(&mut t, now);
                for p in &out {
                    let c = chunk_of(p);
                    assert_eq!(c.chunk_size as usize, chunk);
                    assert_eq!(p.len(), CLIP_HEADER_LEN + c.data.len());
                    sizes.push(c.data.len());
                    // Ack everything sent so far to keep the window open.
                    let a = ClipAck { id: c.id, cum: c.index + 1, latest: c.index, bits: 0, refused: false };
                    t.on_ack(&a, now);
                    index = c.index + 1;
                }
                now += 1_000;
            }
            let last = sizes.pop().unwrap();
            assert!(sizes.iter().all(|&s| s == chunk));
            assert_eq!(last, total - sizes.len() * chunk);
        }
    }

    #[test]
    fn reassembles_through_loss_reordering_and_duplicates() {
        let mut rng = Rng(77);
        for (seed, loss, owd) in [(1u64, 2u64, 1_000u64), (2, 10, 15_000), (3, 10, 40_000), (4, 25, 5_000)] {
            let items = vec![Item::Text(rng.text(700)), Item::Png(rng.bytes(300_000))];
            let ch = Channel { owd, loss, dup: 5, reorder: 10, seed };
            let (got, events, end, tx) = run_channel(&items, 1232, 8_000_000, ch);
            assert_eq!(got, vec![items.clone()], "seed {seed}");
            assert_eq!(events, vec![TxEvent::Sent(describe(&items))], "seed {seed}");
            assert!(end < GIVE_UP_US, "seed {seed}: {end}");
            if loss > 0 {
                assert!(tx.totals.resent > 0, "seed {seed}");
            }
        }
    }

    #[test]
    fn retransmit_timers_have_exact_values() {
        let items = vec![Item::Text("x".repeat(100))];
        let mut tx = Tx::new(1232, 4_000_000, 0);
        tx.start(&items, 0);
        let (out, _) = pump(&mut tx, 0);
        assert_eq!(out.len(), 1);
        // Before the first RTT sample: 300 ms.
        assert_eq!(tx.next_due(0), Some(RTO_FIRST_US));
        assert_eq!(RTO_FIRST_US, 300_000);
        assert!(pump(&mut tx, 299_999).0.is_empty());
        assert_eq!(pump(&mut tx, 300_000).0.len(), 1);
        assert_eq!(tx.totals.resent, 1);
        // Doubled after an expiry: 600 ms, then 1.2 s, 2.4 s, then the 3 s cap.
        assert_eq!(tx.next_due(300_000), Some(900_000));
        assert_eq!(pump(&mut tx, 900_000).0.len(), 1);
        assert_eq!(tx.next_due(900_000), Some(2_100_000));
        assert_eq!(pump(&mut tx, 2_100_000).0.len(), 1);
        assert_eq!(tx.next_due(2_100_000), Some(4_500_000));
        assert_eq!(pump(&mut tx, 4_500_000).0.len(), 1);
        assert_eq!(tx.next_due(4_500_000), Some(7_500_000));
        assert_eq!(RTO_MAX_US, 3_000_000);
        // No progress for 15 s since the start: given up, once.
        let mut now = 7_500_000;
        while now < GIVE_UP_US {
            let (_, e) = pump(&mut tx, now);
            assert_eq!(e, None);
            now = tx.next_due(now).unwrap();
        }
        assert_eq!(now, 15_000_000);
        assert_eq!(pump(&mut tx, 14_999_999).1, None);
        assert_eq!(pump(&mut tx, 15_000_000).1, Some(TxEvent::GaveUp("text (100 bytes)".into())));
        assert!(!tx.busy());
        assert_eq!(pump(&mut tx, 15_000_001).1, None);
        assert_eq!(tx.next_due(15_000_001), None);
    }

    #[test]
    fn rto_follows_the_smoothed_rtt_with_a_150_ms_floor() {
        // Two chunks; the first acked after 40 ms: srtt 40 ms, rto 150 ms.
        let items = vec![Item::Png(vec![7; 2000])];
        let mut tx = Tx::new(1232, 8_000_000, 0);
        tx.start(&items, 0);
        let (out, _) = pump(&mut tx, 0);
        assert_eq!(out.len(), 2);
        let a = ClipAck { id: 1, cum: 1, latest: 0, bits: 0, refused: false };
        assert_eq!(tx.on_ack(&a, 40_000), None);
        assert_eq!(tx.srtt(), Some(40_000));
        assert_eq!(tx.next_due(40_000), Some(150_000));
        // A 100 ms sample: rto 2 x 100 ms. A sample from a resent chunk is
        // not taken (Karn).
        let mut tx = Tx::new(1232, 8_000_000, 0);
        tx.start(&[Item::Png(vec![7; 4000])], 0);
        pump(&mut tx, 0);
        tx.on_ack(&ClipAck { id: 1, cum: 1, latest: 0, bits: 0, refused: false }, 100_000);
        assert_eq!(tx.srtt(), Some(100_000));
        // rto = 2 x 100 ms = 200 ms after the chunks still in flight (sent at 0).
        assert_eq!(tx.next_due(100_000), Some(200_000));
        assert_eq!(pump(&mut tx, 200_000).0.len(), 3);
        tx.on_ack(&ClipAck { id: 1, cum: 2, latest: 1, bits: 0, refused: false }, 210_000);
        assert_eq!(tx.srtt(), Some(100_000));
    }

    #[test]
    fn a_chunk_is_lost_after_three_later_sends_are_acked() {
        let mut tx = Tx::new(1232, 1_000_000_000, 0);
        tx.start(&[Item::Png(vec![1; 10 * 1192])], 0);
        let (out, _) = pump(&mut tx, 0);
        assert_eq!(out.len(), BURST);
        // Chunks 1 and 2 acked past a hole at 0: not lost yet.
        let a = ClipAck { id: 1, cum: 0, latest: 2, bits: 0b11, refused: false };
        tx.on_ack(&a, 10_000);
        let (out, _) = pump(&mut tx, 10_000);
        assert!(out.iter().all(|p| chunk_of(p).index >= 4), "no resend yet");
        // Chunk 3 acked too: 0 is three sends behind, resent at once.
        let a = ClipAck { id: 1, cum: 0, latest: 3, bits: 0b111, refused: false };
        tx.on_ack(&a, 11_000);
        let (out, _) = pump(&mut tx, 11_000);
        assert_eq!(chunk_of(&out[0]).index, 0);
        assert_eq!(tx.totals.resent, 1);
    }

    #[test]
    fn window_grows_while_the_queue_is_short_and_halves_when_it_is_long() {
        let mut tx = Tx::new(1232, 1_000_000_000, 0);
        tx.start(&[Item::Png(vec![1; 400 * 1192])], 0);
        assert_eq!(tx.window(), Some(START_WINDOW));
        let mut now = 0;
        // Acks after a steady 30 ms: no queue, +1 per smoothed RTT.
        let mut windows = Vec::new();
        for _ in 0..6 {
            let (out, _) = pump(&mut tx, now);
            let last = out.iter().map(|p| chunk_of(p).index).max().unwrap();
            now += 30_000;
            tx.on_ack(&ClipAck { id: 1, cum: last + 1, latest: last, bits: 0, refused: false }, now);
            windows.push(tx.window().unwrap());
        }
        assert_eq!(windows, vec![9, 10, 11, 12, 13, 14]);
        // RTT samples climbing to 80 ms: a queue over the 24 ms a 30 ms path
        // halves at, so halved, not below 2.
        let mut rtt = 30_000;
        while tx.window().unwrap() > MIN_WINDOW {
            let (out, _) = pump(&mut tx, now);
            let Some(last) = out.iter().map(|p| chunk_of(p).index).max() else { break };
            rtt = (rtt + 10_000).min(80_000);
            now += rtt;
            tx.on_ack(&ClipAck { id: 1, cum: last + 1, latest: last, bits: 0, refused: false }, now);
        }
        assert_eq!(tx.window(), Some(MIN_WINDOW));
        // Counted for the session end line.
        let t = tx.cur.as_ref().unwrap();
        assert!(t.halvings >= 2, "{}", t.halvings);
        assert!(t.at_min_since.is_some());
    }

    #[test]
    fn pacing_sends_bursts_of_four_then_waits_for_tokens() {
        let mut tx = Tx::new(1232, 1_000_000, 0);
        tx.start(&[Item::Png(vec![1; 50 * 1192])], 0);
        // A full bucket holds four datagrams.
        assert_eq!(pump(&mut tx, 0).0.len(), 4);
        // One more 1232-byte datagram at 1 Mbit/s: 9856 us.
        assert_eq!(tx.next_due(0), Some(9_856));
        assert!(pump(&mut tx, 9_855).0.is_empty());
        assert_eq!(pump(&mut tx, 9_856).0.len(), 1);
        // The bucket is full again, but the window (8) lets three go.
        assert_eq!(pump(&mut tx, 100_000).0.len(), 3);
        // All acked: 50 ms of tokens, but the bucket holds four datagrams.
        assert_eq!(tx.on_ack(&ClipAck { id: 1, cum: 8, latest: 7, bits: 0, refused: false }, 150_000), None);
        assert_eq!(pump(&mut tx, 150_000).0.len(), 4);
        assert!(pump(&mut tx, 150_001).0.is_empty());
        assert_eq!(tx.next_due(150_001), Some(150_000 + 9_856));
    }

    #[test]
    fn the_bucket_covers_a_coarse_tick_only_while_it_holds_the_sender_back() {
        let mut tx = Tx::new(1232, 8_000_000, 0);
        tx.start(&[Item::Png(vec![1; 300 * 1192])], 0);
        tx.cur.as_mut().unwrap().window = MAX_WINDOW;
        // Four at once, then held back by the bucket alone.
        assert_eq!(pump(&mut tx, 0).0.len(), BURST);
        // 15.6 ms later: the tokens of the whole gap (12.66 datagrams).
        assert_eq!(pump(&mut tx, 15_600).0.len(), 12);
        // A longer gap: 16 ms of tokens plus one datagram at most (13.98).
        assert_eq!(pump(&mut tx, 55_600).0.len(), 13);
        // The window full: one goes, and the bucket no longer holds the
        // sender back.
        tx.cur.as_mut().unwrap().window = 30;
        assert_eq!(pump(&mut tx, 60_000).0.len(), 1);
        // After that pause, a 40 ms gap gives four datagrams, not 16 ms.
        tx.cur.as_mut().unwrap().window = MAX_WINDOW;
        assert_eq!(pump(&mut tx, 100_000).0.len(), BURST);
        // A transfer that ends leaves no burst for the next one.
        let a = ClipAck { id: 1, cum: 0, latest: 0, bits: 0, refused: true };
        assert!(tx.on_ack(&a, 100_000).is_some());
        tx.start(&[Item::Png(vec![2; 300 * 1192])], 1_100_000);
        tx.cur.as_mut().unwrap().window = MAX_WINDOW;
        assert_eq!(pump(&mut tx, 1_100_000).0.len(), BURST);
    }

    #[test]
    fn a_newer_copy_replaces_the_one_in_flight_and_older_ids_never_apply() {
        let mut rng = Rng(3);
        let old = vec![Item::Text(rng.text(5000))];
        let new = vec![Item::Png(rng.bytes(4000))];
        let mut tx = Tx::new(1232, 1_000_000_000, 0);
        tx.start(&old, 0);
        let (first, _) = pump(&mut tx, 0);
        assert_eq!(tx.start(&new, 1_000), Some(2));
        let mut second = Vec::new();
        let mut now = 1_000;
        while second.len() < 4 {
            second.extend(pump(&mut tx, now).0);
            now += 1_000;
        }
        let mut rx = Rx::default();
        // Id 1 starts arriving, then id 2 supersedes it.
        rx.on_chunk(&chunk_of(&first[0]));
        assert!(rx.held() > 0);
        let mut applied = Vec::new();
        for p in &second {
            applied.extend(rx.on_chunk(&chunk_of(p)).items);
        }
        assert_eq!(applied, vec![new.clone()]);
        // Late chunks of id 1: no ack, no partial, never applied.
        for p in &first[1..] {
            assert_eq!(rx.on_chunk(&chunk_of(p)), RxStep::default());
        }
        assert_eq!(rx.held(), 0);
        // An ack for the old id does not move the new transfer.
        assert_eq!(tx.on_ack(&ClipAck { id: 1, cum: 5, latest: 4, bits: 0, refused: false }, now), None);
        assert!(tx.busy());
        assert_eq!(rx.totals.received, 1);
    }

    #[test]
    fn malformed_chunks_are_dropped_and_memory_is_the_declared_total() {
        let mut rx = Rx::default();
        let data = vec![5u8; 600];
        let ok = |index: u32, data: &'static [u8]| ClipChunk { id: 4, index, total: 1500, chunk_size: 600, data };
        let leaked: &'static [u8] = Box::leak(data.into_boxed_slice());
        // Id 0, chunk size under 536 or over 8152: dropped, nothing held.
        assert_eq!(rx.on_chunk(&ClipChunk { id: 0, ..ok(0, leaked) }), RxStep::default());
        assert_eq!(rx.on_chunk(&ClipChunk { chunk_size: 535, ..ok(0, &leaked[..535]) }), RxStep::default());
        assert_eq!(rx.on_chunk(&ClipChunk { chunk_size: 8153, total: 9000, ..ok(0, leaked) }), RxStep::default());
        assert_eq!(rx.held(), 0);
        assert_eq!(MIN_CHUNK, 536);
        assert_eq!(MAX_CHUNK, 8152);
        // A total over the cap is refused without allocating.
        let step = rx.on_chunk(&ClipChunk { id: 5, total: (MAX_TOTAL + 1) as u32, ..ok(0, leaked) });
        assert!(step.ack.unwrap().refused);
        assert_eq!(rx.held(), 0);
        // A good first chunk: the declared total is held, no more.
        let step = rx.on_chunk(&ClipChunk { id: 6, ..ok(1, leaked) });
        assert_eq!(rx.held(), 1500);
        assert!(step.ack.is_some(), "gap at 0: acked at once");
        // Index out of range, wrong length, other chunk size or total: dropped.
        for bad in [
            ClipChunk { id: 6, ..ok(3, leaked) },
            ClipChunk { id: 6, ..ok(0, &leaked[..599]) },
            ClipChunk { id: 6, ..ok(2, leaked) },
            ClipChunk { id: 6, chunk_size: 700, ..ok(0, leaked) },
            ClipChunk { id: 6, total: 1400, ..ok(0, leaked) },
        ] {
            assert_eq!(rx.on_chunk(&bad), RxStep::default());
        }
        assert_eq!(rx.held(), 1500);
        // A newer id whose chunk does not fit the shape it declares itself
        // (index past its last chunk, wrong length, no total, bad chunk
        // size) is dropped before it may raise the newest id, or replace or
        // allocate a partial: id 6 carries on below.
        for bad in [
            ClipChunk { id: 7, ..ok(3, leaked) },
            ClipChunk { id: 7, ..ok(2, leaked) },
            ClipChunk { id: 7, ..ok(0, &leaked[..599]) },
            ClipChunk { id: 7, total: 0, ..ok(0, leaked) },
            ClipChunk { id: 7, chunk_size: 535, ..ok(0, &leaked[..535]) },
            ClipChunk { id: 9, total: (MAX_TOTAL + 1) as u32, ..ok(0, &leaked[..599]) },
            ClipChunk { id: 9, total: (MAX_TOTAL + 1) as u32, index: u32::MAX, ..ok(0, leaked) },
        ] {
            assert_eq!(rx.on_chunk(&bad), RxStep::default());
            assert_eq!(rx.held(), 1500);
            assert_eq!(rx.newest, 6);
        }
        // Final chunk is the remainder (300 bytes); a damaged payload is
        // reported by size, never applied.
        rx.on_chunk(&ClipChunk { id: 6, ..ok(0, leaked) });
        let step = rx.on_chunk(&ClipChunk { id: 6, ..ok(2, &leaked[..300]) });
        assert_eq!(step.damaged, Some(1500));
        assert_eq!(step.items, None);
        assert_eq!(rx.totals.received, 0);
    }

    #[test]
    fn acks_follow_every_second_chunk_gaps_duplicates_and_completion() {
        let items = vec![Item::Png(vec![9; 6 * 1192 - ITEM_HEADER])];
        let mut tx = Tx::new(1232, 1_000_000_000, 0);
        tx.start(&items, 0);
        let mut out = pump(&mut tx, 0).0;
        out.extend(pump(&mut tx, 100).0);
        assert_eq!(out.len(), 6);
        let c: Vec<_> = out.iter().map(|p| chunk_of(p)).collect();
        let mut rx = Rx::default();
        assert_eq!(rx.on_chunk(&c[0]).ack, None);
        assert_eq!(rx.tick().map(|a| (a.cum, a.latest)), Some((1, NO_INDEX)));
        assert_eq!(rx.tick(), None);
        assert_eq!(rx.on_chunk(&c[1]).ack, None);
        let a = rx.on_chunk(&c[2]).ack.unwrap();
        assert_eq!((a.cum, a.latest, a.bits), (3, 2, 0));
        // A gap: acked at once, the bitmap shows the chunk past it.
        let a = rx.on_chunk(&c[4]).ack.unwrap();
        assert_eq!((a.cum, a.latest, a.bits), (3, 4, 0b1));
        // A duplicate: acked at once.
        assert_eq!(rx.on_chunk(&c[4]).ack.unwrap().latest, 4);
        assert_eq!(rx.on_chunk(&c[3]).ack, None);
        let step = rx.on_chunk(&c[5]);
        assert_eq!(step.ack.unwrap().cum, 6);
        assert_eq!(step.items, Some(items));
        // After completion, a duplicate chunk is acked as complete again.
        let a = rx.on_chunk(&c[2]).ack.unwrap();
        assert_eq!((a.id, a.cum, a.latest, a.refused), (1, 6, 2, false));
        assert_eq!(rx.totals.received, 1);
        // The sender finishes on it, and counts it once.
        assert_eq!(tx.on_ack(&a, 50_000), Some(TxEvent::Sent("image (PNG, 7147 bytes)".into())));
        assert_eq!(tx.totals.sent, 1);
        assert_eq!(tx.on_ack(&a, 60_000), None);
    }

    #[test]
    fn a_refusal_ends_the_transfer() {
        let mut tx = Tx::new(1232, 1_000_000_000, 0);
        tx.start(&[Item::Text("hello".into())], 0);
        pump(&mut tx, 0);
        let a = ClipAck { id: 1, cum: 0, latest: 0, bits: 0, refused: true };
        assert_eq!(tx.on_ack(&a, 5_000), Some(TxEvent::Refused("text (5 bytes)".into())));
        assert!(!tx.busy());
    }

    #[test]
    fn a_new_session_starts_over_at_id_one() {
        let items = vec![Item::Text("abc".into())];
        for _ in 0..2 {
            let (got, events, _, _) = run_channel(&items, 576, 1_000_000, Channel { owd: 2_000, seed: 9, ..CLEAN });
            assert_eq!(got, vec![items.clone()]);
            assert_eq!(events.len(), 1);
        }
        let mut tx = Tx::new(576, 1_000_000, 0);
        assert_eq!(tx.start(&items, 0), Some(1));
        assert_eq!(tx.start(&items, 0), Some(2));
    }

    #[test]
    fn negotiation_names_the_side_that_is_off() {
        struct Nop;
        impl Backend for Nop {
            fn activate(&self) {}
            fn take_copy(&self) -> Option<Vec<Item>> {
                None
            }
            fn apply(&self, _: Vec<Item>) {}
            fn deactivate(&self) {}
        }
        let on = Setting::On(Arc::new(Nop));
        assert_eq!(on.features(), 1);
        assert_eq!(Setting::Off("--no-clipboard").features(), 0);
        assert_eq!(Setting::Unavailable.features(), 0);
        assert!(on.negotiate(Some(1), "client").is_ok());
        assert!(on.negotiate(Some(0xff), "client").is_ok());
        assert_eq!(on.negotiate(None, "client").err().unwrap(), "clipboard: off (the client is older than 0.4.0)");
        assert_eq!(on.negotiate(Some(0xfe), "host").err().unwrap(), "clipboard: off (not shared by the host)");
        assert_eq!(
            Setting::Off("--view-only").negotiate(Some(1), "client").err().unwrap(),
            "clipboard: off (--view-only)"
        );
        assert_eq!(Setting::Unavailable.negotiate(Some(1), "host").err().unwrap(), "clipboard: not available");
        assert_eq!(format!("{on:?}"), "On");
    }

    #[test]
    fn file_seam_sends_new_copies_and_records_only_kind_size_and_hash() {
        let dir = std::env::temp_dir().join(format!("hyperspace-clip-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("text"), "abc").unwrap();
        fs::write(dir.join("seq"), "1").unwrap();
        // The host side: what is there at activation is not sent.
        let host = FileClipboard::new(dir.clone(), false);
        assert_eq!(host.take_copy(), None, "inactive");
        host.activate();
        assert_eq!(host.take_copy(), None);
        std::thread::sleep(FILE_POLL);
        fs::write(dir.join("seq"), "2").unwrap();
        assert_eq!(host.take_copy(), Some(vec![Item::Text("abc".into())]));
        std::thread::sleep(FILE_POLL);
        assert_eq!(host.take_copy(), None, "same seq");
        // The client side: a copy made before the session is pending.
        let client = FileClipboard::new(dir.clone(), true);
        client.activate();
        assert_eq!(client.take_copy(), Some(vec![Item::Text("abc".into())]));
        client.apply(vec![Item::Text("abc".into()), Item::Png(vec![1, 2, 3])]);
        let got = fs::read_to_string(dir.join("received")).unwrap();
        assert_eq!(
            got,
            "1 text 3 ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n\
             1 png 3 039058c6f2c0cb492c533b0a4d14ef77cc0f78abccced5287d84a1a2011cfb81\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_transfer_with_nothing_usable_is_not_counted_as_received() {
        // Only a kind a later version added: decoded, nothing to apply.
        let later = [9u8, 3, 0, 0, 0, 1, 2, 3];
        let mut rx = Rx::default();
        let step = rx.on_chunk(&ClipChunk { id: 1, index: 0, total: 8, chunk_size: 600, data: &later });
        assert_eq!(step.items, Some(vec![]));
        assert!(step.ack.is_some());
        assert_eq!(rx.totals, RxTotals { received: 0, bytes: 0 });
        // A usable one is counted, with its payload size.
        let enc = encode(&[Item::Text("abc".into())]);
        let step = rx.on_chunk(&ClipChunk { id: 2, index: 0, total: enc.len() as u32, chunk_size: 600, data: &enc });
        assert_eq!(step.items, Some(vec![Item::Text("abc".into())]));
        assert_eq!(rx.totals, RxTotals { received: 1, bytes: enc.len() as u64 });
    }

    /// A link the coarse tick test puts the sender's bursts on, bit/s.
    const LINK_BPS: u64 = 20_000_000;

    /// Wire bytes and datagrams sent in one second when the sender gets a
    /// send opportunity only every `tick` us, each chunk acked at once; the
    /// most sent at one opportunity; and the longest queue (us) the bursts
    /// build on a [`LINK_BPS`] link, which video behind them waits for.
    fn sent_in_a_second(tick: u64, rate: u64) -> (u64, usize, usize, u64) {
        let mut tx = Tx::new(1232, rate, 0);
        let mut rx = Rx::default();
        tx.start(&[Item::Png(vec![7; 4 << 20])], 0).unwrap();
        let (mut bytes, mut sent, mut most) = (0u64, 0usize, 0usize);
        let (mut backlog, mut last, mut queue) = (0u64, 0u64, 0u64);
        let mut now = tick;
        while now <= 1_000_000 {
            let (out, e) = pump(&mut tx, now);
            assert_eq!(e, None);
            most = most.max(out.len());
            backlog = backlog.saturating_sub((now - last) * LINK_BPS / 1_000_000) + out.len() as u64 * 1232 * 8;
            last = now;
            queue = queue.max(backlog * 1_000_000 / LINK_BPS);
            for p in &out {
                assert_eq!(p.len() + DATA_OVERHEAD, 1232);
                bytes += 1232;
                sent += 1;
                if let Some(a) = rx.on_chunk(&chunk_of(p)).ack {
                    tx.on_ack(&a, now);
                }
            }
            if let Some(a) = rx.tick() {
                tx.on_ack(&a, now);
            }
            now += tick;
        }
        assert_eq!(tx.totals.resent, 0);
        (bytes, sent, most, queue)
    }

    #[test]
    fn coarse_timer_ticks_still_reach_the_rate_in_one_burst_per_tick() {
        assert_eq!(HOST_RATE_BPS, 8_000_000);
        assert_eq!(CLIENT_RATE_BPS, 8_000_000);
        assert_eq!(COARSE_WAKE_US, 16_000);
        let dg = cost(1232);
        // Windows wakes a timed wait on a 15.6 ms tick unless the process
        // asks for 1 ms (the host does, at start). While the bucket alone
        // holds the sender back, it refills for the whole gap, up to 16 ms,
        // so on 15.6 ms ticks the rate holds, in one burst per tick of at
        // most 16 ms of tokens plus a datagram. Never above the rate (plus
        // the first full bucket).
        for rate in [4_000_000, HOST_RATE_BPS] {
            let (bytes, _, most, queue) = sent_in_a_second(15_600, rate);
            let bits = bytes * 8;
            assert!(bits >= rate * 90 / 100 && bits <= rate + cost(BURST * 1232) / 1_000_000, "{rate}: {bits}");
            assert!(most > BURST && most as u64 <= (rate * COARSE_WAKE_US + dg) / dg, "{rate}: {most}");
            // The queue such a burst adds ahead of the video: its bits on
            // the link.
            assert!(queue <= (rate * COARSE_WAKE_US + dg) / LINK_BPS, "{rate}: {queue} us");
            println!("15.6 ms ticks, {rate} bit/s: {bits} bits in a second, bursts up to {most}, queue up to {queue} us");
        }
        // On 1 ms ticks: four at most at a time, the rate held, and the
        // queue of four datagrams.
        for rate in [4_000_000, HOST_RATE_BPS] {
            let (bytes, _, most, queue) = sent_in_a_second(1_000, rate);
            assert!(most <= BURST);
            let bits = bytes * 8;
            assert!(bits >= rate * 97 / 100 && bits <= rate + cost(BURST * 1232) / 1_000_000, "{rate}: {bits}");
            assert!(queue <= cost(BURST * 1232) / LINK_BPS, "{rate}: {queue} us");
            println!("1 ms ticks, {rate} bit/s: {bits} bits in a second, bursts up to {most}, queue up to {queue} us");
        }
    }

    #[test]
    fn the_end_line_lists_each_transfer_sent_with_its_rtt_and_window() {
        assert_eq!(ms1(0), "0.0");
        assert_eq!(ms1(1_949), "1.9");
        assert_eq!(ms1(1_950), "2.0");
        assert_eq!(ms1(123_456), "123.5");
        let t = TransferStats { bytes: 10, us: 1_500, rtt: None, at_min_pct: 40, halvings: 3 };
        assert_eq!(t.to_string(), "10 bytes in 1 ms (no rtt samples, 40% at window 2, 3 halvings)");
        // A clean 2 ms path: every sample is 2 ms, the window never at its floor.
        let items = vec![Item::Png(vec![5; 50_000])];
        let total = encode(&items).len() as u64;
        let (_, _, end, tx) = run_channel(&items, 1232, 8_000_000, CLEAN);
        assert_eq!(tx.listed.len(), 1);
        let t = tx.listed[0];
        assert_eq!((t.bytes, t.us, t.rtt, t.at_min_pct, t.halvings), (total, end, Some((2_000, 2_000)), 0, 0));
        assert_eq!(
            t.to_string(),
            format!("{total} bytes in {} ms (rtt min 2.0 median 2.0 ms, 0% at window 2, 0 halvings)", end / 1000)
        );
        // Through a Share: the totals, then the latest eight transfers.
        let mut share = Share::start(Arc::new(Rec::default()), 1232, 1_000_000_000, 0);
        assert_eq!(share.totals(), "0 sent (0 bytes), 0 received (0 bytes), 0 chunks resent");
        let mut rx = Rx::default();
        let mut now = 0;
        for k in 0..10u8 {
            share.tx.start(&[Item::Png(vec![k; 3000])], now);
            while share.tx.busy() {
                let mut out = Vec::new();
                share.poll(now, &mut |p: &[u8]| out.push(p.to_vec()));
                now += 1_000;
                for p in out {
                    if let Some(a) = rx.on_chunk(&chunk_of(&p)).ack {
                        share.on_ack(&a, now, &mut |_: &[u8]| {});
                    }
                }
                assert!(now < 1_000_000);
            }
        }
        let one = "3005 bytes in 1 ms (rtt min 1.0 median 1.0 ms, 0% at window 2, 0 halvings)";
        let mut want = format!("10 sent (30050 bytes), 0 received (0 bytes), 0 chunks resent; sent {one}");
        for _ in 1..LISTED_TRANSFERS {
            want.push_str(&format!(", {one}"));
        }
        want.push_str(", 2 earlier not listed");
        assert_eq!(share.totals(), want);
    }

    /// The bottleneck of [`run_path`], bit/s.
    const PATH_BPS: u64 = 100_000_000;

    /// A one-way delay that wanders between points drawn 0..`j` us, one
    /// every max(10 ms, `j`): it moves at most 1 ms per ms and never
    /// reorders, like a relayed path.
    struct Wander {
        rng: Rng,
        j: u64,
        period: u64,
        pts: Vec<u64>,
        last: u64,
    }

    impl Wander {
        fn new(seed: u64, j: u64) -> Wander {
            let mut rng = Rng(seed);
            for _ in 0..8 {
                rng.next();
            }
            Wander { rng, j, period: j.max(10_000), pts: Vec::new(), last: 0 }
        }

        fn point(&mut self, k: usize) -> u64 {
            while self.pts.len() <= k {
                let v = if self.j == 0 { 0 } else { self.rng.next() % self.j };
                self.pts.push(v);
            }
            self.pts[k]
        }

        /// When something sent into the delay at `t` comes out.
        fn deliver(&mut self, t: u64) -> u64 {
            let k = (t / self.period) as usize;
            let f = t - k as u64 * self.period;
            let (a, b) = (self.point(k), self.point(k + 1));
            let at = (t + (a * (self.period - f) + b * f) / self.period).max(self.last);
            self.last = at;
            at
        }
    }

    const TO_RX: u8 = 0;
    const TO_TX: u8 = 1;
    const WAKE: u8 = 2;
    const RX_TICK: u8 = 3;

    /// One transfer over a path on a simulated clock: see [`run_path`].
    struct PathSim {
        tx: Tx,
        rx: Rx,
        rtt: u64,
        fwd: Wander,
        rev: Wander,
        ev: std::collections::BinaryHeap<std::cmp::Reverse<(u64, u64, u8, Vec<u8>)>>,
        seq: u64,
        link_free: u64,
        wake_at: u64,
    }

    impl PathSim {
        fn push(&mut self, t: u64, kind: u8, p: Vec<u8>) {
            self.seq += 1;
            self.ev.push(std::cmp::Reverse((t, self.seq, kind, p)));
        }

        /// A send opportunity at `t`, then the next wake: false when the
        /// sender gave up.
        fn opportunity(&mut self, t: u64) -> bool {
            let (out, e) = pump(&mut self.tx, t);
            for p in out {
                let start = t.max(self.link_free);
                self.link_free = start + (p.len() + DATA_OVERHEAD + 28) as u64 * 8_000_000 / PATH_BPS;
                let at = self.fwd.deliver(self.link_free + self.rtt / 2);
                self.push(at, TO_RX, p);
            }
            if matches!(e, Some(TxEvent::GaveUp(_))) {
                return false;
            }
            if let Some(due) = self.tx.next_due(t) {
                let next = (t + 1_000).max(due.min(t + 20_000));
                if next < self.wake_at || self.wake_at <= t {
                    self.wake_at = next;
                    self.push(next, WAKE, Vec::new());
                }
            }
            true
        }
    }

    /// Sends `size` bytes at 8 Mbit/s with the window thresholds `thr`
    /// over a path: a FIFO bottleneck of [`PATH_BPS`], then half the RTT
    /// plus a [`Wander`] of `wander` us; acks take half the RTT plus their
    /// own wander. The receiver ticks every 20 ms; the sender wakes on
    /// each ack and at its next due time (1 to 20 ms later). Returns the
    /// time the last ack came (None: given up) and the sender.
    fn run_path(size: usize, rtt: u64, wander: u64, seed: u64, thr: fn(u64) -> (u64, u64)) -> (Option<u64>, Tx) {
        let mut sim = PathSim {
            tx: Tx::new(1232, 8_000_000, 0).with_thresholds(thr),
            rx: Rx::default(),
            rtt,
            fwd: Wander::new(seed, wander),
            rev: Wander::new(seed + 1000, wander),
            ev: std::collections::BinaryHeap::new(),
            seq: 0,
            link_free: 0,
            wake_at: 0,
        };
        sim.tx.start(&[Item::Png(vec![9; size])], 0).unwrap();
        sim.push(0, WAKE, Vec::new());
        sim.push(20_000, RX_TICK, Vec::new());
        while let Some(std::cmp::Reverse((t, _, kind, p))) = sim.ev.pop() {
            assert!(t < 600_000_000, "still running after 600 s");
            match kind {
                TO_RX => {
                    if let Some(a) = sim.rx.on_chunk(&chunk_of(&p)).ack {
                        let at = sim.rev.deliver(t + rtt / 2);
                        sim.push(at, TO_TX, wire::clip_ack(&a).to_vec());
                    }
                }
                RX_TICK => {
                    if let Some(a) = sim.rx.tick() {
                        let at = sim.rev.deliver(t + rtt / 2);
                        sim.push(at, TO_TX, wire::clip_ack(&a).to_vec());
                    }
                    if sim.tx.busy() {
                        sim.push(t + 20_000, RX_TICK, Vec::new());
                    }
                }
                TO_TX => {
                    sim.tx.on_ack(&ack_of(&p), t);
                    if !sim.tx.busy() {
                        return (Some(t), sim.tx);
                    }
                    if !sim.opportunity(t) {
                        return (None, sim.tx);
                    }
                }
                _ => {
                    if t == sim.wake_at && !sim.opportunity(t) {
                        return (None, sim.tx);
                    }
                }
            }
        }
        (None, sim.tx)
    }

    #[test]
    fn a_transfer_completes_over_a_path_at_10_30_and_100_ms() {
        for rtt in [10_000, 30_000, 100_000] {
            let (end, tx) = run_path(1 << 20, rtt, 0, 1, thresholds);
            let end = end.expect("completed");
            assert_eq!(tx.totals.resent, 0, "{rtt}");
            assert_eq!(tx.listed.len(), 1, "{rtt}");
            let t = tx.listed[0];
            assert_eq!(t.us, end);
            assert!(t.rtt.unwrap().0 as u64 >= rtt, "{rtt}: {t}");
            println!("rtt {} ms, no jitter: {t}", rtt / 1000);
        }
        // Under a wandering delay, it completes too.
        let (end, tx) = run_path(1 << 20, 100_000, 30_000, 1, thresholds);
        assert!(end.is_some());
        println!("rtt 100 ms, wander 30 ms: {}", tx.listed[0]);
    }

    #[test]
    fn the_thresholds_follow_the_smallest_rtt_and_never_go_under_10_and_20_ms() {
        assert_eq!(thresholds(0), (GROW_BELOW_US, HALVE_ABOVE_US));
        assert_eq!(thresholds(5_000), (10_000, 20_000));
        assert_eq!(thresholds(12_500), (10_000, 20_000));
        assert_eq!(thresholds(30_000), (12_000, 24_000));
        assert_eq!(thresholds(50_000), (20_000, 40_000));
        assert_eq!(thresholds(75_000), (30_000, 60_000));
        assert_eq!(thresholds(100_000), (30_000, 60_000));
        assert_eq!(thresholds(u64::MAX), (30_000, 60_000));
    }

    #[test]
    fn rtt_scaled_thresholds_match_the_old_ones_on_a_steady_path_and_win_under_wander() {
        let old: fn(u64) -> (u64, u64) = |_| (GROW_BELOW_US, HALVE_ABOVE_US);
        let size = 1 << 20;
        let row = |rtt: u64, wander: u64, seed: u64| {
            let (a, ta) = run_path(size, rtt, wander, seed, old);
            let (b, tb) = run_path(size, rtt, wander, seed, thresholds);
            let (a, b) = (a.expect("old completed"), b.expect("new completed"));
            println!(
                "rtt {} ms, wander {} ms, seed {seed}: old {} ms ({}), new {} ms ({})",
                rtt / 1000,
                wander / 1000,
                a / 1000,
                ta.listed[0],
                b / 1000,
                tb.listed[0]
            );
            (a, b, ta.listed[0], tb.listed[0])
        };
        // A steady 10 ms path: the same thresholds, so the same run.
        let (a, b, ta, tb) = row(10_000, 0, 1);
        assert_eq!((a, ta), (b, tb));
        // Steady 30 and 100 ms paths: never slower.
        for rtt in [30_000, 100_000] {
            let (a, b, _, _) = row(rtt, 0, 1);
            assert!(b <= a, "rtt {rtt}: old {a} us, new {b} us");
        }
        // A 100 ms path whose delay wanders over 30 ms: faster, and halved
        // less often.
        for seed in 1..=3 {
            let (a, b, ta, tb) = row(100_000, 30_000, seed);
            assert!(b < a, "seed {seed}: old {a} us, new {b} us");
            assert!(tb.halvings <= ta.halvings, "seed {seed}: {ta} / {tb}");
        }
    }

    /// Chunk `j` of `payload` as transfer `id` sends it, 1192 bytes a chunk.
    fn part_of(id: u32, payload: &[u8], j: usize) -> ClipChunk<'_> {
        let c = 1192;
        let data = &payload[j * c..((j + 1) * c).min(payload.len())];
        ClipChunk { id, index: j as u32, total: payload.len() as u32, chunk_size: c as u16, data }
    }

    #[test]
    fn the_time_left_of_a_copy_coming_in_is_estimated_at_most_at_the_pace() {
        use std::sync::atomic::Ordering::Relaxed;
        let rec = Arc::new(Rec::default());
        let mut share = Share::start(rec.clone(), 1232, CLIENT_RATE_BPS, 0);
        let pace = CLIENT_RATE_BPS;
        let mut sink = |_: &[u8]| {};
        assert_eq!(share.incoming(0, pace), None);
        let big = encode(&[Item::Png(vec![6; 2_000_000])]);
        let total = big.len() as u64;
        // One chunk here: the pace.
        share.on_chunk(&part_of(1, &big, 0), 1_000_000, &mut sink);
        let left = total - 1192;
        assert_eq!(share.incoming(1_000_000, pace), Some(Incoming { id: 1, left, est_us: left * 8_000_000 / pace }));
        // The second 100 us later: the pace, and over a second left (the
        // host does not hold a paste then).
        share.on_chunk(&part_of(1, &big, 1), 1_000_100, &mut sink);
        let left = total - 2 * 1192;
        let est = share.incoming(1_000_100, pace).unwrap();
        assert_eq!(est, Incoming { id: 1, left, est_us: left * 8_000_000 / pace });
        assert!(est.est_us > 1_000_000, "{est:?}");
        // 100 ms in, slower than the pace, but two chunks since the first
        // are too few bytes to go by: still the pace.
        share.on_chunk(&part_of(1, &big, 2), 1_100_000, &mut sink);
        let left = total - 3 * 1192;
        assert_eq!(share.incoming(1_100_000, pace), Some(Incoming { id: 1, left, est_us: left * 8_000_000 / pace }));
        // 200 ms in, 14 chunks since the first: the rate seen since then.
        for j in 3..15 {
            share.on_chunk(&part_of(1, &big, j), 1_200_000, &mut sink);
        }
        let left = total - 15 * 1192;
        let seen = 14 * 1192 * 8_000_000 / 200_000;
        assert_eq!(seen, 667_520);
        assert_eq!(share.incoming(1_200_000, pace), Some(Incoming { id: 1, left, est_us: left * 8_000_000 / seen }));
        // Faster than the pace since the first chunk: the pace.
        for j in 15..200 {
            share.on_chunk(&part_of(1, &big, j), 1_210_000, &mut sink);
        }
        let left = total - 200 * 1192;
        assert!(199 * 1192 * 8_000_000 / 210_000 > pace);
        assert_eq!(share.incoming(1_210_000, pace), Some(Incoming { id: 1, left, est_us: left * 8_000_000 / pace }));
        // A newer copy, complete but not on the clipboard yet: nothing left
        // to come, still incoming.
        rec.unsettled.store(true, Relaxed);
        let small = encode(&[Item::Text("x".repeat(3000))]);
        for j in 0..3 {
            share.on_chunk(&part_of(2, &small, j), 1_300_000, &mut sink);
        }
        assert_eq!(share.incoming(1_300_000, pace), Some(Incoming { id: 2, left: 0, est_us: 0 }));
        rec.unsettled.store(false, Relaxed);
        assert_eq!(share.incoming(1_300_000, pace), None);
        // A damaged one: nothing to wait for.
        rec.unsettled.store(true, Relaxed);
        let bad = vec![0xee; small.len()];
        for j in 0..3 {
            share.on_chunk(&part_of(3, &bad, j), 1_400_000, &mut sink);
        }
        assert_eq!(share.incoming(1_400_000, pace), None);
    }

    #[test]
    fn a_stall_early_in_a_small_copy_still_holds() {
        // A 128 KiB copy, four chunks in, then nothing for a while: the
        // few bytes seen say nothing about the path, so the estimate stays
        // at the pace, under a second (the host holds the paste). The rate
        // seen since the first chunk would put it past a second each time.
        let mut share = Share::start(Arc::new(Rec::default()), 1232, CLIENT_RATE_BPS, 0);
        let pace = CLIENT_RATE_BPS;
        let mut sink = |_: &[u8]| {};
        let copy = encode(&[Item::Png(vec![7; 128 * 1024])]);
        let t0 = 1_000_000;
        share.on_chunk(&part_of(1, &copy, 0), t0, &mut sink);
        for j in 1..4 {
            share.on_chunk(&part_of(1, &copy, j), t0 + 2_000, &mut sink);
        }
        let left = copy.len() as u64 - 4 * 1192;
        for after in [50_000, 150_000, 500_000] {
            let est = share.incoming(t0 + after, pace).unwrap();
            assert_eq!(est, Incoming { id: 1, left, est_us: left * 8_000_000 / pace }, "{after} us");
            assert!(est.est_us <= PASTE_HOLD_US, "{after} us: {est:?}");
            let seen = 3 * 1192 * 8_000_000 / after;
            assert!(left * 8_000_000 / seen > PASTE_HOLD_US, "{after} us");
        }
    }

    #[test]
    fn sixteen_kib_in_before_100_ms_still_goes_by_the_pace() {
        // The time floor on its own: 14 chunks since the first (16688
        // bytes, past the byte floor) 50 ms in. The rate seen then is under
        // the pace, but the estimate stays at the pace until 100 ms have
        // passed since the first chunk.
        let mut share = Share::start(Arc::new(Rec::default()), 1232, CLIENT_RATE_BPS, 0);
        let pace = CLIENT_RATE_BPS;
        let mut sink = |_: &[u8]| {};
        let copy = encode(&[Item::Png(vec![5; 2_000_000])]);
        let t0 = 1_000_000;
        share.on_chunk(&part_of(1, &copy, 0), t0, &mut sink);
        for j in 1..15 {
            share.on_chunk(&part_of(1, &copy, j), t0 + 50_000, &mut sink);
        }
        assert!(14 * 1192 >= SEEN_RATE_AFTER_BYTES);
        let left = copy.len() as u64 - 15 * 1192;
        for after in [50_000, SEEN_RATE_AFTER_US - 1] {
            assert!(14 * 1192 * 8_000_000 / after < pace, "{after} us");
            assert_eq!(share.incoming(t0 + after, pace), Some(Incoming { id: 1, left, est_us: left * 8_000_000 / pace }), "{after} us");
        }
        // At 100 ms, the rate seen since the first chunk.
        let seen = 14 * 1192 * 8_000_000 / SEEN_RATE_AFTER_US;
        assert_eq!(seen, 1_335_040);
        assert_eq!(share.incoming(t0 + SEEN_RATE_AFTER_US, pace), Some(Incoming { id: 1, left, est_us: left * 8_000_000 / seen }));
    }

    #[test]
    fn a_slow_path_seen_over_a_long_span_still_skips() {
        // A 512 KiB copy coming at 1 Mbit/s, a chunk every 9536 us. At the
        // pace it would be in within a second; seen over 500 ms and 52
        // chunks, it cannot be (the host does not hold the paste).
        let mut share = Share::start(Arc::new(Rec::default()), 1232, CLIENT_RATE_BPS, 0);
        let pace = CLIENT_RATE_BPS;
        let mut sink = |_: &[u8]| {};
        let copy = encode(&[Item::Png(vec![8; 512 * 1024])]);
        let t0 = 1_000_000;
        for j in 0..53 {
            share.on_chunk(&part_of(1, &copy, j), t0 + j as u64 * 9_536, &mut sink);
        }
        let left = copy.len() as u64 - 53 * 1192;
        let seen = 52 * 1192 * 8_000_000 / 500_000;
        assert_eq!(seen, 991_744);
        let est = share.incoming(t0 + 500_000, pace).unwrap();
        assert_eq!(est, Incoming { id: 1, left, est_us: left * 8_000_000 / seen });
        assert!(est.est_us > PASTE_HOLD_US, "{est:?}");
        assert!(left * 8_000_000 / pace <= PASTE_HOLD_US);
    }

    #[test]
    fn a_copy_whose_chunks_stopped_coming_is_not_waited_for() {
        let mut share = Share::start(Arc::new(Rec::default()), 1232, CLIENT_RATE_BPS, 0);
        let pace = CLIENT_RATE_BPS;
        let mut sink = |_: &[u8]| {};
        let copy = encode(&[Item::Png(vec![9; 128 * 1024])]);
        let t0 = 1_000_000;
        for j in 0..4 {
            share.on_chunk(&part_of(2, &copy, j), t0, &mut sink);
        }
        // Up to a second after its last chunk it is waited for; past that
        // the sender may have stopped, and a paste waits for nothing.
        assert!(share.incoming(t0 + PASTE_HOLD_US, pace).is_some());
        assert_eq!(share.incoming(t0 + PASTE_HOLD_US + 1, pace), None);
        // A new chunk: waited for again.
        let t1 = t0 + 1_500_000;
        share.on_chunk(&part_of(2, &copy, 4), t1, &mut sink);
        let left = copy.len() as u64 - 5 * 1192;
        assert_eq!(share.incoming(t1, pace), Some(Incoming { id: 2, left, est_us: left * 8_000_000 / pace }));
        // A chunk already here, an older copy's or a malformed one is no
        // sign of life.
        share.on_chunk(&part_of(2, &copy, 4), t1 + 900_000, &mut sink);
        share.on_chunk(&part_of(1, &copy, 5), t1 + 900_000, &mut sink);
        let mut cut = part_of(2, &copy, 5);
        cut.data = &cut.data[..100];
        share.on_chunk(&cut, t1 + 900_000, &mut sink);
        assert!(share.incoming(t1 + PASTE_HOLD_US, pace).is_some());
        assert_eq!(share.incoming(t1 + PASTE_HOLD_US + 1, pace), None);
    }

    #[test]
    fn a_copy_never_written_is_waited_for_a_second_at_most() {
        // A backend whose write failed and that never says settled: a
        // paste waits for the copy only within a second of its arrival.
        use std::sync::atomic::Ordering::Relaxed;
        let rec = Arc::new(Rec::default());
        rec.unsettled.store(true, Relaxed);
        let mut share = Share::start(rec.clone(), 1232, CLIENT_RATE_BPS, 0);
        let pace = CLIENT_RATE_BPS;
        let mut sink = |_: &[u8]| {};
        let small = encode(&[Item::Text("y".repeat(3000))]);
        let t0 = 2_000_000;
        for j in 0..3 {
            share.on_chunk(&part_of(1, &small, j), t0, &mut sink);
        }
        let unwritten = Some(Incoming { id: 1, left: 0, est_us: 0 });
        assert_eq!(share.incoming(t0, pace), unwritten);
        assert_eq!(share.incoming(t0 + PASTE_HOLD_US, pace), unwritten);
        assert_eq!(share.incoming(t0 + PASTE_HOLD_US + 1, pace), None);
        // A chunk of it sent again (the sender missed the ack) does not
        // make it new.
        share.on_chunk(&part_of(1, &small, 2), t0 + 900_000, &mut sink);
        assert_eq!(share.incoming(t0 + PASTE_HOLD_US + 1, pace), None);
        // The next copy gets its own second.
        let t1 = t0 + 5_000_000;
        for j in 0..3 {
            share.on_chunk(&part_of(2, &small, j), t1, &mut sink);
        }
        assert_eq!(share.incoming(t1 + PASTE_HOLD_US, pace), Some(Incoming { id: 2, left: 0, est_us: 0 }));
        assert_eq!(share.incoming(t1 + PASTE_HOLD_US + 1, pace), None);
    }

    /// A backend that hands out one queued copy and counts the calls.
    #[derive(Default)]
    struct Rec {
        copy: Mutex<Option<Vec<Item>>>,
        undelivered: std::sync::atomic::AtomicU32,
        unsettled: std::sync::atomic::AtomicBool,
    }

    impl Backend for Rec {
        fn activate(&self) {}
        fn take_copy(&self) -> Option<Vec<Item>> {
            self.copy.lock().unwrap().take()
        }
        fn apply(&self, _: Vec<Item>) {}
        fn undelivered(&self) {
            self.undelivered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        fn settled(&self) -> bool {
            !self.unsettled.load(std::sync::atomic::Ordering::Relaxed)
        }
        fn deactivate(&self) {}
    }

    impl Rec {
        fn with(items: Vec<Item>) -> Arc<Rec> {
            let r = Arc::new(Rec::default());
            *r.copy.lock().unwrap() = Some(items);
            r
        }
        fn count(&self) -> u32 {
            self.undelivered.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    #[test]
    fn a_copy_cut_off_or_given_up_is_named_undelivered_once() {
        let items = || vec![Item::Png(vec![3; 20_000])];
        // The session ends mid-transfer: named once, at the end.
        let rec = Rec::with(items());
        let mut share = Share::start(rec.clone(), 1232, 1_000_000_000, 0);
        share.poll(0, &mut |_: &[u8]| {});
        assert_eq!(rec.count(), 0);
        drop(share);
        assert_eq!(rec.count(), 1);
        // Delivered in full: never named.
        let rec = Rec::with(items());
        let mut share = Share::start(rec.clone(), 1232, 1_000_000_000, 0);
        let mut rx = Rx::default();
        let mut now = 0;
        loop {
            let mut out = Vec::new();
            share.poll(now, &mut |p: &[u8]| out.push(p.to_vec()));
            if out.is_empty() && share.next_due(now).is_none() {
                break;
            }
            for p in out {
                if let Some(a) = rx.on_chunk(&chunk_of(&p)).ack {
                    share.on_ack(&a, now, &mut |_: &[u8]| {});
                }
            }
            if let Some(a) = rx.tick() {
                share.on_ack(&a, now, &mut |_: &[u8]| {});
            }
            now += 1_000;
            assert!(now < 10_000_000);
        }
        assert_eq!(rx.totals.received, 1);
        drop(share);
        assert_eq!(rec.count(), 0);
        // Never acked: named when the sender gives up, not again at the end.
        let rec = Rec::with(items());
        let mut share = Share::start(rec.clone(), 1232, 1_000_000_000, 0);
        let mut now = 0;
        while now <= GIVE_UP_US + 1_000_000 {
            share.poll(now, &mut |_: &[u8]| {});
            now += 20_000;
        }
        assert_eq!(share.next_due(now), None, "gave up");
        assert_eq!(rec.count(), 1);
        drop(share);
        assert_eq!(rec.count(), 1);
    }

    #[test]
    fn file_seam_offers_a_cut_off_copy_again_only_while_it_is_the_latest() {
        let dir = std::env::temp_dir().join(format!("hyperspace-clip-redo-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let copy = |text: &str, seq: u32| {
            fs::write(dir.join("text"), text).unwrap();
            fs::write(dir.join("seq"), seq.to_string()).unwrap();
        };
        let item = |text: &str| Some(vec![Item::Text(text.into())]);
        let later = |b: &FileClipboard| {
            std::thread::sleep(FILE_POLL);
            b.take_copy()
        };
        let session = |b: &FileClipboard| {
            b.deactivate();
            b.activate();
        };
        copy("abc", 1);

        // The client: a cut-off copy still on the pasteboard goes again, once.
        let client = FileClipboard::new(dir.clone(), true);
        client.activate();
        assert_eq!(client.take_copy(), item("abc"));
        client.undelivered();
        session(&client);
        assert_eq!(client.take_copy(), item("abc"));
        assert_eq!(later(&client), None, "once");
        // Delivered that time: nothing at the next session.
        session(&client);
        assert_eq!(client.take_copy(), None);
        // A newer copy made in the gap: that one goes (it is pending), and
        // the cut-off one never.
        copy("def", 2);
        assert_eq!(later(&client), item("def"));
        client.undelivered();
        client.deactivate();
        copy("ghi", 3);
        client.activate();
        assert_eq!(client.take_copy(), item("ghi"));
        assert_eq!(later(&client), None);
        // Something received after the take replaced it: not offered again.
        copy("jkl", 4);
        assert_eq!(later(&client), item("jkl"));
        client.apply(vec![Item::Text("in".into())]);
        client.undelivered();
        session(&client);
        assert_eq!(client.take_copy(), None);
        // Named undelivered in a later session without a take there: no.
        client.undelivered();
        session(&client);
        assert_eq!(client.take_copy(), None);

        // The host: a cut-off copy still on the clipboard goes again, once.
        copy("mno", 10);
        let host = FileClipboard::new(dir.clone(), false);
        host.activate();
        assert_eq!(host.take_copy(), None, "there at the start");
        copy("pqr", 11);
        assert_eq!(later(&host), item("pqr"));
        host.undelivered();
        session(&host);
        assert_eq!(host.take_copy(), item("pqr"));
        assert_eq!(later(&host), None, "once");
        // A copy made on the PC in the gap is content present at the start
        // of the next session: neither it nor the cut-off one is sent.
        copy("stu", 12);
        assert_eq!(later(&host), item("stu"));
        host.undelivered();
        host.deactivate();
        copy("vwx", 13);
        host.activate();
        assert_eq!(host.take_copy(), None);
        assert_eq!(later(&host), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn arrival_follows_a_transfer_until_it_ends() {
        let mut rx = Rx::default();
        assert_eq!(rx.arriving(), None);
        let enc = encode(&[Item::Png(vec![4; 1500])]);
        fn part(id: u32, index: u32, data: &[u8]) -> ClipChunk<'_> {
            ClipChunk { id, index, total: 1500 + ITEM_HEADER as u32, chunk_size: 600, data }
        }
        rx.on_chunk(&part(3, 0, &enc[..600]));
        assert_eq!(rx.arriving(), Some(3));
        assert_eq!(rx.arrival(3), Arrival::Arriving);
        rx.on_chunk(&part(3, 1, &enc[600..1200]));
        let step = rx.on_chunk(&part(3, 2, &enc[1200..]));
        assert!(step.items.is_some());
        assert_eq!(rx.arriving(), None);
        assert_eq!(rx.arrival(3), Arrival::Arrived);
        // A newer one starts (the last one still arrived), then one newer
        // still replaces it.
        rx.on_chunk(&part(4, 0, &enc[..600]));
        assert_eq!(rx.arrival(3), Arrival::Arrived);
        assert_eq!(rx.arrival(4), Arrival::Arriving);
        rx.on_chunk(&part(5, 1, &enc[600..1200]));
        assert_eq!(rx.arriving(), Some(5));
        assert_eq!(rx.arrival(4), Arrival::Replaced);
        // Damaged on completion.
        let bad = vec![0xee; enc.len()];
        rx.on_chunk(&part(6, 0, &bad[..600]));
        rx.on_chunk(&part(6, 1, &bad[600..1200]));
        let step = rx.on_chunk(&part(6, 2, &bad[1200..]));
        assert_eq!(step.damaged, Some(enc.len()));
        assert_eq!(rx.arrival(6), Arrival::Damaged);
        assert_eq!(rx.arrival(5), Arrival::Replaced);
        // The default backend has nothing left to write.
        struct Nop;
        impl Backend for Nop {
            fn activate(&self) {}
            fn take_copy(&self) -> Option<Vec<Item>> {
                None
            }
            fn apply(&self, _: Vec<Item>) {}
            fn deactivate(&self) {}
        }
        assert!(Nop.settled());
    }
}
