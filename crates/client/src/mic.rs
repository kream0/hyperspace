//! The microphone's samples on their way to the host, apart from the macOS
//! capture so the tests run everywhere.
//!
//! The capture hands over buffers as macOS delivers them: at the input's own
//! rate, with any number of channels, 100 ms or more at a time. Here they
//! become mono 48 kHz samples, go out one packet at a time at the pace they
//! were spoken (the host holds only 100 ms), and give the level shown in the
//! menu. Nothing here keeps, writes or logs the sound itself.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hyperspace_proto::mic::{sample_from_f32, Cutter, Level, JITTER_TARGET, SAMPLE_RATE};
use hyperspace_proto::secure::DATA_OVERHEAD;
use hyperspace_proto::wire::{feature, Welcome, FRAG_HEADER_LEN};

use crate::session::{Connection, Link};

/// From the capture to the sender. A burst lasts as long as the switch is
/// on, through any number of captures (one starts again when the Mac's input
/// changes). Each capture has its own id: a buffer that arrives after its
/// capture ended (the tap can still be running while it is removed) is
/// dropped, not taken for the next one.
///
/// Only `Off` ends the burst. Each end makes the host put the PC's recording
/// default back, so a pause in speech goes out as silence, never as an end.
pub enum Msg {
    /// A capture starts: its buffers are taken.
    Begin(u64),
    Chunk {
        capture: u64,
        rate: f64,
        samples: Vec<f32>,
    },
    /// A capture stopped. The burst goes on: another capture may follow.
    End(u64),
    /// The switch went off, or the session is ending: what is queued goes,
    /// then the burst's LAST packet.
    Off,
}

/// Messages the way to the sender holds: 64 buffers, 6 s of the tap's
/// usual 100 ms. The sender takes them all every 10 ms; a full way means it
/// is stuck.
const QUEUE: usize = 64;

/// The way from the capture to the sender. The tap drops a buffer it finds
/// no room for (`try_send`) rather than wait on an audio thread; the window's
/// few messages wait for room, a tick of the sender at most.
pub fn channel() -> (SyncSender<Msg>, Receiver<Msg>) {
    sync_channel(QUEUE)
}

/// Whether the host took the microphone in this session.
pub fn granted(welcome: &Welcome) -> bool {
    welcome.features.is_some_and(|f| f & feature::MIC != 0)
}

/// A channel counts in the mix once a sample of it went above this: -60
/// dBFS.
const HEARD_PEAK: f32 = 0.001;
/// How long a channel counts after it was last heard, in seconds.
const HEARD_FOR: f64 = 2.0;

/// Mono from the input's channels: the average of those heard in the last
/// 2 s. An interface with eight inputs and one microphone gives that
/// microphone at its own level, not 18 dB lower. One channel always counts:
/// the last one heard, or the first.
#[derive(Default)]
pub struct Downmix {
    /// For each channel, the frames since one of its samples went above
    /// -60 dBFS.
    quiet: Vec<u64>,
    /// The channels in the mix of the buffer at hand.
    counted: Vec<usize>,
}

impl Downmix {
    /// Mono in `out` from `channels`, each holding `frames` samples `stride`
    /// apart (an interleaved buffer gives every channel the same memory, one
    /// sample further), at `rate` Hz. A channel heard in this buffer counts
    /// in its mix at once.
    pub fn mix(&mut self, channels: &[&[f32]], stride: usize, frames: usize, rate: f64, out: &mut Vec<f32>) {
        out.clear();
        if channels.is_empty() || stride == 0 {
            return;
        }
        if self.quiet.len() != channels.len() {
            self.quiet = vec![u64::MAX; channels.len()];
        }
        for (c, quiet) in channels.iter().zip(&mut self.quiet) {
            let heard = (0..frames).rev().find(|&i| c.get(i * stride).is_some_and(|x| x.abs() > HEARD_PEAK));
            *quiet = match heard {
                Some(i) => (frames - 1 - i) as u64,
                None => quiet.saturating_add(frames as u64),
            };
        }
        let window = (rate * HEARD_FOR) as u64;
        self.counted.clear();
        self.counted.extend((0..channels.len()).filter(|&c| self.quiet[c] < window));
        if self.counted.is_empty() {
            // The first of those heard last.
            let last = (0..channels.len()).min_by_key(|&c| self.quiet[c]).unwrap_or(0);
            self.counted.push(last);
        }
        let scale = 1.0 / self.counted.len() as f32;
        for at in (0..frames).map(|i| i * stride) {
            let sum: f32 = self.counted.iter().map(|&c| channels[c].get(at).copied().unwrap_or(0.0)).sum();
            out.push(sum * scale);
        }
    }
}

/// The input's rate in whole Hz, or None for a rate no microphone has.
pub fn rate_of(hz: f64) -> Option<u32> {
    (hz.is_finite() && (8_000.0..=384_000.0).contains(&hz)).then(|| hz.round() as u32)
}

/// Linear resampling to 48 kHz, its phase exact from one buffer to the
/// next. A change of rate starts over.
#[derive(Default)]
pub struct Resampler {
    rate: u32,
    /// The input sample before the next buffer's first.
    prev: Option<f32>,
    /// Where the next output sample falls after `prev`, in 1/48000ths of an
    /// input sample.
    at: u64,
}

impl Resampler {
    pub fn reset(&mut self) {
        *self = Resampler::default();
    }

