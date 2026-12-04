//! The PC's own clipboard. One thread owns a message-only window (setting
//! the clipboard needs one), watches the clipboard's sequence number, reads
//! the copies made during a session and sets the copies the client sends.
//! The [`Backend`] methods only touch shared state or post to that thread:
//! none of them opens the clipboard, converts an image or waits.
//!
//! What a copy holds is private: log lines name its type and size only.

use super::hr_str;
use hyperspace_proto::clip::{Backend, Item, Setting, PNG_CAP, TEXT_CAP};
use hyperspace_proto::log;
use std::fmt;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use windows::core::{w, Error, IUnknown, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, E_FAIL, HANDLE, HGLOBAL, HWND};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA, IWICBitmapEncoder, IWICBitmapFrameEncode,
    IWICImagingFactory, IWICPalette, WICBitmapDitherTypeNone, WICBitmapEncoderNoCache, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, GetHGlobalFromStream, IPropertyBag2};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, IStream, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, STREAM_SEEK_END,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, HWND_MESSAGE, MSG, PM_REMOVE, QS_ALLINPUT,
    WINDOW_EX_STYLE, WINDOW_STYLE,
};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;
const LCS_SRGB: u32 = 0x7352_4742;
const LCS_GM_IMAGES: u32 = 4;

/// How often the sequence number is read during a session.
const POLL: Duration = Duration::from_millis(250);
/// How long a change must hold still before it is read: an app that sets
/// several formats one after the other has finished by then.
const SETTLE: Duration = Duration::from_millis(150);
/// Another app may hold the clipboard open: tries, and the pause between them.
const OPEN_TRIES: u32 = 10;
const OPEN_GAP: Duration = Duration::from_millis(20);
/// Reads of one copy before it is given up as busy.
const BUSY_TRIES: u32 = 3;
/// Reads in a row dropped because the copy changed while it was read,
/// before the copy is given up.
const MOVED_TRIES: u32 = 3;
/// Largest bitmap built or read, as 32-bit pixels: width * height * 4 bytes.
const MAX_BITMAP: u64 = 128 << 20;
const V5_HEADER: usize = 124;
const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

/// The PC's clipboard for the host's sessions: one thread for the whole
/// process, started on first use. Unavailable if it cannot start.
pub fn start() -> Setting {
    static BACKEND: OnceLock<Option<Arc<WinClipboard>>> = OnceLock::new();
    match BACKEND.get_or_init(spawn) {
        Some(b) => {
            let b: Arc<dyn Backend> = b.clone();
            Setting::On(b)
        }
        None => Setting::Unavailable,
    }
}

/// What the trait methods share with the clipboard thread. Its methods
/// take the sequence number as an argument: tests drive them without the
/// PC's clipboard.
struct State {
    /// A session has the clipboard on.
    active: bool,
    /// Bumped by every activate and deactivate: work begun for an older
    /// session is dropped.
    gen: u64,
    /// The sequence number when the session began: what the clipboard held
    /// then is not sent.
    start_seq: u32,
    /// A copy read from the PC, with its sequence number, waiting for
    /// `take_copy`.
    copy: Option<(u32, Vec<Item>)>,
    /// The sequence number of the latest copy taken in this session.
    taken: Option<u32>,
    /// The latest copy taken did not get across: its sequence number.
    redo: Option<u32>,
    /// Set by activate when the clipboard still holds that copy: the
    /// thread reads it again, and it is offered again.
    reread: bool,
    /// The newest received copy, waiting for the thread to set it. A newer
    /// one replaces it: only the newest is ever set, so at most two are
    /// held, this one and the one the thread is setting.
    pending: Option<Vec<Item>>,
    /// The thread took a received copy and is not done setting it (or
    /// giving up on it).
    writing: bool,
}

impl State {
    fn new() -> State {
        State {
            active: false,
            gen: 0,
            start_seq: 0,
            copy: None,
            taken: None,
            redo: None,
            reread: false,
            pending: None,
            writing: false,
        }
    }

    /// A session begins, the clipboard's sequence number being `seq`.
    fn activate(&mut self, seq: u32) {
        self.gen = self.gen.wrapping_add(1);
        self.active = true;
        self.start_seq = seq;
        self.copy = None;
        self.pending = None;
        // The copy the last session did not get across goes again only if
        // the clipboard has not changed since it was taken.
        self.reread = self.redo.take() == Some(seq);
        // Only a copy taken in this session can be cut off by its end.
        self.taken = None;
    }

    fn take_copy(&mut self) -> Option<Vec<Item>> {
        if !self.active {
            return None;
        }
        let (seq, items) = self.copy.take()?;
        self.taken = Some(seq);
        self.redo = None;
        Some(items)
    }

    fn undelivered(&mut self) {
        self.redo = self.taken;
    }

    /// A received copy for the thread to set. It replaces one the thread
    /// has not taken yet. False outside a session: it is dropped.
    fn queue(&mut self, items: Vec<Item>) -> bool {
        if !self.active {
            return false;
        }
        // It replaces what the clipboard held: a copy taken before it is
        // not offered again.
        self.taken = None;
        self.redo = None;
        self.pending = Some(items);
        true
    }

    /// The thread takes the newest received copy, with the session it
    /// belongs to. Not settled until `wrote`.
    fn take_pending(&mut self) -> Option<(u64, Vec<Item>)> {
        let items = self.pending.take()?;
        self.writing = true;
        Some((self.gen, items))
    }

    /// The thread is done with the copy it took, set or not.
    fn wrote(&mut self) {
        self.writing = false;
    }

    fn settled(&self) -> bool {
        self.pending.is_none() && !self.writing
    }

    fn deactivate(&mut self) {
        self.gen = self.gen.wrapping_add(1);
        self.active = false;
        self.copy = None;
        self.pending = None;
        self.reread = false;
    }

    /// The thread catches up with the current session: the sequence number
    /// it takes as seen, and the copy to read at once (the one offered
    /// again), if any.
    fn begin(&mut self) -> (u32, Option<u32>) {
        let again = std::mem::take(&mut self.reread) && self.active;
        (self.start_seq, again.then_some(self.start_seq))
    }
}

impl fmt::Debug for State {
    // The copy shows as its items' types and sizes only (Item's own Debug).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("State")
            .field("active", &self.active)
            .field("gen", &self.gen)
            .field("start_seq", &self.start_seq)
            .field("copy", &self.copy)
            .field("pending", &self.pending)
            .field("taken", &self.taken)
            .field("redo", &self.redo)
            .field("reread", &self.reread)
            .field("writing", &self.writing)
            .finish()
    }
}

fn lock(st: &Mutex<State>) -> MutexGuard<'_, State> {
    st.lock().unwrap_or_else(|e| e.into_inner())
}

/// Marks the received copy the thread took as done when dropped: after its
/// write, and while a panic unwinds (tests unwind; the release build
/// aborts), so `settled` never stays false for a copy no one sets.
struct Done(Arc<Mutex<State>>);

impl Drop for Done {
    fn drop(&mut self) {
        lock(&self.0).wrote();
    }
}

fn seq_now() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

struct WinClipboard {
    /// Shared with the clipboard thread, which takes received copies from
    /// it.
    st: Arc<Mutex<State>>,
}

impl Backend for WinClipboard {
    fn activate(&self) {
        let seq = seq_now();
        lock(&self.st).activate(seq);
    }

    fn take_copy(&self) -> Option<Vec<Item>> {
        lock(&self.st).take_copy()
    }

    fn apply(&self, items: Vec<Item>) {
        lock(&self.st).queue(items);
    }

    fn undelivered(&self) {
        self.undelivered_impl();
    }

    fn settled(&self) -> bool {
        self.settled_impl()
    }

    fn deactivate(&self) {
        lock(&self.st).deactivate();
    }
}

impl WinClipboard {
    /// The latest copy taken did not get across: the next activate offers
    /// it again if the PC's clipboard still holds it (same sequence
    /// number), else forgets it. The thread reads it again then. Lock only:
    /// no clipboard call here.
    pub fn undelivered_impl(&self) {
        lock(&self.st).undelivered();
    }

    /// Every received copy is on the PC's clipboard, or the thread gave up
    /// on it (clipboard busy, image not converted): false only while the
    /// thread still has a copy waiting or is setting one. Lock only.
    pub fn settled_impl(&self) -> bool {
        lock(&self.st).settled()
    }
}

fn spawn() -> Option<Arc<WinClipboard>> {
    let st = Arc::new(Mutex::new(State::new()));
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let shared = st.clone();
    let spawned = std::thread::Builder::new().name("clipboard".into()).spawn(move || match Worker::new(shared) {
        Ok(worker) => {
            let _ = ready_tx.send(Ok(()));
            worker.run();
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
        }
    });
    if let Err(e) = spawned {
        log!("clipboard: could not start ({e})");
        return None;
    }
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Some(Arc::new(WinClipboard { st })),
        Ok(Err(e)) => {
            log!("clipboard: could not start ({e})");
            None
        }
        Err(_) => {
            log!("clipboard: could not start (its thread did not answer)");
            None
        }
    }
}

/// Registered clipboard formats (0: the name could not be registered).
struct Formats {
    png: u32,
    /// Set by apps (password managers) on copies that must stay private.
    exclude: u32,
    ignore: u32,
    /// A DWORD 0 here asks clipboard history and cloud sync to skip the copy.
    history: u32,
    cloud: u32,
}

impl Formats {
    /// Every private-copy marker has an id. Without one, a copy marked with
    /// it could not be told private, so the clipboard does not start. "PNG"
    /// may be missing: images are then read and set as bitmaps only.
    fn markers_ok(&self) -> bool {
        [self.exclude, self.ignore, self.history, self.cloud].iter().all(|&x| x != 0)
    }
}

