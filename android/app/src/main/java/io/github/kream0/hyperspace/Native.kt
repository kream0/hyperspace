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
     * happens next is told to the listener, from a native thread.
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

/** Called from a native thread, never the main thread. Must not throw. */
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
