package io.github.kream0.hyperspace

/** PC "set 1" scancodes. Extended keys carry bit 0x100. */
object Sc {
    const val ESC = 0x01
    const val BACKSPACE = 0x0E
    const val TAB = 0x0F
    const val ENTER = 0x1C
    const val LCTRL = 0x1D
    const val LSHIFT = 0x2A
    const val RSHIFT = 0x36
    const val LALT = 0x38
    const val SPACE = 0x39
    const val CAPS_LOCK = 0x3A
    const val F1 = 0x3B
    const val F11 = 0x57
    const val F12 = 0x58
    const val INTL_BACKSLASH = 0x56
    const val KP_ENTER = 0x11C
    const val RCTRL = 0x11D
    const val ALTGR = 0x138
    const val HOME = 0x147
    const val UP = 0x148
    const val PAGE_UP = 0x149
    const val LEFT = 0x14B
    const val RIGHT = 0x14D
    const val END = 0x14F
    const val DOWN = 0x150
    const val PAGE_DOWN = 0x151
    const val INSERT = 0x152
    const val DELETE = 0x153
    const val LWIN = 0x15B
    const val RWIN = 0x15C

    /** F1..F12. */
    fun f(n: Int): Int = when (n) {
        in 1..10 -> F1 + n - 1
        11 -> F11
        12 -> F12
        else -> throw IllegalArgumentException("no F$n key")
    }
}

/** One key press on the PC: a scancode, with Shift and/or AltGr held around it. */
data class Stroke(val scancode: Int, val shift: Boolean = false, val altGr: Boolean = false)

/** One key event sent to the PC. */
data class KeyAction(val scancode: Int, val down: Boolean)

/** The keyboard layout set on the PC. Typed characters are turned into keys for it. */
enum class PcLayout(val prefValue: String) {
    US_QWERTY("us"),
    FR_AZERTY("fr");

    companion object {
        fun fromPref(value: String?): PcLayout? = entries.firstOrNull { it.prefValue == value }

        /** French AZERTY when the phone speaks French, otherwise US QWERTY. */
        fun defaultFor(language: String): PcLayout = if (language == "fr") FR_AZERTY else US_QWERTY
    }
}

/**
 * Character tables: which keys produce a character on the PC, for each layout.
 * A character maps to a list of strokes, because some need a dead key first.
 */
object KeyLayouts {
    private val us: Map<Char, List<Stroke>> = buildUs()
    private val fr: Map<Char, List<Stroke>> = buildFr()

    /** The strokes that type [c] with [layout], or null when the layout cannot type it. */
    fun strokes(layout: PcLayout, c: Char): List<Stroke>? = when (layout) {
        PcLayout.US_QWERTY -> us[c]
        PcLayout.FR_AZERTY -> fr[c]
    }

    /** Same as [strokes] for a Unicode code point (characters outside the BMP are never typeable). */
    fun strokes(layout: PcLayout, codePoint: Int): List<Stroke>? =
        if (codePoint in 0..0xFFFF) strokes(layout, codePoint.toChar()) else null

    private fun common(m: HashMap<Char, List<Stroke>>) {
        m[' '] = listOf(Stroke(Sc.SPACE))
        m[Char(0x00A0)] = listOf(Stroke(Sc.SPACE)) // no-break space
        m[Char(0x202F)] = listOf(Stroke(Sc.SPACE)) // narrow no-break space
        m['\n'] = listOf(Stroke(Sc.ENTER))
        m['\t'] = listOf(Stroke(Sc.TAB))
    }

    private fun letters(m: HashMap<Char, List<Stroke>>, rows: List<Pair<String, Int>>) {
        for ((row, first) in rows) {
            row.forEachIndexed { i, ch ->
                m[ch] = listOf(Stroke(first + i))
                m[ch.uppercaseChar()] = listOf(Stroke(first + i, shift = true))
            }
        }
    }

    private fun buildUs(): Map<Char, List<Stroke>> {
        val m = HashMap<Char, List<Stroke>>()
        fun put(c: Char, sc: Int, shift: Boolean = false) {
            m[c] = listOf(Stroke(sc, shift))
        }
        letters(m, listOf("qwertyuiop" to 0x10, "asdfghjkl" to 0x1E, "zxcvbnm" to 0x2C))
        "1234567890".forEachIndexed { i, ch -> put(ch, 0x02 + i) }
        "!@#$%^&*()".forEachIndexed { i, ch -> put(ch, 0x02 + i, shift = true) }
        put('-', 0x0C); put('_', 0x0C, true)
        put('=', 0x0D); put('+', 0x0D, true)
        put('[', 0x1A); put('{', 0x1A, true)
        put(']', 0x1B); put('}', 0x1B, true)
        put(';', 0x27); put(':', 0x27, true)
        put('\'', 0x28); put('"', 0x28, true)
        put('`', 0x29); put('~', 0x29, true)
        put('\\', 0x2B); put('|', 0x2B, true)
        put(',', 0x33); put('<', 0x33, true)
        put('.', 0x34); put('>', 0x34, true)
        put('/', 0x35); put('?', 0x35, true)
        common(m)
        return m
    }

