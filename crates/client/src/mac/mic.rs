//! The Mac's microphone: macOS's permission, and the default input captured
//! with AVAudioEngine while the menu's switch is on.
//!
//! Nothing here asks, opens an audio device or runs before the switch is
//! first turned on. The permission is the terminal's that started the
//! client: macOS asks once, then remembers (System Settings > Privacy &
//! Security > Microphone). The samples go straight to the sender thread
//! (see `crate::mic`), never to a file or the log.

use std::ptr::{null_mut, NonNull};
use std::sync::mpsc::SyncSender;
use std::sync::Mutex;

use super::UserEvent;
use crate::mic::{rate_of, Downmix, Msg};
use block2::RcBlock;
use objc2::msg_send;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool, ProtocolObject};
use objc2_avf_audio::{
    AVAudioCommonFormat, AVAudioEngine, AVAudioEngineConfigurationChangeNotification, AVAudioFormat,
    AVAudioNodeTapBlock, AVAudioPCMBuffer, AVAudioTime,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol, NSString};
use winit::event_loop::EventLoopProxy;

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    /// The media type of sound, for AVCaptureDevice.
    static AVMediaTypeAudio: &'static NSString;
}

// In tap.m (built by build.rs): the calls into AVAudioEngine that can raise
// an Objective-C exception. It is caught there; here it would end the client,
// whose release build aborts on any unwinding. Every object they hand back is
// the caller's to release.
extern "C" {
    /// The format of the engine's input; null with `why` set.
    fn hs_mic_input_format(engine: &AVAudioEngine, why: *mut *mut NSString) -> *mut AVAudioFormat;
    /// Installs `tap` on the input's bus 0 in `format` and starts the engine:
    /// null once it runs, else why not (the tap removed).
    fn hs_mic_tap_start(
        engine: &AVAudioEngine,
        format: &AVAudioFormat,
        frames: u32,
        tap: AVAudioNodeTapBlock,
    ) -> *mut NSString;
    /// Removes the tap from the input's bus 0 and stops the engine.
    fn hs_mic_tap_stop(engine: &AVAudioEngine);
}

/// AVAuthorizationStatus: the person has not answered yet.
const NOT_DETERMINED: isize = 0;
/// AVAuthorizationStatus: a rule of the Mac's administrator forbids it.
const RESTRICTED: isize = 1;
/// AVAuthorizationStatus: the microphone may be used.
const AUTHORIZED: isize = 3;

/// What macOS says of the microphone.
pub enum Access {
    Granted,
    /// Never asked: asking shows macOS's dialog.
    Undecided,
    /// Refused in macOS's dialog or in System Settings.
    Refused,
    /// Forbidden on this Mac by its administrator: no setting of the
    /// person's changes it.
    Restricted,
    /// AVFoundation is not there to ask.
    Unavailable,
}

fn capture_device() -> Option<&'static AnyClass> {
    AnyClass::get(c"AVCaptureDevice")
}

pub fn access() -> Access {
    let Some(cls) = capture_device() else { return Access::Unavailable };
    let status: isize = unsafe { msg_send![cls, authorizationStatusForMediaType: AVMediaTypeAudio] };
    match status {
        AUTHORIZED => Access::Granted,
        NOT_DETERMINED => Access::Undecided,
        RESTRICTED => Access::Restricted,
        _ => Access::Refused,
    }
}

/// Shows macOS's dialog. The answer comes back as `UserEvent::MicAccess`,
/// whatever thread macOS gives it on.
pub fn ask(proxy: EventLoopProxy<UserEvent>) {
    let Some(cls) = capture_device() else {
        let _ = proxy.send_event(UserEvent::MicAccess(false));
        return;
    };
    let answer = RcBlock::new(move |granted: Bool| {
        let _ = proxy.send_event(UserEvent::MicAccess(granted.as_bool()));
    });
    // macOS copies the block: ours can go once the call returns.
    let _: () = unsafe { msg_send![cls, requestAccessForMediaType: AVMediaTypeAudio, completionHandler: &*answer] };
}

/// Whether the Mac has a microphone to capture: the default input.
fn has_input() -> bool {
    let Some(cls) = capture_device() else { return false };
    autoreleasepool(|_| {
        let device: Option<Retained<AnyObject>> =
            unsafe { msg_send![cls, defaultDeviceWithMediaType: AVMediaTypeAudio] };
        device.is_some()
    })
}

/// The buffers asked of the tap: 100 ms at 48 kHz. macOS may give other
/// sizes; the sender takes any.
const TAP_FRAMES: u32 = 4_800;

type TapBlock = RcBlock<dyn Fn(NonNull<AVAudioPCMBuffer>, NonNull<AVAudioTime>)>;

