//! The host's clipboard setting for its sessions: off, the test seam, or the
//! PC's own clipboard.

use hyperspace_proto::clip::{FileClipboard, Setting};

/// The clipboard this host shares. `--no-clipboard` turns it off, and so
/// does `--view-only`: a client that only watches gets nothing from the PC
/// and puts nothing on it. The test seam (`HYPERSPACE_TEST_CLIPBOARD`) stands
/// in for the system clipboard on any system.
pub fn setting(no_clipboard: bool, view_only: bool) -> Setting {
    if no_clipboard {
        return Setting::Off("--no-clipboard");
    }
    if view_only {
        return Setting::Off("--view-only");
    }
    match FileClipboard::from_env(false) {
        Some(seam) => Setting::On(seam),
        None => system(),
    }
}

/// The PC's own clipboard: on Windows, its clipboard thread (Unavailable
/// if that cannot start).
#[cfg(windows)]
fn system() -> Setting {
    crate::win::clipboard::start()
}

/// Other systems have no clipboard backend: every session says "clipboard:
/// not available" and its WELCOME leaves the clipboard bit clear.
#[cfg(not(windows))]
fn system() -> Setting {
    Setting::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_clipboard_and_view_only_turn_it_off_and_say_which() {
        assert_eq!(format!("{:?}", setting(true, false)), "Off(--no-clipboard)");
        assert_eq!(format!("{:?}", setting(true, true)), "Off(--no-clipboard)");
        assert_eq!(format!("{:?}", setting(false, true)), "Off(--view-only)");
    }
}
