package io.github.kream0.hyperspace

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import android.widget.Button
import android.widget.RadioGroup
import android.widget.Switch
import android.widget.TextView

class SettingsActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_settings)
        WindowPadding.apply(findViewById(R.id.root))
        val prefs = Prefs(this)

        val layoutGroup = findViewById<RadioGroup>(R.id.layoutGroup)
        layoutGroup.check(if (prefs.layout == PcLayout.FR_AZERTY) R.id.layoutFr else R.id.layoutUs)
        layoutGroup.setOnCheckedChangeListener { _, id ->
            prefs.layout = if (id == R.id.layoutFr) PcLayout.FR_AZERTY else PcLayout.US_QWERTY
        }

        val touchGroup = findViewById<RadioGroup>(R.id.touchGroup)
        touchGroup.check(if (prefs.touchMode == TouchMode.DIRECT) R.id.touchDirect else R.id.touchTrackpad)
        touchGroup.setOnCheckedChangeListener { _, id ->
            prefs.touchMode = if (id == R.id.touchDirect) TouchMode.DIRECT else TouchMode.TRACKPAD
        }

        val fpsGroup = findViewById<RadioGroup>(R.id.fpsGroup)
        fpsGroup.check(if (prefs.fps == 30) R.id.fps30 else R.id.fps60)
        fpsGroup.setOnCheckedChangeListener { _, id ->
            prefs.fps = if (id == R.id.fps30) 30 else 60
        }

        val stats = findViewById<Switch>(R.id.stats)
        stats.isChecked = prefs.showStats
        stats.setOnCheckedChangeListener { _, on -> prefs.showStats = on }

        findViewById<Button>(R.id.log).setOnClickListener {
            startActivity(Intent(this, LogActivity::class.java))
        }

        val lib = NativeGuard.call<String?>(null) { Native.version() } ?: getString(R.string.version_unknown)
        findViewById<TextView>(R.id.version).text = getString(R.string.version_line, BuildConfig.VERSION_NAME, lib)
    }
}
