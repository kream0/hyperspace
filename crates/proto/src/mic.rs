//! Microphone audio, client to host: the sender's side, shared so a client
//! never writes MIC packets by hand.
//!
//! The client sends MIC packets only in a session whose HELLO offered
//! [`feature::MIC`] and whose WELCOME granted it. Each packet is
//! [`MIC_HEADER_LEN`] bytes of header (type, start u32, format u8, flags
//! u8) and then [`mic_format::PCM16`] samples: signed 16-bit
//! little-endian, mono, 48 kHz. It is sealed like every other packet.
//!
//! `start` counts samples, not packets: it is the position in the stream of
//! the packet's first sample. The receiver places every packet exactly,
//! whatever its size, and measures a loss in samples. A burst (the
//! microphone switched on, then off) ends with a packet flagged
//! [`LAST`]; the next burst goes on from the position the last
//! one reached. LAST is sent only when the user switches the microphone
//! off, as the session ends, or after a failed capture restart: never at a
//! pause in speech, which is sent as the silence it is.
//!
//! [`feature::MIC`]: crate::wire::feature::MIC
//! [`LAST`]: crate::wire::mic_flag::LAST

use std::collections::VecDeque;

use crate::secure::DATA_OVERHEAD;
use crate::wire::{self, mic_format, MAX_DATAGRAM, MIC_HEADER_LEN, MIN_DATAGRAM};

/// Samples per second of [`mic_format::PCM16`].
pub const SAMPLE_RATE: u32 = 48_000;
/// The most samples one packet carries: 10 ms. A larger datagram does not
/// make packets longer, since each one waits until it is full.
pub const MAX_PACKET_SAMPLES: usize = 480;

/// Samples per packet for a session datagram of `datagram` bytes: as many
/// as fit once sealed, up to [`MAX_PACKET_SAMPLES`]. 272 (5.7 ms) at the
/// 576-byte minimum, 480 from 992 bytes up.
pub fn samples_for(datagram: usize) -> usize {
    let room = datagram.clamp(MIN_DATAGRAM, MAX_DATAGRAM) - DATA_OVERHEAD - MIC_HEADER_LEN;
    (room / 2).min(MAX_PACKET_SAMPLES)
}

/// One sample from a float in -1.0..=1.0; louder is clipped, NaN is 0.
pub fn sample_from_f32(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16
}

/// Cuts captured samples into MIC packets for one session.
///
/// Feed it mono 48 kHz samples as they are captured with [`Cutter::push`]
/// (or [`Cutter::push_f32`]); it hands every full packet to `send`, to be
/// sealed and sent. A packet waits until it is full, so it adds at most
/// one packet (10 ms) of delay. When the microphone is switched off, call
/// [`Cutter::end`]: it sends what is held, the final packet flagged LAST.
pub struct Cutter {
    per_packet: usize,
    /// Position of the first held sample (of the next packet).
    next: u32,
    held: Vec<i16>,
    buf: Vec<u8>,
}

impl Cutter {
    /// `datagram` is the session datagram: on the client, the WELCOME's
    /// chunk plus [`DATA_OVERHEAD`] plus [`crate::wire::FRAG_HEADER_LEN`].
    pub fn new(datagram: usize) -> Cutter {
        let per_packet = samples_for(datagram);
        Cutter {
            per_packet,
            next: 0,
            held: Vec::with_capacity(per_packet),
            buf: Vec::with_capacity(MIC_HEADER_LEN + 2 * per_packet),
        }
    }

    pub fn samples_per_packet(&self) -> usize {
        self.per_packet
    }

    /// Position of the next sample pushed: the count of samples sent and
    /// held so far, wrapping at 2^32.
    pub fn position(&self) -> u32 {
        self.next.wrapping_add(self.held.len() as u32)
    }

    /// Samples held, waiting for their packet to fill.
    pub fn held(&self) -> usize {
        self.held.len()
    }

    pub fn push(&mut self, samples: &[i16], send: &mut dyn FnMut(&[u8])) {
        let mut rest = samples;
        while !rest.is_empty() {
            let take = (self.per_packet - self.held.len()).min(rest.len());
            self.held.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.held.len() == self.per_packet {
                self.flush(false, send);
            }
        }
    }

    /// [`Cutter::push`] for float samples in -1.0..=1.0.
    pub fn push_f32(&mut self, samples: &[f32], send: &mut dyn FnMut(&[u8])) {
        let mut tmp = [0i16; MAX_PACKET_SAMPLES];
        for part in samples.chunks(MAX_PACKET_SAMPLES) {
            for (d, &s) in tmp.iter_mut().zip(part) {
                *d = sample_from_f32(s);
            }
            self.push(&tmp[..part.len()], send);
        }
    }