/// Lines said at most once per session.
#[derive(Default)]
struct Told {
    files: bool,
    busy_read: bool,
    busy_write: bool,
    moved: bool,
}

struct Worker {
    hwnd: HWND,
    fmt: Formats,
    wic: Option<IWICImagingFactory>,
    st: Arc<Mutex<State>>,
    gen: u64,
    active: bool,
    /// The last sequence number read, written, or taken as seen.
    seen: u32,
    /// A change waiting to settle: its sequence number and when it was seen.
    changed: Option<(u32, Instant)>,
    next_poll: Instant,
    busy: u32,
    /// Reads in a row dropped because the copy changed while it was read.
    moved: u32,
    told: Told,
}

fn register(name: PCWSTR) -> u32 {
    unsafe { RegisterClipboardFormatW(name) }
}

fn has(fmt: u32) -> bool {
    fmt != 0 && unsafe { IsClipboardFormatAvailable(fmt) }.is_ok()
}

/// The image converter, for this thread (a single-threaded apartment). None
/// if the PC has none: text and PNG copies still work.
fn image_factory() -> Option<IWICImagingFactory> {
    if unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_err() {
        return None;
    }
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None::<&IUnknown>, CLSCTX_INPROC_SERVER) }.ok()
}

/// Runs the messages waiting for this thread's windows.
fn pump() {
    let mut msg = MSG::default();
    while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
        unsafe {
            let _ = DispatchMessageW(&msg);
        }
    }
}

/// Waits up to `ms`, waking for any message to this thread.
fn wait(ms: u32) {
    unsafe {
        let _ = MsgWaitForMultipleObjects(None, false, ms, QS_ALLINPUT);
    }
}

/// Sleeps for `d` while still answering messages.
fn pause(d: Duration) {
    let end = Instant::now() + d;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        wait(left.as_millis().clamp(1, 1000) as u32);
        pump();
    }
}

/// The clipboard, open on this thread until dropped.
struct Open;

impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Runs `f` on a format's bytes, the clipboard being open. None if there is
/// no such data or it cannot be locked.
fn with_data<R>(fmt: u32, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    if fmt == 0 {
        return None;
    }
    let h = unsafe { GetClipboardData(fmt) }.ok()?;
    let g = HGLOBAL(h.0);
    let len = unsafe { GlobalSize(g) };
    if len == 0 {
        return None;
    }
    let p = unsafe { GlobalLock(g) } as *const u8;
    if p.is_null() {
        return None;
    }
    let r = f(unsafe { std::slice::from_raw_parts(p, len) });
    unsafe {
        let _ = GlobalUnlock(g);
    }
    Some(r)
}

/// Whether the app that made a copy marked it private, from the marker
/// formats the copy lists and the value of a listed DWORD marker (None:
/// unreadable, taken as private).
fn private(f: &Formats, listed: &[u32], dword: impl Fn(u32) -> Option<u32>) -> bool {
    let on = |x: u32| x != 0 && listed.contains(&x);
    on(f.exclude) || on(f.ignore) || [f.history, f.cloud].into_iter().any(|x| on(x) && dword(x).map_or(true, |v| v == 0))
}

/// The first bitmap format the clipboard lists: the one the app placed
/// comes before the ones Windows makes from it.
fn first_dib() -> Option<u32> {
    let mut f = 0;
    for _ in 0..4096 {
        f = unsafe { EnumClipboardFormats(f) };
        if f == 0 {
            return None;
        }
        if f == CF_DIBV5 || f == CF_DIB {
            return Some(f);
        }
    }
    None
}

fn copy_bytes(b: &[u8]) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(b.len()).ok()?;
    v.extend_from_slice(b);
    Some(v)
}

/// An image copied out of the clipboard, to convert once it is closed.
enum Img {
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

/// What a copy holds, copied out while the clipboard is open.
struct Grab {
    text: Option<Vec<u16>>,
    image: Option<Img>,
}

// The Debug of every type that holds what a copy holds shows its type and
// size only, never its bytes or text.

/// Stands for content in Debug output: its size and unit.
struct Size(usize, &'static str);

impl fmt::Debug for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.0, self.1)
    }
}

impl fmt::Debug for Img {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Img::Png(b) => f.debug_tuple("Png").field(&Size(b.len(), "bytes")).finish(),
            Img::Dib(b) => f.debug_tuple("Dib").field(&Size(b.len(), "bytes")).finish(),
        }
    }
}

impl fmt::Debug for Grab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Grab")
            .field("text", &self.text.as_ref().map(|t| Size(t.len(), "UTF-16 units")))
            .field("image", &self.image)
            .finish()
    }
}

fn dib_skipped(e: DibError, n: usize) {
    match e {
        DibError::Malformed => log!("clipboard: not sent: a damaged image (DIB, {n} bytes)"),
        DibError::Unsupported => {
            log!("clipboard: not sent: an image in a format this version does not read (DIB, {n} bytes)")
        }
        DibError::TooLarge => log!("clipboard: not sent: image (DIB, {n} bytes) is too large to convert"),
    }
}

impl Worker {
    fn new(st: Arc<Mutex<State>>) -> Result<Worker, String> {
        // Registered before the window: a failure leaves nothing to clean up.
        let fmt = Formats {
            png: register(w!("PNG")),
            exclude: register(w!("ExcludeClipboardContentFromMonitorProcessing")),
            ignore: register(w!("Clipboard Viewer Ignore")),
            history: register(w!("CanIncludeInClipboardHistory")),
            cloud: register(w!("CanUploadToCloudClipboard")),
        };
        if !fmt.markers_ok() {
            return Err("the PC's clipboard formats could not be registered".into());
        }
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .map_err(|e| format!("window: {}", hr_str(&e)))?;
        let wic = image_factory();
        if wic.is_none() {
            log!("clipboard: no image converter on this PC: only PNG images are shared");
        }
        Ok(Worker {
            hwnd,
            fmt,
            wic,
            st,
            gen: 0,
            active: false,
            seen: 0,
            changed: None,
            next_poll: Instant::now(),
            busy: 0,
            moved: 0,
            told: Told::default(),
        })
    }

    fn run(mut self) {
        loop {
            pump();
            self.sync();
            self.commands();
            if self.active {
                self.watch();
            }
            wait(if self.active { 20 } else { 100 });
        }
    }

    /// Catches up with activate and deactivate.
    fn sync(&mut self) {
        let (gen, active, (start, again)) = {
            let mut st = lock(&self.st);
            if st.gen == self.gen {
                return;
            }
            (st.gen, st.active, st.begin())
        };
        self.gen = gen;
        self.active = active;
        self.changed = None;
        self.busy = 0;
        self.moved = 0;
        if active {
            self.seen = start;
            // The copy offered again is read once it has held still, as
            // any other: a copy made since replaces it.
            self.changed = again.map(|seq| (seq, Instant::now()));
            self.next_poll = Instant::now();
            self.told = Told::default();
        }
    }

    /// Sets the newest received copy, if it belongs to this session.
    fn commands(&mut self) {
        let Some((gen, items)) = lock(&self.st).take_pending() else { return };
        // Settled once this returns, whether the write worked or not (a busy
        // clipboard or an image that could not be converted never holds a
        // paste for long), and on a panic too.
        let _done = Done(self.st.clone());
        self.sync();
        if gen == self.gen && self.active {
            self.write(items);
        }
    }

    /// Polls the sequence number, and reads a change once it holds still.
    fn watch(&mut self) {
        let now = Instant::now();
        if let Some((seq, since)) = self.changed {
            if now.duration_since(since) < SETTLE {
                return;
            }
            let cur = seq_now();
            if cur != seq {
                self.changed = Some((cur, now));
                return;
            }
            self.changed = None;
            self.read(seq);
            self.next_poll = Instant::now() + POLL;
            return;
        }
        if now < self.next_poll {
            return;
        }
        self.next_poll = now + POLL;
        let cur = seq_now();
        if cur != self.seen {
            self.changed = Some((cur, now));
        }
    }

    fn open(&self) -> Option<Open> {
        for i in 0..OPEN_TRIES {
            if unsafe { OpenClipboard(Some(self.hwnd)) }.is_ok() {
                return Some(Open);
            }
            if i + 1 < OPEN_TRIES {
                pause(OPEN_GAP);
            }
        }
        None
    }

    /// Reads the copy with sequence number `seq` and leaves it for
    /// take_copy. Its private markers and its data are read in one opening
    /// of the clipboard. If the sequence number moved meanwhile (an app
    /// rendering a format on request can do that), the read is dropped and
    /// the next poll reads the copy as it is then.
    fn read(&mut self, seq: u32) {
        let Some(open) = self.open() else {
            self.busy += 1;
            if self.busy < BUSY_TRIES {
                self.changed = Some((seq, Instant::now()));
            } else {
                self.busy = 0;
                self.seen = seq;
                if !self.told.busy_read {
                    self.told.busy_read = true;
                    log!("clipboard: the PC's clipboard stayed busy: a copy was not read");
                }
            }
            return;
        };
        // Both numbers are taken while the clipboard is open: no other app
        // can set a copy between them.
        let first = seq_now();
        let grab = if self.marked_private() { None } else { Some(self.grab()) };
        let last = seq_now();
        drop(open);
        self.busy = 0;
        if first != last {
            self.moved += 1;
            if self.moved < MOVED_TRIES {
                self.seen = first;
                return;
            }
            // Once per session, like every Told line (reset when a session
            // begins): an app that keeps rewriting its copy would otherwise
            // add this line every few reads.
            if !self.told.moved {
                self.told.moved = true;
                log!("clipboard: not sent: the copy kept changing while it was read");
            }
        }
        self.moved = 0;
        self.seen = last;
        if first != last {
            return;
        }
        let Some(grab) = grab else {
            log!("clipboard: not sent (marked private by the app)");
            return;
        };
        let items = self.items(grab);
        let mut st = lock(&self.st);
        if st.gen == self.gen && st.active && !items.is_empty() {
            st.copy = Some((last, items));
        }
    }

