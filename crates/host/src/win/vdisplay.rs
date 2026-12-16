//! A virtual display to stream while the monitor is off, through the Parsec
//! Virtual Display Driver.
//!
//! The driver interface follows core/parsec-vdd.h of parsec-vdd
//! (https://github.com/nomi-san/parsec-vdd/, BSD-2-Clause, Copyright (c) 2023
//! Nguyen Duy): the same device interface, IOCTL codes, buffers and call
//! order, written again in Rust. Nothing is installed and nothing is written
//! to the registry: the driver has to be there already.
//!
//! The driver unplugs its displays about two seconds after the last ping it
//! receives, so a virtual display lives only while a thread of this process
//! pings it: a host that crashes or is killed leaves its display behind for
//! those two seconds only (unless another program pings the same driver).
//!
//! When to add or remove one is decided in vdisplay_policy.rs.

use super::capture::{enumerate_outputs, Capture, SECURE_DESKTOP};
use super::{hr_str, wide_to_string};
use crate::pipeline::Config;
use crate::vdisplay_policy::{self, Action, Policy, Target, VirtualDisplayMode, CHECK_EVERY, DEFAULT_MODE};
use hyperspace_proto::log;
use std::ffi::c_void;
use std::ptr::{addr_of, addr_of_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, SetupDiGetDeviceRegistryPropertyW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    GUID_DEVCLASS_MONITOR, HDEVINFO, SPDRP_HARDWAREID, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    SP_DEVINFO_DATA,
};
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ALL_PATHS,
    QDC_ONLY_ACTIVE_PATHS, QUERY_DISPLAY_CONFIG_FLAGS,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, GENERIC_READ,
    GENERIC_WRITE, HANDLE, LUID,
};
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_TYPE, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL,
    DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OVERLAPPED, FILE_FLAG_WRITE_THROUGH,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResultEx, OVERLAPPED};

/// The driver's device interface (`VDD_ADAPTER_GUID`).
const ADAPTER_GUID: GUID = GUID::from_u128(0x00b41627_04c4_429e_a26e_0265cf50c8fa);

// `VddCtlCode`.
const IOCTL_ADD: u32 = 0x0022_e004;
const IOCTL_REMOVE: u32 = 0x0022_a008;
const IOCTL_UPDATE: u32 = 0x0022_a00c;
const IOCTL_VERSION: u32 = 0x0022_e010;

/// `VddIoControl` waits this long for an answer.
const IOCTL_WAIT_MS: u32 = 5000;

/// The header asks for a ping more often than every 100 ms.
const PING_EVERY: Duration = Duration::from_millis(50);

/// A display index the driver can hand out: `VDD_MAX_DISPLAYS` is 8, and the
/// header notes up to 16 per adapter.
const MAX_INDEX: u32 = 16;

/// How long a new display may take to reach the desktop.
const ATTACH_WAIT: Duration = Duration::from_secs(10);

/// How long a virtual display removed just before may take to leave it.
const DETACH_WAIT: Duration = Duration::from_secs(5);

/// How long, once a virtual display is removed, the displays that were there
/// before may take to come back.
const RESTORE_WAIT: Duration = Duration::from_secs(5);

const DRIVER_NAME: &str = "Parsec Virtual Display Driver";

/// `STATUS_PENDING` in `OVERLAPPED.Internal`: the request is still in flight.
const STATUS_PENDING: usize = 0x103;

enum VddError {
    /// The driver is not installed.
    NotFound,
    /// It is there but gave us no display.
    Refused(String),
    /// The session ended meanwhile.
    Stopped,
    /// When a session starts: the display was added, but the lock screen or
    /// a UAC prompt keeps it from being captured.
    SecureDesktop(String),
}

impl VddError {
    /// The one line a session logs about it.
    fn line(&self) -> String {
        match self {
            VddError::NotFound => format!(
                "no monitor is connected and the {DRIVER_NAME} is not installed: streaming with the monitor off needs it; carrying on without it and trying again now and then"
            ),
            VddError::Refused(why) => format!(
                "no monitor is connected and the {DRIVER_NAME} gave no virtual display ({why}): streaming with the monitor off needs it; carrying on without it and trying again now and then"
            ),
            VddError::Stopped => "the session ended".into(),
            VddError::SecureDesktop(name) => format!(
                "the session cannot start: no monitor is connected and the PC shows the lock screen or a UAC prompt, which Windows lets nothing capture (virtual display {name}, removed again)"
            ),
        }
    }
}

