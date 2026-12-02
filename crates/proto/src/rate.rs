//! Receiver-driven bitrate control.
//!
//! The stream has no jitter buffer to hide congestion behind, so the client
//! watches for its earliest signs - frames arriving later than they used to,
//! repairs, unrecoverable loss - and asks the host for a lower bitrate before
//! the delay becomes visible, then probes back up while the path keeps up.
//!
//! On a still screen a hardware encoder may hold a frame until its next
//! input. The host then re-sends the last image after 100 ms, which releases
//! the held frame with its old capture stamp, and the re-sent one follows a
//! few ms behind. The held frame looks 100 ms late, as if it had queued,
//! although the path is idle: its delay sample is corrected (see
//! `held_sample`) so that a few frames a second do not cut the bitrate. Only
//! frames captured about one nudge apart can be corrected, so a burst after a
//! stall, or a queue, is measured as before at any other frame rate.

/// What the receiver observed during one interval (about a second).
#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    /// Frames that arrived in the interval.
    pub frames: u64,
    /// Mean of the delay samples resolved in the interval, None if there was
    /// none. A frame's sample is (arrival - capture) on one clock, less the
    /// time the encoder held it, if it did. It is known once the next frame
    /// arrives, so the last frame of an interval counts in the next one, or
    /// raw in this one if it arrived too long ago to look held (see
    /// `RateControl::end_interval`).
    pub delay_avg_us: Option<u64>,
    /// Minimum (arrival - capture) of the frames that arrived in the
    /// interval, never corrected.
    pub delay_min_us: Option<u64>,
    /// Frames lost for good (a keyframe was needed).
    pub dropped: u64,
    /// Retransmission requests sent.
    pub nacks: u64,
    pub rtt_us: u64,
}

/// How much shorter than the gap to the next capture a frame's excess delay
/// may be, for the frame to count as held.
const HELD_SLACK_US: u64 = 10_000;

/// The capture gaps, on the host clock, between a held frame and the nudge
/// that released it. They mirror the host's fixed nudge period, which no
/// message carries: 100 ms since v0.1.0 (the same at v0.3.0 and v0.3.1). The
/// host re-sends its last image once more than 100 ms have passed since it
/// last submitted one, checking at least every 4 ms. The held frame was
/// stamped when it was captured, before that submit, so the gap is above
/// 100 ms; 5 ms below that is margin. Above: up to 4 ms of polling, up to one
/// frame slot (16.7 ms at 60 fps) if the held frame had to wait for its turn,
/// and a few ms to convert and submit it, about 121 ms in all, plus margin.
/// The encoder may also wait for an input slot before the submit
/// (`take_credit` on the host, up to one frame interval), so the worst case
/// is about 137 ms. A host with another period, a frame that waited a slower
/// slot, or one that waited that long, is measured raw, as before.
const NUDGE_GAP_MIN_US: u64 = 95_000;
const NUDGE_GAP_MAX_US: u64 = 130_000;

/// One interval's delay samples, fed frame by frame.
#[derive(Debug, Default)]
struct Interval {
    frames: u64,
    raw_min_us: Option<u64>,
    sum_us: u64,
    samples: u64,
    held: u64,
}

/// The newest frame: its delay sample waits for the next frame.
#[derive(Clone, Copy, Debug)]
struct Pending {
    id: u32,
    /// Host clock at capture.
    ts_us: u64,
    /// Local clock when its first fragment arrived.
    rx_us: u64,
    /// Arrival - capture, on the local clock.
    raw_us: u64,
}

#[derive(Debug)]
pub struct RateControl {
    current: u32,
    requested: u32,
    min: u32,
    max: u32,
    /// Delay of an uncongested path, tracked as a slowly rising minimum.
    base_delay_us: Option<u64>,
    clean_intervals: u32,
    interval: Interval,
    pending: Option<Pending>,
    /// Held frames since the session began.
    held_total: u64,
}

impl RateControl {
    /// `max == 0` disables control (the source has no adjustable bitrate).
    pub fn new(start_kbps: u32, max_kbps: u32) -> RateControl {
        let max = max_kbps.max(start_kbps);
        RateControl {
            current: start_kbps,
            requested: start_kbps,
            min: 1_000.min(start_kbps.max(1)),
            max: if max_kbps == 0 { 0 } else { max },
            base_delay_us: None,
            clean_intervals: 0,
            interval: Interval::default(),
            pending: None,
            held_total: 0,
        }
    }

    pub fn current_kbps(&self) -> u32 {
        self.current
    }