    /// Whether the app that made the copy marked it private, the clipboard
    /// being open. Reading a DWORD marker has a marker rendered on request
    /// rendered now, in this same opening.
    fn marked_private(&self) -> bool {
        let f = &self.fmt;
        let listed: Vec<u32> = [f.exclude, f.ignore, f.history, f.cloud].into_iter().filter(|&x| has(x)).collect();
        private(f, &listed, |x| with_data(x, |b| rd_u32(b, 0)).flatten())
    }

    /// Copies the text and an image out of the open clipboard.
    fn grab(&mut self) -> Grab {
        let mut g = Grab { text: None, image: None };
        if has(CF_HDROP) && !self.told.files {
            self.told.files = true;
            log!("clipboard: copied files are not shared");
        }
        g.text = match with_data(CF_UNICODETEXT, |b| utf16_units(b, 2 * TEXT_CAP)) {
            Some(Ok(units)) if !units.is_empty() => Some(units),
            // The scan stops one unit past the limit: the text is longer.
            Some(Err(n)) if n > 2 * TEXT_CAP => {
                log!("clipboard: not sent: text (over {} bytes of UTF-16) is over the {} MiB limit", 2 * TEXT_CAP, TEXT_CAP >> 20);
                None
            }
            Some(Err(n)) => {
                log!("clipboard: not sent: text ({n} bytes of UTF-16) could not be copied");
                None
            }
            _ => None,
        };
        g.image = self.grab_image();
        g
    }

    fn grab_image(&self) -> Option<Img> {
        if has(self.fmt.png) {
            let got = with_data(self.fmt.png, |b| match png_len(b) {
                Some(n) if n > PNG_CAP => Err((true, n)),
                Some(n) => b.get(..n).and_then(copy_bytes).ok_or((true, n)),
                None => Err((false, b.len())),
            });
            match got {
                Some(Ok(png)) => return Some(Img::Png(png)),
                Some(Err((true, n))) => {
                    log!("clipboard: not sent: image (PNG, {n} bytes) is over the {} MiB limit", PNG_CAP >> 20);
                    return None;
                }
                Some(Err((false, n))) if first_dib().is_none() => {
                    log!("clipboard: not sent: a damaged image (PNG, {n} bytes)");
                    return None;
                }
                // A damaged PNG next to a bitmap: the bitmap is sent.
                _ => {}
            }
        }
        let fmt = first_dib()?;
        let got = with_data(fmt, |b| {
            dib_layout(b)
                .and_then(|l| b.get(..l.end).and_then(copy_bytes).ok_or(DibError::TooLarge))
                .map_err(|e| (e, b.len()))
        });
        match got? {
            Ok(dib) => Some(Img::Dib(dib)),
            Err((e, n)) => {
                dib_skipped(e, n);
                None
            }
        }
    }

    /// The items to send, converted with the clipboard closed.
    fn items(&self, g: Grab) -> Vec<Item> {
        let mut items = Vec::new();
        if let Some(units) = g.text {
            let t = to_lf(&String::from_utf16_lossy(&units));
            if !t.is_empty() {
                items.push(Item::Text(t));
            }
        }
        match g.image {
            Some(Img::Png(p)) => items.push(Item::Png(p)),
            Some(Img::Dib(d)) => {
                if let Some(p) = self.dib_to_png(&d) {
                    items.push(Item::Png(p));
                }
            }
            None => {}
        }
        items
    }

    fn dib_to_png(&self, dib: &[u8]) -> Option<Vec<u8>> {
        let n = dib.len();
        let bm = match dib_decode(dib) {
            Ok(bm) => bm,
            Err(e) => {
                dib_skipped(e, n);
                return None;
            }
        };
        let Some(wic) = &self.wic else {
            log!("clipboard: not sent: image (DIB, {n} bytes) could not be converted");
            return None;
        };
        match encode_png(wic, &bm, PNG_CAP) {
            Ok(Ok(p)) => Some(p),
            Ok(Err(size)) => {
                log!("clipboard: not sent: image (DIB, {n} bytes; PNG, {size} bytes) is over the {} MiB limit", PNG_CAP >> 20);
                None
            }
            Err(e) => {
                log!("clipboard: not sent: image (DIB, {n} bytes) could not be converted ({})", hr_str(&e));
                None
            }
        }
    }

    /// Puts a received copy on the PC's clipboard, and takes the write as
    /// seen so it is not sent back.
    fn write(&mut self, items: Vec<Item>) {
        let p = prepare(self.wic.as_ref(), &items);
        drop(items);
        if p.text.is_none() && p.png.is_none() {
            return;
        }
        let cloud = if self.fmt.cloud != 0 { Global::from_bytes(&0u32.to_le_bytes()) } else { None };
        let Some(open) = self.open() else {
            if !self.told.busy_write {
                self.told.busy_write = true;
                log!("clipboard: the PC's clipboard stayed busy: a received copy was not set");
            }
            return;
        };
        if unsafe { EmptyClipboard() }.is_err() {
            drop(open);
            log!("clipboard: could not put the received copy on the PC's clipboard");
            return;
        }
        if let Some(g) = p.text {
            if !g.set(CF_UNICODETEXT) {
                log!("clipboard: could not put text on the PC's clipboard");
            }
        }
        if let Some(g) = p.png {
            if !g.set(self.fmt.png) {
                log!("clipboard: could not put image (PNG) on the PC's clipboard");
            }
        }
        if let Some(g) = p.dib {
            if !g.set(CF_DIBV5) {
                log!("clipboard: could not put image (bitmap) on the PC's clipboard");
            }
        }
        if let Some(g) = cloud {
            let _ = g.set(self.fmt.cloud);
        }
        drop(open);
        self.seen = seq_now();
        self.changed = None;
        // The newest copy wins: a PC copy read before this one is not sent.
        let mut st = lock(&self.st);
        if st.gen == self.gen {
            st.copy = None;
        }
    }
}

/// A block of global memory for the clipboard, freed unless the clipboard
/// took it.
struct Global {
    h: HGLOBAL,
    len: usize,
}

impl fmt::Debug for Global {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Global").field(&Size(self.len, "bytes")).finish()
    }
}

impl Global {
    fn alloc(len: usize) -> Option<Global> {
        let h = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, len.max(1)) }.ok()?;
        Some(Global { h, len })
    }

    fn fill<R>(&mut self, f: impl FnOnce(&mut [u8]) -> R) -> Option<R> {
        let p = unsafe { GlobalLock(self.h) } as *mut u8;
        if p.is_null() {
            return None;
        }
        let r = f(unsafe { std::slice::from_raw_parts_mut(p, self.len) });
        unsafe {
            let _ = GlobalUnlock(self.h);
        }
        Some(r)
    }

    fn from_bytes(b: &[u8]) -> Option<Global> {
        let mut g = Global::alloc(b.len())?;
        g.fill(|m| m.copy_from_slice(b))?;
        Some(g)
    }

    /// Hands the block to the clipboard, which this thread has open and
    /// emptied. The clipboard owns it on success.
    fn set(self, fmt: u32) -> bool {
        if fmt == 0 {
            return false;
        }
        let ok = unsafe { SetClipboardData(fmt, Some(HANDLE(self.h.0))) }.is_ok();
        if ok {
            std::mem::forget(self);
        }
        ok
    }

    #[cfg(test)]
    fn to_vec(&mut self) -> Vec<u8> {
        self.fill(|m| m.to_vec()).unwrap_or_default()
    }
}

impl Drop for Global {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalFree(Some(self.h));
        }
    }
}

/// Clipboard text: UTF-16 with CRLF line ends and a closing NUL.
fn text_global(t: &str) -> Option<Global> {
    let units: Vec<u16> = to_crlf(t).encode_utf16().chain(std::iter::once(0)).collect();
    let mut g = Global::alloc(units.len().checked_mul(2)?)?;
    g.fill(|m| {
        for (d, u) in m.chunks_exact_mut(2).zip(&units) {
            d.copy_from_slice(&u.to_le_bytes());
        }
    })?;
    Some(g)
}

/// What a received copy becomes on the PC's clipboard, built before the
/// clipboard is opened.
struct Prepared {
    text: Option<Global>,
    png: Option<Global>,
    dib: Option<Global>,
}

impl fmt::Debug for Prepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Prepared").field("text", &self.text).field("png", &self.png).field("dib", &self.dib).finish()
    }
}