/// An open handle on the driver (`OpenDeviceHandle`).
struct Vdd(HANDLE);

// The handle is only used for overlapped DeviceIoControl calls, each with its
// own OVERLAPPED and buffers, which Windows allows from any thread at once.
unsafe impl Send for Vdd {}
unsafe impl Sync for Vdd {}

impl Drop for Vdd {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct DevInfo(HDEVINFO);

impl Drop for DevInfo {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

impl Vdd {
    /// `OpenDeviceHandle`: the first interface of the adapter that opens.
    fn open() -> Result<Vdd, VddError> {
        let set = unsafe {
            SetupDiGetClassDevsW(Some(&ADAPTER_GUID as *const GUID), PCWSTR::null(), None, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE)
        }
        .map_err(|e| VddError::Refused(format!("cannot list its devices: {}", hr_str(&e))))?;
        let set = DevInfo(set);
        let mut open_error = None;
        let mut i = 0;
        loop {
            let mut iface = SP_DEVICE_INTERFACE_DATA { cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32, ..Default::default() };
            if unsafe { SetupDiEnumDeviceInterfaces(set.0, None, &ADAPTER_GUID, i, &mut iface) }.is_err() {
                break;
            }
            i += 1;
            let mut needed = 0u32;
            let _ = unsafe { SetupDiGetDeviceInterfaceDetailW(set.0, &iface, None, 0, Some(&mut needed), None) };
            if (needed as usize) < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
                continue;
            }
            // u64 storage keeps the structure aligned.
            let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            let opened = unsafe {
                (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                if SetupDiGetDeviceInterfaceDetailW(set.0, &iface, Some(detail), needed, None, None).is_err() {
                    continue;
                }
                CreateFileW(
                    PCWSTR(addr_of!((*detail).DevicePath) as *const u16),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED | FILE_FLAG_WRITE_THROUGH,
                    None,
                )
            };
            match opened {
                Ok(h) if !h.is_invalid() => return Ok(Vdd(h)),
                Ok(_) => {}
                Err(e) => open_error = Some(e),
            }
        }
        Err(match open_error {
            Some(e) => VddError::Refused(format!("cannot open it: {}", hr_str(&e))),
            None => VddError::NotFound,
        })
    }

    /// `VddIoControl`: 32 zeroed bytes in (the start overwritten by `data`),
    /// one DWORD out, an answer awaited for up to 5 s. `None` where the header
    /// returns -1; unlike the header, a request the driver turns down at once
    /// is not waited for.
    fn ioctl(&self, code: u32, data: &[u8]) -> Option<u32> {
        #[repr(C)]
        struct Io {
            input: [u8; 32],
            output: u32,
            ov: OVERLAPPED,
        }
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.ok()?;
        let mut io = Box::new(Io { input: [0; 32], output: 0, ov: OVERLAPPED { hEvent: event, ..Default::default() } });
        let n = data.len().min(io.input.len());
        io.input[..n].copy_from_slice(&data[..n]);
        // On the heap and freed by hand: should the driver never answer, the
        // buffers must outlive this call.
        let io = Box::into_raw(io);
        unsafe {
            let free = move || {
                drop(Box::from_raw(io));
                let _ = CloseHandle(event);
            };
            if let Err(e) = DeviceIoControl(
                self.0,
                code,
                Some(addr_of!((*io).input) as *const c_void),
                32,
                Some(addr_of_mut!((*io).output) as *mut c_void),
                4,
                None,
                Some(addr_of_mut!((*io).ov)),
            ) {
                if e.code() != ERROR_IO_PENDING.to_hresult() {
                    free();
                    return None;
                }
            }
            let mut transferred = 0u32;
            if GetOverlappedResultEx(self.0, addr_of!((*io).ov), &mut transferred, IOCTL_WAIT_MS, false).is_ok() {
                let out = (*io).output;
                free();
                return Some(out);
            }
            let _ = CancelIoEx(self.0, Some(addr_of!((*io).ov)));
            let _ = GetOverlappedResultEx(self.0, addr_of!((*io).ov), &mut transferred, 1000, false);
            if std::ptr::read_volatile(addr_of!((*io).ov.Internal)) != STATUS_PENDING {
                free();
            }
            // else: still in flight even after cancelling; leave the buffers to it.
            None
        }
    }

    /// `VddVersion`: the driver's minor version (0.minor).
    fn version(&self) -> Option<u32> {
        self.ioctl(IOCTL_VERSION, &[])
    }

