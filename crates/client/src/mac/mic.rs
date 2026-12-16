//! The Mac's microphone: macOS's permission, and the default input captured
//! with AVAudioEngine while the menu's switch is on.
//!
//! Nothing here asks, opens an audio device or runs before the switch is
//! first turned on. The permission is the terminal's that started the
//! client: macOS asks once, then remembers (System Settings > Privacy &
//! Security > Microphone). The samples go straight to the sender thread
//! (see `crate::mic`), never to a file or the log.

use std::ptr::NonNull;
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::time::Instant;

use super::UserEvent;
use crate::mic::{rate_of, Downmix, Msg};
use block2::RcBlock;
use objc2::msg_send;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2_avf_audio::{AVAudioCommonFormat, AVAudioEngine, AVAudioPCMBuffer, AVAudioTime};
use objc2_foundation::NSString;
use winit::event_loop::EventLoopProxy;

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    /// The media type of sound, for AVCaptureDevice.
    static AVMediaTypeAudio: &'static NSString;
}

/// AVAuthorizationStatus: the person has not answered yet.
const NOT_DETERMINED: isize = 0;
/// AVAuthorizationStatus: the microphone may be used.
const AUTHORIZED: isize = 3;

/// What macOS says of the microphone.
pub enum Access {
    Granted,
    /// Never asked: asking shows macOS's dialog.
    Undecided,
    /// Refused, or not allowed by the Mac's administrator.
    Refused,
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
unsafe fn take(buf: &AVAudioPCMBuffer, id: u64, mix: &Mutex<Downmix>, to: &Sender<Msg>) {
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
    let _ = to.send(Msg::Chunk { capture: id, rate, samples: mono });
}

/// The default input, captured while this lives: its buffers go to the
/// sender thread as capture `id`, between a Begin and an End.
pub struct Capture {
    engine: Retained<AVAudioEngine>,
    /// Ours until the tap is removed.
    _tap: TapBlock,
    tx: Sender<Msg>,
    id: u64,
    pub started: Instant,
}

impl Capture {
    pub fn start(tx: Sender<Msg>, id: u64) -> Result<Capture, String> {
        if !has_input() {
            return Err("this Mac has no microphone".into());
        }
        autoreleasepool(|_| unsafe { Capture::open(tx, id) })
    }

    unsafe fn open(tx: Sender<Msg>, id: u64) -> Result<Capture, String> {
        let engine = AVAudioEngine::new();
        let input = engine.inputNode();
        let format = input.outputFormatForBus(0);
        let (channels, rate) = (format.channelCount(), format.sampleRate());
        // A tap in a format the input cannot give raises an exception, which
        // would end the client: only the input's own format, checked first.
        if channels == 0 || rate_of(rate).is_none() || format.commonFormat() != AVAudioCommonFormat::PCMFormatFloat32 {
            return Err(format!("the microphone gives a format it cannot use ({channels} channels at {rate:.0} Hz)"));
        }
        let _ = tx.send(Msg::Begin(id));
        let to = tx.clone();
        let mix = Mutex::new(Downmix::default());
        let tap: TapBlock = RcBlock::new(move |buf: NonNull<AVAudioPCMBuffer>, _when: NonNull<AVAudioTime>| unsafe {
            take(buf.as_ref(), id, &mix, &to);
        });
        input.installTapOnBus_bufferSize_format_block(0, TAP_FRAMES, Some(&*format), RcBlock::as_ptr(&tap));
        engine.prepare();
        if let Err(e) = engine.startAndReturnError() {
            input.removeTapOnBus(0);
            let _ = tx.send(Msg::End(id));
            return Err(e.localizedDescription().to_string());
        }
        Ok(Capture { engine, _tap: tap, tx, id, started: Instant::now() })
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
            self.engine.inputNode().removeTapOnBus(0);
            self.engine.stop();
        });
        let _ = self.tx.send(Msg::End(self.id));
    }
}