fn prepare(wic: Option<&IWICImagingFactory>, items: &[Item]) -> Prepared {
    let mut p = Prepared { text: None, png: None, dib: None };
    for item in items {
        match item {
            Item::Text(t) if !t.is_empty() => {
                p.text = text_global(t);
                if p.text.is_none() {
                    log!("clipboard: could not put text ({} bytes) on the PC's clipboard", t.len());
                }
            }
            Item::Png(b) if !b.is_empty() => {
                p.png = Global::from_bytes(b);
                if p.png.is_none() {
                    log!("clipboard: could not put image (PNG, {} bytes) on the PC's clipboard", b.len());
                    continue;
                }
                p.dib = match wic.map(|w| png_to_dibv5(w, b)) {
                    Some(Ok(g)) => Some(g),
                    Some(Err(ToDib::TooLarge)) => {
                        log!(
                            "clipboard: received image (PNG, {} bytes) set as PNG only: as a bitmap it would be over {} MiB",
                            b.len(),
                            MAX_BITMAP >> 20
                        );
                        None
                    }
                    Some(Err(ToDib::Failed)) => {
                        log!("clipboard: received image (PNG, {} bytes) set as PNG only: it could not be decoded", b.len());
                        None
                    }
                    None => {
                        log!("clipboard: received image (PNG, {} bytes) set as PNG only: no image converter on this PC", b.len());
                        None
                    }
                };
            }
            _ => {}
        }
    }
    p
}

// ---- Text

/// CRLF to LF. A lone CR stays.
fn to_lf(s: &str) -> String {
    s.replace("\r\n", "\n")
}

/// LF to CRLF: an LF not already after a CR gets one. A lone CR stays.
fn to_crlf(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + s.len() / 8);
    let mut prev = '\0';
    for c in s.chars() {
        if c == '\n' && prev != '\r' {
            out.push('\r');
        }
        out.push(c);
        prev = c;
    }
    out
}

/// The UTF-16 units of clipboard text, up to its first NUL. Text over
/// `max` bytes gives Err with where the scan stopped, one unit past `max`:
/// a long buffer with no NUL is not walked to its end. Err(n) with n <=
/// `max`: no memory for the copy.
fn utf16_units(b: &[u8], max: usize) -> Result<Vec<u16>, usize> {
    let mut n = 0;
    while n <= max {
        match b.get(n..n + 2) {
            Some(u) if u != [0, 0] => n += 2,
            _ => break,
        }
    }
    if n > max {
        return Err(n);
    }
    let mut v = Vec::new();
    v.try_reserve_exact(n / 2).map_err(|_| n)?;
    v.extend(b[..n].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])));
    Ok(v)
}

// ---- Images

/// The length of the PNG at the start of `b`: the signature, IHDR first,
/// then chunks up to IEND. None if it is not one.
fn png_len(b: &[u8]) -> Option<usize> {
    if b.get(..8)? != &PNG_SIG[..] {
        return None;
    }
    let mut at = 8usize;
    let mut first = true;
    loop {
        let len = usize::try_from(rd_u32_be(b, at)?).ok()?;
        let kind = b.get(at.checked_add(4)?..at.checked_add(8)?)?;
        if first && kind != b"IHDR" {
            return None;
        }
        first = false;
        let end = at.checked_add(12)?.checked_add(len)?;
        if end > b.len() {
            return None;
        }
        if kind == b"IEND" {
            return Some(end);
        }
        at = end;
    }
}

fn rd_u32_be(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn rd_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn rd_i32(b: &[u8], at: usize) -> Option<i32> {
    rd_u32(b, at).map(|v| v as i32)
}

fn rd_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DibError {
    /// Not a valid bitmap.
    Malformed,
    /// Valid, but a kind this version does not read (palette, RLE, JPEG).
    Unsupported,
    /// Over [`MAX_BITMAP`].
    TooLarge,
}

/// Where a packed DIB's pixels are and how to read them.
#[derive(Debug, PartialEq, Eq)]
struct Layout {
    w: u32,
    h: u32,
    top_down: bool,
    bpp: u16,
    /// Red, green, blue and alpha masks (alpha 0: opaque). 24 bpp ignores them.
    masks: [u32; 4],
    pixels: usize,
    stride: usize,
    /// Where the pixels end: the bytes worth copying.
    end: usize,
}

fn dib_layout(b: &[u8]) -> Result<Layout, DibError> {
    use DibError::{Malformed, TooLarge, Unsupported};
    match rd_u32(b, 0).ok_or(Malformed)? {
        40 | 52 | 56 | 108 | 124 => {}
        12 => return Err(Unsupported),
        _ => return Err(Malformed),
    }
    let size = rd_u32(b, 0).ok_or(Malformed)? as usize;
    if b.len() < size {
        return Err(Malformed);
    }
    let width = rd_i32(b, 4).ok_or(Malformed)?;
    let height = rd_i32(b, 8).ok_or(Malformed)?;
    let planes = rd_u16(b, 12).ok_or(Malformed)?;
    let bpp = rd_u16(b, 14).ok_or(Malformed)?;
    let compression = rd_u32(b, 16).ok_or(Malformed)?;
    let clr_used = rd_u32(b, 32).ok_or(Malformed)?;
    if planes != 1 || width <= 0 || height == 0 || height == i32::MIN {
        return Err(Malformed);
    }
    match compression {
        BI_RGB | BI_BITFIELDS | BI_ALPHABITFIELDS => {}
        1 | 2 | 4 | 5 => return Err(Unsupported),
        _ => return Err(Malformed),
    }
    match bpp {
        16 | 24 | 32 => {}
        1 | 4 | 8 => return Err(Unsupported),
        _ => return Err(Malformed),
    }
    let w = width as u32;
    let h = height.unsigned_abs();
    let mut at = size;
    let masks = if compression == BI_RGB {
        if bpp == 16 {
            [0x7C00, 0x03E0, 0x001F, 0]
        } else {
            // 32-bit BI_RGB: the top byte is read as alpha; all zero means opaque.
            [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, if bpp == 32 { 0xFF00_0000 } else { 0 }]
        }
    } else {
        if bpp == 24 {
            return Err(Malformed);
        }
        let n = if size >= 52 {
            0
        } else if compression == BI_ALPHABITFIELDS {
            4
        } else {
            3
        };
        let alpha = if size >= 56 || n == 4 { rd_u32(b, 52).ok_or(Malformed)? } else { 0 };
        let m = [
            rd_u32(b, 40).ok_or(Malformed)?,
            rd_u32(b, 44).ok_or(Malformed)?,
            rd_u32(b, 48).ok_or(Malformed)?,
            alpha,
        ];
        at += n * 4;
        if (m[0] | m[1] | m[2]) == 0 {
            return Err(Malformed);
        }
        m
    };
    // A colour table holds at most 256 entries: a larger count is a
    // damaged header, and its table is never copied.
    if clr_used > 256 {
        return Err(Malformed);
    }
    let colours = clr_used as usize * 4;
    let px = u64::from(w).checked_mul(u64::from(h)).and_then(|p| p.checked_mul(4)).ok_or(TooLarge)?;
    if px > MAX_BITMAP {
        return Err(TooLarge);
    }
    let stride = (u64::from(w) * u64::from(bpp)).div_ceil(32) * 4;
    let image = usize::try_from(stride.checked_mul(u64::from(h)).ok_or(TooLarge)?).map_err(|_| TooLarge)?;
    let stride = usize::try_from(stride).map_err(|_| TooLarge)?;
    // Some apps repeat the masks after a header that already holds them.
    if compression != BI_RGB && size >= 52 {
        let mut dup = [0u8; 12];
        for (d, m) in dup.chunks_exact_mut(4).zip(&masks) {
            d.copy_from_slice(&m.to_le_bytes());
        }
        let fits = at.checked_add(12 + colours).and_then(|p| p.checked_add(image)).is_some_and(|e| e <= b.len());
        if fits && b.get(at..at + 12) == Some(&dup[..]) {
            at += 12;
        }
    }
    let pixels = at.checked_add(colours).ok_or(Malformed)?;
    let end = pixels.checked_add(image).ok_or(Malformed)?;
    if end > b.len() {
        return Err(Malformed);
    }
    Ok(Layout { w, h, top_down: height < 0, bpp, masks, pixels, stride, end })
}

/// One colour channel of a 16- or 32-bit pixel.
#[derive(Clone, Copy)]
struct Channel {
    mask: u32,
    shift: u32,
    max: u32,
}

impl Channel {
    fn new(mask: u32) -> Channel {
        let shift = if mask == 0 { 0 } else { mask.trailing_zeros() };
        Channel { mask, shift, max: mask >> shift }
    }

    fn get(self, v: u32) -> u8 {
        if self.max == 0 {
            return 0;
        }
        let x = (v & self.mask) >> self.shift;
        if self.max == 255 {
            return x as u8;
        }
        ((u64::from(x) * 255 + u64::from(self.max) / 2) / u64::from(self.max)).min(255) as u8
    }
}

/// 32-bit pixels, BGRA, rows top-down, alpha straight.
struct Bitmap {
    w: u32,
    h: u32,
    px: Vec<u8>,
}

impl fmt::Debug for Bitmap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bitmap").field("w", &self.w).field("h", &self.h).field("px", &Size(self.px.len(), "bytes")).finish()
    }
}

fn dib_decode(b: &[u8]) -> Result<Bitmap, DibError> {
    let l = dib_layout(b)?;
    let (w, h) = (l.w as usize, l.h as usize);
    let n = w.checked_mul(h).and_then(|p| p.checked_mul(4)).ok_or(DibError::TooLarge)?;
    let mut px = Vec::new();
    px.try_reserve_exact(n).map_err(|_| DibError::TooLarge)?;
    let [r, g, bl, a] = l.masks.map(Channel::new);
    let opaque = a.max == 0;
    let row_len = w * usize::from(l.bpp / 8);
    for y in 0..h {
        let src = if l.top_down { y } else { h - 1 - y };
        let start = l.pixels + src * l.stride;
        let row = b.get(start..start + row_len).ok_or(DibError::Malformed)?;
        let mut put = |v: u32| px.extend_from_slice(&[bl.get(v), g.get(v), r.get(v), if opaque { 255 } else { a.get(v) }]);
        match l.bpp {
            24 => {
                for p in row.chunks_exact(3) {
                    put(u32::from_le_bytes([p[0], p[1], p[2], 0]));
                }
            }
            16 => {
                for p in row.chunks_exact(2) {
                    put(u32::from(u16::from_le_bytes([p[0], p[1]])));
                }
            }
            _ => {
                for p in row.chunks_exact(4) {
                    put(u32::from_le_bytes([p[0], p[1], p[2], p[3]]));
                }
            }
        }
    }
    if !opaque && px.chunks_exact(4).all(|p| p[3] == 0) {
        for p in px.chunks_exact_mut(4) {
            p[3] = 255;
        }
    }
    Ok(Bitmap { w: l.w, h: l.h, px })
}