    /// Appends to `out` the 48 kHz samples that `input`, at `rate`, makes.
    pub fn push(&mut self, rate: u32, input: &[f32], out: &mut Vec<f32>) {
        if rate != self.rate {
            self.reset();
            self.rate = rate;
        }
        if rate == SAMPLE_RATE {
            out.extend_from_slice(input);
            return;
        }
        let mut input = input;
        let prev = match self.prev {
            Some(p) => p,
            None => match input.split_first() {
                Some((&first, rest)) => {
                    input = rest;
                    first
                }
                None => return,
            },
        };
        let one = u64::from(SAMPLE_RATE);
        let n = input.len() as u64;
        // Sample j after `prev`: `prev` itself for 0, then the input's.
        let s = |j: u64| if j == 0 { prev } else { input[j as usize - 1] };
        while self.at < n * one {
            let j = self.at / one;
            let frac = (self.at % one) as f32 / one as f32;
            let (a, b) = (s(j), s(j + 1));
            out.push(a + (b - a) * frac);
            self.at += u64::from(rate);
        }
        self.at -= n * one;
        self.prev = Some(input.last().copied().unwrap_or(prev));
    }
}

/// The credit kept while nothing waits to be sent (40 ms): a buffer that
/// comes late goes out at once, but a long gap does not become a burst.
const CREDIT_CAP: usize = JITTER_TARGET;
/// Samples queued beyond the largest buffer (50 ms) that show the capture
/// runs a little faster than this clock: one more packet goes each time.
const SLACK: usize = 2_400;
/// The most samples queued: 1 s. Older ones are dropped.
const QUEUE_CAP: usize = SAMPLE_RATE as usize;
const NANOS: u128 = 1_000_000_000;
/// How long a large buffer counts in the slack: 5 s.
const BIGGEST_FOR: Duration = Duration::from_secs(5);

/// Sends the samples at the pace they were captured: whole packets as time
/// allows, whatever the size of the buffers they came in.
struct Pacer {
    queue: VecDeque<i16>,
    /// Samples that may go now.
    credit: usize,
    /// Time not yet in `credit`, in nanoseconds times 48000: under a sample.
    part: u128,
    last: Instant,
    /// The buffers pushed in the last 5 s that no later one is as large as,
    /// with when: the first is the largest. Between two buffers, the queue
    /// holds up to that.
    sizes: VecDeque<(Instant, usize)>,
}

impl Pacer {
    fn new(now: Instant) -> Pacer {
        Pacer { queue: VecDeque::new(), credit: CREDIT_CAP, part: 0, last: now, sizes: VecDeque::new() }
    }

    /// A new burst from `now`: the first samples may go at once.
    fn restart(&mut self, now: Instant) {
        self.credit = CREDIT_CAP;
        self.part = 0;
        self.last = now;
        self.sizes.clear();
    }

    fn push(&mut self, samples: &[i16], now: Instant) {
        while self.sizes.front().is_some_and(|&(at, _)| now.saturating_duration_since(at) >= BIGGEST_FOR) {
            self.sizes.pop_front();
        }
        while self.sizes.back().is_some_and(|&(_, len)| len <= samples.len()) {
            self.sizes.pop_back();
        }
        self.sizes.push_back((now, samples.len()));
        self.queue.extend(samples);
        let over = self.queue.len().saturating_sub(QUEUE_CAP);
        self.queue.drain(..over);
    }

    /// Moves to `out` the samples due by `now`, in whole packets. With
    /// `fill`, silence makes up what the queue lacks: the stream goes on at
    /// its pace with nothing captured.
    fn due(&mut self, now: Instant, per_packet: usize, fill: bool, out: &mut Vec<i16>) {
        self.part += now.saturating_duration_since(self.last).as_nanos() * u128::from(SAMPLE_RATE);
        self.last = self.last.max(now);
        self.credit += (self.part / NANOS) as usize;
        self.part %= NANOS;
        if fill {
            let room = self.credit - self.credit % per_packet;
            self.queue.resize(self.queue.len().max(room), 0);
        }
        let mut take = 0;
        while self.credit >= per_packet && self.queue.len() - take >= per_packet {
            self.credit -= per_packet;
            take += per_packet;
        }
        if self.queue.len() - take > self.biggest() + SLACK {
            take += per_packet;
        }
        self.credit = self.credit.min(CREDIT_CAP);
        out.extend(self.queue.drain(..take));
    }

    /// The largest buffer pushed in the last 5 s.
    fn biggest(&self) -> usize {
        self.sizes.front().map_or(0, |&(_, len)| len)
    }

    fn queued(&self) -> usize {
        self.queue.len()
    }

    fn take_all(&mut self, out: &mut Vec<i16>) {
        out.extend(self.queue.drain(..));
    }

    fn clear(&mut self) {
        self.queue.clear();
    }
}

/// Steps of the level shown in the menu: 0 is silence (or below -60 dBFS),
/// the last is full scale.
pub const LEVEL_STEPS: u8 = 10;
/// Samples measured for each level shown: 100 ms.
const LEVEL_WINDOW: u64 = 4_800;
/// The quietest level shown above 0, in dB below full scale.
const LEVEL_FLOOR: f64 = -60.0;

/// The step shown for a mean loudness of `dbfs`.
pub fn level_step(dbfs: f64) -> u8 {
    let step = (dbfs - LEVEL_FLOOR) / -LEVEL_FLOOR * f64::from(LEVEL_STEPS);
    step.round().clamp(0.0, f64::from(LEVEL_STEPS)) as u8
}

/// The level of what is captured, as steps for the menu: only the
/// loudness, never the sound.
#[derive(Default)]
struct Meter {
    level: Level,
    shown: Option<u8>,
    changed: bool,
}

impl Meter {
    fn add(&mut self, samples: &[i16]) {
        for &s in samples {
            self.level.add(s);
            if self.level.samples() >= LEVEL_WINDOW {
                let step = self.level.rms_dbfs().map(level_step);
                self.level = Level::default();
                self.show(step);
            }
        }
    }

    fn close(&mut self) {
        self.level = Level::default();
        self.show(None);
    }

    fn show(&mut self, step: Option<u8>) {
        if self.shown != step {
            self.shown = step;
            self.changed = true;
        }
    }