    /// End the burst: send the held samples in a packet flagged LAST (with
    /// no samples when none are held).
    pub fn end(&mut self, send: &mut dyn FnMut(&[u8])) {
        self.flush(true, send);
    }

    fn flush(&mut self, last: bool, send: &mut dyn FnMut(&[u8])) {
        wire::mic_header(&mut self.buf, self.next, mic_format::PCM16, last);
        for s in &self.held {
            self.buf.extend_from_slice(&s.to_le_bytes());
        }
        send(&self.buf);
        self.next = self.next.wrapping_add(self.held.len() as u32);
        self.held.clear();
    }
}

/// Samples held before a burst starts playing: 40 ms.
pub const JITTER_TARGET: usize = 1920;
/// The most samples held, received or awaited: 100 ms. Older ones are
/// dropped to stay this close to the sender.
pub const JITTER_CAP: usize = 4800;
/// Burst ends remembered at once; more only come from a sender gone wrong.
const MAX_ENDS: usize = 16;

/// `a - b` for stream positions, which wrap at 2^32.
fn diff(a: u32, b: u32) -> i64 {
    a.wrapping_sub(b) as i32 as i64
}

/// What a [`Jitter`] has seen, counted from its start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JitterCounts {
    /// MIC packets received.
    pub packets: u64,
    /// Packets (whole or in part) that came after their place had played
    /// or their burst had ended; their late samples are dropped.
    pub late: u64,
    /// Runs of missing samples played as silence.
    pub gaps: u64,
    /// Missing samples played as silence.
    pub gap_samples: u64,
    /// Times playback ran out of samples before its burst ended.
    pub underruns: u64,
    /// Received samples dropped unplayed, to keep at most the cap held or
    /// when a burst is cut short.
    pub dropped: u64,
    /// Received samples played.
    pub played: u64,
}

impl JitterCounts {
    /// The counts since `earlier`, taken from the same jitter.
    pub fn since(&self, earlier: &JitterCounts) -> JitterCounts {
        JitterCounts {
            packets: self.packets - earlier.packets,
            late: self.late - earlier.late,
            gaps: self.gaps - earlier.gaps,
            gap_samples: self.gap_samples - earlier.gap_samples,
            underruns: self.underruns - earlier.underruns,
            dropped: self.dropped - earlier.dropped,
            played: self.played - earlier.played,
        }
    }
}

/// Loudness of the samples played: the only thing about the sound that is
/// ever reported.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Level {
    peak: u16,
    sum_sq: f64,
    n: u64,
}

impl Level {
    pub fn add(&mut self, s: i16) {
        self.peak = self.peak.max(s.unsigned_abs());
        self.sum_sq += f64::from(s) * f64::from(s);
        self.n += 1;
    }

    pub fn samples(&self) -> u64 {
        self.n
    }

    /// Mean loudness in dB below full scale (a full-scale square wave is
    /// 0); None for no samples, -120 for silence.
    pub fn rms_dbfs(&self) -> Option<f64> {
        (self.n > 0).then(|| dbfs((self.sum_sq / self.n as f64).sqrt()))
    }

    /// Loudest sample in dB below full scale; None for no samples.
    pub fn peak_dbfs(&self) -> Option<f64> {
        (self.n > 0).then(|| dbfs(f64::from(self.peak)))
    }
}

fn dbfs(x: f64) -> f64 {
    (20.0 * (x / f64::from(i16::MAX)).log10()).max(-120.0)
}

impl std::fmt::Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.rms_dbfs(), self.peak_dbfs()) {
            (Some(rms), Some(peak)) => write!(f, "level {rms:.1} dBFS, peak {peak:.1} dBFS"),
            _ => f.write_str("nothing played"),
        }
    }
}

