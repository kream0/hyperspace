package io.github.kream0.hyperspace

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Path
import android.graphics.RectF
import android.os.SystemClock
import android.text.InputType
import android.util.AttributeSet
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.PointerIcon
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import kotlin.math.max
import kotlin.math.roundToInt

/**
 * The view over the picture: it takes the fingers, the mouse and the keyboard, and draws
 * the PC's pointer. What to do with them is up to [host].
 */
class SessionSurface(context: Context, attrs: AttributeSet?) : View(context, attrs) {

    interface Host {
        val transform: ViewTransform
        val pointer: PcPointer

        /** A finger went down on an empty screen: a new gesture starts. */
        fun onTouchDown()

        /** A mouse moved to the view point (vx, vy). */
        fun mouseMoveTo(vx: Float, vy: Float)

        fun mouseButton(button: Int, down: Boolean)

        /** Wheel units, 120 a notch: dy > 0 scrolls up, dx > 0 scrolls right. */
        fun mouseWheel(dx: Int, dy: Int)

        /** The keyboard replaced [removed] (already typed) with [added]. */
        fun typeText(removed: String, added: String)

        fun backspace(count: Int)

        fun enter()

        /** A key event sent by the on-screen keyboard. */
        fun imeKey(event: KeyEvent)

        /** A key from a real keyboard; true when it was sent to the PC. */
        fun hardwareKey(event: KeyEvent): Boolean
    }

    var host: Host? = null
    var interpreter: TouchInterpreter? = null