/// The size of a packed CF_DIBV5 for a w x h image: None if it is empty or
/// over [`MAX_BITMAP`]. Checked before anything is allocated.
fn dibv5_size(w: u32, h: u32) -> Option<usize> {
    if w == 0 || h == 0 || w > i32::MAX as u32 || h > i32::MAX as u32 {
        return None;
    }
    let px = u64::from(w).checked_mul(u64::from(h))?.checked_mul(4)?;
    if px > MAX_BITMAP {
        return None;
    }
    usize::try_from(px).ok()?.checked_add(V5_HEADER)
}

/// A BITMAPV5HEADER for 32-bit bottom-up pixels with alpha, in sRGB.
fn v5_header(w: u32, h: u32) -> [u8; V5_HEADER] {
    let mut v = [0u8; V5_HEADER];
    let mut put = |at: usize, x: u32| v[at..at + 4].copy_from_slice(&x.to_le_bytes());
    put(0, V5_HEADER as u32);
    put(4, w);
    put(8, h);
    put(12, 1 | (32 << 16));
    put(16, BI_BITFIELDS);
    put(20, w.wrapping_mul(h).wrapping_mul(4));
    put(40, 0x00FF_0000);
    put(44, 0x0000_FF00);
    put(48, 0x0000_00FF);
    put(52, 0xFF00_0000);
    put(56, LCS_SRGB);
    put(108, LCS_GM_IMAGES);
    v
}

