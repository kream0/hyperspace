package io.github.kream0.hyperspace

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import java.util.Locale

class TouchInterpreterTest {
    private class Recorder : TouchSink {
        val events = ArrayList<String>()

        override fun moveBy(dx: Float, dy: Float, dtMs: Long) {
            events += "moveBy ${dx.toInt()} ${dy.toInt()} $dtMs"
        }

        override fun moveTo(x: Float, y: Float) {
            events += "moveTo ${x.toInt()} ${y.toInt()}"
        }

        override fun button(button: Int, down: Boolean) {
            events += "button $button ${if (down) "down" else "up"}"
        }

        override fun click(button: Int) {
            events += "click $button"
        }

        override fun scroll(dx: Float, dy: Float) {
            events += "scroll ${dx.toInt()} ${dy.toInt()}"
        }

        override fun zoom(factor: Float, fx: Float, fy: Float) {
            events += String.format(Locale.ROOT, "zoom %.2f", factor)
        }

        override fun pan(dx: Float, dy: Float) {
            events += "pan ${dx.toInt()} ${dy.toInt()}"
        }

        override fun toggleKeyboard() {
            events += "keyboard"
        }
    }

    private val rec = Recorder()
    private val touch = TouchInterpreter(rec, 10f)

    private fun f(id: Int, x: Int, y: Int) = Finger(id, x.toFloat(), y.toFloat())

    private fun ev(action: TouchAction, time: Long, actionId: Int, vararg fingers: Finger) =
        touch.onTouch(TouchSample(action, actionId, fingers.toList(), time))

    private fun down(time: Long, x: Int, y: Int) = ev(TouchAction.DOWN, time, 0, f(0, x, y))

    private fun move(time: Long, x: Int, y: Int) = ev(TouchAction.MOVE, time, 0, f(0, x, y))

    private fun up(time: Long, x: Int, y: Int) = ev(TouchAction.UP, time, 0, f(0, x, y))

    // --- Trackpad ---

    @Test
    fun trackpadTapClicksOnceTheDoubleTapWindowHasPassed() {
        down(0, 100, 100)
        up(100, 100, 100)
        assertEquals(emptyList<String>(), rec.events)
        assertEquals(100L + TouchInterpreter.DOUBLE_TAP_MS, touch.nextDeadline())
        touch.onTick(319)
        assertEquals(emptyList<String>(), rec.events)
        touch.onTick(320)
        assertEquals(listOf("click 0"), rec.events)
        assertNull(touch.nextDeadline())
    }

    @Test
    fun trackpadLongRestIsNotAClick() {
        down(0, 100, 100)
        up(800, 100, 100)
        touch.onTick(5000)
        assertEquals(emptyList<String>(), rec.events)
    }

    @Test
    fun trackpadDoubleTapIsADoubleClick() {
        down(0, 100, 100)
        up(100, 100, 100)
        down(200, 102, 101)
        up(280, 102, 101)
        touch.onTick(2000)
        assertEquals(listOf("click 0", "click 0"), rec.events)
    }

    @Test
    fun trackpadTapThenTouchAndMoveIsALeftDrag() {
        down(0, 100, 100)
        up(100, 100, 100)
        down(200, 100, 100)
        move(250, 130, 100)
        move(270, 140, 110)
        up(300, 140, 110)
        touch.onTick(2000)
        assertEquals(listOf("button 0 down", "moveBy 30 0 50", "moveBy 10 10 20", "button 0 up"), rec.events)
    }

    @Test
    fun trackpadMoveStartsPastTheSlopWithTheWholeTravel() {
        down(0, 100, 100)
        move(10, 105, 100)
        assertEquals(emptyList<String>(), rec.events)
        move(20, 115, 100)
        move(30, 120, 103)
        up(40, 120, 103)
        touch.onTick(2000)
        assertEquals(listOf("moveBy 15 0 20", "moveBy 5 3 10"), rec.events)
    }

    @Test
    fun twoFingerTapIsARightClick() {
        down(0, 100, 100)
        ev(TouchAction.POINTER_DOWN, 20, 1, f(0, 100, 100), f(1, 200, 100))
        ev(TouchAction.POINTER_UP, 100, 1, f(0, 100, 100), f(1, 200, 100))
        up(120, 100, 100)
        touch.onTick(2000)
        assertEquals(listOf("click 1"), rec.events)
    }

    @Test
    fun slowTwoFingerTouchIsNotARightClick() {
        down(0, 100, 100)
        ev(TouchAction.POINTER_DOWN, 20, 1, f(0, 100, 100), f(1, 200, 100))
        ev(TouchAction.POINTER_UP, 900, 1, f(0, 100, 100), f(1, 200, 100))
        up(950, 100, 100)
        assertEquals(emptyList<String>(), rec.events)
    }

    @Test
    fun twoFingerDragScrollsNaturally() {
        down(0, 100, 100)
        ev(TouchAction.POINTER_DOWN, 10, 1, f(0, 100, 100), f(1, 200, 100))
        ev(TouchAction.MOVE, 20, 0, f(0, 100, 130), f(1, 200, 130))
        ev(TouchAction.MOVE, 30, 0, f(0, 100, 140), f(1, 200, 140))
        ev(TouchAction.POINTER_UP, 40, 1, f(0, 100, 140), f(1, 200, 140))
        up(50, 100, 140)
        // The finger travel goes to the sink as is; WheelAccumulator turns it into
        // notches, finger down = wheel dy > 0 (scrolls up).
        assertEquals(listOf("scroll 0 30", "scroll 0 10"), rec.events)
    }