    /// `VddUpdate`: the keep-alive ping.
    fn update(&self) -> bool {
        self.ioctl(IOCTL_UPDATE, &[]).is_some()
    }

    /// `VddAddDisplay`: the new display's index.
    fn add(&self) -> Option<u32> {
        let index = self.ioctl(IOCTL_ADD, &[]);
        self.update();
        match index {
            Some(i) if i < MAX_INDEX => Some(i),
            Some(i) => {
                // Not an index it hands out: should it name a display all the
                // same, take it off. Only when it fits whole in the request,
                // so as never to name another display.
                if u16::try_from(i).is_ok() {
                    self.remove(i);
                }
                None
            }
            None => None,
        }
    }

    /// `VddRemoveDisplay`: the index goes in big-endian, as the header sends it.
    fn remove(&self, index: u32) -> bool {
        let done = self.ioctl(IOCTL_REMOVE, &(index as u16).to_be_bytes()).is_some();
        self.update();
        done
    }
}

fn query_paths(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Option<Vec<DISPLAYCONFIG_PATH_INFO>> {
    // The configuration can change between the two calls: try again then.
    for _ in 0..3 {
        let (mut n_paths, mut n_modes) = (0u32, 0u32);
        if unsafe { GetDisplayConfigBufferSizes(flags, &mut n_paths, &mut n_modes) } != ERROR_SUCCESS {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n_paths as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); n_modes as usize];
        let r = unsafe { QueryDisplayConfig(flags, &mut n_paths, paths.as_mut_ptr(), &mut n_modes, modes.as_mut_ptr(), None) };
        if r == ERROR_SUCCESS {
            paths.truncate(n_paths as usize);
            return Some(paths);
        }
        if r != ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
    }
    None
}

/// (friendly name, device path) of the monitor on a target.
fn target_name(adapter: LUID, id: u32) -> Option<(String, String)> {
    let mut n = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: adapter,
            id,
        },
        ..Default::default()
    };
    (unsafe { DisplayConfigGetDeviceInfo(&mut n.header) } == 0)
        .then(|| (wide_to_string(&n.monitorFriendlyDeviceName), wide_to_string(&n.monitorDevicePath)))
}

/// GDI name (`\\.\DISPLAY3`) of a source.
fn source_name(adapter: LUID, id: u32) -> Option<String> {
    let mut n = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: adapter,
            id,
        },
        ..Default::default()
    };
    (unsafe { DisplayConfigGetDeviceInfo(&mut n.header) } == 0).then(|| wide_to_string(&n.viewGdiDeviceName))
}

/// Every display target, once each: a target shows up in one path per
/// source it could be driven from.
fn display_config_targets() -> Option<Vec<Target>> {
    let paths = query_paths(QDC_ALL_PATHS)?;
    let mut targets: Vec<((u32, i32, u32), Target)> = Vec::new();
    for p in &paths {
        let t = &p.targetInfo;
        let key = (t.adapterId.LowPart, t.adapterId.HighPart, t.id);
        let available = t.targetAvailable.as_bool();
        match targets.iter_mut().find(|(k, _)| *k == key) {
            Some((_, e)) => {
                e.available |= available;
                e.status_flags |= t.statusFlags;
            }
            None => targets.push((
                key,
                Target { available, status_flags: t.statusFlags, technology: t.outputTechnology.0, ..Default::default() },
            )),
        }
    }
    for ((low, high, id), t) in &mut targets {
        if t.available {
            if let Some((name, path)) = target_name(LUID { LowPart: *low, HighPart: *high }, *id) {
                // An answer with both names empty tells nothing either.
                t.named = !name.is_empty() || !path.is_empty();
                t.friendly_name = name;
                t.device_path = path;
            }
        }
    }
    Some(targets.into_iter().map(|(_, t)| t).collect())
}

fn hardware_ids(set: &DevInfo, dev: &SP_DEVINFO_DATA) -> Vec<String> {
    let mut buf = vec![0u8; 512];
    for _ in 0..2 {
        let mut needed = 0u32;
        match unsafe { SetupDiGetDeviceRegistryPropertyW(set.0, dev, SPDRP_HARDWAREID, None, Some(&mut buf), Some(&mut needed)) } {
            Ok(()) => {
                let (pairs, _) = buf[..(needed as usize).min(buf.len())].as_chunks::<2>();
                let wide: Vec<u16> = pairs.iter().map(|&c| u16::from_le_bytes(c)).collect();
                return wide.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect();
            }
            Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && needed as usize > buf.len() => {
                buf.resize(needed as usize, 0)
            }
            Err(_) => break,
        }
    }
    Vec::new()
}

