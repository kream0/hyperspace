package io.github.kream0.hyperspace

import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.max

/** How fingers on the picture drive the PC's pointer. */
enum class TouchMode(val prefValue: String) {
    TRACKPAD("trackpad"),
    DIRECT("direct");

    companion object {
        fun fromPref(value: String?): TouchMode = entries.firstOrNull { it.prefValue == value } ?: TRACKPAD
    }
}

/** Mouse buttons, as Native.button numbers them. */
object MouseButton {
    const val LEFT = 0
    const val RIGHT = 1
    const val MIDDLE = 2
}

enum class TouchAction { DOWN, POINTER_DOWN, MOVE, POINTER_UP, UP, CANCEL }

data class Finger(val id: Int, val x: Float, val y: Float)

/**
 * One touch event, without Android types. [fingers] holds every finger in the event,
 * including the one going up in POINTER_UP and UP; [actionId] is the finger going down
 * or up (any finger for MOVE and CANCEL).
 */
class TouchSample(val action: TouchAction, val actionId: Int, val fingers: List<Finger>, val timeMs: Long)

/** What a gesture asks for. Coordinates and travel are view pixels. */
interface TouchSink {
    /** Trackpad: the finger travelled (dx, dy) in [dtMs]. */
    fun moveBy(dx: Float, dy: Float, dtMs: Long)

    /** Direct touch: put the pointer under the view point (x, y). */
    fun moveTo(x: Float, y: Float)

    fun button(button: Int, down: Boolean)

    fun click(button: Int)

    /** Two fingers travelled (dx, dy) together: turn it into the wheel. */
    fun scroll(dx: Float, dy: Float)

    /** Zoom the picture by [factor] around the view point (fx, fy). */
    fun zoom(factor: Float, fx: Float, fy: Float)

    fun pan(dx: Float, dy: Float)

    fun toggleKeyboard()
}

/**
 * Turns touch events into pointer, button, wheel and zoom requests.
 *
 * Trackpad: one finger moves the pointer; a tap clicks (sent [DOUBLE_TAP_MS] later, so
 * that tap, then touch and move, can become a left drag without the PC seeing a click
 * first); a quick second tap makes a double click. Two fingers scroll or pinch-zoom,
 * a two-finger tap right-clicks, a three-finger tap shows or hides the keyboard.
 *
 * Direct touch: the pointer jumps under the finger; a tap clicks, a long press
 * right-clicks, a drag holds the left button. Two fingers scroll (or pan when zoomed)
 * or pinch-zoom; two- and three-finger taps as above.
 *
 * Pinch or scroll is decided once, when the fingers have clearly moved: a pinch when
 * the distance between them changed more than their middle point moved.
 *
 * Not thread safe: call everything from the main thread. Call [onTick] when
 * [nextDeadline] passes.
 */
class TouchInterpreter(private val sink: TouchSink, private val slopPx: Float) {
    var mode: TouchMode = TouchMode.TRACKPAD
        private set

    /** Set by the owner: the picture is zoomed in (Direct touch then pans instead of scrolling). */
    var zoomed = false

    private enum class Two { NONE, PINCH, DRAG, BLOCKED }

    // The current gesture: from the first finger down to the last finger up.
    private var active = false
    private var ignore = false
    private var downTime = 0L
    private var maxFingers = 0
    private var primaryId = -1
    private val startX = HashMap<Int, Float>()
    private val startY = HashMap<Int, Float>()
    private var moved = false
    private var anyMoved = false
    private var lastX = 0f
    private var lastY = 0f
    private var lastT = 0L
    private var dragging = false
    private var secondTap = false
    private var longPressAt = NONE

    private var two = Two.NONE
    private var idA = -1
    private var idB = -1
    private var d0 = 0f
    private var cx0 = 0f
    private var cy0 = 0f
    private var dPrev = 0f
    private var cxPrev = 0f
    private var cyPrev = 0f

    // Between gestures: a trackpad tap waiting to see whether a second one follows.
    private var pendingClickAt = NONE

    fun setMode(m: TouchMode) {
        if (m == mode) return
        flushPendingClick()
        finishActive()
        mode = m
    }

    /** Drop everything (the session went away): lets the button go, sends no click. */
    fun reset() {
        pendingClickAt = NONE
        finishActive()
    }

