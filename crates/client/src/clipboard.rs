//! The client's clipboard setting for its sessions: off, the test seam, or
//! the Mac's own clipboard.

use hyperspace_proto::clip::{FileClipboard, Setting};

/// The clipboard this client shares. `--no-clipboard` turns it off. The test
/// seam (`HYPERSPACE_TEST_CLIPBOARD`) stands in for the system clipboard on
/// any system; a copy made in it before a session starts is sent when the
/// session's clipboard is on.
pub fn setting(no_clipboard: bool) -> Setting {
    if no_clipboard {
        return Setting::Off("--no-clipboard");
    }
    match FileClipboard::from_env(true) {
        Some(seam) => Setting::On(seam),
        None => system(),
    }
}

/// The same with the menu's setting, `on` unless turned off there:
/// `--no-clipboard` wins over it.
pub fn chosen(no_clipboard: bool, on: bool) -> Setting {
    if no_clipboard || on {
        setting(no_clipboard)
    } else {
        Setting::Off("set in the menu")
    }
}

/// The system clipboard: the Mac's pasteboard when the window client set it
/// up. Without it (the headless client, or another system) every session
/// says "clipboard: not available" and its HELLO leaves the clipboard bit
/// clear.
#[cfg(target_os = "macos")]
fn system() -> Setting {
    match crate::mac::clipboard() {
        Some(pasteboard) => Setting::On(pasteboard),
        None => Setting::Unavailable,
    }
}

/// No system clipboard here: every session says "clipboard: not available"
/// and its HELLO leaves the clipboard bit clear.
#[cfg(not(target_os = "macos"))]
fn system() -> Setting {
    Setting::Unavailable
}