/// Whether a monitor device that is not ours is present (`None`: cannot tell).
fn pnp_monitor_present() -> Option<bool> {
    let set = unsafe { SetupDiGetClassDevsW(Some(&GUID_DEVCLASS_MONITOR as *const GUID), PCWSTR::null(), None, DIGCF_PRESENT) }.ok()?;
    let set = DevInfo(set);
    let mut i = 0;
    loop {
        let mut dev = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        if let Err(e) = unsafe { SetupDiEnumDeviceInfo(set.0, i, &mut dev) } {
            return (e.code() == ERROR_NO_MORE_ITEMS.to_hresult()).then_some(false);
        }
        i += 1;
        if vdisplay_policy::is_physical_monitor_device(&hardware_ids(&set, &dev)) {
            return Some(true);
        }
    }
}

/// Whether a monitor is connected. The display configuration answers first;
/// the PnP devices are only asked when it sees none.
fn monitor_present() -> bool {
    let display_config = display_config_targets().map(|t| vdisplay_policy::any_physical(&t));
    if display_config == Some(true) {
        return true;
    }
    vdisplay_policy::monitor_present(display_config, pnp_monitor_present())
}

/// GDI names of the virtual displays attached to the desktop (`None`: cannot tell).
fn our_active_sources() -> Option<Vec<String>> {
    let paths = query_paths(QDC_ONLY_ACTIVE_PATHS)?;
    Some(
        paths
            .iter()
            .filter(|p| {
                target_name(p.targetInfo.adapterId, p.targetInfo.id).is_some_and(|(name, path)| {
                    Target { device_path: path, friendly_name: name, ..Default::default() }.is_ours()
                })
            })
            .filter_map(|p| source_name(p.sourceInfo.adapterId, p.sourceInfo.id))
            .collect(),
    )
}

fn attached(name: &str) -> bool {
    enumerate_outputs().is_ok_and(|outs| outs.iter().any(|o| o.name.eq_ignore_ascii_case(name)))
}

fn attached_names() -> Vec<String> {
    enumerate_outputs().map(|outs| outs.into_iter().map(|o| o.name).collect()).unwrap_or_default()
}

fn has_name(names: &[String], name: &str) -> bool {
    names.iter().any(|n| n.eq_ignore_ascii_case(name))
}

fn show_mode((w, h, hz): (u32, u32, u32)) -> String {
    format!("{w}x{h} @ {hz} Hz")
}

/// A display's current mode: width, height, refresh rate.
fn current_mode(name: &str) -> Option<(u32, u32, u32)> {
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let mut m = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    unsafe { EnumDisplaySettingsW(PCWSTR(wide.as_ptr()), ENUM_CURRENT_SETTINGS, &mut m) }
        .as_bool()
        .then_some((m.dmPelsWidth, m.dmPelsHeight, m.dmDisplayFrequency))
        .filter(|&(w, h, _)| w > 0 && h > 0)
}

/// Switch a display to `w`x`h` @ `hz` for this session only: no
/// CDS_UPDATEREGISTRY, so nothing is stored.
fn set_mode(name: &str, (w, h, hz): (u32, u32, u32)) -> Result<(), String> {
    if current_mode(name) == Some((w, h, hz)) {
        return Ok(());
    }
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let device = PCWSTR(wide.as_ptr());
    let blank = || DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    let mut best: Option<DEVMODEW> = None;
    let mut i = 0;
    loop {
        let mut m = blank();
        if !unsafe { EnumDisplaySettingsW(device, ENUM_DISPLAY_SETTINGS_MODE(i), &mut m) }.as_bool() {
            break;
        }
        i += 1;
        if (m.dmPelsWidth, m.dmPelsHeight, m.dmDisplayFrequency) == (w, h, hz)
            && best.is_none_or(|b| m.dmBitsPerPel > b.dmBitsPerPel)
        {
            best = Some(m);
        }
    }
    let mut mode = best.ok_or_else(|| format!("it offers no {w}x{h} @ {hz} Hz"))?;
    mode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_BITSPERPEL;
    let r = unsafe { ChangeDisplaySettingsExW(device, Some(&mode as *const DEVMODEW), None, CDS_TYPE(0), None) };
    if r == DISP_CHANGE_SUCCESSFUL {
        Ok(())
    } else {
        Err(format!("Windows refused {w}x{h} @ {hz} Hz ({})", r.0))
    }
}

