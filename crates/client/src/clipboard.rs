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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_clipboard_turns_it_off_and_says_so() {
        assert_eq!(format!("{:?}", setting(true)), "Off(--no-clipboard)");
        assert_eq!(setting(true).features(), 0);
    }
}