/// The receiver's side: holds MIC packets until they are due and hands the
/// samples out as the sound card asks for them.
///
/// Every packet is placed by its position, whatever order packets come
/// in. A burst starts playing once [`JITTER_TARGET`] samples are held (or
/// its end has come); a missing packet plays as silence in its place; a
/// packet whose place has already played is dropped; at most
/// [`JITTER_CAP`] samples are held. The jitter keeps no clock: playback
/// moves only as [`Jitter::pull`] takes samples.
pub struct Jitter {
    target: usize,
    cap: usize,
    /// Samples from `head` on; None for one not received.
    buf: VecDeque<Option<i16>>,
    /// Position of `buf[0]`: the next sample to play.
    head: u32,
    /// A burst is under way: something received since the last one ended.
    active: bool,
    /// Handing out samples; else holding them until there are enough.
    playing: bool,
    /// The burst has moved `head`: nothing goes before it any more.
    moved: bool,
    /// End positions of bursts whose LAST packet has come, oldest first.
    ends: VecDeque<u32>,
    /// Where the previous burst ended: anything before belongs to it.
    floor: Option<u32>,
    in_gap: bool,
    counts: JitterCounts,
    level: Level,
}

impl Default for Jitter {
    fn default() -> Self {
        Jitter::new()
    }
}

impl Jitter {
    pub fn new() -> Jitter {
        Jitter::with_sizes(JITTER_TARGET, JITTER_CAP)
    }

    /// A jitter that starts playing at `target` samples and holds at most
    /// `cap` (at least `target`).
    pub fn with_sizes(target: usize, cap: usize) -> Jitter {
        Jitter {
            target,
            cap: cap.max(target).max(1),
            buf: VecDeque::with_capacity(cap),
            head: 0,
            active: false,
            playing: false,
            moved: false,
            ends: VecDeque::new(),
            floor: None,
            in_gap: false,
            counts: JitterCounts::default(),
            level: Level::default(),
        }
    }

    pub fn counts(&self) -> JitterCounts {
        self.counts
    }

    /// The level of the samples played since the last call.
    pub fn take_level(&mut self) -> Level {
        std::mem::take(&mut self.level)
    }

    /// A burst is under way.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Samples held, received or awaited.
    pub fn held(&self) -> usize {
        self.buf.len()
    }

    /// One MIC packet: its first sample's position, its samples, its LAST
    /// flag.
    pub fn push(&mut self, start: u32, samples: &[i16], last: bool) {
        self.counts.packets += 1;
        let end = start.wrapping_add(samples.len() as u32);
        let (mut start, mut samples) = (start, samples);
        // Nothing goes before what has played, nor into a burst that ended.
        let lo = if self.active && self.moved { Some(self.head) } else { self.floor };
        if let Some(lo) = lo {
            let behind = diff(lo, start);
            if behind > 0 {
                if behind as usize >= samples.len() {
                    if !samples.is_empty() {
                        self.counts.late += 1;
                    }
                    // The burst's own end, after its place played: it ends now.
                    let older = self.floor.is_some_and(|f| diff(end, f) <= 0);
                    if last && self.active && self.moved && !older {
                        self.add_end(self.head);
                    }
                    return;
                }
                self.counts.late += 1;
                samples = &samples[behind as usize..];
                start = lo;
            }
        }
        if !self.active {
            if samples.is_empty() {
                // A burst with nothing in it.
                if last {
                    self.floor = Some(start);
                }
                return;
            }
            self.active = true;
            self.playing = false;
            self.moved = false;
            self.head = start;
        }
        // Before head: only while the burst waits to play (else trimmed above).
        let back = diff(self.head, start);
        if back > 0 {
            if back as usize + self.buf.len() > self.cap {
                self.counts.late += 1;
                return;
            }
            for _ in 0..back {
                self.buf.push_front(None);
            }
            self.head = start;
        }
        let need = diff(start, self.head) as usize + samples.len();
        if need > self.cap {
            // Drop the oldest, then any silence the newest would play after.
            let excess = need - self.cap;
            let n = excess.min(self.buf.len());
            self.counts.dropped += self.buf.drain(..n).filter(Option::is_some).count() as u64;
            self.head = self.head.wrapping_add(excess as u32);
            self.moved = true;
            let cut = diff(self.head, start);
            if cut > 0 {
                self.counts.dropped += cut as u64;
                samples = &samples[cut as usize..];
                start = self.head;
            }
        }
        let off = diff(start, self.head) as usize;
        if self.buf.len() < off + samples.len() {
            self.buf.resize(off + samples.len(), None);
        }
        for (slot, &s) in self.buf.range_mut(off..).zip(samples) {
            *slot = Some(s);
        }
        if need > self.cap {
            while let Some(None) = self.buf.front() {
                self.buf.pop_front();
                self.head = self.head.wrapping_add(1);
            }
        }
        if last {
            self.add_end(end);
        }
        if !self.playing && (self.buf.len() >= self.target || !self.ends.is_empty()) {
            self.playing = true;
        }
    }

