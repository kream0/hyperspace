package io.github.kream0.hyperspace

import android.media.MediaCodec
import android.media.MediaFormat
import android.view.Surface
import java.nio.ByteBuffer

/**
 * One hardware decoder drawing straight onto a Surface.
 *
 * [start] and [release] run on the main thread. [queueFrame] runs on the library's
 * thread. One lock guards the codec, so a frame is never fed to a codec being released.
 * Codec errors never escape: the frame is refused (the library then asks the PC for a
 * keyframe) and [onBroken] is told, with the generation of the codec that failed.
 */
class VideoDecoder(private val onBroken: (generation: Int, reason: String) -> Unit) {
    private val lock = Any()

    // Guarded by lock.
    private var codec: MediaCodec? = null
    private var codecGeneration = 0

    /** True until a keyframe went in: frames that need an earlier picture are refused. */
    @Volatile
    var needKeyframe = true
        private set

    // Main thread only.
    private var drain: Thread? = null

    /** Grows by one at each [start]; a late error from an older codec is ignored by its number. */
    @Volatile
    var generation = 0
        private set

    val running: Boolean get() = synchronized(lock) { codec != null }

    /**
     * Creates and starts a decoder for [codecId] (1 H.264, 2 HEVC) at [width] x [height].
     * False when this phone cannot; the reason is in the app log.
     */
    fun start(surface: Surface, width: Int, height: Int, codecId: Int, fps: Int): Boolean {
        release()
        val mime = when (codecId) {
            2 -> MediaFormat.MIMETYPE_VIDEO_HEVC
            1 -> MediaFormat.MIMETYPE_VIDEO_AVC
            else -> {
                AppLog.note("unknown codec $codecId")
                return false
            }
        }
        if (width <= 0 || height <= 0 || !surface.isValid) return false
        val gen = generation + 1
        generation = gen

        val c = try {
            MediaCodec.createDecoderByType(mime)
        } catch (e: Exception) {
            AppLog.note("no decoder for $mime: ${e.javaClass.simpleName}")
            return false
        }
        val name = try {
            c.name
        } catch (e: Exception) {
            "?"
        }

        var configured = tryConfigure(c, lowLatencyFormat(mime, width, height, fps, name), surface)
        if (!configured) {
            AppLog.note("decoder $name refused the low-latency settings, trying plain ones")
            try {
                c.reset()
            } catch (e: Exception) {
                // reset() only fails on a released codec; configure below then fails too.
            }
            configured = tryConfigure(c, plainFormat(mime, width, height), surface)
        }
        if (!configured) {
            AppLog.note("decoder $name cannot be configured for ${width}x$height")
            releaseQuietly(c)
            return false
        }
        try {
            c.start()
        } catch (e: Exception) {
            AppLog.note("decoder $name did not start: ${e.javaClass.simpleName}")
            releaseQuietly(c)
            return false
        }

        synchronized(lock) {
            codec = c
            codecGeneration = gen
            needKeyframe = true
        }
        val t = Thread({ drainLoop(c, gen) }, "hs-video-out")
        t.isDaemon = true
        drain = t
        t.start()
        AppLog.note("decoder $name ${width}x$height")
        return true
    }

