//! Input injection through SendInput, and the look at the window input goes
//! to that tells when Windows drops it (see `focus`).

use super::hr_str;
use crate::focus::{self, Aim, Cache, FocusWatch, Posts, Probe, Target};
use crate::inject::{HeldState, Injector};
use hyperspace_proto::input::InputEvent;
use std::sync::OnceLock;
use windows::core::{w, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, HANDLE, HWND, LPARAM, POINT, WPARAM,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenElevation, TokenIntegrityLevel,
    TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, PostMessageW,
    RegisterWindowMessageW, WindowFromPoint, GA_ROOT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

const XBUTTON1: u32 = 1;
const XBUTTON2: u32 = 2;

pub struct WinInjector {
    held: HeldState,
    /// Captured display in virtual-desktop pixels.
    rect: (i32, i32, i32, i32),
    count: u64,
    warned: std::cell::Cell<bool>,
}

impl WinInjector {
    pub fn new() -> Self {
        let rect = unsafe { (0, 0, GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN)) };
        Self { held: HeldState::default(), rect, count: 0, warned: std::cell::Cell::new(false) }
    }

    fn mouse(&self, dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 },
            },
        };
        self.send(input);
    }

    fn send(&self, input: INPUT) {
        let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 {
            // Read at once, before another call replaces it. This is not a
            // window that runs as administrator: Windows drops input to one
            // without SendInput saying so (see `focus`).
            let err = unsafe { GetLastError() };
            if !self.warned.replace(true) {
                hyperspace_proto::log!("{}", focus::send_refused_line(err.0, &err.to_hresult().message()));
            }
        }
    }

    fn apply(&self, ev: InputEvent) {
        match ev {
            InputEvent::MouseAbs { x, y } => {
                // Normalized over the captured display -> normalized over the
                // whole virtual desktop, which is what SendInput wants.
                let (vx, vy, vw, vh) = unsafe {
                    (
                        GetSystemMetrics(SM_XVIRTUALSCREEN),
                        GetSystemMetrics(SM_YVIRTUALSCREEN),
                        GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
                        GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
                    )
                };
                let (l, t, w, h) = self.rect;
                let px = l as f64 + x as f64 / 65535.0 * (w.max(1) - 1) as f64;
                let py = t as f64 + y as f64 / 65535.0 * (h.max(1) - 1) as f64;
                let nx = ((px - vx as f64) * 65535.0 / (vw - 1) as f64).round() as i32;
                let ny = ((py - vy as f64) * 65535.0 / (vh - 1) as f64).round() as i32;
                self.mouse(
                    nx.clamp(0, 65535),
                    ny.clamp(0, 65535),
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                );
            }
            InputEvent::MouseRel { dx, dy } => self.mouse(dx as i32, dy as i32, 0, MOUSEEVENTF_MOVE),
            InputEvent::Button { button, down } => {
                let (flags, data) = match (button, down) {
                    (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                    (0, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                    (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                    (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (3, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
                    (3, false) => (MOUSEEVENTF_XUP, XBUTTON1),
                    (4, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
                    (4, false) => (MOUSEEVENTF_XUP, XBUTTON2),
                    _ => return,
                };
                self.mouse(0, 0, data as i32, flags);
            }
            InputEvent::Wheel { dx, dy } => {
                if dy != 0 {
                    self.mouse(0, 0, dy as i32, MOUSEEVENTF_WHEEL);
                }
                if dx != 0 {
                    self.mouse(0, 0, dx as i32, MOUSEEVENTF_HWHEEL);
                }
            }
            InputEvent::Key { scancode, down } => {
                let mut flags = KEYEVENTF_SCANCODE;
                if scancode & 0x100 != 0 {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if !down {
                    flags |= KEYEVENTF_KEYUP;
                }
                let input = INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: scancode & 0xff,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                self.send(input);
            }
        }
    }
}

impl Injector for WinInjector {
    fn set_desktop_rect(&mut self, rect: (i32, i32, i32, i32)) {
        self.rect = rect;
    }

    fn inject(&mut self, ev: InputEvent) {
        self.held.track(&ev);
        self.count += 1;
        self.apply(ev);
    }

    fn release_all(&mut self) {
        for ev in self.held.drain_releases() {
            self.apply(ev);
        }
    }

    fn injected(&self) -> u64 {
        self.count
    }
}

/// Closes a handle when dropped.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// The host's own token: whether it runs as administrator, and its
/// integrity level.
struct Own {
    admin: bool,
    rid: u32,
}

static OWN: OnceLock<Result<Own, String>> = OnceLock::new();

fn own() -> &'static Result<Own, String> {
    OWN.get_or_init(query_own)
}

fn query_own() -> Result<Own, String> {
    let mut token = HANDLE::default();
    // GetCurrentProcess is a pseudo-handle: nothing to close.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(|e| format!("cannot open its access token: {}", hr_str(&e)))?;
    let token = Handle(token);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0u32;
    unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    }
    .map_err(|e| format!("cannot read its elevation: {}", hr_str(&e)))?;
    let rid = integrity(token.0).map_err(|e| format!("cannot read its integrity level: {e}"))?;
    Ok(Own { admin: focus::runs_as_admin(elevation.TokenIsElevated != 0, rid), rid })
}

fn admin() -> Result<bool, String> {
    own().as_ref().map(|o| o.admin).map_err(Clone::clone)
}

/// Says once at startup whether the host runs as administrator.
pub fn report_elevation() {
    hyperspace_proto::log!("{}", focus::elevation_line(&admin()));
}

/// A session's watch on the windows its input goes to: it looks only when
/// the host runs without administrator rights.
pub fn session_watch(view_only: bool) -> FocusWatch {
    match own() {
        // The probe (and its test message) only when the watch looks.
        Ok(o) => FocusWatch::new(&Ok(o.admin), view_only, || Box::new(WinProbe::new(o.rid)) as Box<dyn Probe>),
        // Without its own level the host has nothing to compare with.
        Err(_) => FocusWatch::off(),
    }
}

/// The integrity level of a token: the last sub-authority of its label's
/// SID (0x2000 medium, 0x3000 high, 0x4000 system).
fn integrity(token: HANDLE) -> Result<u32, String> {
    // A TOKEN_MANDATORY_LABEL followed by its SID (68 bytes at most); u64s
    // keep the pointer at its start aligned.
    let mut buf = [0u64; 16];
    let mut len = 0u32;
    unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr().cast()),
            std::mem::size_of_val(&buf) as u32,
            &mut len,
        )
    }
    .map_err(|e| hr_str(&e))?;
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid };
    if sid.is_invalid() {
        return Err("the token has no integrity label".into());
    }
    let count = unsafe { *GetSidSubAuthorityCount(sid) };
    if count == 0 {
        return Err("the integrity label is empty".into());
    }
    Ok(unsafe { *GetSidSubAuthority(sid, u32::from(count) - 1) })
}

