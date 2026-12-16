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
//! one reached.
//!
//! [`feature::MIC`]: crate::wire::feature::MIC
//! [`LAST`]: crate::wire::mic_flag::LAST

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
}