    /** French AZERTY as Windows sets it up (kbdfr). */
    private fun buildFr(): Map<Char, List<Stroke>> {
        val m = HashMap<Char, List<Stroke>>()
        fun put(c: Char, sc: Int, shift: Boolean = false, altGr: Boolean = false) {
            m[c] = listOf(Stroke(sc, shift, altGr))
        }
        letters(m, listOf("azertyuiop" to 0x10, "qsdfghjklm" to 0x1E, "wxcvbn" to 0x2C))
        // Digit row: the signs come without Shift, the digits need Shift.
        "&é\"'(-è_çà".forEachIndexed { i, ch -> put(ch, 0x02 + i) }
        "1234567890".forEachIndexed { i, ch -> put(ch, 0x02 + i, shift = true) }
        put('²', 0x29)
        put(')', 0x0C); put('°', 0x0C, shift = true); put(']', 0x0C, altGr = true)
        put('=', 0x0D); put('+', 0x0D, shift = true); put('}', 0x0D, altGr = true)
        put('#', 0x04, altGr = true)
        put('{', 0x05, altGr = true)
        put('[', 0x06, altGr = true)
        put('|', 0x07, altGr = true)
        put('\\', 0x09, altGr = true)
        put('^', 0x0A, altGr = true) // AltGr+9 gives a plain ^, not the dead key
        put('@', 0x0B, altGr = true)
        put('€', 0x12, altGr = true)
        put('$', 0x1B); put('£', 0x1B, shift = true); put('¤', 0x1B, altGr = true)
        put('ù', 0x28); put('%', 0x28, shift = true)
        put('*', 0x2B); put('µ', 0x2B, shift = true)
        put('<', Sc.INTL_BACKSLASH); put('>', Sc.INTL_BACKSLASH, shift = true)
        put(',', 0x32); put('?', 0x32, shift = true)
        put(';', 0x33); put('.', 0x33, shift = true)
        put(':', 0x34); put('/', 0x34, shift = true)
        put('!', 0x35); put('§', 0x35, shift = true)
        common(m)

        // Dead keys. AltGr+é (~) and AltGr+è (`) are dead keys on Windows: a Space after
        // them gives the plain sign. ^ (0x1A) and ¨ (Shift+0x1A) combine with a vowel.
        val circumflex = Stroke(0x1A)
        val diaeresis = Stroke(0x1A, shift = true)
        val grave = Stroke(0x08, altGr = true)
        val tilde = Stroke(0x03, altGr = true)
        m['~'] = listOf(tilde, Stroke(Sc.SPACE))
        m['`'] = listOf(grave, Stroke(Sc.SPACE))
        m['¨'] = listOf(diaeresis, Stroke(Sc.SPACE))
        fun dead(key: Stroke, bases: String, results: String) {
            require(bases.length == results.length)
            bases.forEachIndexed { i, base ->
                val target = results[i]
                val baseStrokes = m[base] ?: error("no base letter $base")
                if (target !in m) m[target] = listOf(key) + baseStrokes
            }
        }
        dead(circumflex, "aeiouAEIOU", "âêîôûÂÊÎÔÛ")
        dead(diaeresis, "aeiouyAEIOU", "äëïöüÿÄËÏÖÜ")
        dead(grave, "aeiouAEIOU", "àèìòùÀÈÌÒÙ")
        dead(tilde, "anoANO", "ãñõÃÑÕ")
        return m
    }
}

/** Turns strokes into the key events sent to the PC. */
object KeyPlan {
    /**
     * The events for one character typed as [strokes], with the modifier scancodes
     * [held] (the toolbar's Ctrl, Alt, Shift, Win) pressed around the whole character.
     */
    fun forStrokes(strokes: List<Stroke>, held: List<Int> = emptyList()): List<KeyAction> {
        val out = ArrayList<KeyAction>(strokes.size * 6 + held.size * 2)
        for (m in held) out += KeyAction(m, true)
        val shiftHeld = Sc.LSHIFT in held
        for (s in strokes) {
            val addShift = s.shift && !shiftHeld
            if (addShift) out += KeyAction(Sc.LSHIFT, true)
            if (s.altGr) out += KeyAction(Sc.ALTGR, true)
            out += KeyAction(s.scancode, true)
            out += KeyAction(s.scancode, false)
            if (s.altGr) out += KeyAction(Sc.ALTGR, false)
            if (addShift) out += KeyAction(Sc.LSHIFT, false)
        }
        for (m in held.asReversed()) out += KeyAction(m, false)
        return out
    }

    /** One key pressed and released, with [held] modifiers around it. */
    fun forKey(scancode: Int, held: List<Int> = emptyList()): List<KeyAction> =
        forStrokes(listOf(Stroke(scancode)), held)
}
