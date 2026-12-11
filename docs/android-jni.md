# hyperspace Android client: the contract between the Rust library and the Kotlin app

The Android client has two halves:
- the Rust library: `crates/android/`, built by `scripts/build-android.sh` (plus a small Android-only TLS branch in `crates/bridge`);
- the Kotlin app: everything under `android/`.
This file is the only interface between them. A change here is a change on both sides.

## Identity
- Android package and applicationId: `io.github.kream0.hyperspace`
- Native library: `libhyperspace_android.so`, loaded with `System.loadLibrary("hyperspace_android")`
- ABI: `arm64-v8a` only. minSdk 29, targetSdk 35, compileSdk 35.
- The .so is copied to `android/app/src/main/jniLibs/arm64-v8a/` by `scripts/build-android.sh` (that folder is git-ignored).
- The .so must be linked with 16 KB page alignment (`-Wl,-z,max-page-size=16384`): recent Android phones use 16 KB pages.

## Kotlin declarations (exact; the Rust side exports the matching JNI symbols)

```kotlin
package io.github.kream0.hyperspace

import java.nio.ByteBuffer

object Native {
    init { System.loadLibrary("hyperspace_android") }

    /** The library's version, e.g. "0.5.0". */
    @JvmStatic external fun version(): String

    /** True when a pairing is saved in configDir. */
    @JvmStatic external fun pairingSaved(configDir: String): Boolean

    /**
     * Check the pairing string (hs1.…) and save it in configDir, in the same
     * file format as the desktop client. Returns "" when saved, otherwise a short
     * error sentence in English. The string itself is never logged or echoed.
     */
    @JvmStatic external fun savePairing(configDir: String, pairing: String): String

    /** Delete the saved pairing (and anything remembered with it). */
    @JvmStatic external fun forgetPairing(configDir: String)

    /**
     * Start connecting with the pairing saved in configDir: the direct addresses,
     * the address lookup, and the relay named in the pairing if any, exactly as
     * the desktop client does. Returns at once with a handle (never 0). All that
     * happens next is told to the listener, from a native thread (except in the
     * two start failures: see Notes).
     * fps 0 = default (60). bitrateKbps 0 = the host's default.
     */
    @JvmStatic external fun start(configDir: String, fps: Int, bitrateKbps: Int, listener: Listener): Long

    /**
     * Ask the session to end (says goodbye to the host). Returns at once;
     * onState(ENDED, …) follows. Safe to call twice or with a handle that ended.
     */
    @JvmStatic external fun stop(handle: Long)

    // Input. All are no-ops on a handle that is unknown, ended or not connected yet.
    /** Absolute pointer position, 0..65535 on each axis over the PC's screen. */
    @JvmStatic external fun mouseAbs(handle: Long, x: Int, y: Int)
    /** Relative motion in PC pixels. */
    @JvmStatic external fun mouseRel(handle: Long, dx: Int, dy: Int)
    /** 0 left, 1 right, 2 middle, 3 back, 4 forward. */
    @JvmStatic external fun button(handle: Long, button: Int, down: Boolean)
    /** Windows wheel units: 120 = one notch. dy > 0 scrolls up, dx > 0 scrolls right. */
    @JvmStatic external fun wheel(handle: Long, dx: Int, dy: Int)
    /** PC "set 1" scancode; extended keys have bit 0x100 set. */
    @JvmStatic external fun key(handle: Long, scancode: Int, down: Boolean)
}

/** Called from a native thread, never the main thread (except in the two start failures: see Notes). Must not throw. */
interface Listener {
    /**
     * state: 1 CONNECTING, 2 CONNECTED, 3 RECONNECTING, 4 ENDED.
     * detail: a short English sentence for the screen (for ENDED, why it ended).
     * After ENDED nothing else is called for this handle.
     */
    fun onState(state: Int, detail: String)

    /**
     * A session started (the first one, and each one after a reconnect):
     * (re)create the decoder. codec: 1 = H.264, 2 = HEVC. width/height: the PC's
     * screen in pixels. Always called before the first onVideoFrame of a session.
     */
    fun onSession(width: Int, height: Int, codec: Int, fps: Int, relayed: Boolean)

    /**
     * One encoded picture, Annex-B (start codes), `size` bytes at the start of
     * `data` (a direct buffer, valid only during this call: copy it out).
     * A keyframe carries its parameter sets (VPS/SPS/PPS or SPS/PPS) in front.
     * Return false when it cannot be decoded and a keyframe is needed.
     */
    fun onVideoFrame(data: ByteBuffer, size: Int, keyframe: Boolean, tsUs: Long): Boolean

    /**
     * The PC's pointer image: RGBA8, straight alpha, rows top-down,
     * width*height*4 bytes in `rgba` (direct buffer, valid only during this call).
     */
    fun onCursorShape(width: Int, height: Int, hotX: Int, hotY: Int, rgba: ByteBuffer)

    fun onCursorVisible(visible: Boolean)

    /**
     * true: a window on the PC refuses the remote mouse and keyboard (show a
     * notice). false: take the notice down, without saying anything.
     */
    fun onInputBlocked(blocked: Boolean)

    /** One line of statistics, about once a second. */
    fun onStats(line: String)

    /** One log line (what the desktop client prints on its console). */
    fun onLog(line: String)
}
```