/// Swaps rows top for bottom.
fn flip_rows(px: &mut [u8], row: usize) {
    if row == 0 {
        return;
    }
    let h = px.len() / row;
    for i in 0..h / 2 {
        let (top, bottom) = px.split_at_mut((h - 1 - i) * row);
        top[i * row..(i + 1) * row].swap_with_slice(&mut bottom[..row]);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ToDib {
    TooLarge,
    Failed,
}

impl From<Error> for ToDib {
    fn from(_: Error) -> ToDib {
        ToDib::Failed
    }
}

fn fail() -> Error {
    Error::from_hresult(E_FAIL)
}

/// A PNG encoder writing w x h BGRA pixels into a memory stream.
fn png_encoder(
    wic: &IWICImagingFactory,
    w: u32,
    h: u32,
) -> windows::core::Result<(IStream, IWICBitmapEncoder, IWICBitmapFrameEncode)> {
    let stream = unsafe { CreateStreamOnHGlobal(HGLOBAL(std::ptr::null_mut()), true) }?;
    let enc = unsafe { wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()) }?;
    unsafe { enc.Initialize(&stream, WICBitmapEncoderNoCache) }?;
    let mut frame: Option<IWICBitmapFrameEncode> = None;
    let mut props: Option<IPropertyBag2> = None;
    unsafe { enc.CreateNewFrame(&mut frame, &mut props) }?;
    let frame = frame.ok_or_else(fail)?;
    unsafe { frame.Initialize(props.as_ref()) }?;
    unsafe { frame.SetSize(w, h) }?;
    let mut fmt = GUID_WICPixelFormat32bppBGRA;
    unsafe { frame.SetPixelFormat(&mut fmt) }?;
    if fmt != GUID_WICPixelFormat32bppBGRA {
        return Err(fail());
    }
    Ok((stream, enc, frame))
}

/// Commits the encoder and returns the PNG bytes, or Err with their size,
/// not copied, when they are over `max` bytes.
fn png_finish(
    stream: &IStream,
    enc: &IWICBitmapEncoder,
    frame: &IWICBitmapFrameEncode,
    max: usize,
) -> windows::core::Result<Result<Vec<u8>, usize>> {
    unsafe { frame.Commit() }?;
    unsafe { enc.Commit() }?;
    let mut size = 0u64;
    unsafe { stream.Seek(0, STREAM_SEEK_END, Some(&mut size as *mut u64)) }?;
    let size = usize::try_from(size).map_err(|_| fail())?;
    if size > max {
        return Ok(Err(size));
    }
    let h = unsafe { GetHGlobalFromStream(stream) }?;
    if size > unsafe { GlobalSize(h) } {
        return Err(fail());
    }
    let p = unsafe { GlobalLock(h) } as *const u8;
    if p.is_null() {
        return Err(fail());
    }
    let out = copy_bytes(unsafe { std::slice::from_raw_parts(p, size) });
    unsafe {
        let _ = GlobalUnlock(h);
    }
    out.map(Ok).ok_or_else(fail)
}

/// The PNG of a bitmap, or Err with its size when it is over `max` bytes.
fn encode_png(wic: &IWICImagingFactory, bm: &Bitmap, max: usize) -> windows::core::Result<Result<Vec<u8>, usize>> {
    let (stream, enc, frame) = png_encoder(wic, bm.w, bm.h)?;
    unsafe { frame.WritePixels(bm.h, bm.w * 4, &bm.px) }?;
    png_finish(&stream, &enc, &frame, max)
}

/// The CF_DIBV5 to set next to a received PNG: 32-bit pixels with alpha,
/// rows bottom-up. Its size is checked before the pixels are decoded.
fn png_to_dibv5(wic: &IWICImagingFactory, png: &[u8]) -> Result<Global, ToDib> {
    // The stream reads `png` in place: everything made from it is dropped
    // before this returns.
    let stream = unsafe { wic.CreateStream() }?;
    unsafe { stream.InitializeFromMemory(png) }?;
    let dec = unsafe { wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand) }?;
    let frame = unsafe { dec.GetFrame(0) }?;
    let (mut w, mut h) = (0u32, 0u32);
    unsafe { frame.GetSize(&mut w, &mut h) }?;
    let total = dibv5_size(w, h).ok_or(ToDib::TooLarge)?;
    let conv = unsafe { wic.CreateFormatConverter() }?;
    unsafe {
        conv.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None::<&IWICPalette>,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
    }?;
    let mut g = Global::alloc(total).ok_or(ToDib::Failed)?;
    let copied = g
        .fill(|m| {
            let (head, px) = m.split_at_mut(V5_HEADER);
            head.copy_from_slice(&v5_header(w, h));
            let r = unsafe { conv.CopyPixels(std::ptr::null(), w * 4, px) };
            if r.is_ok() {
                flip_rows(px, w as usize * 4);
            }
            r
        })
        .ok_or(ToDib::Failed)?;
    copied?;
    Ok(g)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::COINIT_MULTITHREADED;

    /// Pseudo-random bytes from a seed taken at run time.
    struct Rng(u64);

    impl Rng {
        fn new() -> Rng {
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(1);
            Rng(t | 1)
        }

        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next() as u8).collect()
        }
    }

    fn wic() -> IWICImagingFactory {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoCreateInstance(&CLSID_WICImagingFactory, None::<&IUnknown>, CLSCTX_INPROC_SERVER).expect("image converter")
        }
    }

    fn put(v: &mut [u8], at: usize, x: u32) {
        v[at..at + 4].copy_from_slice(&x.to_le_bytes());
    }

    /// A packed DIB: header of `size` bytes, then `extra` (masks), then pixels.
    fn dib(size: u32, w: i32, h: i32, bpp: u16, comp: u32, extra: &[u8], pixels: &[u8]) -> Vec<u8> {
        let mut v = vec![0u8; size as usize];
        put(&mut v, 0, size);
        put(&mut v, 4, w as u32);
        put(&mut v, 8, h as u32);
        put(&mut v, 12, 1 | (u32::from(bpp) << 16));
        put(&mut v, 16, comp);
        v.extend_from_slice(extra);
        v.extend_from_slice(pixels);
        v
    }

    fn masks(m: &[u32]) -> Vec<u8> {
        m.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn line_ends_both_ways() {
        assert_eq!(to_lf("a\r\nb\rc\n\r\n"), "a\nb\rc\n\n");
        assert_eq!(to_lf(""), "");
        assert_eq!(to_lf("\r\r\n"), "\r\n");
        assert_eq!(to_crlf("a\nb\rc\r\nd"), "a\r\nb\rc\r\nd");
        assert_eq!(to_crlf(""), "");
        assert_eq!(to_crlf("\n\n"), "\r\n\r\n");
        assert_eq!(to_crlf("\r"), "\r");
        assert_eq!(to_crlf("é\n😀"), "é\r\n😀");
        let s = "x\ny\n\nz";
        assert_eq!(to_lf(&to_crlf(s)), s);
    }

    fn le(units: &[u16]) -> Vec<u8> {
        units.iter().flat_map(|u| u.to_le_bytes()).collect()
    }

    #[test]
    fn utf16_with_surrogates_stops_at_nul() {
        let s = "é😀z";
        let units: Vec<u16> = s.encode_utf16().collect();
        assert_eq!(units.len(), 4);
        let mut b = le(&units);
        b.extend_from_slice(&[0, 0, 0x41, 0]);
        let got = utf16_units(&b, 100).unwrap();
        assert_eq!(String::from_utf16_lossy(&got), s);
        // An unpaired surrogate becomes U+FFFD.
        let got = utf16_units(&le(&[0xD800, 0x41]), 100).unwrap();
        assert_eq!(String::from_utf16_lossy(&got), "\u{FFFD}A");
        // No NUL, and an odd byte at the end.
        assert_eq!(utf16_units(&[0x41, 0, 0x42], 100), Ok(vec![0x41]));
        assert_eq!(utf16_units(&[], 100), Ok(vec![]));
        assert_eq!(utf16_units(&[0, 0], 100), Ok(vec![]));
        // Over the limit: the scan stops one unit past it.
        assert_eq!(utf16_units(&le(&[0x41; 10]), 8), Err(10));
        assert_eq!(utf16_units(&le(&[0x41; 5]), 8), Err(10));
        assert_eq!(utf16_units(&le(&[0x41; 4]), 8), Ok(vec![0x41; 4]));
        assert_eq!(utf16_units(&le(&[0x41, 0x41, 0x41, 0x41, 0, 0x41]), 8), Ok(vec![0x41; 4]));
    }

    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut v = (data.len() as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(data);
        v.extend_from_slice(&[0; 4]);
        v
    }

    #[test]
    fn png_length_ends_at_iend() {
        let mut png = PNG_SIG.to_vec();
        png.extend(chunk(b"IHDR", &[0; 13]));
        png.extend(chunk(b"IDAT", &Rng::new().bytes(50)));
        png.extend(chunk(b"IEND", &[]));
        let n = png.len();
        let mut padded = png.clone();
        padded.extend_from_slice(&[0; 7]);
        assert_eq!(png_len(&png), Some(n));
        assert_eq!(png_len(&padded), Some(n));
        assert_eq!(png_len(&png[..n - 1]), None);
        assert_eq!(png_len(&png[..20]), None);
        assert_eq!(png_len(&[]), None);
        let mut bad = png.clone();
        bad[1] = b'X';
        assert_eq!(png_len(&bad), None);
        let mut idat_first = PNG_SIG.to_vec();
        idat_first.extend(chunk(b"IDAT", &[1, 2]));
        idat_first.extend(chunk(b"IEND", &[]));
        assert_eq!(png_len(&idat_first), None);
        // A length that runs past the end.
        let mut long = PNG_SIG.to_vec();
        long.extend(chunk(b"IHDR", &[0; 13]));
        long.extend_from_slice(&u32::MAX.to_be_bytes());
        long.extend_from_slice(b"IEND");
        assert_eq!(png_len(&long), None);
    }

    #[test]
    fn dib_24_bottom_up_with_row_padding() {
        let (w, h) = (5usize, 3usize);
        let mut rng = Rng::new();
        let want = rng.bytes(w * h * 3); // top-down BGR
        let stride = 16;
        let mut pixels = vec![0u8; stride * h];
        for y in 0..h {
            let dst = (h - 1 - y) * stride;
            pixels[dst..dst + w * 3].copy_from_slice(&want[y * w * 3..(y + 1) * w * 3]);
        }
        let b = dib(40, w as i32, h as i32, 24, BI_RGB, &[], &pixels);
        let l = dib_layout(&b).unwrap();
        assert_eq!((l.w, l.h, l.top_down, l.bpp, l.stride, l.pixels, l.end), (5, 3, false, 24, 16, 40, 40 + 48));
        let bm = dib_decode(&b).unwrap();
        assert_eq!((bm.w, bm.h), (5, 3));
        for (i, p) in bm.px.chunks_exact(4).enumerate() {
            assert_eq!(p, &[want[i * 3], want[i * 3 + 1], want[i * 3 + 2], 255]);
        }
        // Extra bytes after the pixels are not part of the copy.
        let mut longer = b.clone();
        longer.extend_from_slice(&[9; 5]);
        assert_eq!(dib_layout(&longer).unwrap().end, b.len());
    }

    #[test]
    fn dib_32_top_down_and_bitfields() {
        let (w, h) = (4usize, 3usize);
        let mut rng = Rng::new();
        let mut px = rng.bytes(w * h * 4);
        for p in px.chunks_exact_mut(4) {
            p[3] = 0;
        }
        // BI_RGB, top-down, top byte all zero: opaque.
        let b = dib(40, w as i32, -(h as i32), 32, BI_RGB, &[], &px);
        let l = dib_layout(&b).unwrap();
        assert!(l.top_down);
        let bm = dib_decode(&b).unwrap();
        for (got, src) in bm.px.chunks_exact(4).zip(px.chunks_exact(4)) {
            assert_eq!(got, &[src[0], src[1], src[2], 255]);
        }
        // BI_BITFIELDS with the masks after a 40-byte header, bottom-up.
        let b = dib(40, w as i32, h as i32, 32, BI_BITFIELDS, &masks(&[0xFF0000, 0xFF00, 0xFF]), &px);
        let l = dib_layout(&b).unwrap();
        assert_eq!((l.pixels, l.masks[3], l.top_down), (52, 0, false));
        let bm = dib_decode(&b).unwrap();
        for y in 0..h {
            for x in 0..w {
                let s = &px[((h - 1 - y) * w + x) * 4..][..4];
                assert_eq!(&bm.px[(y * w + x) * 4..][..4], &[s[0], s[1], s[2], 255]);
            }
        }
        // Red and blue the other way round.
        let b = dib(40, w as i32, -(h as i32), 32, BI_BITFIELDS, &masks(&[0xFF, 0xFF00, 0xFF0000]), &px);
        let bm = dib_decode(&b).unwrap();
        for (got, src) in bm.px.chunks_exact(4).zip(px.chunks_exact(4)) {
            assert_eq!(got, &[src[2], src[1], src[0], 255]);
        }
        // BI_ALPHABITFIELDS: four masks after the header.
        let mut alpha_px = px.clone();
        for p in alpha_px.chunks_exact_mut(4) {
            p[3] = 0x80;
        }
        let b = dib(40, w as i32, -(h as i32), 32, BI_ALPHABITFIELDS, &masks(&[0xFF0000, 0xFF00, 0xFF, 0xFF00_0000]), &alpha_px);
        assert_eq!(dib_layout(&b).unwrap().pixels, 56);
        assert!(dib_decode(&b).unwrap().px.chunks_exact(4).all(|p| p[3] == 0x80));
    }

    fn v5(w: i32, h: i32, comp: u32, alpha: u32, extra: &[u8], pixels: &[u8]) -> Vec<u8> {
        let mut b = dib(124, w, h, 32, comp, extra, pixels);
        put(&mut b, 40, 0xFF0000);
        put(&mut b, 44, 0xFF00);
        put(&mut b, 48, 0xFF);
        put(&mut b, 52, alpha);
        b
    }

    #[test]
    fn dib_v5_keeps_alpha_and_skips_repeated_masks() {
        let (w, h) = (6usize, 2usize);
        let mut rng = Rng::new();
        let mut px = rng.bytes(w * h * 4);
        px[3] = 7; // not all alpha zero
        let b = v5(w as i32, -(h as i32), BI_BITFIELDS, 0xFF00_0000, &[], &px);
        let l = dib_layout(&b).unwrap();
        assert_eq!((l.pixels, l.end, l.masks[3]), (124, 124 + px.len(), 0xFF00_0000));
        assert_eq!(dib_decode(&b).unwrap().px, px);
        let b = v5(w as i32, -(h as i32), BI_BITFIELDS, 0xFF00_0000, &masks(&[0xFF0000, 0xFF00, 0xFF]), &px);
        let l = dib_layout(&b).unwrap();
        assert_eq!((l.pixels, l.end), (136, b.len()));
        assert_eq!(dib_decode(&b).unwrap().px, px);
        // The same bytes in a buffer too short to hold them and the pixels:
        // they are pixels.
        let mut short = v5(w as i32, -(h as i32), BI_BITFIELDS, 0xFF00_0000, &[], &masks(&[0xFF0000, 0xFF00, 0xFF]));
        short.extend_from_slice(&px[12..]);
        assert_eq!(dib_layout(&short).unwrap().pixels, 124);
        // All alpha zero in a V5 with an alpha mask: opaque.
        let mut clear = px.clone();
        for p in clear.chunks_exact_mut(4) {
            p[3] = 0;
        }
        let b = v5(w as i32, h as i32, BI_RGB, 0xFF00_0000, &[], &clear);
        assert!(dib_decode(&b).unwrap().px.chunks_exact(4).all(|p| p[3] == 255));
    }

    #[test]
    fn dib_16_bit() {
        // 565 bitfields, two pixels per row, stride 4.
        let pixels = [0xFF, 0xFF, 0x00, 0xF8, 0xE0, 0x07, 0x1F, 0x00];
        let b = dib(40, 2, -2, 16, BI_BITFIELDS, &masks(&[0xF800, 0x07E0, 0x001F]), &pixels);
        let bm = dib_decode(&b).unwrap();
        assert_eq!(bm.px, [255, 255, 255, 255, 0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255]);
        // BI_RGB 16-bit is 555: 0x7C00 is full red.
        let b = dib(40, 1, 1, 16, BI_RGB, &[], &[0x00, 0x7C, 0, 0]);
        assert_eq!(dib_decode(&b).unwrap().px, [0, 0, 255, 255]);
    }

    #[test]
    fn dib_malformed_or_unsupported_is_refused() {
        use DibError::*;
        let ok = dib(40, 2, 2, 24, BI_RGB, &[], &[0; 16]);
        assert!(dib_layout(&ok).is_ok());
        let cases: Vec<(&str, Vec<u8>, DibError)> = vec![
            ("empty", vec![], Malformed),
            ("short header", ok[..30].to_vec(), Malformed),
            ("truncated pixels", ok[..ok.len() - 1].to_vec(), Malformed),
            ("header size 41", dib(41, 2, 2, 24, BI_RGB, &[], &[0; 16]), Malformed),
            ("core header", {
                let mut b = ok.clone();
                put(&mut b, 0, 12);
                b
            }, Unsupported),
            ("width 0", dib(40, 0, 2, 24, BI_RGB, &[], &[0; 16]), Malformed),
            ("negative width", dib(40, -2, 2, 24, BI_RGB, &[], &[0; 16]), Malformed),
            ("height 0", dib(40, 2, 0, 24, BI_RGB, &[], &[0; 16]), Malformed),
            ("height i32::MIN", dib(40, 2, i32::MIN, 24, BI_RGB, &[], &[0; 16]), Malformed),
            ("bpp 7", dib(40, 2, 2, 7, BI_RGB, &[], &[0; 16]), Malformed),
            ("bpp 0", dib(40, 2, 2, 0, BI_RGB, &[], &[0; 16]), Malformed),
            ("palette", dib(40, 2, 2, 8, BI_RGB, &[], &[0; 16]), Unsupported),
            ("RLE", dib(40, 2, 2, 8, 1, &[], &[0; 16]), Unsupported),
            ("JPEG", dib(40, 2, 2, 0, 4, &[], &[0; 16]), Unsupported),
            ("compression 99", dib(40, 2, 2, 24, 99, &[], &[0; 16]), Malformed),
            ("bitfields at 24 bpp", dib(40, 2, 2, 24, BI_BITFIELDS, &masks(&[0xFF0000, 0xFF00, 0xFF]), &[0; 16]), Malformed),
            ("bitfields without masks", dib(40, 2, 2, 32, BI_BITFIELDS, &[], &[]), Malformed),
            ("zero masks", dib(40, 1, 1, 32, BI_BITFIELDS, &masks(&[0, 0, 0]), &[0; 4]), Malformed),
            ("absurd size", dib(40, i32::MAX, i32::MAX, 32, BI_RGB, &[], &[0; 16]), TooLarge),
            ("over 128 MiB", dib(40, 4096, 8193, 32, BI_RGB, &[], &[0; 16]), TooLarge),
            ("absurd colour count", {
                let mut b = ok.clone();
                put(&mut b, 32, u32::MAX);
                b
            }, Malformed),
            // The buffer holds all 257 entries: the cap is what refuses it.
            ("257 colours", {
                let mut b = dib(40, 2, 2, 24, BI_RGB, &[0; 257 * 4], &[0; 16]);
                put(&mut b, 32, 257);
                b
            }, Malformed),
        ];
        let mut planes = ok.clone();
        planes[12] = 2;
        assert_eq!(dib_layout(&planes), Err(Malformed), "planes 2");
        for (name, b, want) in cases {
            assert_eq!(dib_layout(&b).err(), Some(want), "{name}");
            assert_eq!(dib_decode(&b).err(), Some(want), "{name}");
        }
        // 256 colours, the most a table holds: skipped, the pixels follow.
        let mut b = dib(40, 2, 2, 24, BI_RGB, &[0; 256 * 4], &[0; 16]);
        put(&mut b, 32, 256);
        assert_eq!(dib_layout(&b).map(|l| (l.pixels, l.end)), Ok((40 + 1024, b.len())));
        // Exactly 128 MiB of pixels is allowed (it fails later, on length).
        assert_eq!(dib_layout(&dib(40, 4096, 8192, 32, BI_RGB, &[], &[0; 16])), Err(Malformed));
    }

    #[test]
    fn bitmap_to_png_to_dibv5_keeps_every_pixel() {
        let wic = wic();
        let (w, h) = (37u32, 23u32);
        let mut rng = Rng::new();
        let mut px = rng.bytes((w * h * 4) as usize);
        px[3] = 200;
        let bm = Bitmap { w, h, px: px.clone() };
        let png = encode_png(&wic, &bm, PNG_CAP).unwrap().unwrap();
        assert_eq!(png_len(&png), Some(png.len()));
        // Over the cap given: its size only, nothing copied.
        assert_eq!(encode_png(&wic, &bm, png.len() - 1).unwrap().map(|p| p.len()), Err(png.len()));
        assert_eq!(encode_png(&wic, &bm, png.len()).unwrap().map(|p| p.len()), Ok(png.len()));
        let mut g = png_to_dibv5(&wic, &png).unwrap();
        let v5 = g.to_vec();
        assert_eq!(v5.len(), V5_HEADER + px.len());
        let l = dib_layout(&v5).unwrap();
        assert_eq!((l.w, l.h, l.top_down, l.bpp, l.pixels, l.end), (w, h, false, 32, V5_HEADER, v5.len()));
        assert_eq!(l.masks, [0xFF0000, 0xFF00, 0xFF, 0xFF00_0000]);
        assert_eq!(dib_decode(&v5).unwrap().px, px);

        // A 24-bit bottom-up DIB, as an app would place it.
        let (w, h) = (63usize, 47usize);
        let stride = 192;
        let pixels = rng.bytes(stride * h);
        let b = dib(40, w as i32, h as i32, 24, BI_RGB, &[], &pixels);
        let bm = dib_decode(&b).unwrap();
        let png = encode_png(&wic, &bm, PNG_CAP).unwrap().unwrap();
        let mut g = png_to_dibv5(&wic, &png).unwrap();
        assert_eq!(dib_decode(&g.to_vec()).unwrap().px, bm.px);
    }

    /// A blank PNG, written a few rows at a time.
    fn blank_png(wic: &IWICImagingFactory, w: u32, h: u32) -> Vec<u8> {
        let (stream, enc, frame) = png_encoder(wic, w, h).unwrap();
        let rows = 64u32;
        let zeros = vec![0u8; (w * 4 * rows) as usize];
        let mut done = 0;
        while done < h {
            let n = rows.min(h - done);
            unsafe { frame.WritePixels(n, w * 4, &zeros[..(w * 4 * n) as usize]) }.unwrap();
            done += n;
        }
        png_finish(&stream, &enc, &frame, usize::MAX).unwrap().unwrap()
    }

    #[test]
    fn bitmaps_over_128_mib_are_not_built() {
        assert_eq!(dibv5_size(4096, 8192), Some(V5_HEADER + (128 << 20)));
        assert_eq!(dibv5_size(4096, 8193), None);
        assert_eq!(dibv5_size(0, 5), None);
        assert_eq!(dibv5_size(5, 0), None);
        assert_eq!(dibv5_size(u32::MAX, u32::MAX), None);
        assert_eq!(dibv5_size(1 << 31, 1), None);
        let wic = wic();
        let big = blank_png(&wic, 4100, 8192);
        assert_eq!(png_to_dibv5(&wic, &big).err(), Some(ToDib::TooLarge));
        let p = prepare(Some(&wic), &[Item::Text("a\nb".into()), Item::Png(big.clone())]);
        assert!(p.dib.is_none());
        assert_eq!(p.png.unwrap().to_vec(), big);
        assert_eq!(p.text.unwrap().to_vec(), le(&[0x61, 13, 10, 0x62, 0]));
        let small = blank_png(&wic, 3, 2);
        let p = prepare(Some(&wic), &[Item::Png(small)]);
        assert!(p.text.is_none());
        assert_eq!(p.dib.unwrap().to_vec().len(), V5_HEADER + 24);
        // A damaged PNG is still set as PNG, without a bitmap.
        let p = prepare(Some(&wic), &[Item::Png(PNG_SIG.to_vec())]);
        assert!(p.png.is_some() && p.dib.is_none());
    }

    #[test]
    fn v5_header_fields() {
        let v = v5_header(3, 2);
        let l = dib_layout(&[&v[..], &[0u8; 24][..]].concat()).unwrap();
        assert_eq!((l.w, l.h, l.top_down, l.bpp, l.pixels, l.end), (3, 2, false, 32, V5_HEADER, V5_HEADER + 24));
        assert_eq!(rd_u32(&v, 56), Some(LCS_SRGB));
        assert_eq!(rd_u32(&v, 108), Some(LCS_GM_IMAGES));
        let mut rows = vec![1, 1, 2, 2, 3, 3];
        flip_rows(&mut rows, 2);
        assert_eq!(rows, [3, 3, 2, 2, 1, 1]);
    }

    fn text(s: &str) -> Vec<Item> {
        vec![Item::Text(s.into())]
    }

    fn backend() -> (WinClipboard, Arc<Mutex<State>>) {
        let st = Arc::new(Mutex::new(State::new()));
        (WinClipboard { st: st.clone() }, st)
    }

    #[test]
    fn backend_methods_only_touch_state() {
        let (b, st) = backend();
        b.apply(text("x"));
        assert!(lock(&st).pending.is_none(), "nothing is set outside a session");
        b.activate();
        let gen = lock(&st).gen;
        assert!(b.take_copy().is_none());
        lock(&st).copy = Some((7, text("y")));
        assert_eq!(b.take_copy().map(|i| i.len()), Some(1));
        assert!(b.take_copy().is_none());
        assert_eq!(lock(&st).taken, Some(7));
        b.apply(text("z"));
        assert_eq!(lock(&st).take_pending().map(|(g, i)| (g, i.len())), Some((gen, 1)));
        assert_eq!(lock(&st).taken, None, "a received copy replaces the one taken");
        b.deactivate();
        lock(&st).copy = Some((8, text("y")));
        assert!(b.take_copy().is_none(), "nothing is taken outside a session");
        assert_ne!(lock(&st).gen, gen);
    }

    #[test]
    fn settled_until_the_thread_is_done_writing() {
        let (b, st) = backend();
        b.activate();
        assert!(b.settled_impl() && Backend::settled(&b));
        b.apply(text("z"));
        assert!(!b.settled_impl() && !Backend::settled(&b), "waiting");
        assert_eq!(lock(&st).take_pending().map(|(_, i)| i.len()), Some(1));
        assert!(!b.settled_impl(), "being written");
        // What the thread does once the write is over, whether it worked or
        // not.
        lock(&st).wrote();
        assert!(b.settled_impl() && Backend::settled(&b));
        // Two copies before the thread looks: the newer replaces the older,
        // and only it is set.
        b.apply(text("1"));
        b.apply(vec![Item::Text("2".into()), Item::Png(vec![7; 3])]);
        assert_eq!(lock(&st).take_pending().map(|(_, i)| i.len()), Some(2), "the newest");
        assert!(lock(&st).take_pending().is_none(), "one write");
        assert!(!b.settled_impl());
        // A newer copy while one is being set: settled after both.
        b.apply(text("3"));
        lock(&st).wrote();
        assert!(!b.settled_impl(), "the newer copy waits");
        assert!(lock(&st).take_pending().is_some());
        lock(&st).wrote();
        assert!(b.settled_impl());
        // A copy still waiting when its session ends: dropped.
        b.apply(text("4"));
        b.deactivate();
        assert!(b.settled_impl() && lock(&st).pending.is_none());
        b.apply(text("5"));
        assert!(b.settled_impl(), "nothing waits outside a session");
        // Nor does one from a session that ended without a deactivate.
        b.activate();
        b.apply(text("6"));
        b.activate();
        assert!(b.settled_impl() && lock(&st).take_pending().is_none());
    }

    #[test]
    fn a_panic_while_a_copy_is_set_still_settles() {
        let (b, st) = backend();
        b.activate();
        b.apply(text("x"));
        let shared = st.clone();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let taken = lock(&shared).take_pending();
            let _done = Done(shared.clone());
            assert!(taken.is_some());
            panic!("a panic while a copy is set, as this test expects");
        }));
        assert!(r.is_err());
        assert!(b.settled_impl());
    }

    #[test]
    fn undelivered_copy_is_offered_again_only_if_unchanged() {
        let (b, st) = backend();
        let mut s = State::new();
        s.activate(10);
        assert_eq!(s.begin(), (10, None));
        s.copy = Some((11, text("a")));
        assert!(s.take_copy().is_some());
        s.undelivered();
        s.deactivate();
        // Unchanged since the take: the thread reads it again at once.
        s.activate(11);
        assert_eq!(s.begin(), (11, Some(11)));
        assert_eq!(s.begin(), (11, None), "once per session");
        // Not taken in that session: present at the next start, not sent.
        s.undelivered();
        s.deactivate();
        s.activate(11);
        assert_eq!(s.begin(), (11, None));
        // A new copy since the take: forgotten.
        s.copy = Some((12, text("b")));
        assert!(s.take_copy().is_some());
        s.undelivered();
        s.deactivate();
        s.activate(13);
        assert_eq!(s.begin(), (13, None));
        // A received copy after the take: forgotten, even with the same
        // number (a write that did not happen).
        s.copy = Some((14, text("c")));
        assert!(s.take_copy().is_some());
        assert!(s.queue(text("r")));
        s.undelivered();
        s.deactivate();
        s.activate(14);
        assert_eq!(s.begin(), (14, None));
        // Delivered: no undelivered call, nothing offered again.
        s.copy = Some((15, text("d")));
        assert!(s.take_copy().is_some());
        s.deactivate();
        s.activate(15);
        assert_eq!(s.begin(), (15, None));
        // Given up during the session, then a newer copy taken: only the
        // newer one counts.
        s.copy = Some((16, text("e")));
        assert!(s.take_copy().is_some());
        s.undelivered();
        s.copy = Some((17, text("f")));
        assert!(s.take_copy().is_some());
        s.deactivate();
        s.activate(16);
        assert_eq!(s.begin(), (16, None));
        // Ended again before the thread caught up: no read.
        s.copy = Some((18, text("g")));
        assert!(s.take_copy().is_some());
        s.undelivered();
        s.deactivate();
        s.activate(18);
        s.deactivate();
        assert_eq!(s.begin(), (18, None));

        // The same through the trait object, as the session calls it: with
        // the trait's empty undelivered, nothing is offered again.
        let d: &dyn Backend = &b;
        lock(&st).activate(20);
        lock(&st).copy = Some((21, text("h")));
        assert!(b.take_copy().is_some());
        d.undelivered();
        b.deactivate();
        lock(&st).activate(21);
        assert_eq!(lock(&st).begin(), (21, Some(21)));
        lock(&st).copy = Some((22, text("i")));
        assert!(b.take_copy().is_some());
        d.undelivered();
        b.deactivate();
        lock(&st).activate(22);
        assert_eq!(lock(&st).begin(), (22, Some(22)));
    }

    #[test]
    fn every_private_marker_must_register() {
        let all = Formats { png: 1, exclude: 2, ignore: 3, history: 4, cloud: 5 };
        assert!(all.markers_ok());
        assert!(Formats { png: 0, ..all }.markers_ok(), "PNG may be missing");
        let missing = [
            Formats { exclude: 0, ..all },
            Formats { ignore: 0, ..all },
            Formats { history: 0, ..all },
            Formats { cloud: 0, ..all },
        ];
        for (i, f) in missing.iter().enumerate() {
            assert!(!f.markers_ok(), "marker {i} missing");
        }
    }

    #[test]
    fn private_markers() {
        let f = Formats { png: 1, exclude: 2, ignore: 3, history: 4, cloud: 5 };
        let dw = |v: Option<u32>| move |_: u32| v;
        assert!(!private(&f, &[], dw(Some(0))), "no marker");
        assert!(private(&f, &[2], dw(Some(1))), "ExcludeClipboardContentFromMonitorProcessing");
        assert!(private(&f, &[3], dw(Some(1))), "Clipboard Viewer Ignore");
        assert!(private(&f, &[4], dw(Some(0))), "CanIncludeInClipboardHistory=0");
        assert!(private(&f, &[5], dw(Some(0))), "CanUploadToCloudClipboard=0");
        assert!(!private(&f, &[4], dw(Some(1))), "CanIncludeInClipboardHistory=1");
        assert!(!private(&f, &[5], dw(Some(1))), "CanUploadToCloudClipboard=1");
        assert!(!private(&f, &[4, 5], dw(Some(1))), "both 1");
        assert!(private(&f, &[4], dw(None)), "a DWORD marker that cannot be read");
        let mixed = |x: u32| Some(u32::from(x == 4));
        assert!(private(&f, &[4, 5], mixed), "history 1, cloud 0");
        assert!(!private(&f, &[4], mixed));
        // A marker name that could not be registered is never listed.
        let none = Formats { png: 0, exclude: 0, ignore: 0, history: 0, cloud: 0 };
        assert!(!private(&none, &[0], dw(Some(0))));
        // How the reader takes a DWORD marker's value.
        assert_eq!(rd_u32(&[0, 0, 0, 0], 0), Some(0));
        assert_eq!(rd_u32(&[1, 0, 0, 0], 0), Some(1));
        assert_eq!(rd_u32(&[0, 0], 0), None);
    }

    #[test]
    fn debug_shows_type_and_size_only() {
        let mut rng = Rng::new();
        let mark = format!("{:016x}{:016x}", rng.next(), rng.next());
        let t = format!("{mark} first line\nsecond line");
        let b = rng.bytes(40);
        let units: Vec<u16> = t.encode_utf16().collect();
        let grab = Grab { text: Some(units.clone()), image: Some(Img::Png(b.clone())) };
        let dib = Grab { text: None, image: Some(Img::Dib(b.clone())) };
        let bm = Bitmap { w: 2, h: 5, px: b.clone() };
        let p = Prepared { text: text_global(&t), png: Global::from_bytes(&b), dib: None };
        let tlen = p.text.as_ref().map(|g| g.len).unwrap_or(0);
        let mut st = State::new();
        st.copy = Some((9, vec![Item::Text(t.clone()), Item::Png(b.clone())]));
        st.pending = Some(vec![Item::Text(t.clone())]);
        let shown = [
            (format!("{grab:?}"), format!("Grab {{ text: Some({} UTF-16 units), image: Some(Png(40 bytes)) }}", units.len())),
            (format!("{dib:?}"), "Grab { text: None, image: Some(Dib(40 bytes)) }".to_string()),
            (format!("{bm:?}"), "Bitmap { w: 2, h: 5, px: 40 bytes }".to_string()),
            (
                format!("{p:?}"),
                format!("Prepared {{ text: Some(Global({tlen} bytes)), png: Some(Global(40 bytes)), dib: None }}"),
            ),
            (
                format!("{st:?}"),
                format!(
                    "State {{ active: false, gen: 0, start_seq: 0, copy: Some((9, [text ({0} bytes), image (PNG, 40 bytes)])), \
                     pending: Some([text ({0} bytes)]), taken: None, redo: None, reread: false, writing: false }}",
                    t.len()
                ),
            ),
        ];
        assert!(tlen > 0);
        for (got, want) in &shown {
            assert_eq!(got, want);
            assert!(!got.contains(&mark));
        }
        assert!(!format!("{grab:#?}{st:#?}{p:#?}").contains(&mark));
    }
}