    private val density = resources.displayMetrics.density
    private var cursor: Bitmap? = null
    private var hotX = 0
    private var hotY = 0
    private val bitmapPaint = Paint(Paint.FILTER_BITMAP_FLAG)
    private val dst = RectF()
    private val arrow = Path().apply {
        moveTo(0f, 0f)
        lineTo(0f, 17f)
        lineTo(4f, 13f)
        lineTo(7f, 20f)
        lineTo(9.5f, 19f)
        lineTo(6.5f, 12f)
        lineTo(12f, 12f)
        close()
    }
    private val arrowFill = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.FILL
        color = 0xFFFFFFFF.toInt()
    }
    private val arrowStroke = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeWidth = 1.2f
        strokeJoin = Paint.Join.ROUND
        color = 0xFF000000.toInt()
    }

    var cursorVisible = true
        set(value) {
            field = value
            invalidate()
        }

    private val compose = ComposeTracker()
    private var mouseButtons = 0
    private val tick = Runnable { runTick() }

    init {
        isFocusable = true
        isFocusableInTouchMode = true
    }

    /** The PC's pointer image, or null for the default arrow. */
    fun setCursor(image: CursorImage?) {
        cursor = image?.let {
            try {
                Bitmap.createBitmap(it.argb, it.width, it.height, Bitmap.Config.ARGB_8888)
            } catch (e: Exception) {
                null
            }
        }
        hotX = image?.hotX ?: 0
        hotY = image?.hotY ?: 0
        invalidate()
    }

    /** Forget what the keyboard was composing (it was hidden). */
    fun resetCompose() = compose.finish()

    // ---- Fingers ------------------------------------------------------------------------

    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (isMouse(event)) return onMouse(event)
        val ip = interpreter ?: return true
        val action = when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> TouchAction.DOWN
            MotionEvent.ACTION_POINTER_DOWN -> TouchAction.POINTER_DOWN
            MotionEvent.ACTION_MOVE -> TouchAction.MOVE
            MotionEvent.ACTION_POINTER_UP -> TouchAction.POINTER_UP
            MotionEvent.ACTION_UP -> TouchAction.UP
            MotionEvent.ACTION_CANCEL -> TouchAction.CANCEL
            else -> return true
        }
        if (action == TouchAction.DOWN) host?.onTouchDown()
        val fingers = ArrayList<Finger>(event.pointerCount)
        for (i in 0 until event.pointerCount) fingers += Finger(event.getPointerId(i), event.getX(i), event.getY(i))
        ip.onTouch(TouchSample(action, event.getPointerId(event.actionIndex), fingers, event.eventTime))
        scheduleTick()
        if (action == TouchAction.UP) performClick()
        return true
    }

    override fun performClick(): Boolean {
        // Clicks are sent to the PC by the gesture code; this is for accessibility services.
        super.performClick()
        return true
    }

    private fun scheduleTick() {
        removeCallbacks(tick)
        val deadline = interpreter?.nextDeadline() ?: return
        postDelayed(tick, (deadline - SystemClock.uptimeMillis()).coerceAtLeast(0L) + 1L)
    }

    private fun runTick() {
        interpreter?.onTick(SystemClock.uptimeMillis())
        scheduleTick()
    }

    /** Drops any gesture in progress and its timers. */
    fun cancelGestures() {
        removeCallbacks(tick)
        interpreter?.reset()
    }

    // ---- Mouse ----------------------------------------------------------------------------

    private fun isMouse(e: MotionEvent): Boolean =
        e.isFromSource(InputDevice.SOURCE_MOUSE) || e.getToolType(0) == MotionEvent.TOOL_TYPE_MOUSE

    override fun onHoverEvent(event: MotionEvent): Boolean {
        if (isMouse(event)) return onMouse(event)
        return super.onHoverEvent(event)
    }

    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        if (isMouse(event)) return onMouse(event)
        return super.onGenericMotionEvent(event)
    }

    private fun onMouse(e: MotionEvent): Boolean {
        val h = host ?: return true
        when (e.actionMasked) {
            MotionEvent.ACTION_SCROLL -> {
                val dy = (e.getAxisValue(MotionEvent.AXIS_VSCROLL) * 120f).roundToInt()
                val dx = (e.getAxisValue(MotionEvent.AXIS_HSCROLL) * 120f).roundToInt()
                if (dx != 0 || dy != 0) h.mouseWheel(dx, dy)
            }
            MotionEvent.ACTION_HOVER_EXIT -> Unit
            else -> {
                h.mouseMoveTo(e.x, e.y)
                val buttons = if (e.actionMasked == MotionEvent.ACTION_CANCEL) 0 else e.buttonState
                syncButtons(h, buttons)
            }
        }
        return true
    }

    private fun syncButtons(h: Host, state: Int) {
        val changed = state xor mouseButtons
        if (changed == 0) return
        for ((bit, button) in BUTTONS) {
            if (changed and bit != 0) h.mouseButton(button, state and bit != 0)
        }
        mouseButtons = state
    }

    /** Lets every mouse button go, once (the session is ending, or the window lost focus or paused). */
    fun releaseMouseButtons() {
        val h = host
        if (h != null) syncButtons(h, 0) else mouseButtons = 0
    }

    override fun onResolvePointerIcon(event: MotionEvent, pointerIndex: Int): PointerIcon =
        PointerIcon.getSystemIcon(context, PointerIcon.TYPE_NULL)

    // ---- Pointer image --------------------------------------------------------------------

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        if (!cursorVisible) return
        val h = host ?: return
        val t = h.transform
        if (!t.ready) return
        val p = h.pointer
        val vx = t.pcToViewX(p.x)
        val vy = t.pcToViewY(p.y)
        val bmp = cursor
        if (bmp != null) {
            val s = max(t.scale, density * MIN_CURSOR_SCALE)
            dst.set(vx - hotX * s, vy - hotY * s, vx + (bmp.width - hotX) * s, vy + (bmp.height - hotY) * s)
            canvas.drawBitmap(bmp, null, dst, bitmapPaint)
        } else {
            val save = canvas.save()
            canvas.translate(vx, vy)
            canvas.scale(density, density)
            canvas.drawPath(arrow, arrowFill)
            canvas.drawPath(arrow, arrowStroke)
            canvas.restoreToCount(save)
        }
    }

    // ---- Keyboards ------------------------------------------------------------------------

    override fun dispatchKeyEventPreIme(event: KeyEvent): Boolean {
        // A mouse's back button also comes as BACK. It already went to the PC as a button
        // (see onMouse); taken here, it does not close the on-screen keyboard either.
        if (event.keyCode == KeyEvent.KEYCODE_BACK && event.isFromSource(InputDevice.SOURCE_MOUSE)) return true
        // A real keyboard's keys reach the on-screen keyboard first unless taken here.
        val h = host
        if (h != null && isHardware(event) && event.keyCode != KeyEvent.KEYCODE_BACK && h.hardwareKey(event)) {
            return true
        }
        return super.dispatchKeyEventPreIme(event)
    }

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or
            InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or
            EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING or
            EditorInfo.IME_ACTION_NONE
        outAttrs.initialSelStart = 0
        outAttrs.initialSelEnd = 0
        compose.finish()
        return Connection()
    }

    private inner class Connection : BaseInputConnection(this@SessionSurface, false) {
        override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
            val (removed, added) = compose.commit(text ?: "")
            if (removed.isNotEmpty() || added.isNotEmpty()) host?.typeText(removed, added)
            return true
        }

        override fun setComposingText(text: CharSequence?, newCursorPosition: Int): Boolean {
            val (removed, added) = compose.setComposing(text ?: "")
            if (removed.isNotEmpty() || added.isNotEmpty()) host?.typeText(removed, added)
            return true
        }

        override fun finishComposingText(): Boolean {
            compose.finish()
            return true
        }

        override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
            if (beforeLength > 0) host?.backspace(beforeLength.coerceAtMost(MAX_BACKSPACES))
            return true
        }

        override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int): Boolean {
            if (beforeLength > 0) host?.backspace(beforeLength.coerceAtMost(MAX_BACKSPACES))
            return true
        }

        override fun performEditorAction(actionCode: Int): Boolean {
            host?.enter()
            return true
        }

        override fun sendKeyEvent(event: KeyEvent): Boolean {
            host?.imeKey(event)
            return true
        }
    }

    companion object {
        private const val MIN_CURSOR_SCALE = 0.6f
        const val MAX_BACKSPACES = 64

        private val BUTTONS = listOf(
            MotionEvent.BUTTON_PRIMARY to MouseButton.LEFT,
            MotionEvent.BUTTON_SECONDARY to MouseButton.RIGHT,
            MotionEvent.BUTTON_TERTIARY to MouseButton.MIDDLE,
            MotionEvent.BUTTON_BACK to 3,
            MotionEvent.BUTTON_FORWARD to 4,
        )

        /** A key from a physical keyboard (not the on-screen one, not made by software). */
        fun isHardware(event: KeyEvent): Boolean {
            if (event.deviceId == android.view.KeyCharacterMap.VIRTUAL_KEYBOARD) return false
            val device = event.device ?: return false
            return !device.isVirtual
        }
    }
}
