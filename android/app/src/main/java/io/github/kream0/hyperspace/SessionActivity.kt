package io.github.kream0.hyperspace

import android.app.Activity
import android.graphics.Matrix
import android.graphics.Rect
import android.graphics.SurfaceTexture
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.TypedValue
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import android.view.TextureView
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.view.inputmethod.InputMethodManager
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import java.nio.ByteBuffer
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.min

/**
 * The PC's screen, full screen and landscape. Fingers, a mouse or a keyboard drive the PC.
 *
 * The library calls [callbacks] (through this screen's [NativeRun]) from its own threads;
 * everything but the video frames is moved to the main thread. The session stops as soon
 * as this screen is no longer seen.
 */
class SessionActivity : Activity(), TouchSink, SessionSurface.Host {
    private val main = Handler(Looper.getMainLooper())

    /**
     * This screen's one start of the library, with its own listener. Null until it starts
     * (it waits while an older run is still ending). Its handle is used only while it is live.
     */
    @Volatile
    private var run: NativeRun? = null

    /** Set once ENDED arrives or this screen gives up: the library is never called again. */
    @Volatile
    private var ended = false

    /** The library said something (any state) since this screen started it. */
    @Volatile
    private var heard = false

    /** A new picture size or codec arrived and the decoder is not rebuilt yet. */
    @Volatile
    private var sessionPending = false

    override val transform = ViewTransform()
    override val pointer = PcPointer()
    private val mods = StickyModifiers()
    private val backPolicy = BackPolicy()
    private val matrix = Matrix()

    private lateinit var prefs: Prefs
    private lateinit var pcLayout: PcLayout
    private lateinit var wheel: WheelAccumulator
    private lateinit var interpreter: TouchInterpreter
    private lateinit var decoder: VideoDecoder

    private lateinit var root: FrameLayout
    private lateinit var video: TextureView
    private lateinit var surface: SessionSurface
    private lateinit var overlay: FrameLayout
    private lateinit var toolbar: View
    private lateinit var tbMode: Button
    private lateinit var keysRow: LinearLayout
    private lateinit var stats: TextView
    private lateinit var reconnectBanner: View
    private lateinit var blockedBanner: View
    private lateinit var status: TextView
    private lateinit var handleView: View

    private var density = 1f
    private var videoSurface: Surface? = null
    private var session: SessionInfo? = null
    private var decoderFailures = 0
    private var imeHeight = 0
    private var keyboardOpen = false

    /** The person asked to leave: the end is then not reported as a failure. */
    @Volatile
    private var disconnecting = false
    private var buttonMods: List<Int> = emptyList()

    /** Real keyboard keys down on the PC, by scancode, so each goes up exactly once. */
    private val heldKeys = LinkedHashSet<Int>()
    private var untypeable = 0
    private var handleDragging = false
    private val modifierKeys = LinkedHashMap<Modifier, Button>()

    private val retryDecoder = Runnable { guarded { restartDecoder() } }
    private val finishFallback = Runnable {
        // ENDED is late: leave now. The run was given up at the same moment (see
        // NativeRuns.stop), so the next start goes ahead, and its late calls are dropped.
        ended = true
        run?.dead = true
        if (!isFinishing) finish()
    }

    /**
     * The library said nothing at all since the start (it could not call this app back):
     * the start screen then says the session ended, with the log one tap away.
     */
    private val noAnswer = Runnable {
        guarded {
            val r = run
            if (!ended && !heard && r != null) {
                AppLog.note("no answer from the library within ${START_ANSWER_MS / 1000} s of the start; giving up")
                LastSession.offerLog = true
                LastSession.endDetail = ""
                ended = true
                NativeRuns.stop(r, DISCONNECT_WAIT_MS)
                r.dead = true
                endSession()
            }
        }
    }

    /** Woken on the main thread once no older run is live any more. */
    private val startWhenIdle = Runnable { guarded { tryStart() } }

    private class SessionInfo(val width: Int, val height: Int, val codec: Int, val fps: Int)

    // ---- Setup ------------------------------------------------------------------------------

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        prefs = Prefs(this)
        pcLayout = prefs.layout
        density = resources.displayMetrics.density
        wheel = WheelAccumulator(WHEEL_DP_PER_NOTCH * density)