    /** The next time [onTick] has something to do, or null. */
    fun nextDeadline(): Long? {
        val t = minOf(pendingClickAt, longPressAt)
        return if (t == NONE) null else t
    }

    fun onTick(nowMs: Long) {
        if (pendingClickAt != NONE && nowMs >= pendingClickAt) flushPendingClick()
        if (longPressAt != NONE && nowMs >= longPressAt) {
            longPressAt = NONE
            if (active && !ignore && mode == TouchMode.DIRECT && maxFingers == 1 && !moved && !dragging) {
                sink.click(MouseButton.RIGHT)
                ignore = true
            }
        }
    }

    fun onTouch(s: TouchSample) {
        onTick(s.timeMs)
        when (s.action) {
            TouchAction.DOWN -> onDown(s)
            TouchAction.POINTER_DOWN -> onPointerDown(s)
            TouchAction.MOVE -> onMove(s)
            TouchAction.POINTER_UP -> onPointerUp(s)
            TouchAction.UP -> onUp(s)
            TouchAction.CANCEL -> onCancel()
        }
    }

    private fun onDown(s: TouchSample) {
        if (active) finishActive()
        val f = s.fingers.firstOrNull { it.id == s.actionId } ?: s.fingers.firstOrNull() ?: return
        active = true
        ignore = false
        downTime = s.timeMs
        maxFingers = 1
        primaryId = f.id
        startX.clear()
        startY.clear()
        startX[f.id] = f.x
        startY[f.id] = f.y
        moved = false
        anyMoved = false
        lastX = f.x
        lastY = f.y
        lastT = s.timeMs
        dragging = false
        secondTap = false
        longPressAt = NONE
        two = Two.NONE
        when (mode) {
            TouchMode.TRACKPAD -> if (pendingClickAt != NONE) {
                pendingClickAt = NONE
                secondTap = true
            }
            TouchMode.DIRECT -> {
                sink.moveTo(f.x, f.y)
                longPressAt = s.timeMs + LONG_PRESS_MS
            }
        }
    }

    private fun onPointerDown(s: TouchSample) {
        if (!active || ignore) return
        val f = s.fingers.firstOrNull { it.id == s.actionId } ?: return
        startX[f.id] = f.x
        startY[f.id] = f.y
        val n = s.fingers.size
        maxFingers = max(maxFingers, n)
        if (dragging) return
        longPressAt = NONE
        if (secondTap) {
            // The first tap was a plain click after all.
            secondTap = false
            sink.click(MouseButton.LEFT)
        }
        if (n == 2) startTwo(s) else if (n >= 3 && two == Two.NONE) two = Two.BLOCKED
    }

    private fun startTwo(s: TouchSample) {
        if (two == Two.BLOCKED) return
        val a = s.fingers.firstOrNull { it.id == primaryId } ?: s.fingers[0]
        val b = s.fingers.firstOrNull { it.id != a.id } ?: return
        idA = a.id
        idB = b.id
        two = Two.NONE
        baseline(a, b)
    }

    private fun baseline(a: Finger, b: Finger) {
        d0 = hypot(a.x - b.x, a.y - b.y)
        cx0 = (a.x + b.x) / 2f
        cy0 = (a.y + b.y) / 2f
        dPrev = d0
        cxPrev = cx0
        cyPrev = cy0
    }

    private fun onMove(s: TouchSample) {
        if (!active || ignore) return
        for (f in s.fingers) {
            val sx = startX[f.id] ?: continue
            val sy = startY[f.id] ?: continue
            if (hypot(f.x - sx, f.y - sy) > slopPx) anyMoved = true
        }
        if (maxFingers >= 2 && !dragging) {
            moveTwo(s)
            return
        }
        val f = s.fingers.firstOrNull { it.id == primaryId } ?: return
        if (!moved) {
            if (hypot(f.x - startX.getValue(f.id), f.y - startY.getValue(f.id)) <= slopPx) return
            moved = true
            longPressAt = NONE
        }
        when (mode) {
            TouchMode.TRACKPAD -> {
                if (secondTap && !dragging) {
                    dragging = true
                    sink.button(MouseButton.LEFT, true)
                }
                sink.moveBy(f.x - lastX, f.y - lastY, s.timeMs - lastT)
            }
            TouchMode.DIRECT -> {
                if (!dragging) {
                    dragging = true
                    sink.button(MouseButton.LEFT, true)
                }
                sink.moveTo(f.x, f.y)
            }
        }
        lastX = f.x
        lastY = f.y
        lastT = s.timeMs
    }

