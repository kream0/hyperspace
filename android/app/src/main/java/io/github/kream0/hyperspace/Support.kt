package io.github.kream0.hyperspace

import android.content.Context
import android.os.Build
import android.view.View
import android.view.WindowInsets
import java.io.File

/**
 * Every first touch of [Native] goes through here: a build without the library (or with
 * a broken one) shows a message instead of crashing.
 */
object NativeGuard {
    @Volatile
    var missing = false
        private set

    fun <T> call(fallback: T, block: () -> T): T {
        if (missing) return fallback
        return try {
            block()
        } catch (e: LinkageError) {
            // UnsatisfiedLinkError, ExceptionInInitializerError, then NoClassDefFoundError.
            missing = true
            AppLog.note("native library not usable: ${e.javaClass.simpleName}")
            fallback
        } catch (e: Exception) {
            AppLog.note("native call failed: ${e.javaClass.simpleName}")
            fallback
        }
    }

    /** True when the library loads and answers. */
    fun available(): Boolean = call(false) {
        Native.version()
        true
    }
}

object AppDirs {
    /** The folder the library keeps the pairing in. Created when missing. */
    fun configDir(context: Context): String {
        val dir = File(context.filesDir, "hyperspace")
        if (!dir.isDirectory) dir.mkdirs()
        return dir.absolutePath
    }
}

/** The settings screen's choices, kept in SharedPreferences. */
class Prefs(context: Context) {
    private val sp = context.getSharedPreferences(FILE, Context.MODE_PRIVATE)
    private val language: String = context.resources.configuration.locales[0].language

    var layout: PcLayout
        get() = PcLayout.fromPref(sp.getString(KEY_LAYOUT, null)) ?: PcLayout.defaultFor(language)
        set(value) = sp.edit().putString(KEY_LAYOUT, value.prefValue).apply()

    var touchMode: TouchMode
        get() = TouchMode.fromPref(sp.getString(KEY_TOUCH, null))
        set(value) = sp.edit().putString(KEY_TOUCH, value.prefValue).apply()

    var fps: Int
        get() = if (sp.getInt(KEY_FPS, 60) == 30) 30 else 60
        set(value) = sp.edit().putInt(KEY_FPS, if (value == 30) 30 else 60).apply()

    var showStats: Boolean
        get() = sp.getBoolean(KEY_STATS, false)
        set(value) = sp.edit().putBoolean(KEY_STATS, value).apply()

    /** Where the toolbar handle sits: on the left edge or the right one. */
    var handleLeft: Boolean
        get() = sp.getBoolean(KEY_HANDLE_LEFT, false)
        set(value) = sp.edit().putBoolean(KEY_HANDLE_LEFT, value).apply()

    /** How far down the edge the handle sits, 0 (top) to 1 (bottom). */
    var handleFraction: Float
        get() = sp.getFloat(KEY_HANDLE_Y, 0.5f).coerceIn(0f, 1f)
        set(value) = sp.edit().putFloat(KEY_HANDLE_Y, value.coerceIn(0f, 1f)).apply()

    private companion object {
        const val FILE = "settings"
        const val KEY_LAYOUT = "layout"
        const val KEY_TOUCH = "touch_mode"
        const val KEY_FPS = "fps"
        const val KEY_STATS = "stats"
        const val KEY_HANDLE_LEFT = "handle_left"
        const val KEY_HANDLE_Y = "handle_y"
    }
}

/** How the last session ended, for the start screen. Pairing strings are already hidden. */
object LastSession {
    @Volatile
    var endDetail: String? = null

    /** The end was not asked for: the start screen offers the log next to the sentence. */
    @Volatile
    var offerLog = false
}

object WindowPadding {
    /**
     * Pads [view] by the system bars, the display cutout and the on-screen keyboard, on top
     * of its own padding (the app is drawn edge to edge on recent Android).
     */
    fun apply(view: View) {
        val l = view.paddingLeft
        val t = view.paddingTop
        val r = view.paddingRight
        val b = view.paddingBottom
        view.setOnApplyWindowInsetsListener { v, insets ->
            if (Build.VERSION.SDK_INT >= 30) {
                val i = insets.getInsets(
                    WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout() or WindowInsets.Type.ime(),
                )
                v.setPadding(l + i.left, t + i.top, r + i.right, b + i.bottom)
            } else {
                @Suppress("DEPRECATION")
                v.setPadding(
                    l + insets.systemWindowInsetLeft,
                    t + insets.systemWindowInsetTop,
                    r + insets.systemWindowInsetRight,
                    b + insets.systemWindowInsetBottom,
                )
            }
            insets
        }
        view.requestApplyInsets()
    }

    /** Pads [view] by the display cutout only (the session screen hides the system bars). */
    fun applyCutout(view: View) {
        view.setOnApplyWindowInsetsListener { v, insets ->
            if (Build.VERSION.SDK_INT >= 30) {
                val i = insets.getInsets(WindowInsets.Type.displayCutout())
                v.setPadding(i.left, i.top, i.right, i.bottom)
            } else {
                val c = insets.displayCutout
                v.setPadding(c?.safeInsetLeft ?: 0, c?.safeInsetTop ?: 0, c?.safeInsetRight ?: 0, c?.safeInsetBottom ?: 0)
            }
            insets
        }
        view.requestApplyInsets()
    }
}
