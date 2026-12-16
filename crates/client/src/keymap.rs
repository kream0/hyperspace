//! Physical key -> PC "set 1" scancode. Keys are forwarded by position, so
//! the host's keyboard layout decides which character each key produces.
//!
//! Only the macOS window reads keys (`scancode` and its key codes are macOS
//! only); the keyboard modes, the modifier keys and the keys held on the PC
//! build everywhere, so every platform's tests check them.

use hyperspace_proto::input::InputEvent;
#[cfg(target_os = "macos")]
use winit::keyboard::KeyCode;

/// Extended-key flag (0xE0 prefix) understood by the host.
pub const EXT: u16 = 0x100;

pub const SC_LCTRL: u16 = 0x1d;
pub const SC_RCTRL: u16 = EXT | 0x1d;
pub const SC_CAPS: u16 = 0x3a;
const SC_LSHIFT: u16 = 0x2a;
const SC_RSHIFT: u16 = 0x36;
const SC_LALT: u16 = 0x38;
const SC_RALT: u16 = EXT | 0x38;
const SC_LWIN: u16 = EXT | 0x5b;
const SC_RWIN: u16 = EXT | 0x5c;

/// The key tapped before a Windows key goes up when its press and release
/// did not come from typing (see `Held`): a harmless key.
const WIN_GUARD: u16 = SC_RCTRL;

/// The key tapped before the Alt that Command sends with --cmd-as-alt goes
/// up, in the same cases as `WIN_GUARD`: none, so nothing extra is sent.
const ALT_GUARD: Option<u16> = None;

/// What the Command and Option keys send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The default: Command as the Windows key, Option as Alt.
    CmdAsWin,
    /// --cmd-as-ctrl: Command as Ctrl, Option as Alt.
    CmdAsCtrl,
    /// --cmd-as-alt: both Command keys as the left Alt, Option as the
    /// Windows key.
    CmdAsAlt,
}

impl Mode {
    /// The mode once one more keyboard option is read: --cmd-as-ctrl and
    /// --cmd-as-alt are refused together, in either order. The same option
    /// twice is the option once.
    pub fn with(self, option: Mode) -> Result<Mode, String> {
        match (self, option) {
            (Mode::CmdAsWin, m) | (m, Mode::CmdAsWin) => Ok(m),
            (a, b) if a == b => Ok(a),
            _ => Err("--cmd-as-alt and --cmd-as-ctrl cannot be used together".into()),
        }
    }
}

/// The Mac's modifier keys, by position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modifier {
    CmdLeft,
    CmdRight,
    OptionLeft,
    OptionRight,
    ControlLeft,
    ControlRight,
    ShiftLeft,
    ShiftRight,
    CapsLock,
    Fn,
}

/// What a modifier key sends in each mode. Fn is never sent.
fn modifier(m: Modifier, mode: Mode) -> Option<u16> {
    Some(match (m, mode) {
        // Command: the Windows key by default, Ctrl with --cmd-as-ctrl, the
        // left Alt with --cmd-as-alt.
        (Modifier::CmdLeft, Mode::CmdAsWin) => SC_LWIN,
        (Modifier::CmdRight, Mode::CmdAsWin) => SC_RWIN,
        (Modifier::CmdLeft, Mode::CmdAsCtrl) => SC_LCTRL,
        (Modifier::CmdRight, Mode::CmdAsCtrl) => SC_RCTRL,
        // --cmd-as-alt: both Command keys as the left Alt (`Held` keeps it
        // down while either is down), Option as the Windows key.
        (Modifier::CmdLeft | Modifier::CmdRight, Mode::CmdAsAlt) => SC_LALT,
        (Modifier::OptionLeft, Mode::CmdAsAlt) => SC_LWIN,
        (Modifier::OptionRight, Mode::CmdAsAlt) => SC_RWIN,
        (Modifier::OptionLeft, _) => SC_LALT,
        (Modifier::OptionRight, _) => SC_RALT,
        (Modifier::ControlLeft, _) => SC_LCTRL,
        (Modifier::ControlRight, _) => SC_RCTRL,
        (Modifier::ShiftLeft, _) => SC_LSHIFT,
        (Modifier::ShiftRight, _) => SC_RSHIFT,
        (Modifier::CapsLock, _) => SC_CAPS,
        (Modifier::Fn, _) => return None,
    })
}

