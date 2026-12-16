// The calls into AVAudioEngine that can raise an Objective-C exception (an
// input or a format the engine refuses). The client's release build aborts
// on any unwinding, so an exception reaching its Rust code would end it:
// these catch it here and hand back what it said, as an error.
//
// Built without ARC (see build.rs). Every object handed back, returned or
// through `why`, is +1: the caller owns it and releases it.

#import <AVFAudio/AVFAudio.h>

// What `raised` says, +1.
static NSString *said(id raised) {
    if ([raised isKindOfClass:[NSException class]]) {
        NSException *e = raised;
        return [[NSString alloc] initWithFormat:@"%@: %@", e.name, e.reason];
    }
    return [[NSString alloc] initWithFormat:@"an exception: %@", raised];
}

// The format of the engine's input (+1), or nil with `why` set.
AVAudioFormat *hs_mic_input_format(AVAudioEngine *engine, NSString **why) {
    @try {
        return [[engine.inputNode outputFormatForBus:0] retain];
    } @catch (id raised) {
        *why = said(raised);
        return nil;
    }
}

// Installs `tap` on the input's bus 0, in `format`, and starts the engine.
// nil once it runs; else why not (+1), with the tap removed.
NSString *hs_mic_tap_start(AVAudioEngine *engine, AVAudioFormat *format, AVAudioFrameCount frames,
                           AVAudioNodeTapBlock tap) {
    AVAudioInputNode *input = nil;
    NSString *why = nil;
    @try {
        input = engine.inputNode;
        [input installTapOnBus:0 bufferSize:frames format:format block:tap];
        [engine prepare];
        NSError *error = nil;
        if ([engine startAndReturnError:&error]) {
            return nil;
        }
        why = error ? [error.localizedDescription copy] : [@"the engine did not start" copy];
    } @catch (id raised) {
        why = said(raised);
    }
    @try {
        [input removeTapOnBus:0];
    } @catch (...) {
    }
    return why;
}

// Removes the tap from the input's bus 0 and stops the engine: the capture
// ends. Right after the input changed, either can raise; it ends anyway.
void hs_mic_tap_stop(AVAudioEngine *engine) {
    @try {
        [engine.inputNode removeTapOnBus:0];
    } @catch (...) {
    }
    @try {
        [engine stop];
    } @catch (...) {
    }
}