/// The file name of a process's executable, if it can be read.
fn image_name(process: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.ok()?;
    focus::exe_name(&String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]))
}

/// How the process `pid` compares with the host (integrity level
/// `own_rid`), from its token.
fn window_state(pid: u32, own_rid: u32) -> Target {
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => Handle(h),
        // No such process: it ended after its window was looked at.
        Err(e) if e.code() == ERROR_INVALID_PARAMETER.to_hresult() => return Target::NoWindow,
        Err(e) => return Target::Unknown { name: None, reason: format!("cannot open its process: {}", hr_str(&e)) },
    };
    let name = image_name(process.0);
    let mut token = HANDLE::default();
    if let Err(e) = unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } {
        return Target::Unknown { name, reason: format!("cannot open its access token: {}", hr_str(&e)) };
    }
    let token = Handle(token);
    match integrity(token.0) {
        Ok(rid) => focus::by_level(rid, own_rid, name),
        Err(e) => Target::Unknown { name, reason: format!("cannot read its integrity level: {e}") },
    }
}

/// Posts the test message `msg`, which no window acts on, to `hwnd`: Ok,
/// or the Windows error code.
fn post_test(hwnd: HWND, msg: u32) -> Result<(), u32> {
    unsafe { PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0)) }.map_err(|e| focus::win32_code(e.code().0))
}

/// How window `hwnd` of process `pid` compares with the host: from the
/// process's token, or, when that cannot be read, from whether Windows lets
/// the host post it a test message (`test_msg`, 0 if there is none). The
/// answer is kept in `posts` under `key`, so a window gets one message.
fn look(hwnd: HWND, key: usize, pid: u32, own_rid: u32, test_msg: u32, posts: &mut Posts) -> Target {
    let state = window_state(pid, own_rid);
    if test_msg == 0 || !matches!(state, Target::Unknown { .. }) {
        return state;
    }
    let post = posts.answer(key, pid, || post_test(hwnd, test_msg));
    focus::settle(state, post)
}

/// Looks at the window each key, click and wheel turn goes to, and works out
/// its level only when that window or its process changed. Keys and clicks
/// often go to different windows, so each keeps its own last verdict.
struct WinProbe {
    own_rid: u32,
    /// The registered test message, 0 if it could not be registered.
    test_msg: u32,
    keyboard: Cache,
    pointer: Cache,
    /// Test message answers, for keys and the pointer alike.
    posts: Posts,
}