/// A key down and up.
fn tap(sc: u16) -> [InputEvent; 2] {
    [InputEvent::Key { scancode: sc, down: true }, InputEvent::Key { scancode: sc, down: false }]
}

/// The keys held down on the PC. A Windows key that goes down and up with
/// nothing in between opens the Start menu. When that "tap" is an artefact
/// (Cmd+Tab away from the window, a local shortcut), a harmless key is
/// slipped in before the release. The guard follows the key sent, whichever
/// Mac key sends it. With --cmd-as-alt both Command keys send the left Alt,
/// which stays down while either is down (see `modifier_key`).
pub struct Held {
    mode: Mode,
    keys: Vec<u16>,
    /// With --cmd-as-alt, the Command keys that are down.
    commands: Vec<Modifier>,
    /// A local shortcut was used while keys were held.
    shortcut: bool,
}

impl Held {
    pub fn new(mode: Mode) -> Held {
        Held { mode, keys: Vec::new(), commands: Vec::new(), shortcut: false }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// A local shortcut was used: the next guarded key to go up gets its
    /// guard first.
    pub fn shortcut_used(&mut self) {
        self.shortcut = true;
    }

    /// The key tapped before `sc` goes up after an artefact, if any.
    fn guard(&self, sc: u16) -> Option<u16> {
        let from_command = |m| modifier(m, self.mode) == Some(sc);
        match sc {
            SC_LWIN | SC_RWIN => Some(WIN_GUARD),
            _ if self.mode == Mode::CmdAsAlt && (from_command(Modifier::CmdLeft) || from_command(Modifier::CmdRight)) => {
                ALT_GUARD
            }
            _ => None,
        }
    }

    /// A key goes down or up. Returns the guard tap to send first, in a
    /// datagram of its own, if this release needs one, then the key event;
    /// `None` for the release of a key that was never sent (local shortcut).
    pub fn key(&mut self, sc: u16, down: bool) -> Option<(Option<[InputEvent; 2]>, InputEvent)> {
        let mut first = None;
        if down {
            if !self.keys.contains(&sc) {
                self.keys.push(sc);
            }
        } else {
            if let Some(g) = self.guard(sc) {
                if std::mem::take(&mut self.shortcut) && self.keys.contains(&sc) {
                    first = Some(tap(g));
                }
            }
            let i = self.keys.iter().position(|&k| k == sc)?;
            self.keys.swap_remove(i);
        }
        Some((first, InputEvent::Key { scancode: sc, down }))
    }

    /// A key's auto-repeat: as `key` going down while the key is down on the
    /// PC, nothing (`None`) once it went up with `release_all`, so a key
    /// released for the menu stays up until it is pressed again.
    pub fn repeat(&mut self, sc: u16) -> Option<(Option<[InputEvent; 2]>, InputEvent)> {
        if self.keys.contains(&sc) {
            self.key(sc, true)
        } else {
            None
        }
    }

    /// A Mac modifier key goes down or up: as `key` for the scancode the mode
    /// sends, except with --cmd-as-alt for the two Command keys, which share
    /// the left Alt. It goes down when a Command key goes down while the
    /// other is up, and up when the last Command key down goes up; any other
    /// Command key event sends nothing (`None`), and so does the release of a
    /// Command key that is not down (it went up with `release_all`).
    pub fn modifier_key(&mut self, m: Modifier, down: bool) -> Option<(Option<[InputEvent; 2]>, InputEvent)> {
        let sc = modifier(m, self.mode)?;
        let other = match (m, self.mode) {
            (Modifier::CmdLeft, Mode::CmdAsAlt) => Modifier::CmdRight,
            (Modifier::CmdRight, Mode::CmdAsAlt) => Modifier::CmdLeft,
            _ => return self.key(sc, down),
        };
        let other_down = self.commands.contains(&other);
        if down {
            if !self.commands.contains(&m) {
                self.commands.push(m);
            }
        } else {
            let i = self.commands.iter().position(|&c| c == m)?;
            self.commands.swap_remove(i);
        }
        if other_down {
            return None;
        }
        self.key(sc, down)
    }

    /// Every held key goes up (the window lost the focus, or the client
    /// stops): the guard taps first, each once, then the keys in reverse
    /// order of the held list. A key that goes up leaves the list by
    /// swapping with its last entry, so this is not always the reverse of
    /// the order they were pressed in.
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let mut guards: Vec<u16> = Vec::new();
        for g in self.keys.iter().filter_map(|&k| self.guard(k)) {
            if !guards.contains(&g) {
                guards.push(g);
            }
        }
        self.shortcut = false;
        self.commands.clear();
        let mut evs: Vec<InputEvent> = guards.into_iter().flat_map(tap).collect();
        evs.extend(self.keys.drain(..).rev().map(|scancode| InputEvent::Key { scancode, down: false }));
        evs
    }
}

