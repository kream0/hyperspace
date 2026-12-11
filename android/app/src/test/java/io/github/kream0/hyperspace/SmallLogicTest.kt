package io.github.kream0.hyperspace

import android.view.KeyEvent
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import java.nio.ByteBuffer

class SmallLogicTest {
    @Test
    fun stickyModifiers() {
        val m = StickyModifiers()
        m.tap(Modifier.SHIFT)
        m.tap(Modifier.CTRL)
        assertEquals(listOf(Sc.LCTRL, Sc.LSHIFT), m.held())
        m.consume()
        assertEquals(emptyList<Int>(), m.held())

        m.longPress(Modifier.ALT)
        assertEquals(ModState.LOCKED, m.state(Modifier.ALT))
        m.consume()
        assertEquals(listOf(Sc.LALT), m.held())
        m.tap(Modifier.ALT)
        assertEquals(ModState.OFF, m.state(Modifier.ALT))

        m.tap(Modifier.WIN)
        m.tap(Modifier.WIN)
        assertEquals(ModState.OFF, m.state(Modifier.WIN))
        m.longPress(Modifier.WIN)
        m.longPress(Modifier.WIN)
        assertEquals(ModState.OFF, m.state(Modifier.WIN))
    }

    @Test
    fun backPolicy() {
        val b = BackPolicy()
        assertEquals(BackAction.CLOSE_TOOLBAR, b.onBack(0, toolbarOpen = true, keyboardOpen = true))
        assertEquals(BackAction.HIDE_KEYBOARD, b.onBack(10, toolbarOpen = false, keyboardOpen = true))
        assertEquals(BackAction.ARM, b.onBack(1000, toolbarOpen = false, keyboardOpen = false))
        assertEquals(BackAction.DISCONNECT, b.onBack(2500, toolbarOpen = false, keyboardOpen = false))
        assertEquals(BackAction.ARM, b.onBack(5000, toolbarOpen = false, keyboardOpen = false))
        assertEquals(BackAction.ARM, b.onBack(7500, toolbarOpen = false, keyboardOpen = false))
        assertEquals(BackAction.DISCONNECT, b.onBack(8000, toolbarOpen = false, keyboardOpen = false))
    }

    @Test
    fun composeTracker() {
        val c = ComposeTracker()
        assertEquals("" to "h", c.setComposing("h"))
        assertEquals("" to "e", c.setComposing("he"))
        assertEquals("e" to "a", c.setComposing("ha"))
        assertEquals("" to "t", c.commit("hat"))
        assertEquals("", c.composing)
        assertEquals("" to "x", c.commit("x"))
        c.setComposing("ab")
        c.finish()
        assertEquals("" to "c", c.setComposing("c"))
    }

    @Test
    fun cursorImageConversion() {
        val px = byteArrayOf(0x10, 0x20, 0x30, 0x80.toByte(), 0xFF.toByte(), 0, 0, 0xFF.toByte())
        assertArrayEquals(intArrayOf(0x80102030.toInt(), 0xFFFF0000.toInt()), CursorImage.rgbaToArgb(px, 2, 1))
        assertNull(CursorImage.rgbaToArgb(px, 2, 2))
        assertNull(CursorImage.rgbaToArgb(px, 0, 1))
        assertNull(CursorImage.rgbaToArgb(ByteArray(300 * 4), 300, 1))

        val direct = ByteBuffer.allocateDirect(8)
        direct.put(px)
        val img = CursorImage.from(2, 1, 5, -1, direct)!!
        assertArrayEquals(intArrayOf(0x80102030.toInt(), 0xFFFF0000.toInt()), img.argb)
        assertEquals(1, img.hotX)
        assertEquals(0, img.hotY)
        assertNull(CursorImage.from(4, 4, 0, 0, direct))
    }

    @Test
    fun androidKeyCodes() {
        assertEquals(0x1E, AndroidKeyMap.scancode(KeyEvent.KEYCODE_A, 0))
        assertEquals(0x10, AndroidKeyMap.scancode(KeyEvent.KEYCODE_Q, 0))
        assertEquals(0x0B, AndroidKeyMap.scancode(KeyEvent.KEYCODE_0, 0))
        assertEquals(0x02, AndroidKeyMap.scancode(KeyEvent.KEYCODE_1, 0))
        assertEquals(Sc.UP, AndroidKeyMap.scancode(KeyEvent.KEYCODE_DPAD_UP, 0))
        assertEquals(Sc.ALTGR, AndroidKeyMap.scancode(KeyEvent.KEYCODE_ALT_RIGHT, 0))
        assertEquals(Sc.LWIN, AndroidKeyMap.scancode(KeyEvent.KEYCODE_META_LEFT, 0))
        assertEquals(Sc.DELETE, AndroidKeyMap.scancode(KeyEvent.KEYCODE_FORWARD_DEL, 0))
        assertEquals(Sc.BACKSPACE, AndroidKeyMap.scancode(KeyEvent.KEYCODE_DEL, 0))
        assertEquals(0x58, AndroidKeyMap.scancode(KeyEvent.KEYCODE_F12, 0))
        assertEquals(Sc.KP_ENTER, AndroidKeyMap.scancode(KeyEvent.KEYCODE_NUMPAD_ENTER, 0))
        assertNull(AndroidKeyMap.scancode(KeyEvent.KEYCODE_VOLUME_UP, 0))
        assertNull(AndroidKeyMap.scancode(KeyEvent.KEYCODE_BACK, 0))
    }

    @Test
    fun linuxScanCodesWinByPosition() {
        // A French hardware layout reports the key left of Z as KEYCODE_A, but its
        // position (Linux 16) is the set 1 key 0x10.
        assertEquals(0x10, AndroidKeyMap.scancode(KeyEvent.KEYCODE_A, 16))
        assertEquals(Sc.INTL_BACKSLASH, AndroidKeyMap.scancode(KeyEvent.KEYCODE_UNKNOWN, 86))
        assertEquals(Sc.UP, AndroidKeyMap.scancode(KeyEvent.KEYCODE_DPAD_UP, 103))
        assertEquals(Sc.RCTRL, AndroidKeyMap.scancode(KeyEvent.KEYCODE_CTRL_RIGHT, 97))
        assertEquals(Sc.LWIN, AndroidKeyMap.scancode(KeyEvent.KEYCODE_META_LEFT, 125))
        assertNull(AndroidKeyMap.scancode(KeyEvent.KEYCODE_VOLUME_UP, 115))
    }

    @Test
    fun touchModePreference() {
        assertEquals(TouchMode.DIRECT, TouchMode.fromPref("direct"))
        assertEquals(TouchMode.TRACKPAD, TouchMode.fromPref(null))
        assertEquals(TouchMode.TRACKPAD, TouchMode.fromPref("other"))
    }
}
