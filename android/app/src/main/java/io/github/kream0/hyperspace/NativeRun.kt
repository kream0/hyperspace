package io.github.kream0.hyperspace

import android.os.Handler
import android.os.Looper
import java.nio.ByteBuffer

/**
 * The listener for one [Native.start], and for that start only: each start gets a new one.
 *
 * The library may call it before start returns (CONNECTING at once, ENDED within
 * milliseconds when no pairing is saved), so the run's state lives here, never in the
 * handle. The handle is stored when start returns and is never used once the run ended.
 *
 * When the screen gives the run up ([dead]), its late callbacks are dropped. ENDED is
 * still recorded, so the next start can go ahead, and log lines still reach the log.
 */
class NativeRun(
    private val registry: RunRegistry<NativeRun>,
    private val target: Listener,
) : Listener {
    /** What [Native.start] returned; 0 until it returns. */
    @Volatile
    var handle = 0L

    /** ENDED arrived: the library calls nothing else for this run. */
    @Volatile
    var ended = false
        private set

    /** The screen gave this run up: its callbacks are no longer passed on. */
    @Volatile
    var dead = false

    /** The handle while input may still go to it; 0 before start returns and after the end. */
    val usableHandle: Long
        get() = if (ended || dead) 0L else handle

    override fun onState(state: Int, detail: String) {
        try {
            if (state == STATE_ENDED) ended = true
            if (!dead) target.onState(state, detail)
        } catch (t: Throwable) {
            // A callback must never throw back into the library.
        } finally {
            // Last, so a waiting start begins after this run's end is fully handled.
            if (state == STATE_ENDED) registry.finished(this)
        }
    }

    override fun onSession(width: Int, height: Int, codec: Int, fps: Int, relayed: Boolean) {
        if (dead) return
        try {
            target.onSession(width, height, codec, fps, relayed)
        } catch (t: Throwable) {
            // See onState.
        }
    }

    override fun onVideoFrame(data: ByteBuffer, size: Int, keyframe: Boolean, tsUs: Long): Boolean {
        if (dead) return false
        return try {
            target.onVideoFrame(data, size, keyframe, tsUs)
        } catch (t: Throwable) {
            false
        }
    }

    override fun onCursorShape(width: Int, height: Int, hotX: Int, hotY: Int, rgba: ByteBuffer) {
        if (dead) return
        try {
            target.onCursorShape(width, height, hotX, hotY, rgba)
        } catch (t: Throwable) {
            // See onState.
        }
    }

    override fun onCursorVisible(visible: Boolean) {
        if (dead) return
        try {
            target.onCursorVisible(visible)
        } catch (t: Throwable) {
            // See onState.
        }
    }

    override fun onInputBlocked(blocked: Boolean) {
        if (dead) return
        try {
            target.onInputBlocked(blocked)
        } catch (t: Throwable) {
            // See onState.
        }
    }

    override fun onStats(line: String) {
        if (dead) return
        try {
            target.onStats(line)
        } catch (t: Throwable) {
            // See onState.
        }
    }

    /**
     * Runs on the library's log thread: it only appends to the in-memory log (a short lock,
     * no view work, no disk), because anything slow here stalls the network thread.
     */
    override fun onLog(line: String) {
        try {
            AppLog.line(line)
        } catch (t: Throwable) {
            // See onState.
        }
    }

    companion object {
        const val STATE_ENDED = 4
    }
}

/**
 * The runs that have not said ENDED yet, for the whole app. A new run starts only when
 * none is left: [Native.start] is never called while an older run is still ending.
 *
 * A run asked to stop that stays silent (its close hangs, or the library cannot call back
 * at all) would block every later start, so [stopRequested] gives it up after a wait.
 * Waiters are woken through [dispatch] and the waits run on [schedule] (the main thread
 * in the app).
 */
class RunRegistry<R : Any>(
    private val dispatch: (Runnable) -> Unit,
    private val schedule: (Long, Runnable) -> Unit,
) {
    private val lock = Any()
    private val live = LinkedHashSet<R>()
    private val waiters = ArrayList<Runnable>()

    /** Live runs asked to stop whose wait is running. */
    private val stopping = HashSet<R>()

    /**
     * Records [run] as started and returns true when no other run is live. Otherwise
     * returns false and calls [waiter] once the last live run has ended.
     */
    fun beginOrWait(run: R, waiter: Runnable): Boolean = synchronized(lock) {
        if (live.isEmpty()) {
            live.add(run)
            true
        } else {
            if (waiters.none { it === waiter }) waiters.add(waiter)
            false
        }
    }

    /** [run] ended (or never started). Wakes the waiters when it was the last live run. */
    fun finished(run: R) {
        val wake: List<Runnable>
        synchronized(lock) {
            if (!live.remove(run) || live.isNotEmpty() || waiters.isEmpty()) return
            wake = waiters.toList()
            waiters.clear()
        }
        for (w in wake) dispatch(w)
    }

    /**
     * [run] was asked to stop. If it is still live [waitMs] after the first such request,
     * [giveUp] is called and the run counts as ended, so a waiting start goes ahead. Its
     * ENDED, if it ever comes, then changes nothing. Later requests do not restart the wait.
     */
    fun stopRequested(run: R, waitMs: Long, giveUp: (R) -> Unit) {
        synchronized(lock) {
            if (run !in live || !stopping.add(run)) return
        }
        schedule(waitMs, Runnable {
            val late = synchronized(lock) {
                stopping.remove(run)
                run in live
            }
            if (late) {
                giveUp(run)
                finished(run)
            }
        })
    }

    /** Forgets [waiter] (its screen went away before the older run ended). */
    fun cancel(waiter: Runnable) {
        synchronized(lock) { waiters.removeAll { it === waiter } }
    }

    /** The runs still live, oldest first. */
    fun live(): List<R> = synchronized(lock) { live.toList() }
}

/** The app's registry. Waiters wake, and stop waits run out, on the main thread. */
object NativeRuns {
    private val main by lazy { Handler(Looper.getMainLooper()) }

    val registry = RunRegistry<NativeRun>(
        dispatch = { main.post(it) },
        schedule = { ms, r -> main.postDelayed(r, ms) },
    )

    /**
     * Asks [run] to stop (again is safe). If its ENDED has not come [waitMs] after the first
     * request, the run is given up: its late calls are dropped and the next start goes ahead.
     * The wait runs on this object's own handler, so it outlives the screen that asked.
     */
    fun stop(run: NativeRun, waitMs: Long) {
        val h = run.handle
        if (h != 0L && !run.ended) NativeGuard.call(Unit) { Native.stop(h) }
        registry.stopRequested(run, waitMs) {
            it.dead = true
            AppLog.note("a connection asked to stop did not say it ended within ${waitMs / 1000} s; going on without it")
        }
    }
}
