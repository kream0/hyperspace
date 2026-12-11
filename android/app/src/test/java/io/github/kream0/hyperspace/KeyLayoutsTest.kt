package io.github.kream0.hyperspace

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class KeyLayoutsTest {
    private val us = PcLayout.US_QWERTY
    private val fr = PcLayout.FR_AZERTY

    @Test
    fun everyPrintableAsciiIsTypeableInBothLayouts() {
        for (layout in PcLayout.entries) {
            val missing = (0x20..0x7E).map { it.toChar() }.filter { KeyLayouts.strokes(layout, it) == null }
            assertTrue("$layout cannot type: $missing", missing.isEmpty())
        }
    }

    @Test
    fun frenchAccentedLettersAreTypeable() {
        val letters = "àâäçéèêëîïôöùûüÿœ€ÀÂÄÈÊËÎÏÔÖÙÛÜ"
        // œ is not on the Windows French layout: it is the one expected gap here.
        val missing = letters.filter { KeyLayouts.strokes(fr, it) == null }
        assertEquals("œ", missing)
    }

    @Test
    fun capitalEAcuteAndCCedillaNeedCapsLockSoAreNotTypeable() {
        assertNull(KeyLayouts.strokes(fr, 'É'))
        assertNull(KeyLayouts.strokes(fr, 'Ç'))
    }

    @Test
    fun usSpotChecks() {
        assertEquals(listOf(Stroke(0x10)), KeyLayouts.strokes(us, 'q'))
        assertEquals(listOf(Stroke(0x1E, shift = true)), KeyLayouts.strokes(us, 'A'))
        assertEquals(listOf(Stroke(0x02)), KeyLayouts.strokes(us, '1'))
        assertEquals(listOf(Stroke(0x03, shift = true)), KeyLayouts.strokes(us, '@'))
        assertEquals(listOf(Stroke(0x0B)), KeyLayouts.strokes(us, '0'))
        assertEquals(listOf(Stroke(0x29, shift = true)), KeyLayouts.strokes(us, '~'))
        assertEquals(listOf(Stroke(0x2B)), KeyLayouts.strokes(us, '\\'))
        assertEquals(listOf(Stroke(0x35, shift = true)), KeyLayouts.strokes(us, '?'))
        assertEquals(listOf(Stroke(Sc.SPACE)), KeyLayouts.strokes(us, ' '))
        assertEquals(listOf(Stroke(Sc.ENTER)), KeyLayouts.strokes(us, '\n'))
        assertNull(KeyLayouts.strokes(us, 'é'))
    }

    @Test
    fun frenchSpotChecks() {
        assertEquals(listOf(Stroke(0x10)), KeyLayouts.strokes(fr, 'a'))
        assertEquals(listOf(Stroke(0x1E)), KeyLayouts.strokes(fr, 'q'))
        assertEquals(listOf(Stroke(0x2C)), KeyLayouts.strokes(fr, 'w'))
        assertEquals(listOf(Stroke(0x11)), KeyLayouts.strokes(fr, 'z'))
        assertEquals(listOf(Stroke(0x27)), KeyLayouts.strokes(fr, 'm'))
        assertEquals(listOf(Stroke(0x02, shift = true)), KeyLayouts.strokes(fr, '1'))
        assertEquals(listOf(Stroke(0x0B, shift = true)), KeyLayouts.strokes(fr, '0'))
        assertEquals(listOf(Stroke(0x02)), KeyLayouts.strokes(fr, '&'))
        assertEquals(listOf(Stroke(0x03)), KeyLayouts.strokes(fr, 'é'))
        assertEquals(listOf(Stroke(0x04)), KeyLayouts.strokes(fr, '"'))
        assertEquals(listOf(Stroke(0x08)), KeyLayouts.strokes(fr, 'è'))
        assertEquals(listOf(Stroke(0x0A)), KeyLayouts.strokes(fr, 'ç'))
        assertEquals(listOf(Stroke(0x0B)), KeyLayouts.strokes(fr, 'à'))
        assertEquals(listOf(Stroke(0x0B, altGr = true)), KeyLayouts.strokes(fr, '@'))
        assertEquals(listOf(Stroke(0x0A, altGr = true)), KeyLayouts.strokes(fr, '^'))
        assertEquals(listOf(Stroke(0x04, altGr = true)), KeyLayouts.strokes(fr, '#'))
        assertEquals(listOf(Stroke(0x12, altGr = true)), KeyLayouts.strokes(fr, '€'))
        assertEquals(listOf(Stroke(0x56)), KeyLayouts.strokes(fr, '<'))
        assertEquals(listOf(Stroke(0x56, shift = true)), KeyLayouts.strokes(fr, '>'))
        assertEquals(listOf(Stroke(0x32, shift = true)), KeyLayouts.strokes(fr, '?'))
        assertEquals(listOf(Stroke(0x33, shift = true)), KeyLayouts.strokes(fr, '.'))
        assertEquals(listOf(Stroke(0x34, shift = true)), KeyLayouts.strokes(fr, '/'))
        assertEquals(listOf(Stroke(0x28)), KeyLayouts.strokes(fr, 'ù'))
    }

    @Test
    fun frenchDeadKeys() {
        assertEquals(listOf(Stroke(0x1A), Stroke(0x12)), KeyLayouts.strokes(fr, 'ê'))
        assertEquals(listOf(Stroke(0x1A), Stroke(0x16)), KeyLayouts.strokes(fr, 'û'))
        assertEquals(listOf(Stroke(0x1A, shift = true), Stroke(0x17)), KeyLayouts.strokes(fr, 'ï'))
        assertEquals(listOf(Stroke(0x1A, shift = true), Stroke(0x15)), KeyLayouts.strokes(fr, 'ÿ'))
        assertEquals(listOf(Stroke(0x1A), Stroke(0x12, shift = true)), KeyLayouts.strokes(fr, 'Ê'))
        assertEquals(listOf(Stroke(0x08, altGr = true), Stroke(0x10, shift = true)), KeyLayouts.strokes(fr, 'À'))
        assertEquals(listOf(Stroke(0x03, altGr = true), Stroke(Sc.SPACE)), KeyLayouts.strokes(fr, '~'))
        assertEquals(listOf(Stroke(0x08, altGr = true), Stroke(Sc.SPACE)), KeyLayouts.strokes(fr, '`'))
        assertEquals(listOf(Stroke(0x03, altGr = true), Stroke(0x31)), KeyLayouts.strokes(fr, 'ñ'))
        // The plain letters keep their own keys, not a dead-key sequence.
        assertEquals(listOf(Stroke(0x08)), KeyLayouts.strokes(fr, 'è'))
    }

    @Test
    fun codePointsOutsideTheBmpAreNotTypeable() {
        assertNull(KeyLayouts.strokes(us, 0x1F600))
        assertNotNull(KeyLayouts.strokes(us, 'a'.code))
    }

    @Test
    fun keyPlanWrapsShiftAndAltGr() {
        val a = KeyPlan.forStrokes(KeyLayouts.strokes(us, 'A')!!)
        assertEquals(
            listOf(
                KeyAction(Sc.LSHIFT, true), KeyAction(0x1E, true),
                KeyAction(0x1E, false), KeyAction(Sc.LSHIFT, false),
            ),
            a,
        )
        val at = KeyPlan.forStrokes(KeyLayouts.strokes(fr, '@')!!)
        assertEquals(
            listOf(
                KeyAction(Sc.ALTGR, true), KeyAction(0x0B, true),
                KeyAction(0x0B, false), KeyAction(Sc.ALTGR, false),
            ),
            at,
        )
    }

    @Test
    fun keyPlanHoldsToolbarModifiersAroundTheWholeCharacter() {
        val plan = KeyPlan.forStrokes(KeyLayouts.strokes(us, 'c')!!, listOf(Sc.LCTRL, Sc.LSHIFT))
        assertEquals(
            listOf(
                KeyAction(Sc.LCTRL, true), KeyAction(Sc.LSHIFT, true),
                KeyAction(0x2E, true), KeyAction(0x2E, false),
                KeyAction(Sc.LSHIFT, false), KeyAction(Sc.LCTRL, false),
            ),
            plan,
        )
        // Shift already held: an upper-case letter does not press it a second time.
        val upper = KeyPlan.forStrokes(KeyLayouts.strokes(us, 'C')!!, listOf(Sc.LSHIFT))
        assertEquals(4, upper.size)
    }

    @Test
    fun keyPlanForASingleKey() {
        assertEquals(listOf(KeyAction(Sc.DELETE, true), KeyAction(Sc.DELETE, false)), KeyPlan.forKey(Sc.DELETE))
    }

    @Test
    fun scancodeTable() {
        assertEquals(0x148, Sc.UP)
        assertEquals(0x150, Sc.DOWN)
        assertEquals(0x14B, Sc.LEFT)
        assertEquals(0x14D, Sc.RIGHT)
        assertEquals(0x147, Sc.HOME)
        assertEquals(0x14F, Sc.END)
        assertEquals(0x149, Sc.PAGE_UP)
        assertEquals(0x151, Sc.PAGE_DOWN)
        assertEquals(0x152, Sc.INSERT)
        assertEquals(0x153, Sc.DELETE)
        assertEquals(0x11D, Sc.RCTRL)
        assertEquals(0x138, Sc.ALTGR)
        assertEquals(0x15B, Sc.LWIN)
        assertEquals(0x2A, Sc.LSHIFT)
        assertEquals(0x1D, Sc.LCTRL)
        assertEquals(0x38, Sc.LALT)
        assertEquals(0x01, Sc.ESC)
        assertEquals(0x0E, Sc.BACKSPACE)
        assertEquals(0x0F, Sc.TAB)
        assertEquals(0x1C, Sc.ENTER)
        assertEquals(0x39, Sc.SPACE)
        assertEquals(0x11C, Sc.KP_ENTER)
        assertEquals((0x3B..0x44).toList(), (1..10).map { Sc.f(it) })
        assertEquals(0x57, Sc.f(11))
        assertEquals(0x58, Sc.f(12))
    }

    @Test
    fun layoutPreferences() {
        assertEquals(PcLayout.FR_AZERTY, PcLayout.defaultFor("fr"))
        assertEquals(PcLayout.US_QWERTY, PcLayout.defaultFor("en"))
        assertEquals(PcLayout.US_QWERTY, PcLayout.defaultFor("de"))
        assertEquals(PcLayout.FR_AZERTY, PcLayout.fromPref("fr"))
        assertNull(PcLayout.fromPref("xx"))
    }
}
