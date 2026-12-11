package io.github.kream0.hyperspace

/** The toolbar's modifier keys, in the order they are pressed. */
enum class Modifier(val scancode: Int) {
    CTRL(Sc.LCTRL),
    ALT(Sc.LALT),
    SHIFT(Sc.LSHIFT),
    WIN(Sc.LWIN),
}

enum class ModState { OFF, ONCE, LOCKED }

/**
 * Sticky modifiers: a tap arms one for the next key, a long press locks it until it is
 * tapped again.
 */
class StickyModifiers {
    private val states = HashMap<Modifier, ModState>()

    fun state(m: Modifier): ModState = states[m] ?: ModState.OFF

    /** Tap: OFF arms it, ONCE or LOCKED turns it off. */
    fun tap(m: Modifier) {
        states[m] = if (state(m) == ModState.OFF) ModState.ONCE else ModState.OFF
    }

    /** Long press: locks it, or unlocks it when it was locked. */
    fun longPress(m: Modifier) {
        states[m] = if (state(m) == ModState.LOCKED) ModState.OFF else ModState.LOCKED
    }

    /** Scancodes of the modifiers that apply to the next key, in press order. */
    fun held(): List<Int> = Modifier.entries.filter { state(it) != ModState.OFF }.map { it.scancode }

    val any: Boolean get() = Modifier.entries.any { state(it) != ModState.OFF }

    /** A key went out: the armed (not locked) modifiers are used up. */
    fun consume() {
        for (m in Modifier.entries) if (state(m) == ModState.ONCE) states[m] = ModState.OFF
    }

    fun clear() = states.clear()
}

/** What Back does in a session. */
enum class BackAction { CLOSE_TOOLBAR, HIDE_KEYBOARD, ARM, DISCONNECT }

/** Back closes the toolbar, then the keyboard; pressed twice within 2 s it disconnects. */
class BackPolicy(private val windowMs: Long = 2000L) {
    private var armedAt = Long.MIN_VALUE

    fun onBack(nowMs: Long, toolbarOpen: Boolean, keyboardOpen: Boolean): BackAction {
        if (toolbarOpen) return BackAction.CLOSE_TOOLBAR
        if (keyboardOpen) return BackAction.HIDE_KEYBOARD
        if (armedAt != Long.MIN_VALUE && nowMs - armedAt in 0..windowMs) {
            armedAt = Long.MIN_VALUE
            return BackAction.DISCONNECT
        }
        armedAt = nowMs
        return BackAction.ARM
    }
}

/**
 * Follows an input method's composing text, so that only the change is typed on the PC.
 * Most keyboards commit text directly for this field; some still compose.
 */
class ComposeTracker {
    var composing: String = ""
        private set

    /** The composing text became [text]: returns (removed, added) relative to what is on the PC. */
    fun setComposing(text: CharSequence): Pair<String, String> {
        val new = text.toString()
        val p = commonPrefix(composing, new)
        val out = composing.substring(p) to new.substring(p)
        composing = new
        return out
    }

    /** [text] is committed (replacing any composing text). */
    fun commit(text: CharSequence): Pair<String, String> {
        val out = setComposing(text)
        composing = ""
        return out
    }

    /** The composing text is kept as it is. */
    fun finish() {
        composing = ""
    }

    private fun commonPrefix(a: String, b: String): Int {
        val n = minOf(a.length, b.length)
        var i = 0
        while (i < n && a[i] == b[i]) i++
        // Never split a surrogate pair.
        if (i > 0 && i < n && Character.isHighSurrogate(a[i - 1])) i--
        return i
    }
}
