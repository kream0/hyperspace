//! Input injection through SendInput, and the look at the window in front
//! that tells when Windows drops it (see `focus`).

use super::hr_str;
use crate::focus::{self, FocusWatch, Foreground, Probe};
use crate::inject::{HeldState, Injector};
use hyperspace_proto::input::InputEvent;
use std::sync::OnceLock;
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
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
    GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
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
            // Read at once, before another call replaces it. Input dropped
            // because a window that runs as administrator is in front shows
            // in neither the return value nor this code (see `focus`).
            let err = unsafe { GetLastError() };
            if !self.warned.replace(true) {
                let msg = err.to_hresult().message();
                let msg = msg.trim().trim_end_matches('.');
                let why = if msg.is_empty() { format!("error {}", err.0) } else { format!("error {}: {msg}", err.0) };
                hyperspace_proto::log!(
                    "input was blocked by Windows (an elevated window or the secure desktop has focus; {why}); \
                     run hyperspace-host as administrator to control elevated applications"
                );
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

/// The host's own token: elevated or not, and its integrity level.
struct Own {
    elevated: bool,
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
    Ok(Own { elevated: elevation.TokenIsElevated != 0, rid })
}

fn elevated() -> Result<bool, String> {
    own().as_ref().map(|o| o.elevated).map_err(Clone::clone)
}

/// Says once at startup whether the host runs as administrator.
pub fn report_elevation() {
    hyperspace_proto::log!("{}", focus::elevation_line(&elevated()));
}

/// A session's watch on the window in front: it looks only when the host
/// runs without administrator rights.
pub fn session_watch(view_only: bool) -> FocusWatch {
    let probe = own().as_ref().ok().map(|o| Box::new(WinProbe::new(o.rid)) as Box<dyn Probe>);
    FocusWatch::new(&elevated(), view_only, probe)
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

/// How the process `pid`, whose window is in front, compares with the host
/// (integrity level `own_rid`).
fn window_state(pid: u32, own_rid: u32) -> Foreground {
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => Handle(h),
        Err(e) => return Foreground::Unknown { name: None, reason: format!("cannot open its process: {}", hr_str(&e)) },
    };
    let name = image_name(process.0);
    let mut token = HANDLE::default();
    if let Err(e) = unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } {
        return Foreground::Unknown { name, reason: format!("cannot open its access token: {}", hr_str(&e)) };
    }
    let token = Handle(token);
    match integrity(token.0) {
        Ok(rid) if rid > own_rid => Foreground::Higher(name),
        Ok(_) => Foreground::NotHigher,
        Err(e) => Foreground::Unknown { name, reason: format!("cannot read its integrity level: {e}") },
    }
}

/// Looks at the window in front on each input event, and works out its
/// level only when the window or its process changed.
struct WinProbe {
    own_rid: u32,
    /// The window (as an integer) and process last worked out.
    last: Option<(usize, u32)>,
    state: Foreground,
}

impl WinProbe {
    fn new(own_rid: u32) -> WinProbe {
        WinProbe { own_rid, last: None, state: Foreground::NoWindow }
    }
}

impl Probe for WinProbe {
    fn foreground(&mut self) -> &Foreground {
        let hwnd = unsafe { GetForegroundWindow() };
        let mut pid = 0u32;
        if !hwnd.is_invalid() {
            // 0 if the window has just gone.
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        }
        let key = (hwnd.0 as usize, pid);
        if self.last != Some(key) {
            self.last = Some(key);
            self.state = if pid == 0 { Foreground::NoWindow } else { window_state(pid, self.own_rid) };
        }
        &self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::GetCurrentProcessId;

    #[test]
    fn the_host_reads_its_own_elevation_and_level() {
        // CI runners may or may not run elevated: only the reading is checked.
        let own = query_own().expect("own token");
        assert!(own.rid > 0);
        assert!(elevated().is_ok());
        assert!(focus::elevation_line(&elevated()).starts_with("running "));
    }

    #[test]
    fn a_process_at_the_hosts_own_level_is_not_higher() {
        let own = query_own().unwrap();
        let pid = unsafe { GetCurrentProcessId() };
        assert_eq!(window_state(pid, own.rid), Foreground::NotHigher);
        // One level below this process: it now counts as higher.
        assert_eq!(window_state(pid, own.rid - 1), Foreground::Higher(image_name_of(pid)));
        let name = image_name_of(pid).expect("own executable name");
        assert!(name.ends_with(".exe"), "{name}");
        assert!(!name.contains('\\'), "{name}");
    }

    fn image_name_of(pid: u32) -> Option<String> {
        let process = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.unwrap());
        image_name(process.0)
    }

    #[test]
    fn the_probe_answers_for_whatever_is_in_front() {
        // A runner may have no window in front at all, or another one by the
        // next look: only the calls are checked.
        let own = query_own().unwrap();
        let mut probe = WinProbe::new(own.rid);
        let _ = probe.foreground();
        assert!(probe.last.is_some());
        let _ = probe.foreground();
    }
}