/// The size a TIFF's first image has, read from its header alone, so a copy
/// too large to decode is refused before anything decodes it. Plain code,
/// so its tests run on every system.
#[cfg(any(target_os = "macos", test))]
pub(crate) mod tiff_header {
    /// Whether a TIFF's first image fits a limit, from its header.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Size {
        Fits,
        Over,
        /// No size could be read: the TIFF is refused.
        Unreadable,
    }

    /// Whether the first image of `data` fits in `max` bytes as 32-bit
    /// pixels (width x height x 4).
    pub(crate) fn check(data: &[u8], max: u64) -> Size {
        let Some((w, h)) = size(data) else { return Size::Unreadable };
        match (u64::from(w) * u64::from(h)).checked_mul(4) {
            Some(bytes) if bytes <= max => Size::Fits,
            _ => Size::Over,
        }
    }

    /// The width and height of the first image (IFD0 tags 256 and 257,
    /// SHORT or LONG, either byte order). None when they cannot be read: a
    /// header cut short or out of bounds, BigTIFF or no TIFF, a tag missing,
    /// repeated, of another type or count, or a size of 0.
    pub(crate) fn size(data: &[u8]) -> Option<(u32, u32)> {
        let big = match data.get(..2)? {
            [b'I', b'I'] => false,
            [b'M', b'M'] => true,
            _ => return None,
        };
        let u16_at = |at: usize| -> Option<u16> {
            let b: [u8; 2] = data.get(at..at.checked_add(2)?)?.try_into().ok()?;
            Some(if big { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) })
        };
        let u32_at = |at: usize| -> Option<u32> {
            let b: [u8; 4] = data.get(at..at.checked_add(4)?)?.try_into().ok()?;
            Some(if big { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
        };
        // 42 is a TIFF; BigTIFF (43) is refused.
        if u16_at(2)? != 42 {
            return None;
        }
        let ifd = usize::try_from(u32_at(4)?).ok()?;
        if ifd < 8 {
            return None;
        }
        let entries = usize::from(u16_at(ifd)?);
        let first = ifd.checked_add(2)?;
        let (mut w, mut h) = (None, None);
        for i in 0..entries {
            // Each entry: tag, type, count, then the value in 4 bytes.
            let at = first.checked_add(i.checked_mul(12)?)?;
            let tag = u16_at(at)?;
            let kind = u16_at(at.checked_add(2)?)?;
            let count = u32_at(at.checked_add(4)?)?;
            if tag != 256 && tag != 257 {
                continue;
            }
            let value = match (kind, count) {
                // A SHORT sits in the first 2 bytes of the 4.
                (3, 1) => u32::from(u16_at(at.checked_add(8)?)?),
                (4, 1) => u32_at(at.checked_add(8)?)?,
                _ => return None,
            };
            let slot = if tag == 256 { &mut w } else { &mut h };
            if slot.replace(value).is_some() {
                return None;
            }
        }
        // The next IFD's offset ends this one: a header cut before it is
        // refused too.
        u32_at(first.checked_add(entries.checked_mul(12)?)?)?;
        match (w?, h?) {
            (0, _) | (_, 0) => None,
            wh => Some(wh),
        }
    }

    #[cfg(test)]
    pub(crate) mod tests {
        use super::*;

        const CAP: u64 = 128 << 20;

        /// A TIFF header with one IFD of these entries (tag, type, count,
        /// value), big-endian when `big`. Filler comes before the IFD, as
        /// writers that put it after the pixels do.
        pub(crate) fn header(big: bool, entries: &[(u16, u16, u32, u32)]) -> Vec<u8> {
            let two = |v: u16| if big { v.to_be_bytes() } else { v.to_le_bytes() };
            let four = |v: u32| if big { v.to_be_bytes() } else { v.to_le_bytes() };
            let mut t = if big { b"MM".to_vec() } else { b"II".to_vec() };
            t.extend_from_slice(&two(42));
            t.extend_from_slice(&four(14));
            t.extend_from_slice(&[0x5a; 6]);
            t.extend_from_slice(&two(entries.len() as u16));
            for &(tag, kind, count, value) in entries {
                t.extend_from_slice(&two(tag));
                t.extend_from_slice(&two(kind));
                t.extend_from_slice(&four(count));
                if kind == 3 {
                    t.extend_from_slice(&two(value as u16));
                    t.extend_from_slice(&[0, 0]);
                } else {
                    t.extend_from_slice(&four(value));
                }
            }
            t.extend_from_slice(&four(0));
            t
        }

        #[test]
        fn the_size_is_read_in_either_byte_order_as_short_or_long() {
            for big in [false, true] {
                for (wk, hk) in [(3, 3), (4, 4), (3, 4), (4, 3)] {
                    let w = if wk == 3 { 65535 } else { 70000 };
                    let h = if hk == 3 { 300 } else { 100_000 };
                    // Other tags around them, the height first: the order
                    // of the entries does not matter.
                    let t = header(big, &[(254, 4, 1, 0), (257, hk, 1, h), (258, 3, 1, 8), (256, wk, 1, w), (259, 3, 1, 1)]);
                    assert_eq!(size(&t), Some((w, h)), "big-endian {big}, types {wk} {hk}");
                }
            }
            // Where a SHORT sits: the first 2 bytes of the value field, in
            // the file's byte order.
            assert_eq!(header(true, &[(256, 3, 1, 4)])[24..28], [0, 4, 0, 0]);
            assert_eq!(header(false, &[(256, 3, 1, 4)])[24..28], [4, 0, 0, 0]);
            // The 2 bytes after a SHORT are not part of it.
            for big in [false, true] {
                let mut t = header(big, &[(256, 3, 1, 640), (257, 3, 1, 480)]);
                t[26..28].copy_from_slice(&[0xab, 0xcd]);
                t[38..40].copy_from_slice(&[0xef, 0x01]);
                assert_eq!(size(&t), Some((640, 480)), "big-endian {big}");
            }
        }

        #[test]
        fn the_limit_counts_four_bytes_a_pixel() {
            let long = |big, w, h| header(big, &[(256, 4, 1, w), (257, 4, 1, h)]);
            for big in [false, true] {
                // Exactly the limit, then one row or column over it.
                assert_eq!(check(&long(big, 8192, 4096), CAP), Size::Fits);
                assert_eq!(check(&long(big, 8193, 4096), CAP), Size::Over);
                assert_eq!(check(&long(big, 4096, 8193), CAP), Size::Over);
                // The largest sizes a header can give: over, with no overflow.
                assert_eq!(check(&long(big, u32::MAX, u32::MAX), CAP), Size::Over);
                assert_eq!(check(&long(big, u32::MAX, 1), CAP), Size::Over);
                let short = header(big, &[(256, 3, 1, 65535), (257, 3, 1, 65535)]);
                assert_eq!(check(&short, CAP), Size::Over);
                assert_eq!(check(&long(big, 4, 2), 32), Size::Fits);
                assert_eq!(check(&long(big, 4, 2), 31), Size::Over);
            }
            assert_eq!(check(b"not a TIFF", CAP), Size::Unreadable);
            assert_eq!(check(&[], CAP), Size::Unreadable);
        }

        #[test]
        fn a_size_that_cannot_be_read_is_refused() {
            let good = header(true, &[(256, 3, 1, 640), (257, 4, 1, 480)]);
            assert_eq!(size(&good), Some((640, 480)));
            // Cut anywhere: refused, with no panic.
            for cut in 0..good.len() {
                assert_eq!(size(&good[..cut]), None, "cut at {cut}");
            }
            // No TIFF: the byte order, or the order of the other one.
            for order in [*b"IM", *b"MI", *b"ii", *b"II", [0, 0]] {
                let mut t = good.clone();
                t[..2].copy_from_slice(&order);
                assert_eq!(size(&t), None, "order {order:?}");
            }
            // BigTIFF, or another number than 42.
            for magic in [43u16, 0, 41, 0x2a00] {
                let mut t = good.clone();
                t[2..4].copy_from_slice(&magic.to_be_bytes());
                assert_eq!(size(&t), None, "magic {magic}");
            }
            let mut big_tiff = b"II".to_vec();
            for v in [43u16, 8, 0] {
                big_tiff.extend_from_slice(&v.to_le_bytes());
            }
            big_tiff.extend_from_slice(&16u64.to_le_bytes());
            big_tiff.extend_from_slice(&2u64.to_le_bytes());
            for (tag, value) in [(256u16, 640u64), (257, 480)] {
                big_tiff.extend_from_slice(&tag.to_le_bytes());
                big_tiff.extend_from_slice(&16u16.to_le_bytes());
                big_tiff.extend_from_slice(&1u64.to_le_bytes());
                big_tiff.extend_from_slice(&value.to_le_bytes());
            }
            big_tiff.extend_from_slice(&0u64.to_le_bytes());
            assert_eq!(size(&big_tiff), None);
            // The IFD inside the header, past the end, or far past it.
            for at in [0u32, 4, 7, good.len() as u32, good.len() as u32 - 3, u32::MAX] {
                let mut t = good.clone();
                t[4..8].copy_from_slice(&at.to_be_bytes());
                assert_eq!(size(&t), None, "IFD at {at}");
            }
            // More entries than the IFD holds.
            let mut t = good.clone();
            t[14..16].copy_from_slice(&3u16.to_be_bytes());
            assert_eq!(size(&t), None);
            // A tag missing, or no entries at all.
            for big in [false, true] {
                assert_eq!(size(&header(big, &[(257, 3, 1, 480)])), None);
                assert_eq!(size(&header(big, &[(256, 3, 1, 640)])), None);
                assert_eq!(size(&header(big, &[(258, 3, 1, 8)])), None);
                assert_eq!(size(&header(big, &[])), None);
            }
            // Another type (BYTE, ASCII, RATIONAL, SSHORT, SLONG, LONG8), or
            // another count.
            for kind in [1u16, 2, 5, 8, 9, 16] {
                assert_eq!(size(&header(false, &[(256, kind, 1, 640), (257, 3, 1, 480)])), None, "type {kind}");
                assert_eq!(size(&header(false, &[(256, 3, 1, 640), (257, kind, 1, 480)])), None, "type {kind}");
            }
            for count in [0u32, 2, u32::MAX] {
                assert_eq!(size(&header(false, &[(256, 3, count, 640), (257, 3, 1, 480)])), None, "count {count}");
                assert_eq!(size(&header(false, &[(256, 3, 1, 640), (257, 4, count, 480)])), None, "count {count}");
            }
            // A size of 0.
            assert_eq!(size(&header(false, &[(256, 3, 1, 0), (257, 3, 1, 480)])), None);
            assert_eq!(size(&header(true, &[(256, 4, 1, 640), (257, 4, 1, 0)])), None);
            // A tag given twice: the decoder might take either.
            assert_eq!(size(&header(false, &[(256, 3, 1, 4), (257, 3, 1, 2), (256, 4, 1, 100_000)])), None);
            assert_eq!(size(&header(true, &[(256, 3, 1, 4), (257, 3, 1, 2), (257, 3, 1, 2)])), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_clipboard_turns_it_off_and_says_so() {
        assert_eq!(format!("{:?}", setting(true)), "Off(--no-clipboard)");
        assert_eq!(setting(true).features(), 0);
    }
}
