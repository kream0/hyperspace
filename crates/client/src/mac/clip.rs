//! The Mac's pasteboard as the session's clipboard.
//!
//! The pasteboard is only touched on the main thread (AppKit's), and only
//! while a session's clipboard is on: when the window gains focus, and once
//! when the session's clipboard comes on with the window focused. There is
//! no polling in the background. A copy read there waits in a slot for the
//! network thread, which takes it at its next send opportunity; received
//! items wait in another slot until the main thread writes them. The
//! [`Backend`] methods, called by the network thread, only lock the state
//! for a moment and post a request to the main thread: no pasteboard access
//! and no image conversion happen on the network thread.
//!
//! Each read and write is keyed by the pasteboard's change count, so a copy
//! is sent once, and what this client wrote is never sent back.
//!
//! A copy read when the window gains focus goes out before the input that
//! follows: the first input event waits (briefly) until the network thread
//! has sent the copy's first chunks.

use super::UserEvent;
use hyperspace_proto::clip::{describe, Backend, Item, TEXT_CAP};
use hyperspace_proto::log;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{msg_send, MainThreadMarker};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSRange, NSString};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use winit::event_loop::EventLoopProxy;

const T_TEXT: &str = "public.utf8-plain-text";
const T_PNG: &str = "public.png";
const T_TIFF: &str = "public.tiff";
/// Types a Finder copy (or a promise of files) puts on the pasteboard. Its
/// images are icons, so only its text (the names) is sent.
const T_FILES: [&str; 3] = ["public.file-url", "NSFilenamesPboardType", "com.apple.pasteboard.promised-file-url"];
/// NSBitmapImageFileTypePNG.
const PNG_FILE_TYPE: usize = 4;
/// How long the first input event after a read waits for the copy to go
/// out. The network thread polls at least every 20 ms.
const INPUT_WAIT: Duration = Duration::from_millis(50);
/// Test hook, for CI only: when set, the pasteboard is read when the
/// session's clipboard comes on and then every 200 ms, with or without
/// focus, and each copy read logs its type, size and wall-clock time.
const HOOK_ENV: &str = "HYPERSPACE_TEST_PASTEBOARD_POLL";
const HOOK_EVERY: Duration = Duration::from_millis(200);

/// What the main thread is asked to do.
pub(super) enum Ask {
    /// The session's clipboard came on: read if the window has focus.
    Activated,
    /// Received items wait to be written.
    Write,
    /// The test hook's timer.
    Tick,
}

/// The change counts this client has dealt with.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Book {
    /// The copy the network thread last took to send.
    sent: Option<isize>,
    /// The pasteboard after this client last wrote received items to it.
    written: Option<isize>,
}

impl Book {
    /// The pasteboard at change count `count` holds a copy to read: not one
    /// already sent or written here, nor the one `waiting` in the slot.
    fn wants(&self, count: isize, waiting: Option<isize>) -> bool {
        Some(count) != self.sent && Some(count) != self.written && Some(count) != waiting
    }
}

#[derive(Default)]
struct State {
    /// A session's clipboard is on.
    active: bool,
    book: Book,
    /// A copy read, with its change count, not yet taken by the network thread.
    slot: Option<(isize, Vec<Item>)>,
    /// The network thread took a copy at its last poll. That poll sends the
    /// copy's first chunks after taking it, so they are out once the next
    /// poll begins.
    sending: bool,
    /// Received items not yet written.
    write: Option<Vec<Item>>,
}

impl State {
    /// The pasteboard at `count` is worth reading.
    fn should_read(&self, count: isize) -> bool {
        self.active && self.book.wants(count, self.slot.as_ref().map(|s| s.0))
    }

    /// A copy read at `count` waits for the network thread. False when the
    /// session's clipboard went off during the read, or the copy was dealt
    /// with meanwhile.
    fn put(&mut self, count: isize, items: Vec<Item>) -> bool {
        if !self.active || !self.book.wants(count, None) || items.is_empty() {
            return false;
        }
        self.slot = Some((count, items));
        true
    }

    /// The network thread takes the waiting copy: that change count is sent.
    fn take(&mut self) -> Option<Vec<Item>> {
        if !self.active {
            return None;
        }
        let (count, items) = self.slot.take()?;
        self.book.sent = Some(count);
        self.sending = true;
        Some(items)
    }

    /// A copy read here has not gone out yet.
    fn unsent(&self) -> bool {
        self.active && (self.slot.is_some() || self.sending)
    }