    /// The level to show, when it changed since last asked and `watched`
    /// (the menu shows it). Unwatched, nothing: once watched again, the
    /// level as it is then, changed or not.
    fn take(&mut self, watched: bool) -> Option<Option<u8>> {
        if !watched {
            self.changed = true;
            return None;
        }
        std::mem::take(&mut self.changed).then_some(self.shown)
    }
}

/// The captured samples, made into a 48 kHz stream sent at its pace to the
/// session of the moment. One stream per session: its positions go on from
/// burst to burst, and start over with the next session.
pub struct Sender {
    /// The capture whose buffers are taken.
    open: Option<u64>,
    /// The switch is on: the burst goes on, whatever its captures do.
    burst: bool,
    /// The switch went off: what is queued goes, then the burst's LAST
    /// packet.
    ending: bool,
    /// Samples of this burst went into the session's stream: its end is
    /// owed a LAST packet. A burst that sent nothing ends with nothing.
    sent: bool,
    /// No capture gives samples: the last one ended (the Mac's input
    /// changed), or the next one has given none yet. Once the burst sent,
    /// silence goes meanwhile, so the PC keeps its recording default and the
    /// stream its pace.
    waiting: bool,
    resampler: Resampler,
    pacer: Pacer,
    meter: Meter,
    /// The session's id and its stream.
    stream: Option<(u64, Cutter)>,
    mono: Vec<f32>,
    out: Vec<i16>,
}

impl Sender {
    pub fn new(now: Instant) -> Sender {
        Sender {
            open: None,
            burst: false,
            ending: false,
            sent: false,
            waiting: false,
            resampler: Resampler::default(),
            pacer: Pacer::new(now),
            meter: Meter::default(),
            stream: None,
            mono: Vec::new(),
            out: Vec::new(),
        }
    }

    /// Whether it needs the clock: a burst is on or ending.
    pub fn busy(&self) -> bool {
        self.burst || self.ending
    }

    pub fn message(&mut self, msg: Msg, now: Instant) {
        match msg {
            Msg::Begin(id) => {
                // A capture that starts again, or the switch back on before
                // the last one's tail went: the same burst, at the same pace.
                if !self.busy() {
                    self.pacer.restart(now);
                }
                self.open = Some(id);
                self.burst = true;
                self.ending = false;
                self.waiting = true;
                self.resampler.reset();
            }
            Msg::Chunk { capture, rate, samples } => {
                let Some(rate) = rate_of(rate).filter(|_| self.open == Some(capture)) else {
                    return;
                };
                self.waiting = false;
                self.mono.clear();
                self.resampler.push(rate, &samples, &mut self.mono);
                self.out.clear();
                self.out.extend(self.mono.iter().map(|&x| sample_from_f32(x)));
                self.meter.add(&self.out);
                self.pacer.push(&self.out, now);
            }
            Msg::End(id) => {
                if self.open == Some(id) {
                    self.open = None;
                    self.waiting = true;
                    self.meter.close();
                }
            }
            Msg::Off => {
                self.ending |= std::mem::take(&mut self.burst);
                self.open = None;
                self.meter.close();
            }
        }
    }

    /// Sends what is due by `now` to `session` (its id and datagram size),
    /// or drops it when there is no session that takes the microphone.
    pub fn tick(&mut self, now: Instant, session: Option<(u64, usize)>, send: &mut dyn FnMut(&[u8])) {
        let Some((id, datagram)) = session else {
            self.pacer.clear();
            self.ending = false;
            self.sent = false;
            return;
        };
        if self.stream.as_ref().is_none_or(|(s, _)| *s != id) {
            self.stream = Some((id, Cutter::new(datagram)));
            self.sent = false;
        }
        let Some((_, cutter)) = self.stream.as_mut() else {
            return;
        };
        let per_packet = cutter.samples_per_packet();
        self.out.clear();
        let fill = self.burst && self.waiting && self.sent;
        self.pacer.due(now, per_packet, fill, &mut self.out);
        let end = self.ending && self.pacer.queued() < per_packet;
        if end {
            self.pacer.take_all(&mut self.out);
        }
        self.sent |= !self.out.is_empty();
        cutter.push(&self.out, send);
        if end {
            if self.sent {
                cutter.end(send);
            }
            self.ending = false;
            self.sent = false;
        }
    }

    /// The level to show in the menu, when it changed and the menu shows it
    /// (`watched`): None once the microphone is off.
    pub fn take_level(&mut self, watched: bool) -> Option<Option<u8>> {
        self.meter.take(watched)
    }
}

/// The sender's pace while a burst is on: a packet is 10 ms.
const TICK: Duration = Duration::from_millis(10);

/// One session's way to the host.
struct Target {
    id: u64,
    link: Arc<Link>,
    datagram: usize,
}

/// Where the sender finds the session: set on each connect, read on each
/// send.
#[derive(Default)]
pub struct Sessions {
    inner: Mutex<(u64, Option<Target>)>,
}

impl Sessions {
    /// A new session, whose stream starts over. Returns whether its host
    /// took the microphone; when not, nothing is sent in it.
    pub fn connected(&self, conn: &Connection) -> bool {
        let take = granted(&conn.welcome);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.0 += 1;
        let datagram = usize::from(conn.welcome.chunk) + DATA_OVERHEAD + FRAG_HEADER_LEN;
        inner.1 = take.then(|| Target { id: inner.0, link: conn.link.clone(), datagram });
        take
    }

    fn current(&self) -> Option<(u64, Arc<Link>, usize)> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.1.as_ref().map(|t| (t.id, t.link.clone(), t.datagram))
    }
}