    /**
     * Feeds one Annex-B picture. False when it was not taken (no decoder, waiting for a
     * keyframe, no free buffer, or a codec error): the library then asks for a keyframe.
     */
    fun queueFrame(data: ByteBuffer, size: Int, keyframe: Boolean, tsUs: Long): Boolean {
        synchronized(lock) {
            val c = codec ?: return false
            if (needKeyframe && !keyframe) return false
            if (size <= 0 || size > data.capacity()) return false
            try {
                val index = c.dequeueInputBuffer(INPUT_WAIT_US)
                if (index < 0) {
                    needKeyframe = true
                    return false
                }
                val buf = c.getInputBuffer(index)
                if (buf == null || buf.capacity() < size) {
                    c.queueInputBuffer(index, 0, 0, tsUs, 0)
                    needKeyframe = true
                    AppLog.note("a picture of $size bytes is larger than the decoder buffer")
                    return false
                }
                val src = data.duplicate()
                src.clear()
                src.limit(size)
                buf.clear()
                buf.put(src)
                c.queueInputBuffer(index, 0, size, tsUs, if (keyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
                if (keyframe) needKeyframe = false
                return true
            } catch (e: Exception) {
                needKeyframe = true
                onBroken(codecGeneration, "input: ${e.javaClass.simpleName}")
                return false
            }
        }
    }

    /** Stops and frees the decoder. Safe to call at any time, more than once. */
    fun release() {
        val c: MediaCodec?
        synchronized(lock) {
            c = codec
            codec = null
            needKeyframe = true
        }
        val t = drain
        drain = null
        if (t != null && t !== Thread.currentThread()) {
            try {
                t.join(DRAIN_JOIN_MS)
            } catch (e: InterruptedException) {
                Thread.currentThread().interrupt()
            }
        }
        if (c != null) releaseQuietly(c)
    }

    private fun drainLoop(c: MediaCodec, gen: Int) {
        val info = MediaCodec.BufferInfo()
        while (true) {
            synchronized(lock) { if (codec !== c) return }
            try {
                val index = c.dequeueOutputBuffer(info, OUTPUT_WAIT_US)
                if (index >= 0) {
                    c.releaseOutputBuffer(index, true)
                } else if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                    val f = c.outputFormat
                    val w = if (f.containsKey(MediaFormat.KEY_WIDTH)) f.getInteger(MediaFormat.KEY_WIDTH) else 0
                    val h = if (f.containsKey(MediaFormat.KEY_HEIGHT)) f.getInteger(MediaFormat.KEY_HEIGHT) else 0
                    AppLog.note("decoder output ${w}x$h")
                }
            } catch (e: Exception) {
                val mine = synchronized(lock) { codec === c }
                if (mine) {
                    synchronized(lock) { needKeyframe = true }
                    onBroken(gen, "output: ${e.javaClass.simpleName}")
                }
                return
            }
        }
    }

    private fun tryConfigure(c: MediaCodec, format: MediaFormat, surface: Surface): Boolean = try {
        c.configure(format, surface, null, 0)
        true
    } catch (e: Exception) {
        false
    }

    private fun plainFormat(mime: String, width: Int, height: Int): MediaFormat {
        val f = MediaFormat.createVideoFormat(mime, width, height)
        f.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, maxInputSize(width, height))
        return f
    }

    private fun lowLatencyFormat(mime: String, width: Int, height: Int, fps: Int, name: String): MediaFormat {
        val f = plainFormat(mime, width, height)
        try {
            f.setInteger(MediaFormat.KEY_FRAME_RATE, if (fps > 0) fps else 60)
        } catch (e: Exception) {
            // Optional hint.
        }
        try {
            // MediaFormat.KEY_LOW_LATENCY, spelled out: the constant is newer than minSdk.
            f.setInteger("low-latency", 1)
        } catch (e: Exception) {
            // Optional hint.
        }
        try {
            f.setInteger(MediaFormat.KEY_PRIORITY, 0)
        } catch (e: Exception) {
            // Optional hint.
        }
        try {
            f.setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
        } catch (e: Exception) {
            // Optional hint.
        }
        if (name.startsWith("c2.qti", ignoreCase = true) || name.startsWith("OMX.qcom", ignoreCase = true)) {
            try {
                f.setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
            } catch (e: Exception) {
                // Optional hint.
            }
        }
        return f
    }

    private fun maxInputSize(width: Int, height: Int): Int =
        maxOf(width.toLong() * height, MIN_INPUT_SIZE.toLong()).coerceAtMost(MAX_INPUT_SIZE.toLong()).toInt()

    private fun releaseQuietly(c: MediaCodec) {
        try {
            c.stop()
        } catch (e: Exception) {
            // Not started, or already broken.
        }
        try {
            c.release()
        } catch (e: Exception) {
            // Already released.
        }
    }

    private companion object {
        // A missed buffer drops the picture and waits for a keyframe (a visible freeze),
        // so this waits longer than one 60 fps frame before giving up.
        const val INPUT_WAIT_US = 25_000L
        const val OUTPUT_WAIT_US = 10_000L
        const val DRAIN_JOIN_MS = 500L
        const val MIN_INPUT_SIZE = 1 shl 20
        const val MAX_INPUT_SIZE = 16 shl 20
    }
}