    /// Received items were written; the pasteboard is now at `count`. A
    /// copy still waiting is older than them: it is dropped.
    fn wrote(&mut self, count: isize) {
        self.book.written = Some(count);
        self.slot = None;
    }

    /// The session ended: work not done is dropped. A copy read but not
    /// taken is not marked sent, so the next session reads it again.
    fn deactivate(&mut self) {
        self.active = false;
        self.slot = None;
        self.sending = false;
        self.write = None;
    }
}

/// The state the main thread and the network thread share.
#[derive(Default)]
struct Shared {
    st: Mutex<State>,
    /// Signalled when a copy read has gone out, or the clipboard went off.
    out: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The network thread, at each poll: the copy waiting, if any.
    fn take_copy(&self) -> Option<Vec<Item>> {
        let mut st = self.lock();
        let went_out = std::mem::take(&mut st.sending);
        let items = st.take();
        drop(st);
        if went_out {
            self.out.notify_all();
        }
        items
    }

    fn deactivate(&self) {
        self.lock().deactivate();
        self.out.notify_all();
    }

    /// Waits until a copy read has gone out, `limit` at most. True when it
    /// has (or none was waiting).
    fn wait_out(&self, limit: Duration) -> bool {
        let st = self.lock();
        match self.out.wait_timeout_while(st, limit, |s| s.unsent()) {
            Ok((_, r)) => !r.timed_out(),
            Err(e) => !e.into_inner().1.timed_out(),
        }
    }
}

struct Board {
    shared: Shared,
    proxy: EventLoopProxy<UserEvent>,
    hook: bool,
}

static BOARD: OnceLock<Arc<Board>> = OnceLock::new();

/// Sets up the pasteboard backend. Called by the window client on the main
/// thread before any session starts; without it (the headless client, or
/// AppKit missing) the client has no system clipboard.
pub(super) fn install(proxy: EventLoopProxy<UserEvent>) {
    if MainThreadMarker::new().is_none()
        || AnyClass::get(c"NSPasteboard").is_none()
        || AnyClass::get(c"NSBitmapImageRep").is_none()
    {
        return;
    }
    let hook = std::env::var_os(HOOK_ENV).is_some_and(|v| !v.is_empty());
    let board = Arc::new(Board { shared: Shared::default(), proxy, hook });
    if BOARD.set(board.clone()).is_err() || !hook {
        return;
    }
    let _ = std::thread::Builder::new().name("pasteboard-test-hook".into()).spawn(move || loop {
        std::thread::sleep(HOOK_EVERY);
        let active = board.shared.lock().active;
        if active && board.proxy.send_event(UserEvent::Clip(Ask::Tick)).is_err() {
            break;
        }
    });
}

/// The backend, once [`install`] set it up.
pub(crate) fn installed() -> Option<Arc<dyn Backend>> {
    BOARD.get().map(|b| b.clone() as Arc<dyn Backend>)
}

/// The window gained focus: read a new copy. True when one now waits for
/// the network thread.
pub(super) fn focus_gained() -> bool {
    match (BOARD.get(), MainThreadMarker::new()) {
        (Some(b), Some(mtm)) => b.read(mtm),
        _ => false,
    }
}

/// A request posted to the main thread. True when a copy now waits for the
/// network thread.
pub(super) fn on_ask(ask: Ask, focused: bool) -> bool {
    let (Some(b), Some(mtm)) = (BOARD.get(), MainThreadMarker::new()) else { return false };
    match ask {
        Ask::Activated => (focused || b.hook) && b.read(mtm),
        Ask::Tick => b.hook && b.read(mtm),
        Ask::Write => {
            b.write(mtm);
            false
        }
    }
}

/// Holds the first input event after a read until the copy's first chunks
/// are out, [`INPUT_WAIT`] at most.
pub(super) fn wait_sent() {
    if let Some(b) = BOARD.get() {
        b.shared.wait_out(INPUT_WAIT);
    }
}

impl Board {
    fn ask(&self, ask: Ask) {
        let _ = self.proxy.send_event(UserEvent::Clip(ask));
    }