/// One buffer from the tap, made mono by `mix` and sent as capture `id`.
/// Called on a thread of AVAudioEngine's: it must not panic (nothing would
/// catch it).
///
/// # Safety
///
/// `buf` is the buffer the tap was handed, valid for the call.
unsafe fn take(buf: &AVAudioPCMBuffer, id: u64, mix: &Mutex<Downmix>, to: &SyncSender<Msg>) {
    let (frames, stride, data) = (buf.frameLength() as usize, buf.stride(), buf.floatChannelData());
    if frames == 0 || stride == 0 || data.is_null() {
        return;
    }
    let (channels, rate) = autoreleasepool(|_| {
        let format = buf.format();
        (format.channelCount() as usize, format.sampleRate())
    });
    // Each channel's samples: `frames` of them, `stride` apart (one buffer
    // for all channels when interleaved, one each otherwise).
    let span = (frames - 1) * stride + 1;
    let slices: Vec<&[f32]> =
        (0..channels).map(|c| std::slice::from_raw_parts((*data.add(c)).as_ptr().cast_const(), span)).collect();
    let mut mono = Vec::with_capacity(frames);
    let Ok(mut mix) = mix.lock() else { return };
    mix.mix(&slices, stride, frames, rate, &mut mono);
    // Dropped when the sender is behind: never a wait on this thread.
    let _ = to.try_send(Msg::Chunk { capture: id, rate, samples: mono });
}

/// The default input, captured while this lives: its buffers go to the
/// sender thread as capture `id`, between a Begin and an End.
pub struct Capture {
    engine: Retained<AVAudioEngine>,
    /// Ours until the tap is removed.
    _tap: TapBlock,
    /// Told of the engine's input changes until removed.
    observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    tx: SyncSender<Msg>,
    id: u64,
}

impl Capture {
    /// Starts capture `id`. When the Mac's input changes, AVAudioEngine stops
    /// it and `UserEvent::MicChanged(id)` comes through `proxy`.
    pub fn start(tx: SyncSender<Msg>, id: u64, proxy: EventLoopProxy<UserEvent>) -> Result<Capture, String> {
        if !has_input() {
            return Err("this Mac has no microphone".into());
        }
        autoreleasepool(|_| unsafe { Capture::open(tx, id, proxy) })
    }

    unsafe fn open(tx: SyncSender<Msg>, id: u64, proxy: EventLoopProxy<UserEvent>) -> Result<Capture, String> {
        let engine = AVAudioEngine::new();
        let mut why = null_mut();
        let Some(format) = Retained::from_raw(hs_mic_input_format(&engine, &mut why)) else {
            return Err(Retained::from_raw(why).map_or("the microphone has no format".into(), |why| why.to_string()));
        };
        let (channels, rate) = (format.channelCount(), format.sampleRate());
        // The tap is put in the input's own format, which the sender must
        // take: float samples at a rate it knows.
        if channels == 0 || rate_of(rate).is_none() || format.commonFormat() != AVAudioCommonFormat::PCMFormatFloat32 {
            return Err(format!("the microphone gives a format it cannot use ({channels} channels at {rate:.0} Hz)"));
        }
        let _ = tx.send(Msg::Begin(id));
        let to = tx.clone();
        let mix = Mutex::new(Downmix::default());
        let tap: TapBlock = RcBlock::new(move |buf: NonNull<AVAudioPCMBuffer>, _when: NonNull<AVAudioTime>| unsafe {
            take(buf.as_ref(), id, &mix, &to);
        });
        if let Some(why) = Retained::from_raw(hs_mic_tap_start(&engine, &format, TAP_FRAMES, RcBlock::as_ptr(&tap))) {
            let _ = tx.send(Msg::End(id));
            return Err(why.to_string());
        }
        // Posted on a queue of AVAudioEngine's, which must not drop the
        // engine: only a word to the event loop from there. Its block is
        // copied by the notification center.
        let changed = RcBlock::new(move |_: NonNull<NSNotification>| {
            let _ = proxy.send_event(UserEvent::MicChanged(id));
        });
        let ours: &AnyObject = &engine;
        let observer = NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(AVAudioEngineConfigurationChangeNotification),
            Some(ours),
            None,
            &changed,
        );
        Ok(Capture { engine, _tap: tap, observer, tx, id })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Still capturing: AVAudioEngine stops by itself when the input
    /// changes (another device, another rate).
    pub fn running(&self) -> bool {
        unsafe { self.engine.isRunning() }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        autoreleasepool(|_| unsafe {
            let observer: &AnyObject = (*self.observer).as_ref();
            NSNotificationCenter::defaultCenter().removeObserver(observer);
            hs_mic_tap_stop(&self.engine);
        });
        let _ = self.tx.send(Msg::End(self.id));
    }
}
