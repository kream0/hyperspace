package io.github.kream0.hyperspace

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer

class NativeRunTest {
    /** Writes down what reaches the screen's side. */
    private class Recorder(private val failing: Boolean = false) : Listener {
        val calls = ArrayList<String>()

        private fun hit(what: String) {
            calls.add(what)
            if (failing) throw IllegalStateException(what)
        }

        override fun onState(state: Int, detail: String) = hit("state $state")
        override fun onSession(width: Int, height: Int, codec: Int, fps: Int, relayed: Boolean) = hit("session")
        override fun onVideoFrame(data: ByteBuffer, size: Int, keyframe: Boolean, tsUs: Long): Boolean {
            hit("frame")
            return true
        }
        override fun onCursorShape(width: Int, height: Int, hotX: Int, hotY: Int, rgba: ByteBuffer) = hit("cursor")
        override fun onCursorVisible(visible: Boolean) = hit("visible")
        override fun onInputBlocked(blocked: Boolean) = hit("blocked")
        override fun onStats(line: String) = hit("stats")
        override fun onLog(line: String) = hit("log")
    }

    private class Waiter : Runnable {
        var runs = 0
        override fun run() {
            runs++
        }
    }

    /** The stop waits asked for, run by hand when a test says the time is up. */
    private val timers = ArrayList<Pair<Long, Runnable>>()
    private val registry = RunRegistry<NativeRun>(
        dispatch = { it.run() },
        schedule = { ms, r -> timers.add(ms to r) },
    )
    private val frame: ByteBuffer = ByteBuffer.allocateDirect(16)

    @Test
    fun callbacksBeforeTheHandleReachTheRun() {
        val target = Recorder()
        val run = NativeRun(registry, target)
        assertTrue(registry.beginOrWait(run, Waiter()))

        // CONNECTING then ENDED, both before start returned its handle.
        run.onState(1, "")
        run.onState(NativeRun.STATE_ENDED, "No pairing is saved.")
        assertEquals(listOf("state 1", "state 4"), target.calls)
        assertTrue(run.ended)
        assertTrue(registry.live().isEmpty())

        // The handle that comes after ENDED is never handed out.
        run.handle = 42L
        assertEquals(0L, run.usableHandle)
    }

    @Test
    fun theHandleIsUsableOnlyWhileTheRunIsLive() {
        val run = NativeRun(registry, Recorder())
        assertTrue(registry.beginOrWait(run, Waiter()))
        assertEquals(0L, run.usableHandle)
        run.handle = 7L
        assertEquals(7L, run.usableHandle)
        run.dead = true
        assertEquals(0L, run.usableHandle)
    }

    @Test
    fun aNewStartWaitsUntilTheOlderRunSaysEnded() {
        val old = NativeRun(registry, Recorder())
        assertTrue(registry.beginOrWait(old, Waiter()))
        old.handle = 1L

        val next = NativeRun(registry, Recorder())
        val waiter = Waiter()
        assertFalse(registry.beginOrWait(next, waiter))
        assertFalse(registry.beginOrWait(next, waiter))
        assertEquals(listOf(old), registry.live())

        old.onState(1, "")
        old.onState(3, "")
        assertEquals(0, waiter.runs)

        old.onState(NativeRun.STATE_ENDED, "")
        assertEquals(1, waiter.runs)
        assertTrue(registry.beginOrWait(next, waiter))
        assertEquals(listOf(next), registry.live())
    }

    @Test
    fun aDeadRunDropsCallbacksButStillLogsAndStillEnds() {
        val target = Recorder()
        val run = NativeRun(registry, target)
        assertTrue(registry.beginOrWait(run, Waiter()))
        run.handle = 5L
        run.dead = true

        val waiter = Waiter()
        assertFalse(registry.beginOrWait(NativeRun(registry, Recorder()), waiter))

        run.onState(2, "")
        run.onSession(1920, 1080, 2, 60, false)
        assertFalse(run.onVideoFrame(frame, 4, true, 0L))
        run.onCursorShape(1, 1, 0, 0, frame)
        run.onCursorVisible(true)
        run.onInputBlocked(true)
        run.onStats("stats")
        val line = "a line from a run given up ${System.nanoTime()}"
        run.onLog(line)
        assertTrue(AppLog.lines().contains(line))

        run.onState(NativeRun.STATE_ENDED, "")
        assertTrue(target.calls.isEmpty())
        assertTrue(run.ended)
        assertEquals(1, waiter.runs)
        assertTrue(registry.live().isEmpty())
    }