    fn add_end(&mut self, end: u32) {
        // One behind head ends the burst at once.
        let end = if diff(end, self.head) < 0 { self.head } else { end };
        if self.ends.back() == Some(&end) {
            return;
        }
        if self.ends.len() == MAX_ENDS {
            self.ends.pop_front();
        }
        // Placing the LAST packet has made `buf` reach `end`, its last
        // packets missing or not.
        self.ends.push_back(end);
    }

    /// Fill `out` with the samples due, silence where there are none.
    /// Returns true when a burst ended (its last sample played) in this
    /// call.
    pub fn pull(&mut self, out: &mut [i16]) -> bool {
        let mut i = 0;
        let mut ended = false;
        while self.active {
            if let Some(&end) = self.ends.front() {
                if diff(end, self.head) <= 0 {
                    self.ends.pop_front();
                    ended = true;
                    self.floor = Some(self.head);
                    self.moved = false;
                    self.in_gap = false;
                    if self.buf.is_empty() {
                        self.active = false;
                        self.playing = false;
                        break;
                    }
                    self.playing = !self.ends.is_empty() || self.buf.len() >= self.target;
                    continue;
                }
            }
            if i == out.len() || !self.playing {
                break;
            }
            let Some(s) = self.buf.pop_front() else {
                self.counts.underruns += 1;
                self.playing = false;
                break;
            };
            match s {
                Some(v) => {
                    self.counts.played += 1;
                    self.level.add(v);
                    self.in_gap = false;
                    out[i] = v;
                }
                None => {
                    if !self.in_gap {
                        self.counts.gaps += 1;
                        self.in_gap = true;
                    }
                    self.counts.gap_samples += 1;
                    out[i] = 0;
                }
            }
            self.head = self.head.wrapping_add(1);
            self.moved = true;
            i += 1;
        }
        out[i..].fill(0);
        ended
    }