impl WinProbe {
    fn new(own_rid: u32) -> WinProbe {
        let test_msg = unsafe { RegisterWindowMessageW(w!("hyperspace-uipi-probe")) };
        WinProbe { own_rid, test_msg, keyboard: Cache::new(), pointer: Cache::new(), posts: Posts::new() }
    }
}

/// The window under the pointer, and its top-level window, under which the
/// verdict is kept: the controls of one window share it. None (null) when
/// there is no window; reading the pointer fails on the secure desktop.
fn window_at_pointer() -> (HWND, HWND) {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return (HWND::default(), HWND::default());
    }
    let hwnd = unsafe { WindowFromPoint(pt) };
    if hwnd.is_invalid() {
        return (hwnd, hwnd);
    }
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    (hwnd, if root.is_invalid() { hwnd } else { root })
}

impl Probe for WinProbe {
    fn target(&mut self, aim: Aim) -> &Target {
        // The window that gets the event, and the one its verdict is kept
        // under.
        let (hwnd, key) = match aim {
            Aim::Keyboard => {
                let hwnd = unsafe { GetForegroundWindow() };
                (hwnd, hwnd)
            }
            Aim::Pointer => window_at_pointer(),
        };
        // The process of the window that gets the event: Windows judges
        // its thread. 0 if the window has just gone.
        let mut pid = 0u32;
        if !hwnd.is_invalid() {
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        }
        let WinProbe { own_rid, test_msg, keyboard, pointer, posts } = self;
        let cache = match aim {
            Aim::Keyboard => keyboard,
            Aim::Pointer => pointer,
        };
        let key = key.0 as usize;
        cache.get(key, pid, || look(hwnd, key, pid, *own_rid, *test_msg, posts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::GetCurrentProcessId;

    #[test]
    fn the_host_reads_its_own_rights_and_level() {
        // CI runners may or may not run elevated: only the reading is checked.
        let own = query_own().expect("own token");
        assert!(own.rid > 0);
        assert!(admin().is_ok());
        assert!(focus::elevation_line(&admin()).starts_with("running "));
    }

    #[test]
    fn a_process_at_the_hosts_own_level_is_not_higher() {
        let own = query_own().unwrap();
        let pid = unsafe { GetCurrentProcessId() };
        assert_eq!(window_state(pid, own.rid), Target::NotHigher);
        // One level below this process: it now counts as higher.
        assert_eq!(
            window_state(pid, own.rid - 1),
            Target::Higher { name: image_name_of(pid), admin: own.rid >= focus::HIGH_RID }
        );
        let name = image_name_of(pid).expect("own executable name");
        assert!(name.ends_with(".exe"), "{name}");
        assert!(!name.contains('\\'), "{name}");
    }

    fn image_name_of(pid: u32) -> Option<String> {
        let process = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.unwrap());
        image_name(process.0)
    }

    #[test]
    fn a_process_or_window_that_does_not_exist_is_no_window_or_unknown() {
        let own = query_own().unwrap();
        // Process ids are multiples of 4, far below this one.
        let gone = u32::MAX - 3;
        let state = window_state(gone, own.rid);
        assert!(matches!(state, Target::NoWindow | Target::Unknown { .. }), "{state:?}");
        let probe = WinProbe::new(own.rid);
        assert!((0xC000..=0xFFFF).contains(&probe.test_msg), "{:#x}", probe.test_msg);
        let fake = HWND(0x7fff_fff0usize as *mut _);
        let mut posts = Posts::new();
        let state = look(fake, fake.0 as usize, gone, own.rid, probe.test_msg, &mut posts);
        assert!(matches!(state, Target::NoWindow | Target::Unknown { .. }), "{state:?}");
        // The test message to a window that does not exist (one that closed
        // since it was looked at) finds no window, which is not a refusal.
        let post = post_test(fake, probe.test_msg);
        assert_eq!(post, Err(focus::INVALID_WINDOW));
        let unknown = Target::Unknown { name: None, reason: "test".into() };
        assert_eq!(focus::settle(unknown, post), Target::NoWindow);
    }

    #[test]
    fn the_probe_answers_for_whatever_gets_a_key_or_a_click() {
        // A runner may have no window in front or under the pointer, or
        // another one by the next look: only the calls are checked.
        let own = query_own().unwrap();
        let mut probe = WinProbe::new(own.rid);
        for aim in [Aim::Keyboard, Aim::Pointer, Aim::Keyboard, Aim::Pointer] {
            let _ = probe.target(aim);
        }
    }
}