    @Test
    fun logLinesGoToTheLogOnlyNotToTheScreen() {
        val target = Recorder()
        val run = NativeRun(registry, target)
        val line = "a log line ${System.nanoTime()}"
        run.onLog(line)
        assertTrue(AppLog.lines().contains(line))
        assertTrue(target.calls.isEmpty())
    }

    @Test
    fun aThrowingScreenNeverReachesTheLibrary() {
        val run = NativeRun(registry, Recorder(failing = true))
        assertTrue(registry.beginOrWait(run, Waiter()))
        val waiter = Waiter()
        assertFalse(registry.beginOrWait(NativeRun(registry, Recorder()), waiter))

        run.onSession(1, 1, 1, 60, false)
        run.onStats("x")
        assertFalse(run.onVideoFrame(frame, 4, true, 0L))
        run.onState(NativeRun.STATE_ENDED, "")
        assertTrue(run.ended)
        assertEquals(1, waiter.runs)
    }

    @Test
    fun finishedIsSafeTwiceAndForUnknownRuns() {
        val run = NativeRun(registry, Recorder())
        assertTrue(registry.beginOrWait(run, Waiter()))
        val waiter = Waiter()
        assertFalse(registry.beginOrWait(NativeRun(registry, Recorder()), waiter))

        registry.finished(NativeRun(registry, Recorder()))
        assertEquals(0, waiter.runs)
        registry.finished(run)
        registry.finished(run)
        run.onState(NativeRun.STATE_ENDED, "")
        assertEquals(1, waiter.runs)
    }

    @Test
    fun aCancelledWaiterIsNotWoken() {
        val run = NativeRun(registry, Recorder())
        assertTrue(registry.beginOrWait(run, Waiter()))
        val waiter = Waiter()
        assertFalse(registry.beginOrWait(NativeRun(registry, Recorder()), waiter))
        registry.cancel(waiter)
        run.onState(NativeRun.STATE_ENDED, "")
        assertEquals(0, waiter.runs)
        assertTrue(registry.live().isEmpty())
    }

    @Test
    fun aStoppedRunThatNeverSaysEndedIsGivenUpAfterTheWait() {
        val old = NativeRun(registry, Recorder())
        assertTrue(registry.beginOrWait(old, Waiter()))
        old.handle = 1L
        val waiter = Waiter()
        assertFalse(registry.beginOrWait(NativeRun(registry, Recorder()), waiter))

        var givenUp = 0
        registry.stopRequested(old, 3000L) {
            givenUp++
            it.dead = true
        }
        // Asking again does not restart the wait: it is measured from the first stop.
        registry.stopRequested(old, 3000L) { givenUp += 10 }
        assertEquals(1, timers.size)
        assertEquals(3000L, timers[0].first)
        assertEquals(0, waiter.runs)

        timers[0].second.run()
        assertEquals(1, givenUp)
        assertTrue(old.dead)
        assertEquals(0L, old.usableHandle)
        assertEquals(1, waiter.runs)
        assertTrue(registry.live().isEmpty())

        // The late ENDED, if it ever comes, does not touch the run that started since.
        val next = NativeRun(registry, Recorder())
        assertTrue(registry.beginOrWait(next, waiter))
        old.onState(NativeRun.STATE_ENDED, "")
        assertEquals(listOf(next), registry.live())
        assertEquals(1, waiter.runs)
    }

    @Test
    fun anEndedInTimeLeavesNothingToGiveUp() {
        val run = NativeRun(registry, Recorder())
        assertTrue(registry.beginOrWait(run, Waiter()))
        var givenUp = 0
        registry.stopRequested(run, 3000L) { givenUp++ }
        run.onState(NativeRun.STATE_ENDED, "")

        val next = NativeRun(registry, Recorder())
        assertTrue(registry.beginOrWait(next, Waiter()))
        timers.single().second.run()
        assertEquals(0, givenUp)
        assertFalse(run.dead)
        assertEquals(listOf(next), registry.live())
    }

    @Test
    fun noWaitForARunThatIsNotLive() {
        var givenUp = 0
        val never = NativeRun(registry, Recorder())
        registry.stopRequested(never, 3000L) { givenUp++ }

        val ended = NativeRun(registry, Recorder())
        assertTrue(registry.beginOrWait(ended, Waiter()))
        ended.onState(NativeRun.STATE_ENDED, "")
        registry.stopRequested(ended, 3000L) { givenUp++ }

        assertTrue(timers.isEmpty())
        assertEquals(0, givenUp)
    }
}