/// The sender thread: takes the capture's messages, sends the packets at
/// their pace to the session in `sessions`, and passes each change of level
/// to `show` while `watched` (the menu's settings are open), until `show`
/// returns false (the window is gone) or every sender of `rx` is dropped.
/// Idle, it waits without waking.
pub fn run(rx: Receiver<Msg>, sessions: &Sessions, watched: &AtomicBool, show: &mut dyn FnMut(Option<u8>) -> bool) {
    let mut sender = Sender::new(Instant::now());
    loop {
        let first = if sender.busy() {
            match rx.recv_timeout(TICK) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => return,
            }
        };
        for m in first.into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())) {
            sender.message(m, Instant::now());
        }
        let target = sessions.current();
        let session = target.as_ref().map(|(id, _, datagram)| (*id, *datagram));
        sender.tick(Instant::now(), session, &mut |p| {
            if let Some((_, link, _)) = &target {
                link.send(p);
            }
        });
        if let Some(level) = sender.take_level(watched.load(Ordering::Relaxed)) {
            if !show(level) {
                return;
            }
        }
    }
}

/// The capture's restarts allowed in 30 s; the next one switches the
/// microphone off.
const RESTARTS: usize = 3;
const RESTARTS_WITHIN: Duration = Duration::from_secs(30);

/// When the capture started again, to stop an input that keeps going away
/// from restarting it for ever.
#[derive(Default)]
pub struct Restarts(VecDeque<Instant>);

impl Restarts {
    /// Whether one more restart at `now` is allowed; counts it when so.
    pub fn allow(&mut self, now: Instant) -> bool {
        while self.0.front().is_some_and(|&at| now.saturating_duration_since(at) >= RESTARTS_WITHIN) {
            self.0.pop_front();
        }
        if self.0.len() >= RESTARTS {
            return false;
        }
        self.0.push_back(now);
        true
    }

    /// The switch turned on: none counted.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperspace_proto::mic::{samples_for, MAX_PACKET_SAMPLES};
    use hyperspace_proto::wire::{parse, Packet, MAX_DATAGRAM};

    /// A datagram whose packets hold 480 samples (10 ms).
    const DATAGRAM: usize = 1_200;
    const MS: Duration = Duration::from_millis(1);

    struct Sent {
        start: u32,
        len: usize,
        last: bool,
        pcm: Vec<i16>,
    }

    fn sent(packets: &[Vec<u8>]) -> Vec<Sent> {
        packets
            .iter()
            .map(|p| match parse(p) {
                Some(Packet::Mic(m)) => Sent {
                    start: m.start,
                    len: m.pcm16_len(),
                    last: m.last,
                    pcm: m.pcm16().map(Iterator::collect).unwrap_or_default(),
                },
                _ => panic!("not a MIC packet"),
            })
            .collect()
    }

    /// The samples sent, in runs of one value: (value, how many).
    fn runs(p: &[Sent]) -> Vec<(i16, usize)> {
        let mut runs: Vec<(i16, usize)> = Vec::new();
        for &x in p.iter().flat_map(|p| &p.pcm) {
            match runs.last_mut() {
                Some((v, n)) if *v == x => *n += 1,
                _ => runs.push((x, 1)),
            }
        }
        runs
    }

    /// Each packet starts where the one before it ended.
    fn continuous(p: &[Sent]) -> bool {
        p.windows(2).all(|w| w[1].start == w[0].start + w[0].len as u32)
    }

    fn sine(hz: f64, rate: u32, from: usize, n: usize) -> Vec<f32> {
        (from..from + n)
            .map(|i| (0.5 * (std::f64::consts::TAU * hz * i as f64 / f64::from(rate)).sin()) as f32)
            .collect()
    }

    /// Ticks every 10 ms for `ms`, from `*t`, collecting the packets.
    fn run_for(s: &mut Sender, t: &mut Instant, ms: u64, session: Option<(u64, usize)>, out: &mut Vec<Vec<u8>>) {
        for _ in 0..ms / 10 {
            *t += 10 * MS;
            s.tick(*t, session, &mut |p| out.push(p.to_vec()));
        }
    }

    #[test]
    fn the_test_datagram_holds_ten_ms() {
        assert_eq!(samples_for(DATAGRAM), 480);
    }

    #[test]
    fn downmix_averages_deinterleaved_and_interleaved_channels() {
        let left = [1.0, 0.5, 0.0];
        let right = [0.0, 0.5, 1.0];
        let mut out = Vec::new();
        Downmix::default().mix(&[&left, &right], 1, 3, 48_000.0, &mut out);
        assert_eq!(out, [0.5, 0.5, 0.5]);

        // Interleaved: both channels in one buffer, a sample apart.
        let both = [1.0, 0.0, 0.5, 0.5, 0.0, 1.0];
        Downmix::default().mix(&[&both[..5], &both[1..]], 2, 3, 48_000.0, &mut out);
        assert_eq!(out, [0.5, 0.5, 0.5]);

        Downmix::default().mix(&[&left], 1, 3, 48_000.0, &mut out);
        assert_eq!(out, left);
        Downmix::default().mix(&[], 1, 3, 48_000.0, &mut out);
        assert!(out.is_empty());
    }

    /// The loudest sample of `x`.
    fn peak(x: &[f32]) -> f32 {
        x.iter().fold(0.0, |m, s| m.max(s.abs()))
    }

    #[test]
    fn one_microphone_on_a_many_input_interface_keeps_its_level() {
        let voice = sine(440.0, 48_000, 0, 4_800);
        let silent = vec![0.0; 4_800];
        let mut out = Vec::new();
        for inputs in [2, 8] {
            // The microphone on the second input, the others silent.
            let channels: Vec<&[f32]> = (0..inputs).map(|c| if c == 1 { &voice[..] } else { &silent[..] }).collect();
            let mut d = Downmix::default();
            d.mix(&channels, 1, 4_800, 48_000.0, &mut out);
            assert_eq!(out, voice, "{inputs} inputs");
        }
        // Input noise under -60 dBFS does not count either.
        let hiss = vec![0.000_5; 4_800];
        Downmix::default().mix(&[&hiss, &voice], 1, 4_800, 48_000.0, &mut out);
        assert_eq!(out, voice);
    }

