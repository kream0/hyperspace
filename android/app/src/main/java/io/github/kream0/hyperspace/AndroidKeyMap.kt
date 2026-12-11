package io.github.kream0.hyperspace

import android.view.KeyEvent

/**
 * Hardware and on-screen key codes to PC "set 1" scancodes.
 *
 * Only KeyEvent's constants are used here (the compiler copies their values), so this
 * object runs in plain unit tests.
 */
object AndroidKeyMap {
    /**
     * The scancode for a key, by its position on the keyboard.
     *
     * [linuxScanCode] is KeyEvent.getScanCode(): the Linux key number of a physical key,
     * 0 for keys made by software. Linux numbers 1 to 88 are the set 1 scancodes, so a
     * physical key is sent by where it sits, whatever layout the phone applies to it
     * (Android's French layout turns the key at the Q position into KEYCODE_A, which the
     * key code table alone would send as the PC's A position).
     */
    fun scancode(keyCode: Int, linuxScanCode: Int): Int? {
        fromLinux(linuxScanCode)?.let { return it }
        return byKeyCode[keyCode]
    }

    /** Linux key number to set 1 scancode, or null when unknown. */
    fun fromLinux(code: Int): Int? = when (code) {
        in 1..83, in 86..88 -> code
        else -> linuxExtended[code]
    }

    private val linuxExtended: Map<Int, Int> = mapOf(
        96 to Sc.KP_ENTER,
        97 to Sc.RCTRL,
        98 to 0x135, // keypad /
        99 to 0x137, // Print Screen
        100 to Sc.ALTGR,
        102 to Sc.HOME,
        103 to Sc.UP,
        104 to Sc.PAGE_UP,
        105 to Sc.LEFT,
        106 to Sc.RIGHT,
        107 to Sc.END,
        108 to Sc.DOWN,
        109 to Sc.PAGE_DOWN,
        110 to Sc.INSERT,
        111 to Sc.DELETE,
        125 to Sc.LWIN,
        126 to Sc.RWIN,
        127 to 0x15D, // menu key
    )

    private val byKeyCode: Map<Int, Int> = buildMap {
        val letters = intArrayOf(
            0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32,
            0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
        )
        for (i in 0 until 26) put(KeyEvent.KEYCODE_A + i, letters[i])
        for (i in 1..9) put(KeyEvent.KEYCODE_0 + i, 0x01 + i)
        put(KeyEvent.KEYCODE_0, 0x0B)
        for (n in 1..12) put(KeyEvent.KEYCODE_F1 + n - 1, Sc.f(n))
        put(KeyEvent.KEYCODE_GRAVE, 0x29)
        put(KeyEvent.KEYCODE_MINUS, 0x0C)
        put(KeyEvent.KEYCODE_EQUALS, 0x0D)
        put(KeyEvent.KEYCODE_LEFT_BRACKET, 0x1A)
        put(KeyEvent.KEYCODE_RIGHT_BRACKET, 0x1B)
        put(KeyEvent.KEYCODE_BACKSLASH, 0x2B)
        put(KeyEvent.KEYCODE_SEMICOLON, 0x27)
        put(KeyEvent.KEYCODE_APOSTROPHE, 0x28)
        put(KeyEvent.KEYCODE_COMMA, 0x33)
        put(KeyEvent.KEYCODE_PERIOD, 0x34)
        put(KeyEvent.KEYCODE_SLASH, 0x35)
        put(KeyEvent.KEYCODE_SPACE, Sc.SPACE)
        put(KeyEvent.KEYCODE_TAB, Sc.TAB)
        put(KeyEvent.KEYCODE_ENTER, Sc.ENTER)
        put(KeyEvent.KEYCODE_DEL, Sc.BACKSPACE)
        put(KeyEvent.KEYCODE_FORWARD_DEL, Sc.DELETE)
        put(KeyEvent.KEYCODE_ESCAPE, Sc.ESC)
        put(KeyEvent.KEYCODE_SHIFT_LEFT, Sc.LSHIFT)
        put(KeyEvent.KEYCODE_SHIFT_RIGHT, Sc.RSHIFT)
        put(KeyEvent.KEYCODE_CTRL_LEFT, Sc.LCTRL)
        put(KeyEvent.KEYCODE_CTRL_RIGHT, Sc.RCTRL)
        put(KeyEvent.KEYCODE_ALT_LEFT, Sc.LALT)
        put(KeyEvent.KEYCODE_ALT_RIGHT, Sc.ALTGR)
        put(KeyEvent.KEYCODE_META_LEFT, Sc.LWIN)
        put(KeyEvent.KEYCODE_META_RIGHT, Sc.RWIN)
        put(KeyEvent.KEYCODE_CAPS_LOCK, Sc.CAPS_LOCK)
        put(KeyEvent.KEYCODE_NUM_LOCK, 0x45)
        put(KeyEvent.KEYCODE_SCROLL_LOCK, 0x46)
        put(KeyEvent.KEYCODE_SYSRQ, 0x137)
        put(KeyEvent.KEYCODE_DPAD_UP, Sc.UP)
        put(KeyEvent.KEYCODE_DPAD_DOWN, Sc.DOWN)
        put(KeyEvent.KEYCODE_DPAD_LEFT, Sc.LEFT)
        put(KeyEvent.KEYCODE_DPAD_RIGHT, Sc.RIGHT)
        put(KeyEvent.KEYCODE_MOVE_HOME, Sc.HOME)
        put(KeyEvent.KEYCODE_MOVE_END, Sc.END)
        put(KeyEvent.KEYCODE_PAGE_UP, Sc.PAGE_UP)
        put(KeyEvent.KEYCODE_PAGE_DOWN, Sc.PAGE_DOWN)
        put(KeyEvent.KEYCODE_INSERT, Sc.INSERT)
        val pad = intArrayOf(0x52, 0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49)
        for (i in 0..9) put(KeyEvent.KEYCODE_NUMPAD_0 + i, pad[i])
        put(KeyEvent.KEYCODE_NUMPAD_DOT, 0x53)
        put(KeyEvent.KEYCODE_NUMPAD_DIVIDE, 0x135)
        put(KeyEvent.KEYCODE_NUMPAD_MULTIPLY, 0x37)
        put(KeyEvent.KEYCODE_NUMPAD_SUBTRACT, 0x4A)
        put(KeyEvent.KEYCODE_NUMPAD_ADD, 0x4E)
        put(KeyEvent.KEYCODE_NUMPAD_ENTER, Sc.KP_ENTER)
    }
}