    @Test
    fun spreadingFingersZooms() {
        down(0, 100, 100)
        ev(TouchAction.POINTER_DOWN, 10, 1, f(0, 100, 100), f(1, 200, 100))
        ev(TouchAction.MOVE, 20, 0, f(0, 80, 100), f(1, 220, 100))
        ev(TouchAction.POINTER_UP, 30, 1, f(0, 80, 100), f(1, 220, 100))
        up(40, 80, 100)
        assertEquals(listOf("zoom 1.40", "pan 0 0"), rec.events)
    }

    @Test
    fun threeFingerTapTogglesTheKeyboard() {
        down(0, 100, 100)
        ev(TouchAction.POINTER_DOWN, 10, 1, f(0, 100, 100), f(1, 200, 100))
        ev(TouchAction.POINTER_DOWN, 20, 2, f(0, 100, 100), f(1, 200, 100), f(2, 300, 100))
        ev(TouchAction.POINTER_UP, 100, 2, f(0, 100, 100), f(1, 200, 100), f(2, 300, 100))
        ev(TouchAction.POINTER_UP, 110, 1, f(0, 100, 100), f(1, 200, 100))
        up(120, 100, 100)
        assertEquals(listOf("keyboard"), rec.events)
    }

    @Test
    fun theFingerLeftAfterATwoFingerGestureDoesNotMoveThePointer() {
        down(0, 100, 100)
        ev(TouchAction.POINTER_DOWN, 10, 1, f(0, 100, 100), f(1, 200, 100))
        ev(TouchAction.POINTER_UP, 50, 1, f(0, 100, 100), f(1, 200, 100))
        move(60, 300, 300)
        up(70, 300, 300)
        touch.onTick(2000)
        assertEquals(emptyList<String>(), rec.events)
    }

    @Test
    fun switchingModeSendsTheWaitingClick() {
        down(0, 100, 100)
        up(100, 100, 100)
        touch.setMode(TouchMode.DIRECT)
        assertEquals(listOf("click 0"), rec.events)
    }

    @Test
    fun resetLetsTheButtonGoAndDropsTheWaitingClick() {
        down(0, 100, 100)
        up(100, 100, 100)
        down(200, 100, 100)
        move(250, 130, 100)
        touch.reset()
        touch.onTick(5000)
        assertEquals(listOf("button 0 down", "moveBy 30 0 50", "button 0 up"), rec.events)
        down(6000, 100, 100)
        up(6050, 100, 100)
        touch.reset()
        touch.onTick(9000)
        assertEquals(3, rec.events.size)
    }

    @Test
    fun cancelAfterTheFirstTapStillClicks() {
        down(0, 100, 100)
        up(100, 100, 100)
        down(200, 100, 100)
        ev(TouchAction.CANCEL, 210, 0, f(0, 100, 100))
        assertEquals(listOf("click 0"), rec.events)
    }

    // --- Direct touch ---

    @Test
    fun directTapMovesThenClicks() {
        touch.setMode(TouchMode.DIRECT)
        down(0, 300, 200)
        up(100, 300, 200)
        assertEquals(listOf("moveTo 300 200", "click 0"), rec.events)
    }

    @Test
    fun directLongPressRightClicks() {
        touch.setMode(TouchMode.DIRECT)
        down(0, 300, 200)
        assertEquals(TouchInterpreter.LONG_PRESS_MS, touch.nextDeadline())
        touch.onTick(499)
        touch.onTick(500)
        up(900, 300, 200)
        assertEquals(listOf("moveTo 300 200", "click 1"), rec.events)
    }

    @Test
    fun directLongPressStillRightClicksWhenTheTickComesLate() {
        touch.setMode(TouchMode.DIRECT)
        down(0, 300, 200)
        up(700, 300, 200)
        assertEquals(listOf("moveTo 300 200", "click 1"), rec.events)
    }

    @Test
    fun directDragHoldsTheLeftButton() {
        touch.setMode(TouchMode.DIRECT)
        down(0, 100, 100)
        move(10, 105, 100)
        move(20, 130, 100)
        move(30, 150, 120)
        up(40, 150, 120)
        touch.onTick(2000)
        assertEquals(
            listOf("moveTo 100 100", "button 0 down", "moveTo 130 100", "moveTo 150 120", "button 0 up"),
            rec.events,
        )
    }

    @Test
    fun directTwoFingerDragPansWhenZoomedAndScrollsOtherwise() {
        touch.setMode(TouchMode.DIRECT)
        touch.zoomed = true
        down(0, 100, 100)
        ev(TouchAction.POINTER_DOWN, 10, 1, f(0, 100, 100), f(1, 200, 100))
        ev(TouchAction.MOVE, 20, 0, f(0, 100, 130), f(1, 200, 130))
        ev(TouchAction.POINTER_UP, 30, 1, f(0, 100, 130), f(1, 200, 130))
        up(40, 100, 130)
        touch.onTick(2000)
        assertEquals(listOf("moveTo 100 100", "pan 0 30"), rec.events)

        rec.events.clear()
        touch.zoomed = false
        down(3000, 100, 100)
        ev(TouchAction.POINTER_DOWN, 3010, 1, f(0, 100, 100), f(1, 200, 100))
        ev(TouchAction.MOVE, 3020, 0, f(0, 100, 130), f(1, 200, 130))
        ev(TouchAction.POINTER_UP, 3030, 1, f(0, 100, 130), f(1, 200, 130))
        up(3040, 100, 130)
        touch.onTick(5000)
        assertEquals(listOf("moveTo 100 100", "scroll 0 30"), rec.events)
    }
}
