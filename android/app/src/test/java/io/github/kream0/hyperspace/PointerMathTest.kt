package io.github.kream0.hyperspace

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class PointerMathTest {
    private val eps = 0.001f

    @Test
    fun absoluteRange() {
        assertEquals(0, PointerMath.toAbs(0, 1920))
        assertEquals(65535, PointerMath.toAbs(1919, 1920))
        assertEquals(32784, PointerMath.toAbs(960, 1920))
        assertEquals(65535, PointerMath.toAbs(5000, 1920))
        assertEquals(0, PointerMath.toAbs(-5, 1920))
        assertEquals(0, PointerMath.toAbs(0, 1))
        assertEquals(0, PointerMath.toAbs(3, 0))
        assertEquals(65535, PointerMath.toAbs(7679, 7680))
    }

    @Test
    fun fitKeepsAspectRatioAndCentres() {
        val t = ViewTransform()
        t.setView(2400f, 1080f)
        t.setSource(1920, 1080)
        assertEquals(1f, t.scale, eps)
        assertEquals(240f, t.left, eps)
        assertEquals(0f, t.top, eps)
        assertEquals(0.8f, t.matrixScaleX, eps)
        assertEquals(1f, t.matrixScaleY, eps)
        assertEquals(960f, t.viewToPcX(1200f), eps)
        assertEquals(1200f, t.pcToViewX(960f), eps)

        // A taller PC screen: letterboxed above and below.
        t.setSource(1000, 1000)
        assertEquals(1.08f, t.scale, eps)
        assertEquals((2400f - 1080f) / 2f, t.left, eps)
    }

    @Test
    fun zoomKeepsTheFocusPointAndClamps() {
        val t = ViewTransform()
        t.setView(2400f, 1080f)
        t.setSource(1920, 1080)
        t.zoomBy(2f, 1200f, 540f)
        assertEquals(2f, t.zoom, eps)
        assertEquals(960f, t.viewToPcX(1200f), 0.01f)
        assertEquals(540f, t.viewToPcY(540f), 0.01f)
        t.zoomBy(10f, 0f, 0f)
        assertEquals(ViewTransform.MAX_ZOOM, t.zoom, eps)
        t.zoomBy(0.01f, 0f, 0f)
        assertEquals(ViewTransform.MIN_ZOOM, t.zoom, eps)
        assertEquals(240f, t.left, eps)
    }

    @Test
    fun panStaysInsideThePicture() {
        val t = ViewTransform()
        t.setView(2400f, 1080f)
        t.setSource(1920, 1080)
        t.panBy(500f, 500f)
        assertEquals(240f, t.left, eps) // not zoomed: stays centred
        t.zoomBy(2f, 1200f, 540f)
        t.panBy(10000f, 10000f)
        assertEquals(0f, t.left, eps)
        assertEquals(0f, t.top, eps)
        t.panBy(-10000f, -10000f)
        assertEquals(2400f - 3840f, t.left, eps)
        assertEquals(1080f - 2160f, t.top, eps)
    }

    @Test
    fun followBringsThePointerIntoView() {
        val t = ViewTransform()
        t.setView(2400f, 1080f)
        t.setSource(1920, 1080)
        t.zoomBy(2f, 1200f, 540f)
        t.follow(0f, 0f, 50f)
        assertEquals(0f, t.left, eps)
        assertEquals(0f, t.top, eps)
        t.follow(1919f, 1079f, 50f)
        val vx = t.pcToViewX(1919f)
        val vy = t.pcToViewY(1079f)
        assertTrue(vx <= 2400f && vy <= 1080f)
    }

    @Test
    fun pointerStaysOnTheScreen() {
        val p = PcPointer()
        p.setScreen(1920, 1080)
        assertEquals(959.5f, p.x, eps)
        p.moveBy(10000f, -10000f)
        assertEquals(1919f, p.x, eps)
        assertEquals(0f, p.y, eps)
        assertEquals(65535, p.absX)
        assertEquals(0, p.absY)
        p.setScreen(1280, 720)
        assertEquals(1279f, p.x, eps)
        p.moveTo(Float.NaN, 3f)
        assertEquals(1279f, p.x, eps)
    }

    @Test
    fun accelerationIsMild() {
        assertEquals(1f, PointerMath.acceleration(0f), eps)
        assertEquals(1f, PointerMath.acceleration(0.25f), eps)
        assertEquals(1.75f, PointerMath.acceleration(0.75f), eps)
        assertEquals(2.5f, PointerMath.acceleration(1.25f), eps)
        assertEquals(2.5f, PointerMath.acceleration(50f), eps)
        assertEquals(1f, PointerMath.acceleration(Float.NaN), eps)
    }

    @Test
    fun wheelIsNaturalAndInWholeNotches() {
        val w = WheelAccumulator(24f)
        // Fingers moving down scroll up: dy > 0.
        assertEquals(0 to 120, w.add(0f, 30f))
        assertEquals(0 to 120, w.add(0f, 20f))
        assertEquals(0 to 0, w.add(0f, 20f))
        assertEquals(0 to -120, w.add(0f, -60f))
        w.reset()
        // Fingers moving left scroll right: dx > 0.
        assertEquals(120 to 0, w.add(-25f, 0f))
        assertEquals(-240 to 0, w.add(50f, 0f))
    }
}