    #[test]
    fn a_channel_counts_for_two_seconds_after_it_was_last_heard() {
        let voice = sine(440.0, 48_000, 0, 4_800);
        let silent = vec![0.0; 4_800];
        let mut d = Downmix::default();
        let mut out = Vec::new();
        // Two microphones heard: their average.
        d.mix(&[&voice, &voice], 1, 4_800, 48_000.0, &mut out);
        assert_eq!(out, voice);
        // The second goes quiet: it still counts for 2 s (20 buffers of
        // 100 ms), so the first is at half its level meanwhile.
        for n in 1..=19 {
            d.mix(&[&voice, &silent], 1, 4_800, 48_000.0, &mut out);
            assert!((peak(&out) - peak(&voice) / 2.0).abs() < 1e-6, "buffer {n}");
        }
        d.mix(&[&voice, &silent], 1, 4_800, 48_000.0, &mut out);
        assert_eq!(out, voice);
        // Heard again: it counts from its first buffer.
        d.mix(&[&voice, &voice], 1, 4_800, 48_000.0, &mut out);
        assert_eq!(out, voice);
        // A 2 s window at any rate.
        let slow = sine(440.0, 16_000, 0, 1_600);
        let quiet = vec![0.0; 1_600];
        let mut d = Downmix::default();
        d.mix(&[&slow, &slow], 1, 1_600, 16_000.0, &mut out);
        for _ in 1..=19 {
            d.mix(&[&slow, &quiet], 1, 1_600, 16_000.0, &mut out);
        }
        assert!((peak(&out) - peak(&slow) / 2.0).abs() < 1e-6);
        d.mix(&[&slow, &quiet], 1, 1_600, 16_000.0, &mut out);
        assert_eq!(out, slow);
    }

    #[test]
    fn with_every_channel_silent_one_still_counts() {
        let a = vec![0.000_2; 480];
        let b = vec![0.000_4; 480];
        let mut out = Vec::new();
        // Never heard: the first channel, not an average that hides it.
        let mut d = Downmix::default();
        d.mix(&[&a, &b], 1, 480, 48_000.0, &mut out);
        assert_eq!(out, a);
        // Gone quiet: the one heard last.
        let voice = sine(440.0, 48_000, 0, 480);
        let mut d = Downmix::default();
        d.mix(&[&a, &voice], 1, 480, 48_000.0, &mut out);
        for _ in 0..250 {
            d.mix(&[&a, &b], 1, 480, 48_000.0, &mut out);
        }
        assert_eq!(out, b);
        // Another number of channels (another input) starts over.
        d.mix(&[&b], 1, 480, 48_000.0, &mut out);
        assert_eq!(out, b);
        d.mix(&[&a, &b, &b], 1, 480, 48_000.0, &mut out);
        assert_eq!(out, a);
    }

    #[test]
    fn rates_that_no_microphone_has_are_refused() {
        assert_eq!(rate_of(44_100.0), Some(44_100));
        assert_eq!(rate_of(47_999.6), Some(48_000));
        assert_eq!(rate_of(0.0), None);
        assert_eq!(rate_of(f64::NAN), None);
        assert_eq!(rate_of(1e9), None);
    }