    /// Feed one delivered frame, in delivery order (by id, with gaps where
    /// frames were lost): its id, its capture stamp on the host clock, the
    /// same converted to the local clock (None until the clocks are synced),
    /// and the local time its first fragment arrived.
    pub fn frame(&mut self, id: u32, ts_us: u64, capture_us: Option<u64>, rx_us: u64) {
        let raw = capture_us.map(|c| rx_us.saturating_sub(c));
        self.interval.frames += 1;
        if let Some(raw) = raw {
            self.interval.raw_min_us = Some(self.interval.raw_min_us.map_or(raw, |m| m.min(raw)));
        }
        if let Some(prev) = self.pending.take() {
            // The base as it stands, lowered by this interval's delays so far.
            let base = match (self.base_delay_us, self.interval.raw_min_us) {
                (Some(b), Some(m)) => Some(b.min(m)),
                (b, m) => b.or(m),
            };
            // Only the very next frame tells whether `prev` was held: after a
            // gap in ids, `prev` is measured as it arrived.
            let held = match base {
                Some(base) if id == prev.id.wrapping_add(1) => held_sample(&prev, ts_us, rx_us, base),
                _ => None,
            };
            if held.is_some() {
                self.interval.held += 1;
                self.held_total += 1;
            }
            self.interval.sum_us += held.unwrap_or(prev.raw_us);
            self.interval.samples += 1;
        }
        self.pending = raw.map(|raw_us| Pending { id, ts_us, rx_us, raw_us });
    }

    /// Frames fed since the interval began whose delay sample was corrected
    /// because the encoder held them.
    pub fn held(&self) -> u64 {
        self.interval.held
    }

    /// The same count since the session began, across every interval.
    pub fn held_total(&self) -> u64 {
        self.held_total
    }

    /// Ends the interval fed by `frame` at `now_us` (the clock of `rx_us`)
    /// and returns its sample, with the loss counts and round trip measured
    /// over it.
    ///
    /// The last frame's delay is still pending: it counts in the next
    /// interval, unless the frame arrived more than `NUDGE_GAP_MAX_US` ago.
    /// It can no longer look held then, as that needs its successor within a
    /// quarter of the gap, so its raw delay counts in this interval. A
    /// pending delay thus counts at most once, in the next interval at the
    /// latest; one that falls in an interval without frames is dropped with
    /// it (`update` ignores such an interval). A held frame whose successor
    /// started arriving in time but took more than about 97 ms more to
    /// repair (130 ms less a quarter gap), with an interval closing
    /// meanwhile, is measured raw, as in 0.3.2.
    pub fn end_interval(&mut self, now_us: u64, dropped: u64, nacks: u64, rtt_us: u64) -> Sample {
        if self.pending.is_some_and(|p| now_us.saturating_sub(p.rx_us) > NUDGE_GAP_MAX_US) {
            if let Some(p) = self.pending.take() {
                self.interval.sum_us += p.raw_us;
                self.interval.samples += 1;
            }
        }
        let iv = std::mem::take(&mut self.interval);
        Sample {
            frames: iv.frames,
            delay_avg_us: (iv.samples > 0).then(|| iv.sum_us / iv.samples),
            delay_min_us: iv.raw_min_us,
            dropped,
            nacks,
            rtt_us,
        }
    }

    /// `end_interval`, then `update` with its sample.
    pub fn close_interval(&mut self, now_us: u64, dropped: u64, nacks: u64, rtt_us: u64) -> Option<u32> {
        let s = self.end_interval(now_us, dropped, nacks, rtt_us);
        self.update(&s)
    }

    /// Feed one interval; returns a bitrate to request from the host, if it
    /// should change.
    pub fn update(&mut self, s: &Sample) -> Option<u32> {
        if self.max == 0 || s.frames == 0 {
            return None;
        }
        if let Some(min) = s.delay_min_us {
            // Let the baseline creep up so a route change is eventually forgotten.
            let crept = self.base_delay_us.map(|b| b + 300);
            self.base_delay_us = Some(crept.map_or(min, |b| b.min(min)));
        }
        let queued = match (s.delay_avg_us, self.base_delay_us) {
            (Some(avg), Some(base)) => avg.saturating_sub(base),
            _ => 0,
        };
        let queue_limit = (2 * s.rtt_us).clamp(25_000, 150_000);

        if s.dropped > 0 || queued > queue_limit {
            self.current = ((self.current as u64 * 3 / 4) as u32).max(self.min);
            self.clean_intervals = 0;
        } else if s.nacks * 5 > s.frames {
            // Frequent repairs without delay build-up: ease off gently.
            self.current = ((self.current as u64 * 9 / 10) as u32).max(self.min);
            self.clean_intervals = 0;
        } else {
            self.clean_intervals += 1;
            if self.clean_intervals >= 3 && self.current < self.max {
                self.current = ((self.current as u64 * 11 / 10) as u32 + 100).min(self.max);
            }
        }
        // Skip changes too small to matter.
        let diff = self.current.abs_diff(self.requested);
        if diff * 25 >= self.requested || (self.current == self.max && diff != 0) {
            self.requested = self.current;
            Some(self.current)
        } else {
            None
        }
    }
}