JNI symbol names are therefore `Java_io_github_kream0_hyperspace_Native_version`, `…_pairingSaved`, `…_savePairing`, `…_forgetPairing`, `…_start`, `…_stop`, `…_mouseAbs`, `…_mouseRel`, `…_button`, `…_wheel`, `…_key`. Listener method signatures: `onState(ILjava/lang/String;)V`, `onSession(IIIIZ)V`, `onVideoFrame(Ljava/nio/ByteBuffer;IZJ)Z`, `onCursorShape(IIIILjava/nio/ByteBuffer;)V`, `onCursorVisible(Z)V`, `onInputBlocked(Z)V`, `onStats(Ljava/lang/String;)V`, `onLog(Ljava/lang/String;)V`.

## Notes
- Callbacks can arrive before `start` returns: the connection thread starts at once. Tie them to the listener object, a new one for each `start`, not to the handle.
- To connect again, call `stop` and wait for `onState(ENDED, …)` before the next `start`.
- `onLog` is called on the library's log thread, while the other callbacks may be running: it must only queue the line (for example, post it to the main thread) and return.
- `onVideoFrame` returns false when the frame cannot be decoded and a keyframe is needed. The library asks the PC for a keyframe at most twice a second: a false within 500 ms of the last one passed on is dropped. A listener that throws in `onVideoFrame` counts as false.
- The two start failures: when the listener cannot be held for later, or the connection thread cannot be made, `start` calls the listener on the caller's thread, `onState(CONNECTING, …)` then `onState(ENDED, …)`, before it returns.
- One failure is silent: if the connection thread cannot attach to the Java VM, no listener method can be called, not even ENDED. The reason goes to logcat (tag `hyperspace`) and the handle is dropped (`stop` and the input calls ignore it). An app that hears no `onState` at all after `start` can treat the run as ended after a timeout of its choosing.
- The detail of ENDED is a fixed sentence: it never names an address or the relay. The full error goes to `onLog` and logcat.
- Once `start` has been called at least once, a panic in the library writes its message and place to logcat (tag `hyperspace`) before the app stops.

## Rules for both sides
- The repo is PUBLIC. No IP address, no host name, no pairing string, no key, no password, no person's name in any file. The signing key lives outside the repo; the Gradle build reads its location from the file named by the environment variable `HYPERSPACE_KEYSTORE_PROPERTIES` (keys: storeFile, storePassword, keyAlias, keyPassword) and builds an unsigned release when the variable is not set.
- The pairing string is like an SSH private key: never logged, never shown back on screen after it is typed, never in a crash report. The app keeps it only in its private files dir (`context.filesDir/hyperspace`), which is `configDir`. `android:allowBackup="false"`.
- Nothing Android-specific may change what the Mac, Windows or Linux builds compile or do.
- Clipboard sharing is OFF in this first version (that is 0.7.0).
- No emoji in the user interface. English strings by default, French in `values-fr`.
- The app's version name is `0.6.0-beta1`, version code 1 (set in Gradle only; the Rust workspace version is not changed).