    #[test]
    fn at_48_khz_the_samples_pass_unchanged() {
        let mut r = Resampler::default();
        let input = sine(440.0, 48_000, 0, 1001);
        let mut out = Vec::new();
        r.push(48_000, &input, &mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn resampling_does_not_depend_on_how_the_buffers_are_cut() {
        for rate in [44_100, 16_000, 96_000, 22_050] {
            let input = sine(1000.0, rate, 0, 20_000);
            let mut whole = Vec::new();
            Resampler::default().push(rate, &input, &mut whole);

            let mut cut = Vec::new();
            let mut r = Resampler::default();
            let mut rest = &input[..];
            for size in [1, 7, 1023, 4410, 333, 1].into_iter().cycle() {
                if rest.is_empty() {
                    break;
                }
                let (a, b) = rest.split_at(size.min(rest.len()));
                r.push(rate, a, &mut cut);
                rest = b;
            }
            assert_eq!(cut, whole, "rate {rate}");

            // As many samples as the time they cover, at 48 kHz.
            let expected = (input.len() - 1) as f64 * 48_000.0 / f64::from(rate);
            assert!((whole.len() as f64 - expected).abs() <= 1.0, "rate {rate}: {} for {expected}", whole.len());
        }
    }

    #[test]
    fn a_resampled_tone_keeps_its_pitch() {
        let input = sine(1000.0, 44_100, 0, 44_100);
        let mut out = Vec::new();
        Resampler::default().push(44_100, &input, &mut out);
        let ideal = sine(1000.0, 48_000, 0, out.len());
        let worst = out.iter().zip(&ideal).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        assert!(worst < 0.005, "off by {worst}");
    }

    #[test]
    fn a_change_of_rate_starts_over() {
        let mut r = Resampler::default();
        let mut out = Vec::new();
        r.push(44_100, &sine(1000.0, 44_100, 0, 4410), &mut out);
        out.clear();
        r.push(48_000, &[0.25; 10], &mut out);
        assert_eq!(out, [0.25; 10]);
        out.clear();
        r.push(16_000, &[0.5; 4], &mut out);
        // The first sample of a new rate waits for the next to interpolate.
        assert_eq!(out.len(), 9);
        assert!(out.iter().all(|&x| x == 0.5));
    }

    #[test]
    fn a_large_buffer_goes_out_at_the_pace_it_was_spoken() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        s.message(Msg::Begin(1), t);
        // 400 ms at once, as a tap may hand over.
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 19_200] }, t);
        let mut out = Vec::new();
        s.tick(t, Some((1, DATAGRAM)), &mut |p| out.push(p.to_vec()));
        // At once only what the host would hold before playing: 40 ms.
        assert_eq!(out.len(), JITTER_TARGET / 480);
        run_for(&mut s, &mut t, 100, Some((1, DATAGRAM)), &mut out);
        // Then one packet each 10 ms.
        assert_eq!(out.len(), JITTER_TARGET / 480 + 10);
        run_for(&mut s, &mut t, 1_000, Some((1, DATAGRAM)), &mut out);
        let packets = sent(&out);
        assert_eq!(packets.len(), 40);
        for (n, p) in packets.iter().enumerate() {
            assert_eq!((p.start, p.len, p.last), (n as u32 * 480, 480, false));
        }
    }

    #[test]
    fn a_capture_slightly_faster_than_the_clock_does_not_fall_behind() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        s.message(Msg::Begin(1), t);
        let mut out = Vec::new();
        let mut worst = 0;
        // 100 ms buffers every 99 ms, for 60 s: 600 ms more than the clock.
        for _ in 0..600 {
            s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 4_800] }, t);
            for _ in 0..99 {
                t += MS;
                s.tick(t, Some((1, DATAGRAM)), &mut |p| out.push(p.to_vec()));
            }
            worst = worst.max(s.pacer.queued());
        }
        assert!(worst <= 4_800 + SLACK + 480, "queued {worst}");
        assert_eq!(sent(&out).iter().map(|p| p.len).sum::<usize>() + s.pacer.queued(), 600 * 4_800);
    }

    #[test]
    fn a_large_buffer_counts_in_the_slack_for_five_seconds() {
        let mut t = Instant::now();
        let mut p = Pacer::new(t);
        p.push(&[0; 19_200], t);
        for n in 1..=60 {
            t += 100 * MS;
            p.push(&[0; 4_800], t);
            let want = if n < 50 { 19_200 } else { 4_800 };
            assert_eq!(p.biggest(), want, "after {n} buffers");
        }
        // Larger again: at once.
        p.push(&[0; 9_600], t);
        assert_eq!(p.biggest(), 9_600);
        p.restart(t);
        assert_eq!(p.biggest(), 0);
    }

    #[test]
    fn the_queue_holds_one_second_at_most() {
        let t = Instant::now();
        let mut s = Sender::new(t);
        s.message(Msg::Begin(1), t);
        for _ in 0..30 {
            s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 4_800] }, t);
        }
        assert_eq!(s.pacer.queued(), 48_000);
    }

    #[test]
    fn bursts_go_on_from_where_the_last_one_ended_and_end_with_last() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        let session = Some((7, DATAGRAM));
        s.message(Msg::Begin(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 1_000] }, t);
        s.message(Msg::End(1), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 100, session, &mut out);
        assert!(!s.busy());
        s.message(Msg::Begin(2), t);
        s.message(Msg::Chunk { capture: 2, rate: 48_000.0, samples: vec![0.1; 500] }, t);
        s.message(Msg::End(2), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 100, session, &mut out);
        let p = sent(&out);
        let got: Vec<_> = p.iter().map(|p| (p.start, p.len, p.last)).collect();
        assert_eq!(got, [(0, 480, false), (480, 480, false), (960, 40, true), (1000, 480, false), (1480, 20, true)]);
    }

    #[test]
    fn a_capture_that_starts_again_goes_on_with_the_same_burst() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        let session = Some((7, DATAGRAM));
        let x = sample_from_f32(0.1);
        s.message(Msg::Begin(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 1_000] }, t);
        s.message(Msg::End(1), t);
        // A pause as long as a capture takes to start again: no end.
        run_for(&mut s, &mut t, 500, session, &mut out);
        assert!(s.busy());
        assert!(sent(&out).iter().all(|p| !p.last));
        s.message(Msg::Begin(2), t);
        s.message(Msg::Chunk { capture: 2, rate: 48_000.0, samples: vec![0.1; 500] }, t);
        run_for(&mut s, &mut t, 100, session, &mut out);
        s.message(Msg::End(2), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 100, session, &mut out);
        assert!(!s.busy());
        let p = sent(&out);
        // The pause went as silence, at the pace (500 ms, and the first 40
        // ms of credit): the next capture's samples follow it; the end only
        // at the switch.
        assert!(continuous(&p));
        assert_eq!(runs(&p), [(x, 1_000), (0, 24_920), (x, 500)]);
        assert_eq!(p.iter().map(|p| p.last).collect::<Vec<_>>(), [vec![false; 55], vec![true]].concat());
    }

    #[test]
    fn a_restart_gap_of_four_seconds_goes_out_as_silence() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        let session = Some((7, DATAGRAM));
        let x = sample_from_f32(0.1);
        // Before the burst's first samples, nothing: the PC has not
        // switched its default yet.
        s.message(Msg::Begin(1), t);
        run_for(&mut s, &mut t, 50, session, &mut out);
        assert!(out.is_empty());
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 960] }, t);
        run_for(&mut s, &mut t, 30, session, &mut out);
        assert_eq!(out.len(), 2);
        // The Mac's input changes: the next capture gives its first buffer
        // 4 s later.
        s.message(Msg::End(1), t);
        let mut per_tick = Vec::new();
        for tick in 0..400 {
            if tick == 100 {
                s.message(Msg::Begin(2), t);
            }
            let before = out.len();
            run_for(&mut s, &mut t, 10, session, &mut out);
            per_tick.push(out.len() - before);
        }
        // A packet each 10 ms, after the first tick spent the credit (40 ms).
        assert_eq!(per_tick[0], 5);
        assert!(per_tick[1..].iter().all(|&n| n == 1));
        assert!(s.busy());
        s.message(Msg::Chunk { capture: 2, rate: 48_000.0, samples: vec![0.1; 4_800] }, t);
        // The new capture's samples go at once, and no silence after them.
        run_for(&mut s, &mut t, 100, session, &mut out);
        let at = out.len();
        run_for(&mut s, &mut t, 50, session, &mut out);
        assert_eq!(out.len(), at);
        s.message(Msg::End(2), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 30, session, &mut out);
        assert!(!s.busy());
        let p = sent(&out);
        assert!(continuous(&p));
        assert_eq!(runs(&p), [(x, 960), (0, 4_000 * 48 + 1_920), (x, 4_800)]);
        // The one LAST is the switch's.
        assert_eq!(p.iter().filter(|p| p.last).count(), 1);
        assert!(p.last().is_some_and(|p| p.last && p.len == 0));
    }

    #[test]
    fn no_packet_holds_more_than_the_host_takes_at_the_largest_datagram() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        let session = Some((7, MAX_DATAGRAM));
        let x = sample_from_f32(0.1);
        s.message(Msg::Begin(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 4_801] }, t);
        run_for(&mut s, &mut t, 30, session, &mut out);
        // A restart: half a second of silence, then a buffer that does not
        // fill its last packet.
        s.message(Msg::End(1), t);
        s.message(Msg::Begin(2), t);
        run_for(&mut s, &mut t, 500, session, &mut out);
        s.message(Msg::Chunk { capture: 2, rate: 48_000.0, samples: vec![0.1; 1_001] }, t);
        s.message(Msg::End(2), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 30, session, &mut out);
        assert!(!s.busy());
        // sent() parses each packet, and the parser refuses one over the limit.
        let p = sent(&out);
        assert!(p.iter().all(|p| p.len <= MAX_PACKET_SAMPLES));
        assert!(p.iter().any(|p| p.len == MAX_PACKET_SAMPLES));
        assert!(continuous(&p));
        let r = runs(&p);
        assert_eq!(r.first(), Some(&(x, 4_801)));
        assert!(r.iter().any(|&(v, n)| v == 0 && n >= 12_000));
        assert!(r.last().is_some_and(|&(v, n)| v == x && n == 1_001));
    }

    #[test]
    fn a_restart_that_fails_after_its_silence_ends_the_burst() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        let session = Some((7, DATAGRAM));
        s.message(Msg::Begin(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 960] }, t);
        run_for(&mut s, &mut t, 30, session, &mut out);
        s.message(Msg::End(1), t);
        s.message(Msg::Begin(2), t);
        run_for(&mut s, &mut t, 1_000, session, &mut out);
        // The next capture fails after a second of trying: the switch goes
        // off.
        s.message(Msg::End(2), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 30, session, &mut out);
        assert!(!s.busy());
        let p = sent(&out);
        assert!(continuous(&p));
        let last: Vec<_> = p.iter().filter(|p| p.last).map(|p| (p.start, p.len)).collect();
        assert_eq!(last, [(960 + 48_000 + 1_920, 0)]);
        assert!(p.last().is_some_and(|p| p.last));
    }

    #[test]
    fn a_restart_that_fails_ends_the_burst_that_sent() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        let session = Some((7, DATAGRAM));
        s.message(Msg::Begin(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 960] }, t);
        run_for(&mut s, &mut t, 30, session, &mut out);
        s.message(Msg::End(1), t);
        // The next capture fails to start, and the switch goes off.
        s.message(Msg::Begin(2), t);
        s.message(Msg::End(2), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 30, session, &mut out);
        let got: Vec<_> = sent(&out).iter().map(|p| (p.start, p.len, p.last)).collect();
        assert_eq!(got, [(0, 480, false), (480, 480, false), (960, 0, true)]);
        assert!(!s.busy());
    }

    #[test]
    fn switched_back_on_before_its_tail_went_the_burst_goes_on() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        let session = Some((7, DATAGRAM));
        s.message(Msg::Begin(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 9_600] }, t);
        s.message(Msg::End(1), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 50, session, &mut out);
        s.message(Msg::Begin(2), t);
        s.message(Msg::Chunk { capture: 2, rate: 48_000.0, samples: vec![0.1; 480] }, t);
        run_for(&mut s, &mut t, 300, session, &mut out);
        assert!(sent(&out).iter().all(|p| !p.last));
        s.message(Msg::End(2), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 20, session, &mut out);
        let p = sent(&out);
        assert_eq!(p.len(), 22);
        assert!(p.windows(2).all(|w| w[1].start == w[0].start + w[0].len as u32));
        assert!(p[21].last && p[21].start == 10_080 && p[21].len == 0);
    }

    #[test]
    fn the_queued_tail_still_goes_at_its_pace_after_the_switch_is_off() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        s.message(Msg::Begin(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 9_600] }, t);
        s.message(Msg::End(1), t);
        s.message(Msg::Off, t);
        s.tick(t, Some((1, DATAGRAM)), &mut |p| out.push(p.to_vec()));
        assert_eq!(out.len(), 4);
        assert!(s.busy());
        run_for(&mut s, &mut t, 160, Some((1, DATAGRAM)), &mut out);
        let p = sent(&out);
        // 20 packets, then the LAST one, empty: nothing was left over.
        assert_eq!(p.len(), 21);
        assert!(p[..20].iter().all(|p| p.len == 480 && !p.last));
        assert!(p[20].last && p[20].start == 9_600 && p[20].len == 0);
        assert!(!s.busy());
    }

    #[test]
    fn a_buffer_from_an_ended_capture_is_dropped() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        s.message(Msg::Begin(1), t);
        s.message(Msg::End(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 4_800] }, t);
        run_for(&mut s, &mut t, 200, Some((1, DATAGRAM)), &mut out);
        assert!(out.is_empty());
        // Nor is it taken once the next capture is on.
        s.message(Msg::Begin(2), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 4_800] }, t);
        assert_eq!(s.pacer.queued(), 0);
    }

    #[test]
    fn a_burst_that_sent_nothing_ends_without_a_packet() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        // Off with no burst at all: the switch failed before any capture.
        s.message(Msg::Off, t);
        assert!(!s.busy());
        s.message(Msg::Begin(1), t);
        s.message(Msg::End(1), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 100, Some((1, DATAGRAM)), &mut out);
        assert!(out.is_empty());
        assert!(!s.busy());
    }

    #[test]
    fn a_burst_ends_only_in_the_session_it_sent_in() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        s.message(Msg::Begin(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 960] }, t);
        run_for(&mut s, &mut t, 30, Some((1, DATAGRAM)), &mut out);
        assert_eq!(out.len(), 2);
        // A reconnect: the new host has not heard this burst begin.
        s.message(Msg::End(1), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 30, Some((2, DATAGRAM)), &mut out);
        assert_eq!(out.len(), 2);
        assert!(!s.busy());
    }

    #[test]
    fn a_new_session_starts_its_stream_over() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        s.message(Msg::Begin(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 960] }, t);
        run_for(&mut s, &mut t, 30, Some((1, DATAGRAM)), &mut out);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 960] }, t);
        run_for(&mut s, &mut t, 30, Some((2, DATAGRAM)), &mut out);
        let starts: Vec<_> = sent(&out).iter().map(|p| p.start).collect();
        assert_eq!(starts, [0, 480, 0, 480]);
    }

    #[test]
    fn without_a_session_that_takes_it_nothing_is_kept_or_sent() {
        let mut t = Instant::now();
        let mut s = Sender::new(t);
        let mut out = Vec::new();
        s.message(Msg::Begin(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.1; 4_800] }, t);
        run_for(&mut s, &mut t, 50, None, &mut out);
        assert!(out.is_empty());
        assert_eq!(s.pacer.queued(), 0);
        s.message(Msg::End(1), t);
        s.message(Msg::Off, t);
        run_for(&mut s, &mut t, 50, None, &mut out);
        assert!(out.is_empty());
        assert!(!s.busy());
    }

    #[test]
    fn a_full_way_to_the_sender_drops_the_buffer_without_waiting() {
        let (tx, rx) = channel();
        let chunk = || Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.0; 4_800] };
        for _ in 0..QUEUE {
            assert!(tx.try_send(chunk()).is_ok());
        }
        assert!(matches!(tx.try_send(chunk()), Err(std::sync::mpsc::TrySendError::Full(_))));
        drop(rx.recv());
        assert!(tx.try_send(chunk()).is_ok());
    }

    #[test]
    fn three_restarts_in_thirty_seconds_then_none() {
        let mut t = Instant::now();
        let mut r = Restarts::default();
        assert!(r.allow(t));
        t += Duration::from_secs(10);
        assert!(r.allow(t));
        assert!(r.allow(t));
        assert!(!r.allow(t));
        // The first is 30 s old: one more.
        t += Duration::from_secs(20);
        assert!(r.allow(t));
        assert!(!r.allow(t + Duration::from_secs(9)));
        r.clear();
        assert!(r.allow(t));
    }

    #[test]
    fn the_level_steps_from_silence_to_full_scale() {
        assert_eq!(level_step(-120.0), 0);
        assert_eq!(level_step(-60.0), 0);
        assert_eq!(level_step(-30.0), LEVEL_STEPS / 2);
        assert_eq!(level_step(0.0), LEVEL_STEPS);
        assert_eq!(level_step(3.0), LEVEL_STEPS);
    }

    #[test]
    fn the_level_is_shown_when_it_changes_and_cleared_when_off() {
        let t = Instant::now();
        let mut s = Sender::new(t);
        s.message(Msg::Begin(1), t);
        assert_eq!(s.take_level(true), None);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.0; 4_800] }, t);
        assert_eq!(s.take_level(true), Some(Some(0)));
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.0; 4_800] }, t);
        assert_eq!(s.take_level(true), None);
        // A full-scale square wave.
        let square: Vec<f32> = (0..4_800).map(|i| if i % 2 == 0 { 1.0 } else { -1.0 }).collect();
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: square }, t);
        assert_eq!(s.take_level(true), Some(Some(LEVEL_STEPS)));
        s.message(Msg::End(1), t);
        s.message(Msg::Off, t);
        assert_eq!(s.take_level(true), Some(None));
    }

    #[test]
    fn the_level_goes_to_the_menu_only_while_its_settings_are_open() {
        let t = Instant::now();
        let mut s = Sender::new(t);
        let square: Vec<f32> = (0..4_800).map(|i| if i % 2 == 0 { 1.0 } else { -1.0 }).collect();
        s.message(Msg::Begin(1), t);
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: square.clone() }, t);
        assert_eq!(s.take_level(false), None, "closed: nothing, however it changes");
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: square.clone() }, t);
        assert_eq!(s.take_level(false), None);
        // Opened: the level as it is, though it did not change since.
        assert_eq!(s.take_level(true), Some(Some(LEVEL_STEPS)));
        assert_eq!(s.take_level(true), None);
        // Closed and opened again with the level unchanged: given again.
        assert_eq!(s.take_level(false), None);
        assert_eq!(s.take_level(true), Some(Some(LEVEL_STEPS)));
        s.message(Msg::Chunk { capture: 1, rate: 48_000.0, samples: vec![0.0; 4_800] }, t);
        assert_eq!(s.take_level(true), Some(Some(0)));
    }
}
