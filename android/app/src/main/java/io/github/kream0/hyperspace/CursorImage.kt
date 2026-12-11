package io.github.kream0.hyperspace

import java.nio.ByteBuffer

/** The PC's pointer image, ready for Bitmap.createBitmap(colors, w, h, ARGB_8888). */
class CursorImage(val width: Int, val height: Int, val hotX: Int, val hotY: Int, val argb: IntArray) {
    companion object {
        const val MAX_SIDE = 256

        /** Copies the RGBA bytes out of [rgba] (valid only during the callback) and converts them. */
        fun from(width: Int, height: Int, hotX: Int, hotY: Int, rgba: ByteBuffer): CursorImage? {
            if (width !in 1..MAX_SIDE || height !in 1..MAX_SIDE) return null
            val n = width * height * 4
            if (rgba.capacity() < n) return null
            val bytes = ByteArray(n)
            val view = rgba.duplicate()
            view.clear()
            view.get(bytes)
            val argb = rgbaToArgb(bytes, width, height) ?: return null
            return CursorImage(width, height, hotX.coerceIn(0, width - 1), hotY.coerceIn(0, height - 1), argb)
        }

        /**
         * RGBA8 with straight alpha, rows top-down, to ARGB ints (also straight alpha, which
         * is what Bitmap.createBitmap(int[], ...) expects). Null when the sizes are wrong.
         */
        fun rgbaToArgb(rgba: ByteArray, width: Int, height: Int): IntArray? {
            if (width !in 1..MAX_SIDE || height !in 1..MAX_SIDE) return null
            val count = width * height
            if (rgba.size < count * 4) return null
            val out = IntArray(count)
            for (i in 0 until count) {
                val r = rgba[i * 4].toInt() and 0xFF
                val g = rgba[i * 4 + 1].toInt() and 0xFF
                val b = rgba[i * 4 + 2].toInt() and 0xFF
                val a = rgba[i * 4 + 3].toInt() and 0xFF
                out[i] = (a shl 24) or (r shl 16) or (g shl 8) or b
            }
            return out
        }
    }
}