/// The delay sample of `prev` if the encoder held it, given the next frame
/// (its capture stamp on the host clock and its arrival): None if `prev`
/// does not look held.
///
/// Held: the two were captured about one nudge apart (`NUDGE_GAP_MIN_US`
/// to `NUDGE_GAP_MAX_US`), they arrived within a quarter of that, and `prev`
/// waited, beyond the base, at least about that long. Its sample is then one
/// capture gap shorter, never below the base. A frame that arrived after the
/// next one (lost whole, then repaired) is measured raw: what it waited was
/// the repair. A queue that grows or stands lets frames out no closer
/// together than they were captured, so it is still measured raw. A queue
/// that empties four times faster than frames come, like a burst after a
/// stall, looks held only from a sender at about 10 fps, whose frames are a
/// nudge apart: each of them counts one gap less.
///
/// Two other cases cut where the old mean did not, both because a frame's
/// sample counts when its successor arrives. Modelled only, at a round trip
/// of 0.1 ms (a queue limit of 25 ms), one cut to 3/4 each:
/// - A busy interval whose last frame is D ms later than the others and
///   arrives in the last 130 ms before the close, with little motion after
///   it. That frame counts in the next interval, beside few others, where
///   the old mean spread D over the whole interval. It cuts once D exceeds
///   the limit times that interval's samples: above 50 ms with one frame
///   after it, above 75 ms with two.
/// - A sparse interval whose only resolved sample is a high early one,
///   because its low last frame is still pending at the close. It cuts once
///   that sample is more than 25 ms beyond the base; the old mean, which
///   counted the low frame too, cut only beyond 50 ms.
///
/// No cheap rule found removes either without creating another case.
fn held_sample(prev: &Pending, ts_us: u64, rx_us: u64, base_us: u64) -> Option<u64> {
    let gap = ts_us.checked_sub(prev.ts_us).filter(|g| (NUDGE_GAP_MIN_US..=NUDGE_GAP_MAX_US).contains(g))?;
    let apart = rx_us.checked_sub(prev.rx_us)?;
    let excess = prev.raw_us.saturating_sub(base_us);
    (apart.saturating_mul(4) <= gap && excess.saturating_add(HELD_SLACK_US) >= gap)
        .then(|| prev.raw_us.saturating_sub(gap).max(base_us))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(delay: u64) -> Sample {
        Sample { frames: 60, delay_avg_us: Some(delay + 2_000), delay_min_us: Some(delay), dropped: 0, nacks: 0, rtt_us: 20_000 }
    }

    #[test]
    fn disabled_without_a_ceiling() {
        let mut rc = RateControl::new(0, 0);
        assert_eq!(rc.update(&Sample { frames: 60, dropped: 5, ..Default::default() }), None);
    }

    #[test]
    fn ramps_up_to_the_ceiling_on_a_clean_path() {
        let mut rc = RateControl::new(10_000, 30_000);
        let mut last = 10_000;
        for _ in 0..40 {
            if let Some(k) = rc.update(&clean(15_000)) {
                assert!(k > last && k <= 30_000);
                last = k;
            }
        }
        assert_eq!(last, 30_000);
        assert_eq!(rc.update(&clean(15_000)), None, "stays put at the ceiling");
    }

    #[test]
    fn backs_off_when_delay_builds_and_recovers() {
        let mut rc = RateControl::new(20_000, 20_000);
        for _ in 0..5 {
            assert_eq!(rc.update(&clean(15_000)), None);
        }
        // queue grows by 80 ms
        let congested =
            Sample { frames: 60, delay_avg_us: Some(95_000), delay_min_us: Some(60_000), dropped: 0, nacks: 2, rtt_us: 20_000 };
        assert_eq!(rc.update(&congested), Some(15_000));
        assert_eq!(rc.update(&congested), Some(11_250));
        // path clears: three quiet intervals, then climb
        assert_eq!(rc.update(&clean(15_000)), None);
        assert_eq!(rc.update(&clean(15_000)), None);
        let up = rc.update(&clean(15_000)).unwrap();
        assert!(up > 11_250);
        for _ in 0..30 {
            rc.update(&clean(15_000));
        }
        assert_eq!(rc.current_kbps(), 20_000);
    }

    #[test]
    fn loss_reduces_and_never_goes_below_the_floor() {
        let mut rc = RateControl::new(4_000, 4_000);
        for _ in 0..30 {
            rc.update(&Sample { frames: 60, dropped: 1, rtt_us: 5_000, ..Default::default() });
        }
        assert_eq!(rc.current_kbps(), 1_000);
        // occasional repairs on Wi-Fi are not congestion
        let mut rc = RateControl::new(30_000, 30_000);
        for _ in 0..10 {
            let s = Sample { nacks: 3, ..clean(3_000) };
            assert_eq!(rc.update(&s), None);
        }
        assert_eq!(rc.current_kbps(), 30_000);
    }

    // Per-frame traces.

    /// The host clock runs this far ahead of the client's: capture gaps are
    /// read on the host clock, delays on the client's.
    const HOST_AHEAD: u64 = 7_000_000;
    /// Loopback, in the still-screen traces.
    const NET: u64 = 150;

    /// A delivered frame: capture and first arrival, both on the client clock.
    #[derive(Clone, Copy, Debug)]
    struct F {
        id: u32,
        cap: u64,
        rx: u64,
    }

    /// Each interval's outcome for one trace, through the per-frame feed
    /// (`new`) and through the raw mean of the frames that arrived in the
    /// interval, as the session computed it before held frames were
    /// recognised (`old`).
    #[derive(Default)]
    struct Run {
        new_req: Vec<Option<u32>>,
        old_req: Vec<Option<u32>>,
        new_kbps: Vec<u32>,
        old_kbps: Vec<u32>,
        held: Vec<u64>,
        samples: Vec<Sample>,
    }

    /// `n` intervals closing a second apart, as the session loop closes them.
    fn ends(n: u64, phase: u64) -> Vec<u64> {
        (1..=n).map(|k| phase + k * 1_000_000 + 500).collect()
    }

    /// `loss`: (interval, frames dropped, nacks sent).
    fn run(trace: &[F], ends: &[u64], rtt_us: u64, start: u32, max: u32, loss: &[(usize, u64, u64)]) -> Run {
        let mut new = RateControl::new(start, max);
        let mut old = RateControl::new(start, max);
        let mut r = Run::default();
        let mut frames = trace.iter().peekable();
        for (k, &end) in ends.iter().enumerate() {
            let (dropped, nacks) = loss.iter().find(|l| l.0 == k).map_or((0, 0), |l| (l.1, l.2));
            let (mut n, mut sum, mut min) = (0u64, 0u64, u64::MAX);
            while let Some(f) = frames.next_if(|f| f.rx < end) {
                new.frame(f.id, f.cap + HOST_AHEAD, Some(f.cap), f.rx);
                let raw = f.rx.saturating_sub(f.cap);
                n += 1;
                sum += raw;
                min = min.min(raw);
            }
            // `held` counts this interval only; the total runs on.
            r.held.push(new.held());
            let s = new.end_interval(end, dropped, nacks, rtt_us);
            assert_eq!(new.held_total(), r.held.iter().sum::<u64>(), "interval {k}");
            r.samples.push(s);
            r.new_req.push(new.update(&s));
            r.new_kbps.push(new.current_kbps());
            let o = Sample {
                frames: n,
                delay_avg_us: (n > 0).then(|| sum / n),
                delay_min_us: (n > 0).then_some(min),
                dropped,
                nacks,
                rtt_us,
            };
            r.old_req.push(old.update(&o));
            r.old_kbps.push(old.current_kbps());
        }
        r
    }

    /// The first interval that lowered the bitrate.
    fn first_cut(kbps: &[u32], start: u32) -> Option<usize> {
        let mut prev = start;
        kbps.iter().position(|&k| {
            let cut = k < prev;
            prev = k;
            cut
        })
    }

    /// A still screen whose only change is a caret blinking every 530 ms, on
    /// an encoder that holds each frame until its next input: a second change
    /// `x` ms after the blink (`extras`: blink, x), or else the host's nudge,
    /// stamped 100 ms after the last submit plus 0.3-4 ms of polling, whose
    /// frame follows the released one by 1.5-3.5 ms. Encoding takes 2-4.5 ms.
    fn still_screen(seconds: u64, extras: &[(u64, u64)]) -> Vec<F> {
        let mut sends = Vec::new(); // (capture, on the wire)
        let (mut blink, mut t) = (0u64, 50_000u64);
        while t < seconds * 1_000_000 {
            let enc = 2_000 + blink * 7_919 % 2_500;
            let mut held = t;
            if let Some(&(_, x)) = extras.iter().find(|e| e.0 == blink) {
                // The second change releases the first, and is held in turn:
                // this holds only while it comes before the nudge.
                assert!(x * 1_000 < 100_300, "x {x}: the nudge would release the blink first");
                held = t + x * 1_000;
                sends.push((t, held + enc));
            }
            let nudge = held + 100_000 + 300 + blink * 1_723 % 3_700;
            sends.push((held, nudge + enc));
            sends.push((nudge, nudge + enc + 1_500 + blink * 31 % 2_000));
            blink += 1;
            t += 530_000;
        }
        sends.iter().enumerate().map(|(i, &(cap, wire))| F { id: 1_000 + i as u32, cap, rx: wire + NET }).collect()
    }

    /// Second changes within 100 ms of a blink, by blink. The one a second
    /// change releases is not recognised as held (the change that releases it
    /// is held in turn, so the two do not arrive together): it counts x ms
    /// of delay. Whether that cuts depends on how many short delays share its
    /// interval. With a blink every 530 ms, as here, the first cuts come at
    /// about 98 ms (see `a_second_change_late_after_a_blink_cuts_at_most_once`).
    /// A pair of changes seconds away from any other frame has fewer short
    /// delays beside it: it cuts in every phase from about 52 ms, and in a
    /// few phases from about 28 ms. The raw mean cut there at any x.
    const EXTRAS: [(u64, u64); 4] = [(5, 20), (17, 40), (30, 55), (44, 70)];

    #[test]
    fn a_still_screen_whose_encoder_holds_frames_keeps_its_bitrate() {
        let trace = still_screen(30, &EXTRAS);
        // The trace looks like the host's 5 s lines on a still screen.
        for w in 0..6 {
            let c2w: Vec<u64> = trace.iter().filter(|f| (f.rx - NET) / 5_000_000 == w).map(|f| f.rx - NET - f.cap).collect();
            let fps = c2w.len() as f64 / 5.0;
            let mean = c2w.iter().sum::<u64>() as f64 / c2w.len() as f64 / 1_000.0;
            let max = *c2w.iter().max().unwrap() as f64 / 1_000.0;
            assert!(
                (2.6..=4.8).contains(&fps) && (25.0..=75.0).contains(&mean) && (100.0..=110.0).contains(&max),
                "{w}: {fps} fps, capture to wire {mean} ms on average, {max} ms at most"
            );
        }
        for phase in (0..1_000_000).step_by(25_000) {
            let r = run(&trace, &ends(30, phase), 100, 17_600, 17_600, &[]);
            assert_eq!(first_cut(&r.new_kbps, 17_600), None, "phase {phase}: {:?}", r.samples);
            assert!(r.new_req.iter().all(Option::is_none), "phase {phase}");
            assert!(r.held.iter().sum::<u64>() >= 50, "phase {phase}: {:?}", r.held);
            // The raw mean cut from the first interval, down to the floor.
            assert_eq!(first_cut(&r.old_kbps, 17_600), Some(0), "phase {phase}");
            assert_eq!(r.old_kbps.last(), Some(&1_000), "phase {phase}");
        }
    }

    #[test]
    fn a_frame_released_by_a_second_change_is_measured_raw() {
        // The blink (id 0) is held until a change 80 ms later (id 1)
        // releases it; that one is held until the nudge (id 2).
        let mut rc = RateControl::new(17_600, 17_600);
        rc.frame(0, HOST_AHEAD, Some(0), 83_000);
        rc.frame(1, HOST_AHEAD + 80_000, Some(80_000), 183_000);
        rc.frame(2, HOST_AHEAD + 180_000, Some(180_000), 185_000);
        assert_eq!(rc.held(), 1);
        let s = rc.end_interval(185_000, 0, 0, 100);
        // 83 ms for the blink; the change, corrected, at the 5 ms base.
        assert_eq!((s.frames, s.delay_avg_us, s.delay_min_us), (3, Some(44_000), Some(5_000)));
    }

    #[test]
    fn a_second_change_late_after_a_blink_cuts_at_most_once() {
        // Four of the caret's blinks, 6.4-7.4 s apart, each followed by a second
        // change x ms later: the blink counts x ms raw, beside the short
        // delays of the frames around it, the neighbouring blinks' included.
        // On this trace no phase cuts up to 95 ms; at 100 ms, 22 of the 40
        // phases cut, 25 times in all. Those counts are this trace's only: a
        // pair of changes far from any other frame has fewer short delays
        // beside it (see `EXTRAS`). A cut comes where a blink resolves, once
        // per change at most, and the bitrate is back within 5 intervals: two
        // clean ones, then three raises of 10 % from a cut of 25 %. At 100 ms
        // the second change still comes before the nudge, which waits at
        // least 0.3 ms more.
        let blinks = [5u64, 17, 30, 44];
        for (x, cuts) in [(75, 0), (80, 0), (85, 0), (90, 0), (95, 0), (100, 25)] {
            let extras = blinks.map(|b| (b, x));
            let trace = still_screen(30, &extras);
            let mut cuts_seen = 0;
            for phase in (0..1_000_000).step_by(25_000) {
                let ends = ends(30, phase);
                // The interval where each blink's sample resolves: when the
                // second change arrives.
                let resolves: Vec<usize> = blinks
                    .iter()
                    .map(|b| {
                        let i = trace.iter().position(|f| f.cap == 50_000 + b * 530_000).unwrap();
                        ends.iter().position(|&e| trace[i + 1].rx < e).unwrap()
                    })
                    .collect();
                let r = run(&trace, &ends, 100, 17_600, 17_600, &[]);
                let mut prev = 17_600;
                for (k, &kbps) in r.new_kbps.iter().enumerate() {
                    if kbps < prev {
                        cuts_seen += 1;
                        assert!(resolves.contains(&k), "x {x}, phase {phase}: cut at {k}, blinks resolve at {resolves:?}");
                        assert!(r.new_kbps[k + 5] >= prev, "x {x}, phase {phase}: {:?}", r.new_kbps);
                    }
                    prev = kbps;
                }
                assert_eq!(r.new_kbps.last(), Some(&17_600), "x {x}, phase {phase}");
            }
            assert_eq!(cuts_seen, cuts, "x {x}");
        }
    }

    #[test]
    fn only_a_capture_gap_near_the_nudge_counts_as_held() {
        // A 5 ms path. Frame 2 waits exactly one gap more, and the next one
        // arrives 2 ms after it. 121 ms: a frame that waited a 60 fps slot,
        // and 4 ms of polling.
        let cases = [(50_000, 0), (94_999, 0), (95_000, 1), (100_000, 1), (121_000, 1), (130_000, 1), (130_001, 0), (200_000, 0)];
        for (gap, held) in cases {
            let mut rc = RateControl::new(17_600, 17_600);
            rc.frame(1, HOST_AHEAD, Some(0), 5_000);
            rc.frame(2, HOST_AHEAD + 50_000, Some(50_000), 55_000 + gap);
            rc.frame(3, HOST_AHEAD + 50_000 + gap, Some(50_000 + gap), 57_000 + gap);
            assert_eq!(rc.held(), held, "gap {gap}");
            // Closing the interval starts a new count, not a new total.
            let _ = rc.close_interval(57_000 + gap, 0, 0, 100);
            assert_eq!((rc.held(), rc.held_total()), (0, held), "gap {gap}");
        }
    }

    /// Frames `latency` (+ 0-2 ms) after their capture, `gap(i)` apart.
    fn steady(n: u32, latency: u64, gap: impl Fn(u32) -> u64) -> Vec<F> {
        let mut cap = 0;
        (0..n)
            .map(|i| {
                let f = F { id: i, cap, rx: cap + latency + (i as u64 * 7 % 3) * 1_000 };
                cap += gap(i);
                f
            })
            .collect()
    }

    #[test]
    fn steady_motion_decides_as_the_raw_mean_did() {
        // Some loss too, so that both cut and climb back.
        let loss = [(6, 1, 0), (7, 0, 30), (15, 2, 0)];
        // Latency above the frame gap; frames 16.7 and 40 ms apart.
        let lan = steady(3_000, 20_000, |i| if i % 5 == 3 { 40_000 } else { 16_667 });
        // Through the relay: 60 ms, frames 37-71 ms apart.
        let relay = steady(3_000, 60_000, |i| 37_000 + i as u64 * 13_337 % 34_000);
        // 10 fps, frames a nudge apart, on both paths: none waits anywhere
        // near a capture gap beyond the base (0-2 ms, against 90 ms), so none
        // is held, whatever their spacing.
        let ten_lan = steady(400, 20_000, |_| 100_000);
        let ten_relay = steady(400, 60_000, |_| 100_000);
        for (trace, rtt) in [(lan, 2_000), (relay, 40_000), (ten_lan, 2_000), (ten_relay, 40_000)] {
            let r = run(&trace, &ends(30, 0), rtt, 8_000, 30_000, &loss);
            assert_eq!(r.new_req, r.old_req, "rtt {rtt}");
            assert_eq!(r.new_kbps, r.old_kbps, "rtt {rtt}");
            assert_eq!(r.held.iter().sum::<u64>(), 0, "rtt {rtt}");
            assert!(r.new_req.iter().filter(|q| q.is_some()).count() >= 10, "rtt {rtt}: {:?}", r.new_req);
        }
    }

    #[test]
    fn a_queue_on_a_slow_link_cuts_as_before() {
        // 20 fps at 10 ms; from 3 s on, the queue grows by 50 ms a second.
        let trace: Vec<F> = (0..400)
            .map(|i: u32| {
                let cap = i as u64 * 50_000;
                F { id: i, cap, rx: cap + 10_000 + cap.saturating_sub(3_000_000) / 20 }
            })
            .collect();
        for (rtt, cut) in [(20_000, 4), (40_000, 5)] {
            let r = run(&trace, &ends(12, 0), rtt, 17_600, 17_600, &[]);
            assert_eq!(first_cut(&r.old_kbps, 17_600), Some(cut), "rtt {rtt}");
            assert_eq!(first_cut(&r.new_kbps, 17_600), Some(cut), "rtt {rtt}: {:?}", r.samples);
            assert_eq!(r.held.iter().sum::<u64>(), 0, "rtt {rtt}");
        }
    }

    #[test]
    fn a_standing_queue_at_10_fps_cuts_as_before() {
        // 10 fps at 20 ms; from 3 s on, every frame waits 150 ms. Each then
        // waits more than a capture gap beyond the base, but a standing queue
        // lets them out a capture gap apart, never with the next one.
        let trace: Vec<F> = (0..120)
            .map(|i: u32| {
                let cap = i as u64 * 100_000;
                let latency = if cap < 3_000_000 { 20_000 } else { 150_000 };
                F { id: i, cap, rx: cap + latency + (i as u64 * 7 % 3) * 1_000 }
            })
            .collect();
        let r = run(&trace, &ends(12, 0), 40_000, 17_600, 17_600, &[]);
        assert_eq!(r.held.iter().sum::<u64>(), 0, "{:?}", r.held);
        assert_eq!(first_cut(&r.old_kbps, 17_600), Some(3));
        assert_eq!(first_cut(&r.new_kbps, 17_600), Some(3), "{:?}", r.samples);
    }

    #[test]
    fn loss_still_cuts_a_sparse_interval() {
        let trace = still_screen(12, &[]);
        let r = run(&trace, &ends(12, 0), 100, 17_600, 17_600, &[(6, 1, 0)]);
        assert!(r.samples[6].frames <= 4, "{:?}", r.samples[6]);
        assert!(r.new_req[..6].iter().all(Option::is_none), "{:?}", r.new_req);
        assert_eq!(r.new_req[6], Some(13_200));
        // One repair is a fifth of fewer than 5 frames.
        let r = run(&trace, &ends(12, 0), 100, 17_600, 17_600, &[(6, 0, 1)]);
        assert!(r.samples[6].frames < 5, "{:?}", r.samples[6]);
        assert!(r.new_req[..6].iter().all(Option::is_none), "{:?}", r.new_req);
        assert_eq!(r.new_req[6], Some(15_840));
    }

    #[test]
    fn motion_that_stops_on_a_held_frame_does_not_cut() {
        for stop in [2_300_000, 2_900_000, 2_950_000] {
            // 20 fps at 15 ms...
            let mut trace: Vec<F> = (0..)
                .map(|i: u32| {
                    let cap = i as u64 * 50_000;
                    F { id: i, cap, rx: cap + 15_000 }
                })
                .take_while(|f| f.cap <= stop)
                .collect();
            // ...until the last frame is held, and released by the nudge.
            let last = trace.last_mut().unwrap();
            last.rx = last.cap + 104_000;
            let (id, cap) = (last.id + 1, last.cap + 100_000);
            trace.push(F { id, cap, rx: cap + 6_000 });
            let r = run(&trace, &ends(6, 0), 100, 17_600, 17_600, &[]);
            assert_eq!(first_cut(&r.new_kbps, 17_600), None, "stop {stop}: {:?}", r.samples);
            assert_eq!(r.held.iter().sum::<u64>(), 1, "stop {stop}");
            if stop >= 2_900_000 {
                // In an interval of its own, the raw mean cut.
                assert_eq!(first_cut(&r.old_kbps, 17_600), Some(3), "stop {stop}");
            }
        }
    }

    #[test]
    fn a_gap_in_ids_measures_the_frame_raw() {
        // A 5 ms path; frame 2 waits 104 ms, and the next one arrives 2 ms after it.
        for (next, held, avg) in [(3, 1, 5_000), (4, 0, 54_500)] {
            let mut rc = RateControl::new(17_600, 17_600);
            rc.frame(1, HOST_AHEAD, Some(0), 5_000);
            rc.frame(2, HOST_AHEAD + 50_000, Some(50_000), 154_000);
            rc.frame(next, HOST_AHEAD + 150_000, Some(150_000), 156_000);
            assert_eq!(rc.held(), held, "next {next}");
            let s = rc.end_interval(156_000, 0, 0, 100);
            assert_eq!((s.frames, s.delay_avg_us, s.delay_min_us), (3, Some(avg), Some(5_000)), "next {next}");
        }
    }

    #[test]
    fn a_frame_repaired_after_the_next_one_is_not_held() {
        // 10 fps at 20 ms. Frame 25 is lost whole and repaired: its first
        // fragment arrives a round trip and 10 ms after frame 26's. It waited
        // more than a gap, for the repair, and arrived after the next frame.
        let mut trace = steady(60, 20_000, |_| 100_000);
        trace[25].rx = trace[26].rx + 2_000 + 10_000;
        let r = run(&trace, &ends(6, 0), 2_000, 17_600, 17_600, &[]);
        assert_eq!(r.held.iter().sum::<u64>(), 0, "{:?}", r.samples);
    }

    #[test]
    fn a_pending_sample_counts_once_in_the_next_interval() {
        // 20 fps at 10 ms; the last frame of the first interval took 40 ms.
        let mut motion: Vec<F> = (0..40)
            .map(|i: u32| {
                let cap = i as u64 * 50_000;
                F { id: i, cap, rx: cap + 10_000 }
            })
            .collect();
        motion[19].rx = motion[19].cap + 40_000;
        let r = run(&motion, &ends(2, 0), 20_000, 17_600, 17_600, &[]);
        // Frames 0-18; 19 waits for 20.
        assert_eq!((r.samples[0].frames, r.samples[0].delay_avg_us), (20, Some(10_000)));
        // 19 at 40 ms, then 20-38 at 10 ms; 39 waits.
        assert_eq!((r.samples[1].frames, r.samples[1].delay_avg_us), (20, Some(11_500)));

        // A frame held 100 ms arrives just before the interval closes, and the
        // nudge that released it just after.
        let straddle = [
            F { id: 0, cap: 0, rx: 3_000 },
            F { id: 1, cap: 400_000, rx: 403_000 },
            F { id: 2, cap: 899_000, rx: 999_500 },
            F { id: 3, cap: 999_000, rx: 1_002_000 },
        ];
        let r = run(&straddle, &ends(2, 0), 100, 17_600, 17_600, &[]);
        assert_eq!(r.held, [0, 1]);
        assert_eq!((r.samples[0].delay_avg_us, r.samples[1].delay_avg_us), (Some(3_000), Some(3_000)));
        assert_eq!(first_cut(&r.new_kbps, 17_600), None);
        assert_eq!(first_cut(&r.old_kbps, 17_600), Some(0));
    }

    #[test]
    fn a_late_last_frame_counts_in_its_own_interval() {
        // 60 fps at 5 ms until 9.5 s, the last frame at 40 ms; then the
        // screen stays still until one change at 20.3 s.
        let mut trace: Vec<F> = (0..)
            .map(|i: u32| {
                let cap = i as u64 * 16_667;
                F { id: i, cap, rx: cap + 5_000 }
            })
            .take_while(|f| f.cap <= 9_500_000)
            .collect();
        let last = trace.last_mut().unwrap();
        last.rx = last.cap + 40_000;
        let id = last.id + 1;
        trace.push(F { id, cap: 20_300_000, rx: 20_305_000 });
        let r = run(&trace, &ends(25, 0), 2_000, 17_600, 17_600, &[]);
        // The 40 ms count in their own interval, beside 30 samples at 5 ms
        // (one carried from the interval before).
        assert_eq!(r.samples[9].delay_avg_us, Some((30 * 5_000 + 40_000) / 31), "{:?}", r.samples[9]);
        // Not 10 s later, alone in the change's interval.
        assert_eq!(r.samples[20].delay_avg_us, Some(5_000), "{:?}", r.samples[20]);
        assert_eq!(first_cut(&r.old_kbps, 17_600), None);
        assert_eq!(first_cut(&r.new_kbps, 17_600), None, "{:?}", r.samples);
    }

    #[test]
    fn an_interval_without_a_resolved_sample_does_not_cut() {
        // The first frame of a session, 150 ms late, and nothing after it yet.
        let mut rc = RateControl::new(17_600, 17_600);
        rc.frame(0, HOST_AHEAD, Some(0), 150_000);
        let s = rc.end_interval(150_000, 0, 0, 100);
        assert_eq!((s.frames, s.delay_avg_us, s.delay_min_us), (1, None, Some(150_000)));
        assert_eq!(rc.update(&s), None);
        assert_eq!(rc.current_kbps(), 17_600);
        // Frames before the clocks are synced have no delay at all.
        let mut rc = RateControl::new(17_600, 17_600);
        rc.frame(0, HOST_AHEAD, None, 10_000);
        rc.frame(1, HOST_AHEAD + 50_000, None, 60_000);
        assert_eq!(rc.held(), 0);
        assert_eq!(rc.close_interval(60_000, 0, 0, 100), None);
        assert_eq!(rc.current_kbps(), 17_600);
    }

    /// Frames `gap` apart, 60 ms after their capture, through a relay that
    /// holds everything from 2.1 s for `stall`, then delivers it 1 ms apart.
    fn stalled(gap: u64, stall: u64, n: u32) -> Vec<F> {
        (0..n)
            .map(|i| {
                let cap = i as u64 * gap;
                let mut wire = cap + 60_000;
                if (2_100_000..2_100_000 + stall).contains(&wire) {
                    wire = 2_100_000 + stall + (wire - 2_100_000) / gap * 1_000;
                }
                F { id: i, cap, rx: wire }
            })
            .collect()
    }

    /// For each phase, the first cut through the raw mean and through the
    /// per-frame feed, rtt 40 ms (an 80 ms limit).
    fn stall_cuts(gap: u64, stall: u64, n: u32) -> Vec<(Option<usize>, Option<usize>, u64)> {
        [0, 333_000, 666_000]
            .iter()
            .map(|&phase| {
                let r = run(&stalled(gap, stall, n), &ends(12, phase), 40_000, 17_600, 17_600, &[]);
                (first_cut(&r.old_kbps, 17_600), first_cut(&r.new_kbps, 17_600), r.held.iter().sum())
            })
            .collect()
    }

    #[test]
    fn a_relay_stall_cuts_as_before() {
        // 20 fps: the burst's frames are captured 50 ms apart, not a nudge
        // apart, so none counts as held and every decision is the old one.
        for stall in [300_000, 400_000, 450_000, 500_000, 600_000] {
            for (k, (old, new, held)) in stall_cuts(50_000, stall, 400).into_iter().enumerate() {
                assert_eq!((new, held), (old, 0), "stall {stall}, phase {k}");
                match stall {
                    300_000 => assert_eq!(old, None, "phase {k}"),
                    600_000 => assert_eq!(old, Some(2), "phase {k}"),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn a_relay_stall_at_10_fps_cuts_later() {
        // At 10 fps a burst's frames are a nudge apart, look held and count
        // 100 ms less each: from 450 to 500 ms of stall, some phases no longer
        // cut; from 600 ms on, all cut as before; never earlier.
        let table: [(u64, [Option<usize>; 3], [Option<usize>; 3]); 7] = [
            (300_000, [None, None, None], [None, None, None]),
            (400_000, [None, None, None], [None, None, None]),
            (450_000, [Some(2), Some(2), Some(1)], [None, None, None]),
            (500_000, [Some(2), Some(2), Some(1)], [Some(2), None, Some(1)]),
            (600_000, [Some(2), Some(2), Some(2)], [Some(2), Some(2), Some(2)]),
            (650_000, [Some(2), Some(2), Some(2)], [Some(2), Some(2), Some(2)]),
            (800_000, [Some(2), Some(2), Some(2)], [Some(2), Some(2), Some(2)]),
        ];
        for (stall, old, new) in table {
            let got = stall_cuts(100_000, stall, 200);
            assert_eq!(got.iter().map(|c| c.0).collect::<Vec<_>>(), old, "stall {stall}: {got:?}");
            assert_eq!(got.iter().map(|c| c.1).collect::<Vec<_>>(), new, "stall {stall}: {got:?}");
            assert!(got.iter().all(|c| c.2 > 0), "stall {stall}: {got:?}");
        }
    }
}