    /// Reads the pasteboard into the slot if it changed since this client
    /// last sent or wrote it. Main thread only.
    fn read(&self, _mtm: MainThreadMarker) -> bool {
        if !self.shared.lock().active {
            return false;
        }
        autoreleasepool(|_| {
            let Some(pb) = general() else { return false };
            let count = change_count(&pb);
            if !self.shared.lock().should_read(count) {
                return false;
            }
            let items = read_items(&pb);
            // Changed while being read: the next read takes the new copy.
            if items.is_empty() || change_count(&pb) != count {
                return false;
            }
            let what = self.hook.then(|| describe(&items));
            let put = self.shared.lock().put(count, items);
            if let (true, Some(what)) = (put, what) {
                let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
                log!("clipboard: test read {what} at {ms} ms");
            }
            put
        })
    }

    /// Writes the received items waiting, if any. Main thread only.
    fn write(&self, _mtm: MainThreadMarker) {
        let Some(items) = self.shared.lock().write.take() else { return };
        autoreleasepool(|_| {
            let Some(pb) = general() else { return };
            let (count, ok) = write_items(&pb, &items);
            self.shared.lock().wrote(count);
            if !ok {
                log!("clipboard: the Mac's clipboard did not take {}", describe(&items));
            }
        })
    }
}

impl Backend for Board {
    fn activate(&self) {
        self.shared.lock().active = true;
        self.ask(Ask::Activated);
    }

    fn take_copy(&self) -> Option<Vec<Item>> {
        self.shared.take_copy()
    }

    fn apply(&self, items: Vec<Item>) {
        let mut st = self.shared.lock();
        if !st.active {
            return;
        }
        st.write = Some(items);
        drop(st);
        self.ask(Ask::Write);
    }

    fn deactivate(&self) {
        self.shared.deactivate();
    }
}

// ---- pasteboard access (any pasteboard object, so tests use private ones) ----

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

fn general() -> Option<Retained<AnyObject>> {
    let cls = AnyClass::get(c"NSPasteboard")?;
    unsafe { msg_send![cls, generalPasteboard] }
}

fn change_count(pb: &AnyObject) -> isize {
    unsafe { msg_send![pb, changeCount] }
}

fn types(pb: &AnyObject) -> Vec<String> {
    let t: Option<Retained<NSArray<NSString>>> = unsafe { msg_send![pb, types] };
    t.map(|a| a.iter().map(|s| s.to_string()).collect()).unwrap_or_default()
}

fn data_for(pb: &AnyObject, ty: &str) -> Option<Retained<NSData>> {
    unsafe { msg_send![pb, dataForType: &*ns(ty)] }
}

/// Where the image of a copy comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Image {
    Png,
    Tiff,
}

/// The image to send for a pasteboard holding these types: PNG as is, else
/// TIFF made PNG. None for copied files, whose images are only icons.
fn image_source(types: &[String]) -> Option<Image> {
    let has = |t: &str| types.iter().any(|x| x == t);
    if T_FILES.iter().any(|t| has(t)) {
        None
    } else if has(T_PNG) {
        Some(Image::Png)
    } else if has(T_TIFF) {
        Some(Image::Tiff)
    } else {
        None
    }
}

/// Line ends as LF: CRLF and lone CR.
fn to_lf(s: String) -> String {
    if s.contains('\r') {
        s.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        s
    }
}

/// The copy's text, read as UTF-16 (a lone surrogate becomes U+FFFD).
fn read_text(pb: &AnyObject) -> Option<String> {
    let s: Option<Retained<NSString>> = unsafe { msg_send![pb, stringForType: &*ns(T_TEXT)] };
    let s = s?;
    let len: usize = unsafe { msg_send![&*s, length] };
    if len == 0 {
        return None;
    }
    // Each UTF-16 unit is at least one byte of UTF-8.
    if len > TEXT_CAP {
        log!("clipboard: not sent: text ({len} characters) is over the {} MiB limit", TEXT_CAP >> 20);
        return None;
    }
    let mut units = vec![0u16; len];
    let _: () = unsafe { msg_send![&*s, getCharacters: units.as_mut_ptr(), range: NSRange::new(0, len)] };
    Some(to_lf(String::from_utf16_lossy(&units)))
}

/// PNG bytes of the first image in a TIFF.
fn tiff_to_png(tiff: &NSData) -> Option<Vec<u8>> {
    let cls = AnyClass::get(c"NSBitmapImageRep")?;
    let rep: Option<Retained<AnyObject>> = unsafe { msg_send![cls, imageRepWithData: tiff] };
    let rep = rep?;
    let props = NSDictionary::<NSString, AnyObject>::new();
    let png: Option<Retained<NSData>> =
        unsafe { msg_send![&*rep, representationUsingType: PNG_FILE_TYPE, properties: &*props] };
    let png = png?.to_vec();
    (!png.is_empty()).then_some(png)
}

