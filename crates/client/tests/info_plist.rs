//! The client carries its Info.plist (see build.rs): with no app bundle
//! around it, macOS reads the microphone's usage text from the binary's
//! `__TEXT,__info_plist` section.

#![cfg(target_os = "macos")]

use std::process::Command;

const PLIST: &[u8] = include_bytes!("../Info.plist");

/// The bytes of section `sect` in segment `seg` of a thin 64-bit Mach-O.
fn section<'a>(image: &'a [u8], seg: &str, sect: &str) -> Option<&'a [u8]> {
    let u32_at = |at: usize| Some(u32::from_le_bytes(image.get(at..at + 4)?.try_into().ok()?));
    let u64_at = |at: usize| Some(u64::from_le_bytes(image.get(at..at + 8)?.try_into().ok()?));
    // A 16-byte name, NUL-padded.
    let named = |at: usize, name: &str| Some(image.get(at..at + 16)?.split(|&b| b == 0).next()? == name.as_bytes());
    assert_eq!(u32_at(0)?, 0xfeed_facf, "not a thin 64-bit Mach-O");
    // After the 32-byte header, `ncmds` load commands, each saying its size.
    let mut at = 32;
    for _ in 0..u32_at(16)? {
        // LC_SEGMENT_64: its 72 bytes, then `nsects` sections of 80.
        if u32_at(at)? == 0x19 && named(at + 8, seg)? {
            for s in 0..u32_at(at + 64)? as usize {
                let sec = at + 72 + s * 80;
                if named(sec, sect)? {
                    let (offset, size) = (u32_at(sec + 48)? as usize, u64_at(sec + 40)? as usize);
                    return image.get(offset..offset + size);
                }
            }
        }
        at += u32_at(at + 4)? as usize;
    }
    None
}

#[test]
fn the_client_carries_its_info_plist() {
    let image = std::fs::read(env!("CARGO_BIN_EXE_hyperspace-client")).expect("the client's binary");
    let carried = section(&image, "__TEXT", "__info_plist").expect("a __TEXT,__info_plist section");
    // The linker may pad the section with NULs.
    let end = carried.iter().rposition(|&b| b != 0).map_or(0, |last| last + 1);
    assert!(&carried[..end] == PLIST, "the section is not crates/client/Info.plist");
}

#[test]
fn the_info_plist_has_the_microphones_usage_text() {
    let plist = String::from_utf8_lossy(PLIST);
    assert!(plist.contains("<key>NSMicrophoneUsageDescription</key>"));
    let lint = Command::new("plutil")
        .arg("-lint")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/Info.plist"))
        .status()
        .expect("plutil runs");
    assert!(lint.success(), "plutil finds Info.plist malformed");
}
