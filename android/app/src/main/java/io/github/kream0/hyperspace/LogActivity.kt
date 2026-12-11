package io.github.kream0.hyperspace

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.os.Bundle
import android.widget.Button
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast

/** The library's log and the app's notes, in memory only. Copy hides addresses and pairing strings. */
class LogActivity : Activity() {
    private lateinit var text: TextView
    private lateinit var scroll: ScrollView

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_log)
        WindowPadding.apply(findViewById(R.id.root))
        text = findViewById(R.id.text)
        scroll = findViewById(R.id.scroll)
        findViewById<Button>(R.id.copy).setOnClickListener { copy() }
    }

    override fun onResume() {
        super.onResume()
        val masked = AppLog.maskedText()
        if (masked.isEmpty()) text.setText(R.string.log_empty) else text.text = masked
        scroll.post { scroll.fullScroll(ScrollView.FOCUS_DOWN) }
    }

    private fun copy() {
        val masked = AppLog.maskedText()
        val cm = getSystemService(ClipboardManager::class.java) ?: return
        cm.setPrimaryClip(ClipData.newPlainText(getString(R.string.log_title), masked))
        Toast.makeText(this, R.string.log_copied, Toast.LENGTH_SHORT).show()
    }
}