/// A display the driver added for us. Dropping it removes it, then puts the
/// displays that were there before back in their mode.
struct VirtualDisplay {
    vdd: Arc<Vdd>,
    index: u32,
    /// GDI name, once it reached the desktop.
    name: String,
    stop: Arc<AtomicBool>,
    pinger: Option<JoinHandle<()>>,
    /// Each display's mode just before this one was added.
    previous: Vec<(String, (u32, u32, u32))>,
}

impl VirtualDisplay {
    fn new(vdd: Arc<Vdd>, index: u32) -> Result<VirtualDisplay, VddError> {
        let mut vd = VirtualDisplay {
            vdd,
            index,
            name: String::new(),
            stop: Arc::new(AtomicBool::new(false)),
            pinger: None,
            previous: Vec::new(),
        };
        let (vdd, stop) = (vd.vdd.clone(), vd.stop.clone());
        let pinger = std::thread::Builder::new()
            .name("vdd-keepalive".into())
            .spawn(move || {
                unsafe {
                    // A busy machine must not starve the pings.
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                let mut warned = false;
                while !stop.load(Ordering::Relaxed) {
                    if !vdd.update() && !warned {
                        warned = true;
                        log!("virtual display: the driver did not answer a keep-alive ping");
                    }
                    std::thread::sleep(PING_EVERY);
                }
            })
            // vd drops here and removes the display.
            .map_err(|e| VddError::Refused(format!("cannot start the keep-alive thread: {e}")))?;
        vd.pinger = Some(pinger);
        Ok(vd)
    }

}

/// Mode restores (`put_back`) still under way on their own thread.
static RESTORING: AtomicUsize = AtomicUsize::new(0);

/// How long an add, or the end of the process, waits for those restores:
/// RESTORE_WAIT and the mode changes themselves.
const RESTORES_WAIT: Duration = Duration::from_secs(8);

/// Once the virtual display `name` is gone, give the displays that were
/// there before it their mode again (`previous`): Windows brings a ghost back
/// at 1024x768. For this session only, like `set_mode`; nothing is done once
/// a monitor is connected again.
fn put_back(name: &str, previous: &[(String, (u32, u32, u32))]) {
    // A monitor that came back brings its own mode: do not wait for the
    // displays saved before, which may never come back under their name.
    if previous.is_empty() || monitor_present() {
        return;
    }
    let deadline = Instant::now() + RESTORE_WAIT;
    let names = loop {
        let names = attached_names();
        let gone = name.is_empty() || !has_name(&names, name);
        if (gone && previous.iter().all(|(p, _)| has_name(&names, p))) || Instant::now() >= deadline {
            break names;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let now: Vec<_> = previous
        .iter()
        .filter(|(p, _)| has_name(&names, p))
        .filter_map(|(p, _)| current_mode(p).map(|m| (p.clone(), m)))
        .collect();
    for (name, mode) in vdisplay_policy::restore_plan(previous, &now, monitor_present()) {
        let was = now.iter().find(|(n, _)| n.eq_ignore_ascii_case(&name)).map(|(_, m)| *m).unwrap_or_default();
        // An add that stopped waiting for this restore (RESTORES_WAIT) may
        // have put a display of ours on the desktop under a name saved here:
        // its mode is the session's, not the one to put back.
        if has_name(&our_active_sources().unwrap_or_default(), &name) {
            log!("{name} is a virtual display of ours now: its mode is left as it is");
            continue;
        }
        match set_mode(&name, mode) {
            Ok(()) => log!(
                "{name} put back to {} (Windows brought it back at {})",
                show_mode(current_mode(&name).unwrap_or(mode)),
                show_mode(was)
            ),
            Err(e) => log!("{name} stays at {}: cannot put back {} ({e})", show_mode(was), show_mode(mode)),
        }
    }
}

/// Counts one restore in RESTORING for as long as it lives. A restore that
/// panics ends the whole process in the release build (`panic = "abort"`:
/// nothing unwinds, nothing is dropped); only a build that unwinds takes its
/// count back on the way out.
struct Restoring;

impl Restoring {
    fn start() -> Restoring {
        RESTORING.fetch_add(1, Ordering::SeqCst);
        Restoring
    }
}

impl Drop for Restoring {
    fn drop(&mut self) {
        RESTORING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Waits, at most `limit`, until no restore is under way. True if none is.
fn restores_done(stop: Option<&AtomicBool>, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while RESTORING.load(Ordering::SeqCst) > 0 {
        if Instant::now() >= deadline || stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Called before the process ends: a mode restore still under way gets the
/// time to finish.
pub fn finish_restores() {
    if !restores_done(None, RESTORES_WAIT) {
        log!(
            "virtual display: a display mode is still being put back after {} s; leaving anyway",
            RESTORES_WAIT.as_secs()
        );
    }
}

/// The same, within `limit` (closing the console leaves only seconds).
pub fn finish_restores_within(limit: Duration) {
    restores_done(None, limit);
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        // Removed while the pings still run; were that to fail, the driver
        // removes it anyway once they stop.
        let removed = self.vdd.remove(self.index);
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.pinger.take() {
            let _ = t.join();
        }
        let shown = if self.name.is_empty() { format!("#{}", self.index) } else { self.name.clone() };
        if removed {
            log!("virtual display removed: {shown}");
        } else {
            log!("virtual display removed: {shown} (by stopping its keep-alive)");
        }
        if self.previous.is_empty() {
            return;
        }
        // Windows takes a few seconds to bring the ghost back: the restore
        // waits for it on its own thread, so the end of a session, or an add
        // that failed, does not. The next add waits for it (see `add`).
        let name = std::mem::take(&mut self.name);
        let previous = std::mem::take(&mut self.previous);
        let count = Restoring::start();
        let (name2, previous2) = (name.clone(), previous.clone());
        let spawned = std::thread::Builder::new().name("vdd-restore".into()).spawn(move || {
            let _count = count;
            put_back(&name2, &previous2);
        });
        if spawned.is_err() {
            // The counted restore never ran; its count went with the closure.
            put_back(&name, &previous);
        }
    }
}

/// Add a virtual display, wait until it is on the desktop, give it `size`
/// (when a session starts, `None`: see `vdisplay_policy::start_mode`) and
/// open it for capture.
fn add(stop: &AtomicBool, size: Option<(u32, u32)>) -> Result<(VirtualDisplay, Capture), VddError> {
    // A display removed a moment ago (the session before, on a quick
    // reconnect, or a host that was killed) can still be on the desktop. The
    // new one may take its \\.\DISPLAYn name, and a name seen before is not
    // taken for the new display: wait for the old one to leave first. The
    // ghost it stood in for may still be getting its mode back: wait for
    // that too, or its 1024x768 would be saved as the mode to put back.
    if !restores_done(Some(stop), RESTORES_WAIT) {
        if stop.load(Ordering::Relaxed) {
            return Err(VddError::Stopped);
        }
        // From here the two may overlap: `put_back` leaves every display of
        // ours alone, the one added here included.
        log!(
            "virtual display: a display mode is still being put back after {} s; adding the new display anyway",
            RESTORES_WAIT.as_secs()
        );
    }
    let deadline = Instant::now() + DETACH_WAIT;
    let before = loop {
        let names = our_active_sources().unwrap_or_default();
        if names.is_empty() || Instant::now() >= deadline {
            break names;
        }
        if stop.load(Ordering::Relaxed) {
            return Err(VddError::Stopped);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let outs = enumerate_outputs().unwrap_or_default();
    let previous: Vec<_> = outs
        .iter()
        .filter(|o| !has_name(&before, &o.name))
        .filter_map(|o| current_mode(&o.name).map(|m| (o.name.clone(), m)))
        .collect();
    let wanted = match size {
        Some((w, h)) if w >= 640 && h >= 480 => (w, h, DEFAULT_MODE.2),
        Some(_) => DEFAULT_MODE,
        None => vdisplay_policy::start_mode(
            outs.iter().find(|o| o.primary).map(|o| (o.rect.2 as u32, o.rect.3 as u32)),
        ),
    };
    drop(outs);
    // Each driver call may wait seconds: give up between them once the
    // session is over.
    let stopped = || stop.load(Ordering::Relaxed);
    if stopped() {
        return Err(VddError::Stopped);
    }
    let vdd = Arc::new(Vdd::open()?);
    if stopped() {
        return Err(VddError::Stopped);
    }
    let minor = vdd.version().ok_or_else(|| VddError::Refused("it does not answer".into()))?;
    if stopped() {
        return Err(VddError::Stopped);
    }
    let index = vdd.add().ok_or_else(|| VddError::Refused("it did not add a display".into()))?;
    let mut vd = VirtualDisplay::new(vdd, index)?;
    vd.previous = previous;

    let deadline = Instant::now() + ATTACH_WAIT;
    vd.name = loop {
        if stop.load(Ordering::Relaxed) {
            return Err(VddError::Stopped);
        }
        let new = our_active_sources().unwrap_or_default().into_iter().find(|n| !before.contains(n) && attached(n));
        if let Some(name) = new {
            break name;
        }
        if Instant::now() >= deadline {
            return Err(VddError::Refused("the display it added never reached the desktop".into()));
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    if let Err(e) = set_mode(&vd.name, wanted) {
        if wanted == DEFAULT_MODE || set_mode(&vd.name, DEFAULT_MODE).is_err() {
            log!("virtual display: keeping its own mode ({e})");
        }
    }

    // The lock screen or a UAC prompt refuses the capture until it is gone.
    // During a session: keep the display and wait for as long as it takes.
    // When a session starts, the client is waiting for its first picture:
    // a few seconds, as for anything else, then a clear end (the display is
    // removed when `vd` drops).
    let mut deadline = Instant::now() + Duration::from_secs(3);
    let mut secure = false;
    let cap = loop {
        match Capture::by_name(&vd.name) {
            Ok(c) => break c,
            Err(_) if stopped() => return Err(VddError::Stopped),
            Err(e) if e.ends_with(SECURE_DESKTOP) && size.is_none() => {
                if Instant::now() >= deadline {
                    return Err(VddError::SecureDesktop(vd.name.clone()));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) if e.ends_with(SECURE_DESKTOP) => {
                if !secure {
                    secure = true;
                    log!("virtual display {}: waiting for the lock screen or a UAC prompt to close", vd.name);
                }
                deadline = Instant::now() + Duration::from_secs(3);
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) if Instant::now() >= deadline => return Err(VddError::Refused(format!("cannot capture it: {e}"))),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    log!("virtual display added: {} {}x{} @ {} Hz (driver 0.{minor})", vd.name, cap.width, cap.height, cap.refresh_hz);
    Ok((vd, cap))
}

/// Which display a session captures: the monitor's, or a virtual one while
/// no monitor is connected. Dropping it removes the virtual display, so it
/// must outlive the `Capture` it hands out.
pub struct Displays {
    policy: Policy,
    vd: Option<VirtualDisplay>,
    last_check: Instant,
    pending: Action,
    /// When the last add failed: the next try waits `retry_after` from then.
    failed_at: Instant,
    /// The last failure logged: the same one again, on a later try, is not.
    said: String,
}

impl Displays {
    pub fn new(mode: VirtualDisplayMode) -> Displays {
        Displays {
            policy: Policy::new(mode),
            vd: None,
            last_check: Instant::now(),
            pending: Action::Keep,
            failed_at: Instant::now(),
            said: String::new(),
        }
    }

    /// The display to capture when a session starts. `--display` does not
    /// apply while a virtual display stands in. `None`: the session was
    /// stopped meanwhile (a new client replaced it, or it ended); it captures
    /// nothing and has nothing to log.
    pub fn open(&mut self, cfg: &Config, stop: &AtomicBool) -> Result<Option<Capture>, String> {
        let stopped = || stop.load(Ordering::Relaxed);
        if self.policy.decide(false) == Action::Add && !monitor_present() {
            match self.try_add(stop, None) {
                Ok(cap) => return Ok(Some(cap)),
                // The session ends with INIT_FAILED, this line in the log.
                Err(e @ VddError::SecureDesktop(_)) => return Err(e.line()),
                Err(VddError::Stopped) => return Ok(None),
                Err(_) => {}
            }
        }
        // A stopped session does not capture what Windows keeps of the
        // monitor either: just after a mode is put back, that ghost refuses
        // the capture with the same error as the lock screen, and its log
        // line would blame a lock screen that is not there.
        if stopped() {
            return Ok(None);
        }
        match Capture::new(cfg.display) {
            Ok(cap) => Ok(Some(cap)),
            Err(_) if stopped() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether the display captured now is a virtual one.
    pub fn is_virtual(&self) -> bool {
        self.policy.active()
    }

    fn try_add(&mut self, stop: &AtomicBool, size: Option<(u32, u32)>) -> Result<Capture, VddError> {
        match add(stop, size) {
            Ok((vd, cap)) => {
                self.vd = Some(vd);
                self.policy.added();
                self.said.clear();
                Ok(cap)
            }
            Err(e @ (VddError::NotFound | VddError::Refused(_))) => {
                self.policy.add_failed();
                self.failed_at = Instant::now();
                let line = e.line();
                if line != self.said {
                    log!("{line}");
                    self.said = line;
                }
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Called by the frame loop on every turn; cheap unless a check is due.
    /// True: the display to capture changes, call `switch`.
    pub fn poll(&mut self, since_image: Duration) -> bool {
        // After an add that failed, the picture of what Windows keeps of the
        // monitor is still: once the wait is over, the checks below lead to
        // another try.
        self.policy.retry_due(self.failed_at.elapsed());
        let since_check = self.last_check.elapsed();
        if !self.policy.should_check(since_image, since_check) {
            return false;
        }
        self.last_check = Instant::now();
        let present = monitor_present();
        let missing = self
            .vd
            .as_ref()
            .is_some_and(|vd| our_active_sources().is_some_and(|names| !has_name(&names, &vd.name)));
        if self.policy.left_desktop(missing, present) {
            if let Some(mut vd) = self.vd.take() {
                // Someone turned it off in the display settings: respect that
                // for the rest of the session, and the modes they chose.
                log!("virtual display {} left the desktop", vd.name);
                vd.previous.clear();
                drop(vd);
            }
            self.policy.removed();
            self.policy.declined();
            self.pending = Action::Keep;
            return true;
        }
        self.pending = self.policy.check(present, since_check);
        match self.pending {
            Action::Add => log!("no monitor is connected any more: switching to a virtual display"),
            Action::Remove => log!("a monitor is connected again: removing the virtual display"),
            Action::Keep => {}
        }
        self.pending != Action::Keep
    }

    /// Do what `poll` decided. `old` is released first: its duplication holds
    /// the output. A new virtual display gets the size of the picture so far,
    /// so the stream keeps its size. `None`: the session was stopped meanwhile.
    pub fn switch(&mut self, cfg: &Config, stop: &AtomicBool, old: Capture) -> Option<Capture> {
        let size = (old.width, old.height);
        drop(old);
        match std::mem::replace(&mut self.pending, Action::Keep) {
            Action::Add => {
                if let Ok(cap) = self.try_add(stop, Some(size)) {
                    return Some(cap);
                }
            }
            Action::Remove => {
                if let Some(vd) = self.vd.take() {
                    let name = vd.name.clone();
                    drop(vd);
                    self.policy.removed();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while attached(&name) && Instant::now() < deadline {
                        if stop.load(Ordering::Relaxed) {
                            return None;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
            Action::Keep => {}
        }
        // Back on the monitor's display, or on what Windows keeps of it when
        // no virtual display could be added: wait for it as long as it takes,
        // as the session did before virtual displays (the monitor comes back
        // some day, or the session is stopped). Meanwhile, while no monitor
        // is connected, a virtual display is tried again: every CHECK_EVERY
        // while an add is allowed, the same two looks in a row as `poll`,
        // and after an add that failed only once `retry_after` has passed.
        // Whichever comes first is captured.
        let started = Instant::now();
        let mut said = false;
        let mut looked = Instant::now();
        loop {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            self.policy.retry_due(self.failed_at.elapsed());
            if looked.elapsed() >= CHECK_EVERY && self.policy.decide(false) == Action::Add {
                let since = looked.elapsed();
                looked = Instant::now();
                if self.policy.check(monitor_present(), since) == Action::Add {
                    if let Ok(cap) = self.try_add(stop, Some(size)) {
                        return Some(cap);
                    }
                    if stop.load(Ordering::Relaxed) {
                        return None;
                    }
                }
            }
            match Capture::new(cfg.display) {
                Ok(cap) => return Some(cap),
                Err(e) => {
                    if !said && started.elapsed() >= Duration::from_secs(10) {
                        said = true;
                        log!("no display to capture yet ({e}); waiting");
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
}

/// For `--list`: whether a monitor is connected, and the driver's state.
pub fn describe() -> (bool, String) {
    let driver = match Vdd::open() {
        Ok(vdd) => match vdd.version() {
            Some(minor) => format!("{DRIVER_NAME} 0.{minor}"),
            None => format!("{DRIVER_NAME} (does not answer)"),
        },
        Err(VddError::Refused(why)) => format!("{DRIVER_NAME} ({why})"),
        Err(_) => format!("none (streaming with the monitor off needs the {DRIVER_NAME})"),
    };
    (monitor_present(), driver)
}