    /// End the burst now, without its LAST packet: what is held is dropped,
    /// and a packet of it that comes later is late.
    pub fn cut(&mut self) {
        if !self.active {
            return;
        }
        self.counts.dropped += self.buf.iter().filter(|s| s.is_some()).count() as u64;
        self.floor = Some(self.head.wrapping_add(self.buf.len() as u32));
        self.buf.clear();
        self.ends.clear();
        self.active = false;
        self.playing = false;
        self.moved = false;
        self.in_gap = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secure::{Initiator, Key, Responder};
    use crate::wire::{parse, Packet, DEFAULT_DATAGRAM, FRAG_HEADER_LEN, WAN_DATAGRAM};

    /// Every packet a cutter sends: (start, last, samples).
    fn cut(c: &mut Cutter, pushes: &[&[i16]], end: bool) -> Vec<(u32, bool, Vec<i16>, usize)> {
        let mut got = Vec::new();
        let mut send = |p: &[u8]| {
            let Some(Packet::Mic(m)) = parse(p) else { panic!("not a MIC packet") };
            assert_eq!(m.format, mic_format::PCM16);
            got.push((m.start, m.last, m.pcm16().unwrap().collect::<Vec<_>>(), p.len()));
        };
        for s in pushes {
            c.push(s, &mut send);
        }
        if end {
            c.end(&mut send);
        }
        got
    }

    #[test]
    fn packet_sizes_for_each_datagram() {
        assert_eq!(samples_for(MIN_DATAGRAM), 272);
        assert_eq!(samples_for(0), 272);
        assert_eq!(samples_for(WAN_DATAGRAM), 480);
        assert_eq!(samples_for(DEFAULT_DATAGRAM), 480);
        assert_eq!(samples_for(MAX_DATAGRAM), 480);
        assert_eq!(samples_for(usize::MAX), 480);
        assert_eq!(samples_for(991), 479);
        assert_eq!(samples_for(992), 480);
    }

    #[test]
    fn every_sealed_packet_fits_the_session_datagram() {
        let key = Key::generate();
        let mut init = Initiator::new(&key, b"h");
        let (resp, _) = Responder::accept(&key, init.packet()).unwrap();
        let (host, packet) = resp.finish(b"w");
        let (client, _) = init.finish(&packet).unwrap();
        let tone: Vec<i16> = (0..5000).map(|i| ((i * 977) % 60000 - 30000) as i16).collect();
        for datagram in [MIN_DATAGRAM, 600, WAN_DATAGRAM, DEFAULT_DATAGRAM, MAX_DATAGRAM] {
            // As the client finds it: the welcome's chunk plus the overheads.
            let chunk = datagram - DATA_OVERHEAD - FRAG_HEADER_LEN;
            let mut c = Cutter::new(chunk + DATA_OVERHEAD + FRAG_HEADER_LEN);
            let mut sealed = Vec::new();
            let mut opened = Vec::new();
            let mut heard = Vec::new();
            let mut send = |p: &[u8]| {
                client.seal(p, &mut sealed);
                assert!(sealed.len() <= datagram, "{} > {datagram}", sealed.len());
                let plain = host.open(&sealed, &mut opened).unwrap();
                let Some(Packet::Mic(m)) = parse(plain) else { panic!() };
                assert_eq!(m.start as usize, heard.len());
                heard.extend(m.pcm16().unwrap());
            };
            c.push(&tone, &mut send);
            c.end(&mut send);
            assert_eq!(heard, tone, "{datagram}");
        }
    }

    #[test]
    fn packets_are_full_contiguous_and_only_the_final_one_is_last() {
        let mut c = Cutter::new(WAN_DATAGRAM);
        let a: Vec<i16> = (0..700).collect();
        let b: Vec<i16> = (700..1000).collect();
        let got = cut(&mut c, &[&a, &[], &b], false);
        // 1000 samples: two full packets, 40 held.
        assert_eq!(got.len(), 2);
        assert_eq!((got[0].0, got[0].1, got[0].2.len()), (0, false, 480));
        assert_eq!((got[1].0, got[1].1, got[1].2.len()), (480, false, 480));
        assert_eq!(got[0].3, MIC_HEADER_LEN + 960);
        assert_eq!(c.held(), 40);
        assert_eq!(c.position(), 1000);
        let got = cut(&mut c, &[], true);
        assert_eq!(got, vec![(960, true, (960..1000).collect(), MIC_HEADER_LEN + 80)]);
        assert_eq!(c.held(), 0);
        assert_eq!(c.position(), 1000);

        // Nothing held at the end: an empty LAST packet.
        let got = cut(&mut c, &[], true);
        assert_eq!(got, vec![(1000, true, vec![], MIC_HEADER_LEN)]);
        // The next burst goes on from there.
        let got = cut(&mut c, &[&[5; 480]], true);
        assert_eq!(got, vec![(1000, false, vec![5; 480], MIC_HEADER_LEN + 960), (1480, true, vec![], MIC_HEADER_LEN)]);
    }

    #[test]
    fn small_pushes_make_the_same_packets_as_one_large_push() {
        let tone: Vec<i16> = (0..3000).map(|i| (i * 31 % 2000) as i16).collect();
        let whole = cut(&mut Cutter::new(MIN_DATAGRAM), &[&tone], true);
        let pieces: Vec<&[i16]> = tone.chunks(37).collect();
        assert_eq!(cut(&mut Cutter::new(MIN_DATAGRAM), &pieces, true), whole);
        assert!(whole[..whole.len() - 1].iter().all(|p| p.2.len() == 272 && !p.1));
        assert!(whole.last().unwrap().1);
    }

    #[test]
    fn the_position_wraps() {
        let mut c = Cutter::new(WAN_DATAGRAM);
        c.next = u32::MAX - 100;
        let got = cut(&mut c, &[&[1; 480]], true);
        assert_eq!(got[0].0, u32::MAX - 100);
        assert_eq!(got[1].0, 379);
        assert_eq!(c.position(), 379);
    }

    #[test]
    fn floats_become_samples() {
        assert_eq!(sample_from_f32(0.0), 0);
        assert_eq!(sample_from_f32(1.0), i16::MAX);
        assert_eq!(sample_from_f32(-1.0), -i16::MAX);
        assert_eq!(sample_from_f32(3.0), i16::MAX);
        assert_eq!(sample_from_f32(-3.0), -i16::MAX);
        assert_eq!(sample_from_f32(0.5), 16384);
        assert_eq!(sample_from_f32(f32::NAN), 0);
        let mut c = Cutter::new(WAN_DATAGRAM);
        let mut got = Vec::new();
        let f: Vec<f32> = (0..1000).map(|i| i as f32 / 1000.0).collect();
        c.push_f32(&f, &mut |p: &[u8]| {
            let Some(Packet::Mic(m)) = parse(p) else { panic!() };
            got.extend(m.pcm16().unwrap());
        });
        c.end(&mut |p: &[u8]| {
            let Some(Packet::Mic(m)) = parse(p) else { panic!() };
            got.extend(m.pcm16().unwrap());
        });
        assert_eq!(got, f.iter().map(|&x| sample_from_f32(x)).collect::<Vec<_>>());
    }

    /// The sample a test sender puts at stream position `p`: never 0, so
    /// silence shows.
    fn at(p: u32) -> i16 {
        (p % 1000) as i16 + 1
    }

    fn samples(start: u32, n: usize) -> Vec<i16> {
        (0..n as u32).map(|i| at(start.wrapping_add(i))).collect()
    }

    fn put(j: &mut Jitter, start: u32, n: usize, last: bool) {
        j.push(start, &samples(start, n), last);
    }

    /// Pull `n` samples, in pulls of 480 (or fewer at the end); also says
    /// whether a burst ended.
    fn take(j: &mut Jitter, n: usize) -> (Vec<i16>, bool) {
        let mut out = vec![0; n];
        let mut ended = false;
        for part in out.chunks_mut(480) {
            ended |= j.pull(part);
        }
        (out, ended)
    }

    #[test]
    fn a_burst_waits_for_40_ms_then_plays_every_sample_in_place() {
        let mut j = Jitter::new();
        for k in 0..3 {
            put(&mut j, k * 480, 480, false);
        }
        // 30 ms held: still waiting.
        assert_eq!(take(&mut j, 480), (vec![0; 480], false));
        assert_eq!(j.held(), 1440);
        put(&mut j, 1440, 480, false);
        let (got, ended) = take(&mut j, 1920);
        assert_eq!(got, samples(0, 1920));
        assert!(!ended);
        assert_eq!(j.counts(), JitterCounts { packets: 4, played: 1920, ..Default::default() });
    }

    #[test]
    fn packets_out_of_order_before_playback_are_put_back_in_order() {
        let mut j = Jitter::new();
        put(&mut j, 960, 480, false);
        put(&mut j, 0, 480, false);
        put(&mut j, 1440, 480, false);
        put(&mut j, 480, 480, false);
        assert_eq!(take(&mut j, 1920).0, samples(0, 1920));
        assert_eq!(j.counts().late, 0);
        assert_eq!(j.counts().gaps, 0);
    }

    #[test]
    fn a_missing_packet_plays_as_silence_in_its_place() {
        let mut j = Jitter::new();
        for k in [0, 1, 3, 4, 5] {
            put(&mut j, k * 480, 480, false);
        }
        let (got, _) = take(&mut j, 2880);
        let mut want = samples(0, 2880);
        want[960..1440].fill(0);
        assert_eq!(got, want);
        let c = j.counts();
        assert_eq!((c.gaps, c.gap_samples, c.played, c.late), (1, 480, 2400, 0));
    }

    #[test]
    fn a_packet_whose_place_has_played_is_dropped() {
        let mut j = Jitter::new();
        for k in [0, 1, 3, 4] {
            put(&mut j, k * 480, 480, false);
        }
        take(&mut j, 1200);
        // Packet 2 now: its first 240 samples have played (as silence).
        put(&mut j, 960, 480, false);
        assert_eq!(take(&mut j, 720).0, samples(1200, 720), "the part not played yet is used");
        assert_eq!(j.counts().late, 1);
        // Wholly behind: dropped, nothing changes.
        put(&mut j, 0, 480, false);
        assert_eq!(j.counts().late, 2);
        assert_eq!(j.held(), 480);
        assert_eq!(j.counts().gap_samples, 240);
    }

    #[test]
    fn at_most_100_ms_is_held_the_oldest_dropped_first() {
        let mut j = Jitter::new();
        for k in 0..13 {
            put(&mut j, k * 480, 480, false);
        }
        // 6240 received, nothing played: the first 1440 go.
        assert_eq!(j.held(), JITTER_CAP);
        assert_eq!(j.counts().dropped, 1440);
        assert_eq!(take(&mut j, 480).0, samples(1440, 480));
        // A packet far ahead: everything before it goes, and it plays next,
        // with no silence before it.
        put(&mut j, 100_000, 480, false);
        assert_eq!(j.held(), 480, "no silence before it");
        assert_eq!(j.counts().dropped, 1440 + 4320);
        assert_eq!(take(&mut j, 480).0, samples(100_000, 480));
        assert_eq!(j.counts().gaps, 0);
    }

    #[test]
    fn a_packet_longer_than_the_cap_keeps_its_newest_samples() {
        // Alone: its first 1200 go, the rest is held.
        let mut j = Jitter::new();
        put(&mut j, 0, 6000, false);
        assert_eq!(j.held(), JITTER_CAP);
        assert_eq!(j.counts().dropped, 1200);
        assert_eq!(take(&mut j, JITTER_CAP).0, samples(1200, JITTER_CAP));
        // After a packet waiting to play: that one goes too.
        let mut j = Jitter::new();
        put(&mut j, 0, 480, false);
        put(&mut j, 480, 10_000, false);
        assert_eq!(j.held(), JITTER_CAP);
        assert_eq!(j.counts().dropped, 480 + 5200);
        assert_eq!(take(&mut j, JITTER_CAP).0, samples(5680, JITTER_CAP));
        assert_eq!((j.counts().gaps, j.counts().late), (0, 0));
    }

    /// A sender whose clock makes `tenths / 10` samples per 10 ms of the
    /// receiver's (4800: the same clock), in full packets of 480, for
    /// `steps` of 10 ms, the receiver taking 480 at each. Returns the
    /// counts, the samples sent, the most ever held, the samples held at
    /// the end, and how many samples played out of order.
    fn drift(tenths: u64, steps: u64) -> (JitterCounts, u64, usize, usize, u64) {
        let mut j = Jitter::new();
        let (mut sent, mut most, mut next, mut out_of_order) = (0u64, 0, 0u32, 0);
        let mut out = [0i16; 480];
        for step in 0..steps {
            while sent + 480 <= step * tenths / 10 {
                put(&mut j, sent as u32, 480, false);
                sent += 480;
                most = most.max(j.held());
            }
            j.pull(&mut out);
            for &s in out.iter().filter(|&&s| s != 0) {
                if s != at(next) {
                    out_of_order += 1;
                }
                next = next.wrapping_add(1);
            }
        }
        (j.counts(), sent, most, j.held(), out_of_order)
    }

    #[test]
    fn a_sender_clock_half_a_percent_fast_drops_the_excess_and_holds_at_most_the_cap() {
        // Two minutes: 28 800 samples more than the receiver takes.
        let (c, sent, most, held, _) = drift(4824, 12_000);
        assert!(most <= JITTER_CAP, "{most}");
        assert_eq!(c.played + c.dropped + held as u64, sent);
        assert!(c.dropped > 0, "the cap was reached");
        assert!(c.dropped <= sent / 200, "only about the excess is dropped: {c:?}");
        assert_eq!((c.underruns, c.gaps, c.late), (0, 0, 0), "{c:?}");
    }

    #[test]
    fn a_sender_clock_half_a_percent_slow_runs_dry_now_and_then_and_loses_nothing() {
        // Two minutes: 28 800 samples fewer than the receiver takes.
        let (c, sent, most, held, out_of_order) = drift(4776, 12_000);
        assert!(most <= JITTER_TARGET + 480, "{most}");
        assert_eq!(c.played + held as u64, sent);
        assert_eq!(out_of_order, 0);
        assert_eq!((c.dropped, c.gaps, c.late), (0, 0, 0), "{c:?}");
        // Each time it runs dry it waits for 40 ms again: not more than
        // once every 4 s.
        assert!(c.underruns >= 1 && c.underruns <= 12_000 / 400, "{c:?}");
    }

    #[test]
    fn last_plays_a_short_burst_at_once_and_ends_it() {
        let mut j = Jitter::new();
        put(&mut j, 0, 480, false);
        put(&mut j, 480, 200, true);
        assert!(j.is_active());
        let (got, ended) = take(&mut j, 960);
        let mut want = samples(0, 680);
        want.resize(960, 0);
        assert_eq!(got, want);
        assert!(ended);
        assert!(!j.is_active());
        assert_eq!(j.counts().underruns, 0, "a burst's end is no underrun");
        // A straggler of that burst is late, not a new burst.
        put(&mut j, 0, 480, false);
        assert!(!j.is_active());
        assert_eq!(j.counts().late, 1);
        // The next burst goes on from the end, and waits for 40 ms again.
        for k in 0..4 {
            put(&mut j, 680 + k * 480, 480, false);
        }
        assert_eq!(take(&mut j, 1920), (samples(680, 1920), false));
    }

    #[test]
    fn an_empty_last_packet_ends_the_burst_where_it_says() {
        let mut j = Jitter::with_sizes(960, 4800);
        put(&mut j, 0, 960, false);
        take(&mut j, 480);
        // The packet before the end was lost: its place plays as silence.
        put(&mut j, 1440, 0, true);
        let (got, ended) = take(&mut j, 1440);
        let mut want = samples(480, 480);
        want.resize(1440, 0);
        assert_eq!(got, want);
        assert!(ended);
        assert_eq!(j.counts().gap_samples, 480);
        // An empty LAST right where playback stands (sent twice): the burst
        // ends at the next pull.
        put(&mut j, 1440, 960, false);
        take(&mut j, 960);
        put(&mut j, 2400, 0, true);
        put(&mut j, 2400, 0, true);
        assert!(j.is_active());
        assert!(j.pull(&mut []));
        assert!(!j.is_active());
        assert_eq!(j.counts().underruns, 0);
    }

    #[test]
    fn a_late_last_ends_its_own_burst_but_never_the_next() {
        let mut j = Jitter::with_sizes(480, 4800);
        put(&mut j, 0, 480, false);
        // 480..960, the burst's LAST, is held up; the next burst's first
        // packet comes and plays.
        put(&mut j, 960, 480, false);
        let want = [samples(0, 480), vec![0; 480], samples(960, 480)].concat();
        assert_eq!(take(&mut j, 1440), (want, false));
        put(&mut j, 480, 480, true);
        assert_eq!(j.counts().late, 1);
        assert!(j.pull(&mut []), "ended at once");
        assert!(!j.is_active());
        // The next burst, then an old LAST from before its start: ignored.
        put(&mut j, 1440, 480, false);
        take(&mut j, 240);
        put(&mut j, 0, 100, true);
        assert_eq!(j.counts().late, 2);
        assert_eq!(take(&mut j, 240), (samples(1680, 240), false));
    }

    #[test]
    fn running_dry_waits_for_40_ms_again() {
        let mut j = Jitter::new();
        for k in 0..4 {
            put(&mut j, k * 480, 480, false);
        }
        take(&mut j, 2400);
        assert_eq!(j.counts().underruns, 1);
        put(&mut j, 1920, 480, false);
        assert_eq!(take(&mut j, 480).0, vec![0; 480]);
        for k in 5..8 {
            put(&mut j, k * 480, 480, false);
        }
        assert_eq!(take(&mut j, 1920).0, samples(1920, 1920));
        assert_eq!(j.counts().underruns, 1);
    }

    #[test]
    fn cut_drops_what_is_held_and_ends_the_burst() {
        let mut j = Jitter::new();
        for k in 0..4 {
            put(&mut j, k * 480, 480, false);
        }
        take(&mut j, 480);
        j.cut();
        assert!(!j.is_active());
        assert_eq!(j.held(), 0);
        assert_eq!(j.counts().dropped, 1440);
        put(&mut j, 1440, 480, false);
        assert_eq!(j.counts().late, 1);
        assert!(!j.is_active());
        put(&mut j, 1920, 480, true);
        assert_eq!(take(&mut j, 480), (samples(1920, 480), true));
    }

    #[test]
    fn positions_wrap() {
        let mut j = Jitter::new();
        let start = u32::MAX - 1000;
        for k in 0..4 {
            put(&mut j, start.wrapping_add(k * 480), 480, false);
        }
        put(&mut j, start.wrapping_add(1920), 80, true);
        let (got, ended) = take(&mut j, 2000);
        assert_eq!(got, samples(start, 2000));
        assert!(ended);
        assert_eq!(j.counts().played, 2000);
        put(&mut j, start, 480, false);
        assert_eq!(j.counts().late, 1, "before the floor, across the wrap");
    }

    #[test]
    fn counts_since_and_level() {
        let mut j = Jitter::new();
        let before = j.counts();
        let tone: Vec<i16> = (0..4800)
            .map(|i| sample_from_f32(0.5 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin()))
            .collect();
        j.push(0, &tone, true);
        let (got, ended) = take(&mut j, 4800);
        assert_eq!(got, tone);
        assert!(ended);
        let c = j.counts().since(&before);
        assert_eq!((c.packets, c.played), (1, 4800));
        let level = j.take_level();
        assert_eq!(level.samples(), 4800);
        assert!((level.rms_dbfs().unwrap() + 9.03).abs() < 0.1, "{level}");
        assert!((level.peak_dbfs().unwrap() + 6.02).abs() < 0.1, "{level}");
        assert_eq!(j.take_level().rms_dbfs(), None);
        assert_eq!(Level::default().to_string(), "nothing played");
        let mut quiet = Level::default();
        quiet.add(0);
        assert_eq!(quiet.rms_dbfs(), Some(-120.0));
    }
}