        setContentView(R.layout.activity_session)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        window.attributes = window.attributes.apply {
            layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
        }
        goImmersive()

        root = findViewById(R.id.root)
        video = findViewById(R.id.video)
        surface = findViewById(R.id.surface)
        overlay = findViewById(R.id.overlay)
        toolbar = findViewById(R.id.toolbar)
        tbMode = findViewById(R.id.tbMode)
        keysRow = findViewById(R.id.keysRow)
        stats = findViewById(R.id.stats)
        reconnectBanner = findViewById(R.id.reconnectBanner)
        blockedBanner = findViewById(R.id.blockedBanner)
        status = findViewById(R.id.status)
        handleView = findViewById(R.id.handle)

        decoder = VideoDecoder { gen, reason ->
            main.post {
                if (!isDestroyed) {
                    guarded {
                        if (gen == decoder.generation && !ended) {
                            AppLog.note("decoder stopped ($reason), starting a new one")
                            restartDecoder()
                        }
                    }
                }
            }
        }

        interpreter = TouchInterpreter(this, ViewConfiguration.get(this).scaledTouchSlop.toFloat())
        interpreter.setMode(prefs.touchMode)
        surface.host = this
        surface.interpreter = interpreter

        WindowPadding.applyCutout(overlay)
        root.setOnApplyWindowInsetsListener { _, insets ->
            guarded { onInsets(insets) }
            insets
        }
        video.surfaceTextureListener = textureListener
        overlay.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
            guarded {
                placeHandle()
                updateEdgeExclusion()
            }
        }
        surface.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> guarded { updateEdgeExclusion() } }

        buildToolbar()
        setupHandle()
        showStatus(getString(R.string.connecting))
        surface.requestFocus()
        tryStart()
    }

    /**
     * Starts the library with a new listener, unless an older run has not said ENDED yet:
     * then that run is asked to stop (again; it is safe) and this tries once more when it ends.
     */
    private fun tryStart() {
        if (ended || run != null || isFinishing || isDestroyed) return
        val registry = NativeRuns.registry
        val r = NativeRun(registry, callbacks)
        if (!registry.beginOrWait(r, startWhenIdle)) {
            showStatus(getString(R.string.previous_closing))
            // One that stays silent is given up after the wait, so this never waits forever.
            for (old in registry.live()) NativeRuns.stop(old, DISCONNECT_WAIT_MS)
            return
        }
        // Callbacks may come before start returns, ENDED included: they go to r, not to a handle.
        run = r
        showStatus(getString(R.string.connecting))
        val dir = AppDirs.configDir(this)
        val h = NativeGuard.call(0L) { Native.start(dir, prefs.fps, 0, r) }
        if (h == 0L) {
            // The library is missing or start failed: no ENDED will come for this run.
            r.dead = true
            registry.finished(r)
            if (!r.ended) {
                // With the library missing the start screen says so itself.
                LastSession.offerLog = !NativeGuard.missing
                LastSession.endDetail = if (NativeGuard.missing) null else ""
            }
            ended = true
            if (!isFinishing) finish()
            return
        }
        // Stored even after an early ENDED; NativeRun.usableHandle then stays 0, so it is never used.
        r.handle = h
        // The library says CONNECTING at once; silence means it cannot call this app back.
        main.postDelayed(noAnswer, START_ANSWER_MS)
    }

    private fun goImmersive() {
        if (Build.VERSION.SDK_INT >= 30) {
            // Needed on Android 11 to 14; Android 15 draws edge to edge anyway and ignores it.
            @Suppress("DEPRECATION")
            window.setDecorFitsSystemWindows(false)
            window.insetsController?.let {
                it.hide(WindowInsets.Type.systemBars())
                it.systemBarsBehavior = WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            }
        } else {
            @Suppress("DEPRECATION")
            window.decorView.systemUiVisibility = View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                View.SYSTEM_UI_FLAG_FULLSCREEN or
                View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
                View.SYSTEM_UI_FLAG_LAYOUT_STABLE or
                View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN or
                View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
        }
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        guarded { if (hasFocus) goImmersive() else releaseHeld() }
    }

    override fun onPause() {
        super.onPause()
        guarded { releaseHeld() }
    }

    /** The on-screen keyboard's height: the picture moves into the space left above it. */
    private fun onInsets(insets: WindowInsets) {
        if (Build.VERSION.SDK_INT < 30) return
        val ime = insets.getInsets(WindowInsets.Type.ime()).bottom
        keyboardOpen = insets.isVisible(WindowInsets.Type.ime())
        if (!keyboardOpen) surface.resetCompose()
        if (ime != imeHeight) {
            imeHeight = ime
            updateViewArea()
            placeHandle()
        }
    }

    private val textureListener = object : TextureView.SurfaceTextureListener {
        override fun onSurfaceTextureAvailable(st: SurfaceTexture, width: Int, height: Int) {
            guarded {
                videoSurface?.release()
                videoSurface = Surface(st)
                updateViewArea()
                restartDecoder()
            }
        }

        override fun onSurfaceTextureSizeChanged(st: SurfaceTexture, width: Int, height: Int) {
            guarded { updateViewArea() }
        }

        override fun onSurfaceTextureDestroyed(st: SurfaceTexture): Boolean {
            guarded {
                decoder.release()
                videoSurface?.release()
                videoSurface = null
            }
            return true
        }

        override fun onSurfaceTextureUpdated(st: SurfaceTexture) = Unit
    }

    // ---- The library's callbacks ------------------------------------------------------------

    /**
     * This screen's side of the callbacks. They reach it only through its live [NativeRun],
     * which catches anything thrown here and drops calls once the run is given up.
     */
    private val callbacks = object : Listener {
        override fun onState(state: Int, detail: String) {
            heard = true
            if (state == STATE_ENDED) {
                ended = true
                // A failed connect offers the log next to the sentence; leaving on purpose does not.
                LastSession.offerLog = !disconnecting
                LastSession.endDetail = LogMask.mask(detail)
            }
            post { onStateMain(state, detail) }
        }

        override fun onSession(width: Int, height: Int, codec: Int, fps: Int, relayed: Boolean) {
            sessionPending = true
            post { applySession(width, height, codec, fps, relayed) }
        }

        override fun onVideoFrame(data: ByteBuffer, size: Int, keyframe: Boolean, tsUs: Long): Boolean =
            !sessionPending && decoder.queueFrame(data, size, keyframe, tsUs)

        override fun onCursorShape(width: Int, height: Int, hotX: Int, hotY: Int, rgba: ByteBuffer) {
            // The buffer is only valid during this call: copy it here, draw it later.
            val image = CursorImage.from(width, height, hotX, hotY, rgba)
            post { surface.setCursor(image) }
        }

        override fun onCursorVisible(visible: Boolean) {
            post { surface.cursorVisible = visible }
        }

        override fun onInputBlocked(blocked: Boolean) {
            post { blockedBanner.visibility = if (blocked) View.VISIBLE else View.GONE }
        }

        override fun onStats(line: String) {
            post {
                if (prefs.showStats) {
                    stats.text = LogMask.mask(line)
                    stats.visibility = View.VISIBLE
                }
            }
        }

        // NativeRun writes the log lines itself, for every run, so this is never called.
        override fun onLog(line: String) = Unit
    }

    private fun post(block: () -> Unit) {
        main.post {
            if (!isDestroyed) guarded(block)
        }
    }

    private inline fun guarded(block: () -> Unit) {
        try {
            block()
        } catch (t: Throwable) {
            AppLog.note("session screen error: ${t.javaClass.simpleName}")
        }
    }

    private fun onStateMain(state: Int, detail: String) {
        when (state) {
            STATE_CONNECTING -> if (!disconnecting) {
                showStatus(
                    if (detail.isBlank()) getString(R.string.connecting)
                    else getString(R.string.connecting_detail, LogMask.mask(detail)),
                )
            }
            STATE_CONNECTED -> {
                if (!disconnecting) status.visibility = View.GONE
                reconnectBanner.visibility = View.GONE
            }
            STATE_RECONNECTING -> reconnectBanner.visibility = View.VISIBLE
            STATE_ENDED -> endSession()
        }
    }

    private fun applySession(width: Int, height: Int, codec: Int, fps: Int, relayed: Boolean) {
        if (ended) return
        session = SessionInfo(width, height, codec, fps)
        transform.setSource(width, height)
        pointer.setScreen(width, height)
        decoderFailures = 0
        updateViewArea()
        restartDecoder()
        sessionPending = false
        val name = when (codec) {
            2 -> "HEVC"
            1 -> "H.264"
            else -> "codec $codec"
        }
        AppLog.note("picture ${width}x$height $name $fps fps" + if (relayed) " (relayed)" else "")
    }

    private fun endSession() {
        ended = true
        main.removeCallbacks(retryDecoder)
        main.removeCallbacks(finishFallback)
        main.removeCallbacks(noAnswer)
        surface.cancelGestures()
        decoder.release()
        if (!isFinishing) finish()
    }

    // ---- Picture -----------------------------------------------------------------------------

    private fun restartDecoder() {
        main.removeCallbacks(retryDecoder)
        if (ended) return
        val s = session ?: return
        val target = videoSurface ?: return
        if (decoder.start(target, s.width, s.height, s.codec, s.fps)) {
            decoderFailures = 0
            if (status.text.toString() == getString(R.string.decoder_failed)) status.visibility = View.GONE
            return
        }
        decoderFailures++
        if (decoderFailures >= MAX_DECODER_TRIES) {
            showStatus(getString(R.string.decoder_failed))
        } else {
            main.postDelayed(retryDecoder, DECODER_RETRY_MS)
        }
    }

    /** The part of the screen the picture may use: all of it, or what the keyboard leaves. */
    private fun updateViewArea() {
        val w = video.width
        val h = video.height
        if (w <= 0 || h <= 0) return
        val usable = if (imeHeight > 0) max(h - imeHeight, h / 4) else h
        transform.setView(w.toFloat(), usable.toFloat())
        applyMatrix()
    }

    /** Letterboxes, zooms and pans the picture. A TextureView first stretches it to its own size. */
    private fun applyMatrix() {
        val w = video.width
        val h = video.height
        if (w > 0 && h > 0 && transform.ready) {
            matrix.setScale(transform.width / w, transform.height / h)
            matrix.postTranslate(transform.left, transform.top)
            video.setTransform(matrix)
        }
        interpreter.zoomed = transform.zoom > ZOOMED
        surface.invalidate()
    }

    // ---- Fingers (TouchSink) ------------------------------------------------------------------

    override fun moveBy(dx: Float, dy: Float, dtMs: Long) {
        if (!transform.ready) return
        val speed = hypot(dx, dy) / density / max(dtMs, 1L).toFloat()
        val factor = PointerMath.acceleration(speed) / transform.scale
        pointer.moveBy(dx * factor, dy * factor)
        sendPointer()
        if (interpreter.mode == TouchMode.TRACKPAD && transform.zoom > ZOOMED) {
            transform.follow(pointer.x, pointer.y, FOLLOW_MARGIN_DP * density)
            applyMatrix()
        }
        surface.invalidate()
    }

    override fun moveTo(x: Float, y: Float) {
        if (!transform.ready) return
        pointer.moveTo(transform.viewToPcX(x), transform.viewToPcY(y))
        sendPointer()
        surface.invalidate()
    }

    override fun button(button: Int, down: Boolean) {
        if (down) {
            // Sticky Ctrl, Shift... apply to the click or drag that follows.
            buttonMods = mods.held()
            for (m in buttonMods) send { Native.key(it, m, true) }
            send { Native.button(it, button, true) }
        } else {
            send { Native.button(it, button, false) }
            for (m in buttonMods.asReversed()) send { Native.key(it, m, false) }
            if (buttonMods.isNotEmpty()) consumeModifiers()
            buttonMods = emptyList()
        }
    }

    override fun click(button: Int) {
        this.button(button, true)
        this.button(button, false)
    }

    override fun scroll(dx: Float, dy: Float) {
        val (wx, wy) = wheel.add(dx, dy)
        if (wx != 0 || wy != 0) send { Native.wheel(it, wx, wy) }
    }

    override fun zoom(factor: Float, fx: Float, fy: Float) {
        transform.zoomBy(factor, fx, fy)
        applyMatrix()
    }

    override fun pan(dx: Float, dy: Float) {
        transform.panBy(dx, dy)
        applyMatrix()
    }

    override fun toggleKeyboard() {
        if (keyboardOpen) hideKeyboard() else showKeyboard()
    }

    // ---- Mouse and keyboards (SessionSurface.Host) --------------------------------------------

    override fun onTouchDown() {
        wheel.reset()
    }

    override fun mouseMoveTo(vx: Float, vy: Float) = moveTo(vx, vy)

    override fun mouseButton(button: Int, down: Boolean) = send { Native.button(it, button, down) }

    override fun mouseWheel(dx: Int, dy: Int) = send { Native.wheel(it, dx, dy) }

    override fun typeText(removed: String, added: String) {
        val back = removed.codePointCount(0, removed.length)
        if (back > 0) backspace(back.coerceAtMost(SessionSurface.MAX_BACKSPACES))
        var skipped = 0
        var i = 0
        while (i < added.length) {
            val cp = added.codePointAt(i)
            i += Character.charCount(cp)
            when (cp) {
                '\n'.code -> pressKey(Sc.ENTER)
                '\t'.code -> pressKey(Sc.TAB)
                else -> {
                    val strokes = KeyLayouts.strokes(pcLayout, cp)
                    if (strokes == null) {
                        skipped++
                    } else {
                        sendActions(KeyPlan.forStrokes(strokes, mods.held()))
                        consumeModifiers()
                    }
                }
            }
        }
        if (skipped > 0) {
            // Only the count: what was typed is never written down.
            untypeable += skipped
            AppLog.note("$skipped character(s) have no key on the PC layout ($untypeable this session)")
        }
    }

    override fun backspace(count: Int) {
        repeat(count) { pressKey(Sc.BACKSPACE) }
    }

    override fun enter() = pressKey(Sc.ENTER)

    override fun imeKey(event: KeyEvent) {
        if (event.action != KeyEvent.ACTION_DOWN) return
        when (event.keyCode) {
            KeyEvent.KEYCODE_DEL -> pressKey(Sc.BACKSPACE)
            KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> pressKey(Sc.ENTER)
            else -> {
                val ch = event.unicodeChar
                if (ch > 0 && !Character.isISOControl(ch)) {
                    typeText("", String(Character.toChars(ch)))
                } else {
                    val sc = AndroidKeyMap.scancode(event.keyCode, event.scanCode) ?: return
                    pressKey(sc)
                }
            }
        }
    }

    /** A real keyboard: each key goes down and up on the PC as it does here (repeats included). */
    override fun hardwareKey(event: KeyEvent): Boolean {
        if (event.keyCode == KeyEvent.KEYCODE_BACK) return false
        val sc = AndroidKeyMap.scancode(event.keyCode, event.scanCode) ?: return false
        when (event.action) {
            KeyEvent.ACTION_DOWN -> {
                heldKeys.add(sc)
                send { Native.key(it, sc, true) }
            }
            // Already let go (the window lost focus meanwhile): the PC must not get it twice.
            KeyEvent.ACTION_UP -> if (heldKeys.remove(sc)) send { Native.key(it, sc, false) }
            else -> return false
        }
        return true
    }

    /**
     * Lets go of everything held down on the PC, once: real keyboard keys, mouse buttons,
     * a finger's held button and the Ctrl, Shift... held with it. Called when the window
     * loses focus, pauses or closes, since the releases themselves may then never come here.
     */
    private fun releaseHeld() {
        surface.releaseMouseButtons()
        // A finger drag lets its button go here, and the modifiers held with it (see button).
        surface.cancelGestures()
        for (sc in heldKeys.toList().asReversed()) send { Native.key(it, sc, false) }
        heldKeys.clear()
        if (buttonMods.isNotEmpty()) {
            for (m in buttonMods.asReversed()) send { Native.key(it, m, false) }
            buttonMods = emptyList()
            consumeModifiers()
        }
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        // A mouse's back button also comes as BACK. It already went to the PC as a button
        // (see SessionSurface.onMouse), so here it neither goes back nor ends the session.
        if (event.keyCode == KeyEvent.KEYCODE_BACK && event.isFromSource(InputDevice.SOURCE_MOUSE)) return true
        if (event.keyCode == KeyEvent.KEYCODE_BACK) {
            if (event.action == KeyEvent.ACTION_UP && !event.isCanceled) guarded { onBackRequested() }
            return true
        }
        // A real keyboard's key that did not go through the picture view (focus elsewhere).
        if (SessionSurface.isHardware(event) && hardwareKey(event)) return true
        return super.dispatchKeyEvent(event)
    }

    @Deprecated("Back is handled in dispatchKeyEvent; this catches any other route.")
    override fun onBackPressed() {
        guarded { onBackRequested() }
    }

    private fun onBackRequested() {
        when (backPolicy.onBack(SystemClock.uptimeMillis(), toolbar.visibility == View.VISIBLE, keyboardOpen)) {
            BackAction.CLOSE_TOOLBAR -> setToolbarOpen(false)
            BackAction.HIDE_KEYBOARD -> hideKeyboard()
            BackAction.ARM -> Toast.makeText(this, R.string.back_again, Toast.LENGTH_SHORT).show()
            BackAction.DISCONNECT -> disconnect()
        }
    }

    private fun pressKey(scancode: Int) {
        sendActions(KeyPlan.forKey(scancode, mods.held()))
        consumeModifiers()
    }

    private fun sendActions(actions: List<KeyAction>) {
        for (a in actions) send { Native.key(it, a.scancode, a.down) }
    }

    private fun sendPointer() = send { Native.mouseAbs(it, pointer.absX, pointer.absY) }

    /**
     * Calls the library with this screen's live handle. Nothing before start returns, and
     * nothing once the run ended or was given up (a handle that came after ENDED included).
     */
    private inline fun send(block: (Long) -> Unit) {
        if (ended) return
        val h = run?.usableHandle ?: 0L
        if (h == 0L) return
        try {
            block(h)
        } catch (e: Exception) {
            // Input is best effort.
        } catch (e: LinkageError) {
            // Input is best effort.
        }
    }

    private fun showKeyboard() {
        surface.requestFocus()
        val imm = getSystemService(InputMethodManager::class.java) ?: return
        imm.showSoftInput(surface, 0)
        keyboardOpen = true
    }

    private fun hideKeyboard() {
        val imm = getSystemService(InputMethodManager::class.java)
        imm?.hideSoftInputFromWindow(surface.windowToken, 0)
        surface.resetCompose()
        keyboardOpen = false
    }

    // ---- Toolbar -----------------------------------------------------------------------------

    private fun buildToolbar() {
        findViewById<Button>(R.id.tbKeyboard).setOnClickListener { guarded { toggleKeyboard() } }
        findViewById<Button>(R.id.tbDisconnect).setOnClickListener { guarded { disconnect() } }
        tbMode.setOnClickListener {
            guarded {
                val next = if (interpreter.mode == TouchMode.TRACKPAD) TouchMode.DIRECT else TouchMode.TRACKPAD
                interpreter.setMode(next)
                prefs.touchMode = next
                updateModeLabel()
            }
        }
        updateModeLabel()

        addKey(getString(R.string.key_esc), Sc.ESC)
        addKey(getString(R.string.key_tab), Sc.TAB)
        addModifier(Modifier.CTRL, R.string.key_ctrl)
        addModifier(Modifier.ALT, R.string.key_alt)
        addModifier(Modifier.SHIFT, R.string.key_shift)
        addModifier(Modifier.WIN, R.string.key_win)
        addKey(getString(R.string.key_del), Sc.DELETE)
        addKey(getString(R.string.key_left), Sc.LEFT)
        addKey(getString(R.string.key_up), Sc.UP)
        addKey(getString(R.string.key_down), Sc.DOWN)
        addKey(getString(R.string.key_right), Sc.RIGHT)
        addKey(getString(R.string.key_home), Sc.HOME)
        addKey(getString(R.string.key_end), Sc.END)
        addKey(getString(R.string.key_pgup), Sc.PAGE_UP)
        addKey(getString(R.string.key_pgdn), Sc.PAGE_DOWN)
        for (n in 1..12) addKey(getString(R.string.key_f, n), Sc.f(n))
        refreshModifierKeys()
    }

    private fun updateModeLabel() {
        tbMode.setText(if (interpreter.mode == TouchMode.TRACKPAD) R.string.touch_trackpad else R.string.touch_direct)
    }

    private fun addKey(label: String, scancode: Int) {
        keyButton(label).setOnClickListener { guarded { pressKey(scancode) } }
    }

    private fun addModifier(m: Modifier, label: Int) {
        val b = keyButton(getString(label))
        b.setOnClickListener {
            guarded {
                mods.tap(m)
                refreshModifierKeys()
            }
        }
        b.setOnLongClickListener {
            guarded {
                mods.longPress(m)
                refreshModifierKeys()
            }
            true
        }
        modifierKeys[m] = b
    }

    private fun keyButton(label: String): Button {
        val b = Button(this)
        b.text = label
        b.isAllCaps = false
        b.isFocusable = false
        b.minWidth = 0
        b.minimumWidth = dp(KEY_MIN_DP)
        b.minHeight = 0
        b.minimumHeight = dp(KEY_MIN_DP)
        b.setPadding(dp(10), 0, dp(10), 0)
        b.setTextSize(TypedValue.COMPLEX_UNIT_SP, KEY_TEXT_SP)
        b.setTextColor(getColor(R.color.text_primary))
        b.background = keyBackground(R.color.key_bg)
        val lp = LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, dp(KEY_MIN_DP))
        lp.marginEnd = dp(4)
        keysRow.addView(b, lp)
        return b
    }

    private fun keyBackground(colorRes: Int): GradientDrawable = GradientDrawable().apply {
        cornerRadius = dp(6).toFloat()
        setColor(getColor(colorRes))
    }

    private fun consumeModifiers() {
        if (!mods.any) return
        mods.consume()
        refreshModifierKeys()
    }

    private fun refreshModifierKeys() {
        for ((m, b) in modifierKeys) {
            val color = when (mods.state(m)) {
                ModState.OFF -> R.color.key_bg
                ModState.ONCE -> R.color.key_bg_active
                ModState.LOCKED -> R.color.key_bg_locked
            }
            b.background = keyBackground(color)
            b.isSelected = mods.state(m) != ModState.OFF
        }
    }

    private fun setToolbarOpen(open: Boolean) {
        toolbar.visibility = if (open) View.VISIBLE else View.GONE
    }

    // ---- The toolbar's handle ------------------------------------------------------------------

    private fun setupHandle() {
        val slop = ViewConfiguration.get(this).scaledTouchSlop.toFloat()
        handleView.setOnClickListener { guarded { setToolbarOpen(toolbar.visibility != View.VISIBLE) } }
        handleView.setOnTouchListener(object : View.OnTouchListener {
            private var downX = 0f
            private var downY = 0f
            private var startX = 0f
            private var startY = 0f

            override fun onTouch(v: View, e: MotionEvent): Boolean {
                when (e.actionMasked) {
                    MotionEvent.ACTION_DOWN -> {
                        downX = e.rawX
                        downY = e.rawY
                        startX = v.left + v.translationX
                        startY = v.top + v.translationY
                        handleDragging = false
                    }
                    MotionEvent.ACTION_MOVE -> {
                        val dx = e.rawX - downX
                        val dy = e.rawY - downY
                        if (!handleDragging && hypot(dx, dy) > slop) handleDragging = true
                        if (handleDragging) {
                            v.translationX = (startX + dx).coerceIn(handleMinX(), handleMaxX()) - v.left
                            v.translationY = (startY + dy).coerceIn(handleMinY(), handleVisibleMaxY()) - v.top
                        }
                    }
                    MotionEvent.ACTION_UP -> {
                        if (handleDragging) {
                            handleDragging = false
                            val x = v.left + v.translationX
                            val y = v.top + v.translationY
                            prefs.handleLeft = x + v.width / 2f < (handleMinX() + handleMaxX() + v.width) / 2f
                            val range = handleMaxY() - handleMinY()
                            prefs.handleFraction = if (range > 0f) ((y - handleMinY()) / range).coerceIn(0f, 1f) else 0.5f
                            guarded { placeHandle() }
                        } else {
                            v.performClick()
                        }
                    }
                    MotionEvent.ACTION_CANCEL -> {
                        handleDragging = false
                        guarded { placeHandle() }
                    }
                }
                return true
            }
        })
    }

    private fun handleMinX() = overlay.paddingLeft.toFloat()
    private fun handleMaxX() = max(handleMinX(), (overlay.width - overlay.paddingRight - handleView.width).toFloat())
    private fun handleMinY() = overlay.paddingTop.toFloat()
    private fun handleMaxY() = max(handleMinY(), (overlay.height - overlay.paddingBottom - handleView.height).toFloat())

    /** The lowest the handle may sit now: above the on-screen keyboard while it is up. */
    private fun handleVisibleMaxY(): Float {
        if (imeHeight <= 0) return handleMaxY()
        val aboveKeyboard = (overlay.height - imeHeight - handleView.height).toFloat()
        return max(handleMinY(), min(handleMaxY(), aboveKeyboard))
    }

    /**
     * Puts the handle against its saved edge, at its saved height (kept as a share of the
     * whole height), raised above the on-screen keyboard while it is up.
     */
    private fun placeHandle() {
        // A layout pass (a new statistics line, say) must not pull the handle out of the finger.
        if (handleDragging || overlay.width <= 0 || handleView.width <= 0) return
        val x = if (prefs.handleLeft) handleMinX() else handleMaxX()
        val y = (handleMinY() + prefs.handleFraction * (handleMaxY() - handleMinY())).coerceAtMost(handleVisibleMaxY())
        handleView.translationX = x - handleView.left
        handleView.translationY = y - handleView.top
        // Dragging the handle must not start the system's back gesture at the screen edge.
        handleView.systemGestureExclusionRects = listOf(Rect(0, 0, handleView.width, handleView.height))
    }

    /**
     * Keeps the system's back gesture off the middle of the left and right edges, in both
     * touch modes, so a finger coming in from an edge stays with the PC. Android honours at
     * most 200 dp of height per edge for the whole window, so the bands leave room for the
     * handle's own rect.
     */
    private fun updateEdgeExclusion() {
        val w = surface.width
        val h = surface.height
        if (w <= 0 || h <= 0) return
        val band = (dp(EDGE_LIMIT_DP) - handleView.height).coerceIn(0, h)
        val edge = dp(EDGE_WIDTH_DP).coerceAtMost(w / 2)
        val top = (h - band) / 2
        surface.systemGestureExclusionRects = listOf(
            Rect(0, top, edge, top + band),
            Rect(w - edge, top, w, top + band),
        )
    }

    // ---- Ending ------------------------------------------------------------------------------

    private fun disconnect() {
        if (disconnecting) return
        disconnecting = true
        hideKeyboard()
        setToolbarOpen(false)
        showStatus(getString(R.string.disconnecting))
        releaseHeld()
        val r = run
        if (ended || r == null || r.usableHandle == 0L) {
            // Not started yet (still waiting for an older run) or already over.
            NativeRuns.registry.cancel(startWhenIdle)
            ended = true
            finish()
            return
        }
        NativeRuns.stop(r, DISCONNECT_WAIT_MS)
        main.postDelayed(finishFallback, DISCONNECT_WAIT_MS)
    }

    override fun onStop() {
        super.onStop()
        // No background session: leaving this screen ends it. The run stays counted until
        // its ENDED, or until the wait after the stop runs out (NativeRuns.stop), so a new
        // start waits for it but never forever; its late calls are dropped.
        guarded {
            releaseHeld()
            val r = run
            if (r != null && !ended) NativeRuns.stop(r, DISCONNECT_WAIT_MS)
            r?.dead = true
            ended = true
            NativeRuns.registry.cancel(startWhenIdle)
            decoder.release()
        }
        if (!isFinishing) finish()
    }

    override fun onDestroy() {
        NativeRuns.registry.cancel(startWhenIdle)
        run?.dead = true
        main.removeCallbacksAndMessages(null)
        guarded {
            decoder.release()
            videoSurface?.release()
            videoSurface = null
        }
        surface.host = null
        surface.interpreter = null
        super.onDestroy()
    }

    private fun showStatus(text: String) {
        status.text = text
        status.visibility = View.VISIBLE
    }

    private fun dp(v: Int): Int = (v * density + 0.5f).toInt()

    private companion object {
        const val STATE_CONNECTING = 1
        const val STATE_CONNECTED = 2
        const val STATE_RECONNECTING = 3
        const val STATE_ENDED = 4

        const val ZOOMED = 1.01f
        const val WHEEL_DP_PER_NOTCH = 24f
        const val FOLLOW_MARGIN_DP = 48f
        const val KEY_MIN_DP = 40
        const val KEY_TEXT_SP = 14f
        const val MAX_DECODER_TRIES = 5
        const val DECODER_RETRY_MS = 1000L
        const val DISCONNECT_WAIT_MS = 3000L
        const val START_ANSWER_MS = 5000L
        const val EDGE_LIMIT_DP = 200
        const val EDGE_WIDTH_DP = 48
    }
}