/// The items of the copy on the pasteboard: its text, and its image as PNG.
fn read_items(pb: &AnyObject) -> Vec<Item> {
    let mut items = Vec::new();
    if let Some(t) = read_text(pb) {
        items.push(Item::Text(t));
    }
    let png = match image_source(&types(pb)) {
        Some(Image::Png) => data_for(pb, T_PNG).map(|d| d.to_vec()),
        Some(Image::Tiff) => data_for(pb, T_TIFF).and_then(|d| tiff_to_png(&d)),
        None => None,
    };
    if let Some(p) = png.filter(|p| !p.is_empty()) {
        items.push(Item::Png(p));
    }
    items
}

/// Replaces the pasteboard's content with the items. Gives the change count
/// the write left (clearing bumps it, setting does not), and false when the
/// pasteboard refused an item.
fn write_items(pb: &AnyObject, items: &[Item]) -> (isize, bool) {
    let count: isize = unsafe { msg_send![pb, clearContents] };
    let mut ok = true;
    for item in items {
        let done: bool = match item {
            Item::Text(t) => unsafe { msg_send![pb, setString: &*ns(t), forType: &*ns(T_TEXT)] },
            Item::Png(p) => unsafe { msg_send![pb, setData: &*NSData::with_bytes(p), forType: &*ns(T_PNG)] },
        };
        ok &= done;
    }
    (count, ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const PNG_SIG: &[u8] = b"\x89PNG\r\n\x1a\n";

    /// Random text made here, with every kind of line end.
    fn random_text(n: usize) -> String {
        let mut x = SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1;
        let mut s = String::with_capacity(n + 16);
        for i in 0..n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            s.push((b'a' + (x % 26) as u8) as char);
            match i % 97 {
                10 => s.push_str("\r\n"),
                40 => s.push('\r'),
                70 => s.push('\n'),
                90 => s.push('\u{e9}'),
                _ => {}
            }
        }
        s
    }

    /// An uncompressed RGB TIFF, little-endian, one strip.
    fn tiff(w: u16, h: u16, rgb: &[u8]) -> Vec<u8> {
        let entries = 13u16;
        let bps = 8 + 2 + 12 * entries as u32 + 4;
        let (xres, yres) = (bps + 6, bps + 14);
        let pixels = yres + 8;
        let table: [(u16, u16, u32, u32); 13] = [
            (256, 3, 1, w as u32),
            (257, 3, 1, h as u32),
            (258, 3, 3, bps),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (273, 4, 1, pixels),
            (277, 3, 1, 3),
            (278, 3, 1, h as u32),
            (279, 4, 1, rgb.len() as u32),
            (282, 5, 1, xres),
            (283, 5, 1, yres),
            (284, 3, 1, 1),
            (296, 3, 1, 2),
        ];
        let mut v = b"II".to_vec();
        v.extend_from_slice(&42u16.to_le_bytes());
        v.extend_from_slice(&8u32.to_le_bytes());
        v.extend_from_slice(&entries.to_le_bytes());
        for (tag, ty, count, val) in table {
            v.extend_from_slice(&tag.to_le_bytes());
            v.extend_from_slice(&ty.to_le_bytes());
            v.extend_from_slice(&count.to_le_bytes());
            v.extend_from_slice(&val.to_le_bytes());
        }
        v.extend_from_slice(&0u32.to_le_bytes());
        for _ in 0..3 {
            v.extend_from_slice(&8u16.to_le_bytes());
        }
        for _ in 0..2 {
            v.extend_from_slice(&72u32.to_le_bytes());
            v.extend_from_slice(&1u32.to_le_bytes());
        }
        assert_eq!(v.len() as u32, pixels);
        v.extend_from_slice(rgb);
        v
    }

    /// 4x2, both rows white, black, red, gray (so a flip changes nothing).
    fn test_tiff() -> Vec<u8> {
        let row = [255, 255, 255, 0, 0, 0, 255, 0, 0, 128, 128, 128];
        tiff(4, 2, &[row, row].concat())
    }

    fn pixel(rep: &AnyObject, x: isize) -> [usize; 5] {
        let mut p = [0usize; 5];
        let _: () = unsafe { msg_send![rep, getPixel: p.as_mut_ptr(), atX: x, y: 0isize] };
        p
    }

    /// A pasteboard of its own, so tests never touch the user's copies.
    struct Private(Retained<AnyObject>);
    impl Private {
        fn new() -> Private {
            let cls = AnyClass::get(c"NSPasteboard").expect("NSPasteboard");
            let pb: Option<Retained<AnyObject>> = unsafe { msg_send![cls, pasteboardWithUniqueName] };
            Private(pb.expect("a private pasteboard"))
        }
    }
    impl Drop for Private {
        fn drop(&mut self) {
            let _: () = unsafe { msg_send![&*self.0, releaseGlobally] };
        }
    }

    #[test]
    fn a_copy_is_sent_once_and_what_was_written_is_never_sent_back() {
        let item = || vec![Item::Png(vec![1, 2, 3])];
        let mut st = State::default();
        // Off: nothing is read, nothing waits.
        assert!(!st.should_read(5));
        assert!(!st.put(5, item()));
        assert!(st.take().is_none());

        st.active = true;
        assert!(st.should_read(5));
        assert!(st.put(5, item()));
        assert!(st.unsent());
        // Waiting: not read again.
        assert!(!st.should_read(5));
        assert_eq!(st.take(), Some(item()));
        assert!(st.take().is_none());
        // Sent: not read again, a newer copy is.
        assert!(!st.should_read(5));
        assert!(st.should_read(6));

        // The session ends before the network thread takes a copy: the
        // next session reads it again.
        assert!(st.put(6, item()));
        st.deactivate();
        assert!(!st.unsent());
        assert!(st.take().is_none());
        assert!(!st.should_read(6));
        st.active = true;
        assert!(st.should_read(6));
        assert!(st.put(6, item()));
        assert_eq!(st.take(), Some(item()));
        assert_eq!(st.book, Book { sent: Some(6), written: None });

        // A write drops an older copy still waiting, and its own change
        // count is never read as a copy; the copy after it is.
        assert!(st.put(7, item()));
        st.write = Some(item());
        st.wrote(8);
        assert!(st.take().is_none());
        assert!(!st.should_read(8));
        assert!(st.should_read(9));
        // An empty read waits for nothing.
        assert!(!st.put(9, Vec::new()));
        assert!(st.should_read(9));
        // Off again: the received items not yet written are dropped.
        st.write = Some(item());
        st.deactivate();
        assert!(st.write.is_none());
    }

    #[test]
    fn the_first_input_after_a_read_waits_until_the_copy_is_out() {
        let sh = Shared::default();
        // Nothing read: no wait.
        assert!(sh.wait_out(Duration::from_secs(5)));
        {
            let mut st = sh.lock();
            st.active = true;
            assert!(st.put(1, vec![Item::Png(vec![1])]));
        }
        // Nobody takes it: the wait ends at its limit.
        let t0 = Instant::now();
        assert!(!sh.wait_out(INPUT_WAIT));
        assert!(t0.elapsed() >= INPUT_WAIT);
        // Taken: still not out until the next poll, which ends the wait.
        assert!(sh.take_copy().is_some());
        assert!(sh.lock().unsent());
        assert!(!sh.wait_out(Duration::from_millis(1)));
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(5));
                assert!(sh.take_copy().is_none());
            });
            assert!(sh.wait_out(Duration::from_secs(5)));
        });
        assert!(!sh.lock().unsent());
        // The session ends with a copy waiting: the wait ends too.
        assert!(sh.lock().put(2, vec![Item::Png(vec![2])]));
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(5));
                sh.deactivate();
            });
            assert!(sh.wait_out(Duration::from_secs(5)));
        });
    }

    #[test]
    fn copied_files_send_their_text_only_and_png_comes_before_tiff() {
        let t = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(image_source(&t(&[T_TEXT])), None);
        assert_eq!(image_source(&t(&[T_TIFF])), Some(Image::Tiff));
        assert_eq!(image_source(&t(&[T_TIFF, T_PNG])), Some(Image::Png));
        assert_eq!(image_source(&t(&[T_TEXT, T_PNG])), Some(Image::Png));
        for files in T_FILES {
            assert_eq!(image_source(&t(&[files, T_TEXT, T_TIFF, T_PNG])), None, "{files}");
        }
    }

    #[test]
    fn line_ends_become_lf() {
        assert_eq!(to_lf("a\r\nb\rc\nd\r\n\r".into()), "a\nb\nc\nd\n\n");
        let s = random_text(1000);
        let lf = to_lf(s.clone());
        assert!(!lf.contains('\r'));
        assert_eq!(lf.matches('\n').count(), s.matches('\n').count() + s.matches('\r').count() - s.matches("\r\n").count());
    }

    #[test]
    fn tiff_becomes_png_with_the_same_pixels() {
        autoreleasepool(|_| {
            let png = tiff_to_png(&NSData::with_bytes(&test_tiff())).expect("a PNG");
            assert!(png.starts_with(PNG_SIG));
            let cls = AnyClass::get(c"NSBitmapImageRep").unwrap();
            let rep: Option<Retained<AnyObject>> = unsafe { msg_send![cls, imageRepWithData: &*NSData::with_bytes(&png)] };
            let rep = rep.expect("the PNG loads");
            let w: isize = unsafe { msg_send![&*rep, pixelsWide] };
            let h: isize = unsafe { msg_send![&*rep, pixelsHigh] };
            assert_eq!((w, h), (4, 2));
            let (white, black, red) = (pixel(&rep, 0), pixel(&rep, 1), pixel(&rep, 2));
            assert!(white[..3].iter().all(|&c| c >= 245), "white came back as {:?}", &white[..3]);
            assert!(black[..3].iter().all(|&c| c <= 10), "black came back as {:?}", &black[..3]);
            assert!(red[0] > 200 && red[1] < 60 && red[2] < 60, "red came back as {:?}", &red[..3]);
            // Not a TIFF: no PNG, no panic.
            assert!(tiff_to_png(&NSData::with_bytes(b"not an image")).is_none());
        })
    }

    #[test]
    fn a_private_pasteboard_takes_and_gives_back_text_and_images() {
        autoreleasepool(|_| {
            let pb = Private::new();
            let pb = &*pb.0;
            let png = tiff_to_png(&NSData::with_bytes(&test_tiff())).expect("a PNG");
            let text = random_text(5000);
            let c0 = change_count(pb);

            // What a received copy writes, and what a read gives back.
            let (c1, ok) = write_items(pb, &[Item::Text(text.clone()), Item::Png(png.clone())]);
            assert!(ok);
            assert_ne!(c1, c0);
            assert_eq!(change_count(pb), c1, "setting items after clearing does not change the count");
            let t = types(pb);
            assert!(t.iter().any(|x| x == T_TEXT) && t.iter().any(|x| x == T_PNG), "{t:?}");
            assert!(read_items(pb) == vec![Item::Text(to_lf(text.clone())), Item::Png(png.clone())]);
            // Reading changes nothing.
            assert_eq!(change_count(pb), c1);

            // One item alone.
            let (c2, ok) = write_items(pb, &[Item::Png(png.clone())]);
            assert!(ok && c2 != c1);
            assert!(read_items(pb) == vec![Item::Png(png.clone())]);

            // A TIFF-only copy is sent as PNG.
            let _: isize = unsafe { msg_send![pb, clearContents] };
            let ok: bool = unsafe { msg_send![pb, setData: &*NSData::with_bytes(&test_tiff()), forType: &*ns(T_TIFF)] };
            assert!(ok);
            match read_items(pb).as_slice() {
                [Item::Png(p)] => assert!(p.starts_with(PNG_SIG)),
                other => panic!("a TIFF copy read as {other:?}"),
            }

            // A Finder-like copy: names and icons; only the names are sent.
            let _: isize = unsafe { msg_send![pb, clearContents] };
            let names = random_text(40);
            let ok: bool = unsafe { msg_send![pb, setString: &*ns("file:///private/tmp/hs-test"), forType: &*ns(T_FILES[0])] };
            assert!(ok);
            let ok: bool = unsafe { msg_send![pb, setString: &*ns(&names), forType: &*ns(T_TEXT)] };
            assert!(ok);
            let ok: bool = unsafe { msg_send![pb, setData: &*NSData::with_bytes(&png), forType: &*ns(T_PNG)] };
            assert!(ok);
            assert!(read_items(pb) == vec![Item::Text(to_lf(names))]);

            // Empty: nothing to send.
            let _: isize = unsafe { msg_send![pb, clearContents] };
            assert!(read_items(pb).is_empty());
            assert!(data_for(pb, T_PNG).is_none());
        })
    }
}
