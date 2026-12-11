use hyperspace_proto::input::InputEvent;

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
pub fn modifier(m: Modifier, mode: Mode) -> Option<u16> {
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