    private fun moveTwo(s: TouchSample) {
        if (two == Two.BLOCKED) return
        val a = s.fingers.firstOrNull { it.id == idA } ?: return
        val b = s.fingers.firstOrNull { it.id == idB } ?: return
        val d = hypot(a.x - b.x, a.y - b.y)
        val cx = (a.x + b.x) / 2f
        val cy = (a.y + b.y) / 2f
        if (two == Two.NONE) {
            val dd = abs(d - d0)
            val dc = hypot(cx - cx0, cy - cy0)
            if (max(dd, dc) <= slopPx) return
            two = if (dd > slopPx && dd >= dc) Two.PINCH else Two.DRAG
            anyMoved = true
        }
        when (two) {
            Two.PINCH -> {
                if (dPrev > 0f && d > 0f) sink.zoom(d / dPrev, cxPrev, cyPrev)
                sink.pan(cx - cxPrev, cy - cyPrev)
            }
            Two.DRAG -> {
                if (mode == TouchMode.DIRECT && zoomed) {
                    sink.pan(cx - cxPrev, cy - cyPrev)
                } else {
                    sink.scroll(cx - cxPrev, cy - cyPrev)
                }
            }
            else -> {}
        }
        dPrev = d
        cxPrev = cx
        cyPrev = cy
    }

    private fun onPointerUp(s: TouchSample) {
        if (!active || ignore) return
        val id = s.actionId
        if (dragging && id == primaryId) {
            // The finger holding the button left: let go, and ignore the others.
            dragging = false
            sink.button(MouseButton.LEFT, false)
            ignore = true
            return
        }
        if ((two == Two.PINCH || two == Two.DRAG || two == Two.NONE) && (id == idA || id == idB)) {
            val rest = s.fingers.filter { it.id != id }
            if (rest.size >= 2) {
                val keep = rest.firstOrNull { it.id == idA || it.id == idB } ?: rest[0]
                val other = rest.first { it.id != keep.id }
                idA = keep.id
                idB = other.id
                baseline(keep, other)
            }
        }
    }

    private fun onUp(s: TouchSample) {
        if (!active) return
        if (!ignore) {
            val duration = s.timeMs - downTime
            when {
                dragging -> sink.button(MouseButton.LEFT, false)
                maxFingers == 1 -> if (!moved) singleTap(s.timeMs, duration)
                !anyMoved && (two == Two.NONE || two == Two.BLOCKED) && duration <= MULTI_TAP_MS -> when (maxFingers) {
                    2 -> sink.click(MouseButton.RIGHT)
                    3 -> sink.toggleKeyboard()
                }
            }
        }
        dragging = false
        endGesture()
    }

    private fun singleTap(upTime: Long, duration: Long) {
        when (mode) {
            TouchMode.TRACKPAD -> when {
                secondTap && duration <= TAP_MS -> {
                    sink.click(MouseButton.LEFT)
                    sink.click(MouseButton.LEFT)
                }
                secondTap -> sink.click(MouseButton.LEFT)
                duration <= TAP_MS -> pendingClickAt = upTime + DOUBLE_TAP_MS
            }
            TouchMode.DIRECT -> sink.click(MouseButton.LEFT)
        }
    }

    private fun onCancel() {
        if (!active) return
        if (secondTap) sink.click(MouseButton.LEFT)
        finishActive()
    }

    private fun flushPendingClick() {
        if (pendingClickAt == NONE) return
        pendingClickAt = NONE
        sink.click(MouseButton.LEFT)
    }

    /** Ends the gesture now, letting the button go if it is held. */
    private fun finishActive() {
        if (dragging) sink.button(MouseButton.LEFT, false)
        dragging = false
        endGesture()
    }

    private fun endGesture() {
        active = false
        ignore = false
        secondTap = false
        longPressAt = NONE
        two = Two.NONE
        maxFingers = 0
    }

    companion object {
        const val TAP_MS = 350L
        const val MULTI_TAP_MS = 400L
        const val DOUBLE_TAP_MS = 220L
        const val LONG_PRESS_MS = 500L
        private const val NONE = Long.MAX_VALUE
    }
}
