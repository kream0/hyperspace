package io.github.kream0.hyperspace

import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Where the PC's picture sits in the view: fitted with its own aspect ratio, centred,
 * then zoomed (1x to 4x) and panned. All lengths are view pixels unless named "pc".
 */
class ViewTransform {
    var viewW = 0f
        private set
    var viewH = 0f
        private set
    var srcW = 0
        private set
    var srcH = 0
        private set
    var zoom = 1f
        private set
    var left = 0f
        private set
    var top = 0f
        private set

    val ready: Boolean get() = viewW > 0f && viewH > 0f && srcW > 0 && srcH > 0

    /** View pixels per PC pixel at zoom 1. */
    val baseScale: Float get() = if (ready) min(viewW / srcW, viewH / srcH) else 0f

    /** View pixels per PC pixel now. */
    val scale: Float get() = baseScale * zoom

    val width: Float get() = srcW * scale
    val height: Float get() = srcH * scale

    fun setView(w: Float, h: Float) {
        if (w == viewW && h == viewH) return
        viewW = w
        viewH = h
        clamp()
    }

    fun setSource(w: Int, h: Int) {
        if (w == srcW && h == srcH) return
        srcW = w
        srcH = h
        zoom = 1f
        clamp()
    }

    /** Back to the whole picture. */
    fun reset() {
        zoom = 1f
        clamp()
    }

    /** Zoom by [factor] keeping the picture point under (fx, fy) where it is. */
    fun zoomBy(factor: Float, fx: Float, fy: Float) {
        if (!ready || factor.isNaN() || factor <= 0f) return
        val pcX = viewToPcX(fx)
        val pcY = viewToPcY(fy)
        zoom = (zoom * factor).coerceIn(MIN_ZOOM, MAX_ZOOM)
        left = fx - pcX * scale
        top = fy - pcY * scale
        clamp()
    }

    fun panBy(dx: Float, dy: Float) {
        if (!ready) return
        left += dx
        top += dy
        clamp()
    }

    /** Pan as little as needed so the PC point (pcX, pcY) is at least [margin] inside the view. */
    fun follow(pcX: Float, pcY: Float, margin: Float) {
        if (!ready || zoom <= 1f) return
        val mx = min(margin, viewW / 3f)
        val my = min(margin, viewH / 3f)
        val vx = pcToViewX(pcX)
        val vy = pcToViewY(pcY)
        if (vx < mx) left += mx - vx else if (vx > viewW - mx) left -= vx - (viewW - mx)
        if (vy < my) top += my - vy else if (vy > viewH - my) top -= vy - (viewH - my)
        clamp()
    }

    fun pcToViewX(pcX: Float): Float = left + pcX * scale
    fun pcToViewY(pcY: Float): Float = top + pcY * scale
    fun viewToPcX(vx: Float): Float = if (scale > 0f) (vx - left) / scale else 0f
    fun viewToPcY(vy: Float): Float = if (scale > 0f) (vy - top) / scale else 0f

    /** TextureView stretches the picture over the whole view; this scale undoes it. */
    val matrixScaleX: Float get() = if (viewW > 0f) width / viewW else 1f
    val matrixScaleY: Float get() = if (viewH > 0f) height / viewH else 1f

    private fun clamp() {
        if (!ready) {
            left = 0f
            top = 0f
            return
        }
        zoom = zoom.coerceIn(MIN_ZOOM, MAX_ZOOM)
        left = if (width <= viewW) (viewW - width) / 2f else left.coerceIn(viewW - width, 0f)
        top = if (height <= viewH) (viewH - height) / 2f else top.coerceIn(viewH - height, 0f)
    }

    companion object {
        const val MIN_ZOOM = 1f
        const val MAX_ZOOM = 4f
    }
}

/** The app's own copy of where the PC's pointer is, in PC pixels. */
class PcPointer {
    var screenW = 0
        private set
    var screenH = 0
        private set
    var x = 0f
        private set
    var y = 0f
        private set

    /** A new PC screen size: keep the pointer where it was, inside the screen; centre it the first time. */
    fun setScreen(w: Int, h: Int) {
        val first = screenW == 0 || screenH == 0
        screenW = w
        screenH = h
        if (first) {
            x = (w - 1) / 2f
            y = (h - 1) / 2f
        }
        moveTo(x, y)
    }

    fun moveBy(dx: Float, dy: Float) = moveTo(x + dx, y + dy)

    fun moveTo(nx: Float, ny: Float) {
        if (nx.isNaN() || ny.isNaN()) return
        x = nx.coerceIn(0f, max(0, screenW - 1).toFloat())
        y = ny.coerceIn(0f, max(0, screenH - 1).toFloat())
    }

    val absX: Int get() = PointerMath.toAbs(x.roundToInt(), screenW)
    val absY: Int get() = PointerMath.toAbs(y.roundToInt(), screenH)
}

object PointerMath {
    /** A PC pixel to the 0..65535 range of Native.mouseAbs: x*65535/(w-1). */
    fun toAbs(p: Int, size: Int): Int {
        if (size <= 1) return 0
        val c = p.coerceIn(0, size - 1).toLong()
        return (c * 65535L / (size - 1)).toInt()
    }

    /**
     * Mild pointer acceleration for the trackpad: 1x up to 0.25 dp/ms of finger speed,
     * rising evenly to 2.5x at 1.25 dp/ms and above.
     */
    fun acceleration(speedDpPerMs: Float): Float {
        if (speedDpPerMs.isNaN()) return 1f
        val t = ((speedDpPerMs - 0.25f) / 1.0f).coerceIn(0f, 1f)
        return 1f + 1.5f * t
    }
}

/**
 * Turns finger travel into wheel notches (120 units each), natural direction: fingers
 * moving down scroll up (dy > 0), fingers moving left scroll right (dx > 0).
 */
class WheelAccumulator(private val pxPerNotch: Float) {
    private var accX = 0f
    private var accY = 0f

    /** Adds finger travel and returns the whole notches to send, in wheel units. */
    fun add(fingerDx: Float, fingerDy: Float): Pair<Int, Int> {
        if (pxPerNotch <= 0f) return 0 to 0
        accX += -fingerDx
        accY += fingerDy
        val nx = (accX / pxPerNotch).toInt()
        val ny = (accY / pxPerNotch).toInt()
        accX -= nx * pxPerNotch
        accY -= ny * pxPerNotch
        return nx * 120 to ny * 120
    }

    fun reset() {
        accX = 0f
        accY = 0f
    }
}
