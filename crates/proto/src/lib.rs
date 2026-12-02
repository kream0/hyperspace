//! hyperspace wire protocol.
//!
//! Everything rides on a single UDP flow. Video frames are fragmented into
//! fixed-size chunks; loss is repaired with immediate NACK retransmits and, as
//! a last resort, a fresh keyframe. Input is sent redundantly until acked so a
//! lost datagram never costs a retransmit timeout.

pub mod annexb;
pub mod clock;
pub mod cursor;
pub mod frag;
pub mod input;
pub mod pairing;
pub mod rate;
pub mod relay;
pub mod rendezvous;
pub mod secure;
pub mod wire;

pub use wire::{Codec, FragHeader, Hello, Packet, Welcome};

/// Default UDP port the host listens on.
pub const DEFAULT_PORT: u16 = 45800;

/// Timestamped stderr logging shared by both binaries. A closed terminal or
/// a pipe with no reader loses the line and nothing else: eprintln! would
/// panic there, and a release build aborts on a panic. Tests keep eprintln!,
/// which the test harness captures.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        let t = $crate::clock::now_us();
        if cfg!(test) {
            eprintln!("[{:>4}.{:03}] {}", t / 1_000_000, (t / 1000) % 1000, format_args!($($arg)*));
        } else {
            let _ = ::std::io::Write::write_fmt(
                &mut ::std::io::stderr(),
                format_args!("[{:>4}.{:03}] {}\n", t / 1_000_000, (t / 1000) % 1000, format_args!($($arg)*)),
            );
        }
    }};
}