/// The Mac modifier key a key code is, if it is one.
#[cfg(target_os = "macos")]
pub fn mac_modifier(key: KeyCode) -> Option<Modifier> {
    use KeyCode::*;
    Some(match key {
        SuperLeft => Modifier::CmdLeft,
        SuperRight => Modifier::CmdRight,
        AltLeft => Modifier::OptionLeft,
        AltRight => Modifier::OptionRight,
        ControlLeft => Modifier::ControlLeft,
        ControlRight => Modifier::ControlRight,
        ShiftLeft => Modifier::ShiftLeft,
        ShiftRight => Modifier::ShiftRight,
        CapsLock => Modifier::CapsLock,
        KeyCode::Fn => Modifier::Fn,
        _ => return None,
    })
}

#[cfg(target_os = "macos")]
pub fn scancode(key: KeyCode, mode: Mode) -> Option<u16> {
    use KeyCode::*;
    if let Some(m) = mac_modifier(key) {
        return modifier(m, mode);
    }
    Some(match key {
        Escape => 0x01,
        Digit1 => 0x02,
        Digit2 => 0x03,
        Digit3 => 0x04,
        Digit4 => 0x05,
        Digit5 => 0x06,
        Digit6 => 0x07,
        Digit7 => 0x08,
        Digit8 => 0x09,
        Digit9 => 0x0a,
        Digit0 => 0x0b,
        Minus => 0x0c,
        Equal => 0x0d,
        Backspace => 0x0e,
        Tab => 0x0f,
        KeyQ => 0x10,
        KeyW => 0x11,
        KeyE => 0x12,
        KeyR => 0x13,
        KeyT => 0x14,
        KeyY => 0x15,
        KeyU => 0x16,
        KeyI => 0x17,
        KeyO => 0x18,
        KeyP => 0x19,
        BracketLeft => 0x1a,
        BracketRight => 0x1b,
        Enter => 0x1c,
        KeyA => 0x1e,
        KeyS => 0x1f,
        KeyD => 0x20,
        KeyF => 0x21,
        KeyG => 0x22,
        KeyH => 0x23,
        KeyJ => 0x24,
        KeyK => 0x25,
        KeyL => 0x26,
        Semicolon => 0x27,
        Quote => 0x28,
        Backquote => 0x29,
        Backslash => 0x2b,
        KeyZ => 0x2c,
        KeyX => 0x2d,
        KeyC => 0x2e,
        KeyV => 0x2f,
        KeyB => 0x30,
        KeyN => 0x31,
        KeyM => 0x32,
        Comma => 0x33,
        Period => 0x34,
        Slash => 0x35,
        NumpadMultiply => 0x37,
        Space => 0x39,
        F1 => 0x3b,
        F2 => 0x3c,
        F3 => 0x3d,
        F4 => 0x3e,
        F5 => 0x3f,
        F6 => 0x40,
        F7 => 0x41,
        F8 => 0x42,
        F9 => 0x43,
        F10 => 0x44,
        NumLock => 0x45,
        ScrollLock => 0x46,
        Numpad7 => 0x47,
        Numpad8 => 0x48,
        Numpad9 => 0x49,
        NumpadSubtract => 0x4a,
        Numpad4 => 0x4b,
        Numpad5 => 0x4c,
        Numpad6 => 0x4d,
        NumpadAdd => 0x4e,
        Numpad1 => 0x4f,
        Numpad2 => 0x50,
        Numpad3 => 0x51,
        Numpad0 => 0x52,
        NumpadDecimal => 0x53,
        IntlBackslash => 0x56,
        F11 => 0x57,
        F12 => 0x58,
        NumpadEqual => 0x59,
        F13 => 0x64,
        F14 => 0x65,
        F15 => 0x66,
        F16 => 0x67,
        F17 => 0x68,
        F18 => 0x69,
        F19 => 0x6a,
        F20 => 0x6b,
        F21 => 0x6c,
        F22 => 0x6d,
        F23 => 0x6e,
        F24 => 0x76,
        IntlRo => 0x73,
        IntlYen => 0x7d,
        NumpadComma => 0x7e,

        MediaTrackPrevious => EXT | 0x10,
        MediaTrackNext => EXT | 0x19,
        NumpadEnter => EXT | 0x1c,
        AudioVolumeMute => EXT | 0x20,
        MediaPlayPause => EXT | 0x22,
        MediaStop => EXT | 0x24,
        AudioVolumeDown => EXT | 0x2e,
        AudioVolumeUp => EXT | 0x30,
        NumpadDivide => EXT | 0x35,
        PrintScreen => EXT | 0x37,
        Home => EXT | 0x47,
        ArrowUp => EXT | 0x48,
        PageUp => EXT | 0x49,
        ArrowLeft => EXT | 0x4b,
        ArrowRight => EXT | 0x4d,
        End => EXT | 0x4f,
        ArrowDown => EXT | 0x50,
        PageDown => EXT | 0x51,
        Insert => EXT | 0x52,
        Delete => EXT | 0x53,
        ContextMenu => EXT | 0x5d,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::Modifier::{CmdLeft, CmdRight};

    const MODES: [Mode; 3] = [Mode::CmdAsWin, Mode::CmdAsCtrl, Mode::CmdAsAlt];

    /// Each Mac modifier key and what the PC receives in each mode, written
    /// out: 0x15b / 0x15c left / right Windows, 0x38 / 0x138 left / right
    /// Alt, 0x1d / 0x11d left / right Ctrl, 0x2a / 0x36 left / right Shift,
    /// 0x3a Caps Lock, None: nothing sent.
    const TABLE: [(Modifier, [Option<u16>; 3]); 10] = [
        // Mac key               default      --cmd-as-ctrl  --cmd-as-alt
        (Modifier::CmdLeft, [Some(0x15b), Some(0x1d), Some(0x38)]),
        (Modifier::CmdRight, [Some(0x15c), Some(0x11d), Some(0x38)]),
        (Modifier::OptionLeft, [Some(0x38), Some(0x38), Some(0x15b)]),
        (Modifier::OptionRight, [Some(0x138), Some(0x138), Some(0x15c)]),
        (Modifier::ControlLeft, [Some(0x1d), Some(0x1d), Some(0x1d)]),
        (Modifier::ControlRight, [Some(0x11d), Some(0x11d), Some(0x11d)]),
        (Modifier::ShiftLeft, [Some(0x2a), Some(0x2a), Some(0x2a)]),
        (Modifier::ShiftRight, [Some(0x36), Some(0x36), Some(0x36)]),
        (Modifier::CapsLock, [Some(0x3a), Some(0x3a), Some(0x3a)]),
        (Modifier::Fn, [None, None, None]),
    ];

    /// The guard's tap: right Ctrl down and up.
    const GUARD: [InputEvent; 2] =
        [InputEvent::Key { scancode: 0x11d, down: true }, InputEvent::Key { scancode: 0x11d, down: false }];

    fn ev(scancode: u16, down: bool) -> InputEvent {
        InputEvent::Key { scancode, down }
    }

    /// Mac key `m` goes down or up, sent as the window sends it.
    fn press(h: &mut Held, m: Modifier, down: bool) -> Option<(Option<[InputEvent; 2]>, InputEvent)> {
        h.modifier_key(m, down)
    }

    /// Mac keys go down and up in --cmd-as-alt, as in `list`: (key, down,
    /// what that step sends, with no guard; `None`: nothing). Returns the
    /// keys still held.
    fn check_steps(list: &[(Modifier, bool, Option<InputEvent>)]) -> Held {
        let mut h = Held::new(Mode::CmdAsAlt);
        for (i, &(m, down, want)) in list.iter().enumerate() {
            assert_eq!(press(&mut h, m, down), want.map(|e| (None, e)), "step {i}: {m:?} down {down}");
        }
        h
    }

    #[test]
    fn each_modifier_key_sends_the_table_in_each_mode() {
        for (m, row) in TABLE {
            for (mode, want) in MODES.into_iter().zip(row) {
                assert_eq!(modifier(m, mode), want, "{m:?} in {mode:?}");
            }
        }
    }

    #[test]
    fn fn_sends_nothing_in_any_mode() {
        for mode in MODES {
            assert_eq!(modifier(Modifier::Fn, mode), None, "{mode:?}");
        }
    }

    /// The same table through the key codes the window receives.
    #[cfg(target_os = "macos")]
    #[test]
    fn each_mac_key_code_sends_the_table_in_each_mode() {
        let codes = [
            KeyCode::SuperLeft,
            KeyCode::SuperRight,
            KeyCode::AltLeft,
            KeyCode::AltRight,
            KeyCode::ControlLeft,
            KeyCode::ControlRight,
            KeyCode::ShiftLeft,
            KeyCode::ShiftRight,
            KeyCode::CapsLock,
            KeyCode::Fn,
        ];
        for (code, (m, row)) in codes.into_iter().zip(TABLE) {
            for (mode, want) in MODES.into_iter().zip(row) {
                assert_eq!(scancode(code, mode), want, "{code:?} ({m:?}) in {mode:?}");
            }
        }
        // Other keys are the same in every mode.
        for mode in MODES {
            assert_eq!(scancode(KeyCode::KeyC, mode), Some(0x2e), "{mode:?}");
            assert_eq!(scancode(KeyCode::KeyV, mode), Some(0x2f), "{mode:?}");
            assert_eq!(scancode(KeyCode::Tab, mode), Some(0x0f), "{mode:?}");
            assert_eq!(scancode(KeyCode::ContextMenu, mode), Some(0x15d), "{mode:?}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_fn_key_code_sends_nothing_in_any_mode() {
        for mode in MODES {
            assert_eq!(scancode(KeyCode::Fn, mode), None, "{mode:?}");
        }
    }

    #[test]
    fn the_keyboard_options_combine_only_with_themselves() {
        let refused = Err("--cmd-as-alt and --cmd-as-ctrl cannot be used together".to_string());
        assert_eq!(Mode::CmdAsCtrl.with(Mode::CmdAsAlt), refused);
        assert_eq!(Mode::CmdAsAlt.with(Mode::CmdAsCtrl), refused);
        for mode in MODES {
            assert_eq!(Mode::CmdAsWin.with(mode), Ok(mode), "{mode:?}");
            assert_eq!(mode.with(mode), Ok(mode), "{mode:?}");
        }
    }

    #[test]
    fn a_lone_tap_sends_the_key_down_and_up_only() {
        // The keys that are held: Caps Lock is sent as taps, Fn never.
        let keys: Vec<_> = TABLE.into_iter().filter(|(m, _)| !matches!(m, Modifier::CapsLock | Modifier::Fn)).collect();
        assert_eq!(keys.len(), 8);
        for (i, mode) in MODES.into_iter().enumerate() {
            for &(m, row) in &keys {
                let sc = row[i].expect("a key that is sent");
                let mut h = Held::new(mode);
                assert_eq!(h.key(sc, true), Some((None, ev(sc, true))), "{m:?} in {mode:?}");
                assert_eq!(h.key(sc, false), Some((None, ev(sc, false))), "{m:?} in {mode:?}");
                assert!(h.release_all().is_empty(), "{m:?} in {mode:?}");
                // The same through the Mac key, as the window sends it.
                let mut h = Held::new(mode);
                assert_eq!(press(&mut h, m, true), Some((None, ev(sc, true))), "{m:?} in {mode:?}");
                assert_eq!(press(&mut h, m, false), Some((None, ev(sc, false))), "{m:?} in {mode:?}");
                assert!(h.release_all().is_empty(), "{m:?} in {mode:?}");
            }
        }
    }

    #[test]
    fn with_cmd_as_alt_the_start_menu_guard_follows_option() {
        // Option sends the Windows key: held when the window loses the
        // focus, it goes up behind the guard.
        for (m, sc) in [(Modifier::OptionLeft, 0x15b), (Modifier::OptionRight, 0x15c)] {
            let mut h = Held::new(Mode::CmdAsAlt);
            assert_eq!(press(&mut h, m, true), Some((None, ev(sc, true))), "{m:?}");
            assert_eq!(h.release_all(), [GUARD[0], GUARD[1], ev(sc, false)], "{m:?}");
        }
        // Command sends Alt: no Windows guard, and no Alt guard either.
        for (m, sc) in [(Modifier::CmdLeft, 0x38), (Modifier::CmdRight, 0x38)] {
            let mut h = Held::new(Mode::CmdAsAlt);
            assert_eq!(press(&mut h, m, true), Some((None, ev(sc, true))), "{m:?}");
            assert_eq!(h.release_all(), [ev(sc, false)], "{m:?}");
        }
        // A local shortcut (Control, Option and Command held, then a letter
        // that is never sent): Option's release is guarded, Command's is not.
        let mut h = Held::new(Mode::CmdAsAlt);
        assert_eq!(press(&mut h, Modifier::ControlLeft, true), Some((None, ev(0x1d, true))));
        assert_eq!(press(&mut h, Modifier::OptionLeft, true), Some((None, ev(0x15b, true))));
        assert_eq!(press(&mut h, Modifier::CmdLeft, true), Some((None, ev(0x38, true))));
        h.shortcut_used();
        assert_eq!(h.key(0x21, false), None);
        assert_eq!(press(&mut h, Modifier::CmdLeft, false), Some((None, ev(0x38, false))));
        assert_eq!(press(&mut h, Modifier::OptionLeft, false), Some((Some(GUARD), ev(0x15b, false))));
        assert_eq!(press(&mut h, Modifier::ControlLeft, false), Some((None, ev(0x1d, false))));
        assert!(h.release_all().is_empty());
    }

    #[test]
    fn both_commands_send_one_left_alt_left_released_first() {
        let mut h = check_steps(&[
            (CmdLeft, true, Some(ev(0x38, true))),
            (CmdRight, true, None),
            (CmdLeft, false, None),
            (CmdRight, false, Some(ev(0x38, false))),
        ]);
        assert!(h.release_all().is_empty());
    }

    #[test]
    fn both_commands_send_one_left_alt_right_released_first() {
        let mut h = check_steps(&[
            (CmdLeft, true, Some(ev(0x38, true))),
            (CmdRight, true, None),
            (CmdRight, false, None),
            (CmdLeft, false, Some(ev(0x38, false))),
        ]);
        assert!(h.release_all().is_empty());
    }

    #[test]
    fn both_commands_send_one_left_alt_right_pressed_first() {
        // Left released first, then right released first.
        let mut h = check_steps(&[
            (CmdRight, true, Some(ev(0x38, true))),
            (CmdLeft, true, None),
            (CmdLeft, false, None),
            (CmdRight, false, Some(ev(0x38, false))),
        ]);
        assert!(h.release_all().is_empty());
        let mut h = check_steps(&[
            (CmdRight, true, Some(ev(0x38, true))),
            (CmdLeft, true, None),
            (CmdRight, false, None),
            (CmdLeft, false, Some(ev(0x38, false))),
        ]);
        assert!(h.release_all().is_empty());
    }

    #[test]
    fn losing_the_focus_with_both_commands_held_sends_one_left_alt_up() {
        let mut h = check_steps(&[(CmdLeft, true, Some(ev(0x38, true))), (CmdRight, true, None)]);
        assert_eq!(h.release_all(), [ev(0x38, false)]);
        // The Command keys going up afterwards send nothing.
        assert_eq!(press(&mut h, CmdRight, false), None);
        assert_eq!(press(&mut h, CmdLeft, false), None);
        assert!(h.release_all().is_empty());
        // Pressed again, a Command key sends the left Alt again.
        assert_eq!(press(&mut h, CmdLeft, true), Some((None, ev(0x38, true))));
        assert_eq!(press(&mut h, CmdLeft, false), Some((None, ev(0x38, false))));
        assert!(h.release_all().is_empty());
    }

    #[test]
    fn a_key_held_with_both_commands_then_the_focus_is_lost() {
        // Left Command, A, right Command down, then left Command up: the left
        // Alt and A are still held as the window loses the focus.
        let mut h = check_steps(&[(CmdLeft, true, Some(ev(0x38, true)))]);
        assert_eq!(h.key(0x1e, true), Some((None, ev(0x1e, true))));
        assert_eq!(press(&mut h, CmdRight, true), None);
        assert_eq!(press(&mut h, CmdLeft, false), None);
        // Each goes up once, in reverse order of the held list.
        assert_eq!(h.release_all(), [ev(0x1e, false), ev(0x38, false)]);
        // Right Command's release afterwards sends nothing.
        assert_eq!(press(&mut h, CmdRight, false), None);
        assert!(h.release_all().is_empty());
    }

    #[test]
    fn a_command_release_after_losing_the_focus_keeps_the_left_alt_down() {
        // Left Command is held as the window loses the focus; right Command
        // goes down next, then left Command's release arrives.
        let mut h = check_steps(&[(CmdLeft, true, Some(ev(0x38, true)))]);
        assert_eq!(h.release_all(), [ev(0x38, false)]);
        assert_eq!(press(&mut h, CmdRight, true), Some((None, ev(0x38, true))));
        assert_eq!(press(&mut h, CmdLeft, false), None);
        assert_eq!(press(&mut h, CmdRight, false), Some((None, ev(0x38, false))));
        assert!(h.release_all().is_empty());
    }

    #[test]
    fn a_command_down_again_is_sent_again_only_while_the_other_is_up() {
        // As any key, a Command key down again (a repeat) is sent again and
        // held once, but only while the other Command key is up.
        let mut h = check_steps(&[
            (CmdLeft, true, Some(ev(0x38, true))),
            (CmdLeft, true, Some(ev(0x38, true))),
            (CmdRight, true, None),
            (CmdRight, true, None),
            (CmdLeft, true, None),
            (CmdRight, false, None),
            (CmdLeft, false, Some(ev(0x38, false))),
        ]);
        assert!(h.release_all().is_empty());
    }

    #[test]
    fn without_cmd_as_alt_the_two_commands_send_two_keys() {
        for (mode, left, right) in [(Mode::CmdAsWin, 0x15b, 0x15c), (Mode::CmdAsCtrl, 0x1d, 0x11d)] {
            // Left released first, then right released first.
            for (first, first_sc, last, last_sc) in [(CmdLeft, left, CmdRight, right), (CmdRight, right, CmdLeft, left)] {
                let mut h = Held::new(mode);
                assert_eq!(press(&mut h, CmdLeft, true), Some((None, ev(left, true))), "{mode:?}");
                assert_eq!(press(&mut h, CmdRight, true), Some((None, ev(right, true))), "{mode:?}");
                assert_eq!(press(&mut h, first, false), Some((None, ev(first_sc, false))), "{mode:?} {first:?}");
                assert_eq!(press(&mut h, last, false), Some((None, ev(last_sc, false))), "{mode:?} {first:?}");
                assert!(h.release_all().is_empty(), "{mode:?} {first:?}");
            }
        }
        // Both held as the window loses the focus: each goes up.
        let mut h = Held::new(Mode::CmdAsCtrl);
        press(&mut h, CmdLeft, true);
        press(&mut h, CmdRight, true);
        assert_eq!(h.release_all(), [ev(0x11d, false), ev(0x1d, false)]);
        assert_eq!(press(&mut h, CmdLeft, false), None);
        assert_eq!(press(&mut h, CmdRight, false), None);
    }

    #[test]
    fn without_cmd_as_alt_the_start_menu_guard_is_as_before() {
        // Default: Command sends the Windows key and is guarded, Option is not.
        for (m, sc) in [(Modifier::CmdLeft, 0x15b), (Modifier::CmdRight, 0x15c)] {
            let mut h = Held::new(Mode::CmdAsWin);
            assert_eq!(press(&mut h, m, true), Some((None, ev(sc, true))), "{m:?}");
            assert_eq!(h.release_all(), [GUARD[0], GUARD[1], ev(sc, false)], "{m:?}");
        }
        // --cmd-as-ctrl: Command sends Ctrl, not guarded.
        for (m, sc) in [(Modifier::CmdLeft, 0x1d), (Modifier::CmdRight, 0x11d)] {
            let mut h = Held::new(Mode::CmdAsCtrl);
            assert_eq!(press(&mut h, m, true), Some((None, ev(sc, true))), "{m:?}");
            assert_eq!(h.release_all(), [ev(sc, false)], "{m:?}");
        }
        for mode in [Mode::CmdAsWin, Mode::CmdAsCtrl] {
            for (m, sc) in [(Modifier::OptionLeft, 0x38), (Modifier::OptionRight, 0x138)] {
                let mut h = Held::new(mode);
                assert_eq!(press(&mut h, m, true), Some((None, ev(sc, true))), "{m:?} in {mode:?}");
                assert_eq!(h.release_all(), [ev(sc, false)], "{m:?} in {mode:?}");
            }
        }
        // Both Windows keys held: one guard.
        let mut h = Held::new(Mode::CmdAsWin);
        press(&mut h, Modifier::CmdLeft, true);
        press(&mut h, Modifier::CmdRight, true);
        assert_eq!(h.release_all(), [GUARD[0], GUARD[1], ev(0x15c, false), ev(0x15b, false)]);
        // A local shortcut: the first Windows key to go up after it is
        // guarded, once; other keys going up leave it waiting.
        let mut h = Held::new(Mode::CmdAsWin);
        press(&mut h, Modifier::ControlLeft, true);
        press(&mut h, Modifier::OptionLeft, true);
        press(&mut h, Modifier::CmdLeft, true);
        h.shortcut_used();
        assert_eq!(press(&mut h, Modifier::OptionLeft, false), Some((None, ev(0x38, false))));
        assert_eq!(press(&mut h, Modifier::CmdLeft, false), Some((Some(GUARD), ev(0x15b, false))));
        assert_eq!(press(&mut h, Modifier::CmdLeft, true), Some((None, ev(0x15b, true))));
        assert_eq!(press(&mut h, Modifier::CmdLeft, false), Some((None, ev(0x15b, false))));
        assert_eq!(h.release_all(), [ev(0x1d, false)]);
    }

    #[test]
    fn held_keys_go_up_once_in_reverse_order_of_the_held_list() {
        let mut h = Held::new(Mode::CmdAsWin);
        assert_eq!(h.key(0x2a, true), Some((None, ev(0x2a, true))));
        // A repeat is sent again, and held once.
        assert_eq!(h.key(0x1e, true), Some((None, ev(0x1e, true))));
        assert_eq!(h.key(0x1e, true), Some((None, ev(0x1e, true))));
        // A key that was never sent goes up unsent.
        assert_eq!(h.key(0x21, false), None);
        assert_eq!(h.key(0x1e, false), Some((None, ev(0x1e, false))));
        assert_eq!(h.key(0x1e, false), None);
        assert_eq!(h.key(0x1d, true), Some((None, ev(0x1d, true))));
        assert_eq!(h.release_all(), [ev(0x1d, false), ev(0x2a, false)]);
        assert!(h.release_all().is_empty());
        // The first key pressed goes up: the last one takes its place in the
        // list, so the two left go up in the order they were pressed.
        let mut h = Held::new(Mode::CmdAsWin);
        assert_eq!(h.key(0x2a, true), Some((None, ev(0x2a, true))));
        assert_eq!(h.key(0x1e, true), Some((None, ev(0x1e, true))));
        assert_eq!(h.key(0x1d, true), Some((None, ev(0x1d, true))));
        assert_eq!(h.key(0x2a, false), Some((None, ev(0x2a, false))));
        assert_eq!(h.release_all(), [ev(0x1e, false), ev(0x1d, false)]);
        assert!(h.release_all().is_empty());
    }

    #[test]
    fn a_key_released_for_the_menu_stays_up_through_its_repeats() {
        // W held in a game, then released when the menu opens: its next
        // auto-repeats send nothing, nor does its own release.
        let mut h = Held::new(Mode::CmdAsWin);
        assert_eq!(h.key(0x11, true), Some((None, ev(0x11, true))));
        assert_eq!(h.repeat(0x11), Some((None, ev(0x11, true))));
        assert_eq!(h.release_all(), [ev(0x11, false)]);
        assert_eq!(h.repeat(0x11), None);
        assert_eq!(h.repeat(0x11), None);
        assert!(h.release_all().is_empty());
        assert_eq!(h.key(0x11, false), None);
        // Pressed again, it goes down, and its repeats follow.
        assert_eq!(h.key(0x11, true), Some((None, ev(0x11, true))));
        assert_eq!(h.repeat(0x11), Some((None, ev(0x11, true))));
        assert_eq!(h.release_all(), [ev(0x11, false)]);
    }

    #[test]
    fn losing_the_focus_ends_a_local_shortcut() {
        // Default mode: Ctrl+Option+Cmd+F (the F is never sent), then the
        // window loses the focus with the three keys held.
        let mut h = Held::new(Mode::CmdAsWin);
        assert_eq!(h.key(0x1d, true), Some((None, ev(0x1d, true))));
        assert_eq!(h.key(0x38, true), Some((None, ev(0x38, true))));
        assert_eq!(h.key(0x15b, true), Some((None, ev(0x15b, true))));
        h.shortcut_used();
        assert_eq!(h.key(0x21, false), None);
        assert_eq!(h.release_all(), [ev(0x11d, true), ev(0x11d, false), ev(0x15b, false), ev(0x38, false), ev(0x1d, false)]);
        // The focus is back: a lone Command tap sends the Windows key down
        // and up, with no guard.
        assert_eq!(h.key(0x15b, true), Some((None, ev(0x15b, true))));
        assert_eq!(h.key(0x15b, false), Some((None, ev(0x15b, false))));
        assert!(h.release_all().is_empty());
    }
}
