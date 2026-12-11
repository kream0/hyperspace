package io.github.kream0.hyperspace

import android.app.Activity
import android.app.AlertDialog
import android.content.ClipboardManager
import android.content.Intent
import android.os.Bundle
import android.view.View
import android.view.inputmethod.EditorInfo
import android.widget.Button
import android.widget.EditText
import android.widget.TextView

/**
 * First screen: paste the pairing string once, then connect with one tap.
 *
 * The pairing string is a secret. It lives in the text field only until it is handed to
 * the library, is never logged, never shown back, and the field keeps no saved state.
 */
class StartActivity : Activity() {
    private lateinit var messageRow: View
    private lateinit var message: TextView
    private lateinit var messageLog: Button
    private lateinit var pairingGroup: View
    private lateinit var pairingInput: EditText
    private lateinit var pairingError: TextView
    private lateinit var savedGroup: View
    private lateinit var connectNew: Button
    private lateinit var connectSaved: Button
    private lateinit var forget: Button

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_start)
        WindowPadding.apply(findViewById(R.id.root))

        messageRow = findViewById(R.id.messageRow)
        message = findViewById(R.id.message)
        messageLog = findViewById(R.id.messageLog)
        pairingGroup = findViewById(R.id.pairingGroup)
        pairingInput = findViewById(R.id.pairingInput)
        pairingError = findViewById(R.id.pairingError)
        savedGroup = findViewById(R.id.savedGroup)
        connectNew = findViewById(R.id.connectNew)
        connectSaved = findViewById(R.id.connectSaved)
        forget = findViewById(R.id.forget)

        findViewById<Button>(R.id.paste).setOnClickListener { pasteFromClipboard() }
        connectNew.setOnClickListener { saveAndConnect() }
        pairingInput.setOnEditorActionListener { _, actionId, _ ->
            if (actionId == EditorInfo.IME_ACTION_GO) {
                saveAndConnect()
                true
            } else {
                false
            }
        }
        connectSaved.setOnClickListener { connect() }
        forget.setOnClickListener { confirmForget() }
        messageLog.setOnClickListener { startActivity(Intent(this, LogActivity::class.java)) }
        findViewById<Button>(R.id.settings).setOnClickListener {
            startActivity(Intent(this, SettingsActivity::class.java))
        }
    }

    override fun onResume() {
        super.onResume()
        refresh()
        val ended = LastSession.endDetail
        val offerLog = LastSession.offerLog
        LastSession.endDetail = null
        LastSession.offerLog = false
        if (ended != null) {
            // The sentence is short and fixed; the full reason is in the log, one tap away.
            showMessage(
                if (ended.isBlank()) getString(R.string.session_ended_plain)
                else getString(R.string.session_ended, LogMask.mask(ended)),
                withLog = offerLog,
            )
        }
    }

    /** Shows the pairing form or the saved-PC buttons, and whether the library is there. */
    private fun refresh() {
        val dir = AppDirs.configDir(this)
        val nativeOk = NativeGuard.available()
        val saved = nativeOk && NativeGuard.call(false) { Native.pairingSaved(dir) }
        pairingGroup.visibility = if (saved) View.GONE else View.VISIBLE
        savedGroup.visibility = if (saved) View.VISIBLE else View.GONE
        connectNew.isEnabled = nativeOk
        connectSaved.isEnabled = nativeOk
        forget.isEnabled = nativeOk
        if (!nativeOk) showMessage(getString(R.string.native_missing), withLog = true)
    }

    private fun showMessage(text: String, withLog: Boolean = false) {
        message.text = text
        messageLog.visibility = if (withLog) View.VISIBLE else View.GONE
        messageRow.visibility = View.VISIBLE
    }

    private fun showPairingError(text: String?) {
        pairingError.text = text ?: ""
        pairingError.visibility = if (text.isNullOrEmpty()) View.GONE else View.VISIBLE
    }

    private fun clipboard(): ClipboardManager? = getSystemService(ClipboardManager::class.java)

    private fun pasteFromClipboard() {
        val clip = try {
            clipboard()?.primaryClip
        } catch (e: SecurityException) {
            null
        }
        val text = if (clip != null && clip.itemCount > 0) clip.getItemAt(0).coerceToText(this)?.toString() else null
        if (text.isNullOrBlank()) {
            showPairingError(getString(R.string.clipboard_empty))
            return
        }
        showPairingError(null)
        pairingInput.setText(text.trim())
        pairingInput.setSelection(pairingInput.length())
    }

    private fun saveAndConnect() {
        val pairing = pairingInput.text.toString().trim()
        if (pairing.isEmpty()) {
            showPairingError(getString(R.string.pairing_empty))
            return
        }
        val dir = AppDirs.configDir(this)
        val error = NativeGuard.call<String?>(null) { Native.savePairing(dir, pairing) }
        when {
            error == null -> showPairingError(getString(R.string.native_missing))
            error.isNotEmpty() -> showPairingError(LogMask.mask(error))
            else -> {
                showPairingError(null)
                pairingInput.text.clear()
                clearClipboardIfItHolds(pairing)
                AppLog.note("pairing saved")
                connect()
            }
        }
    }

    /** The pairing string should not stay on the clipboard once it is saved. */
    private fun clearClipboardIfItHolds(pairing: String) {
        try {
            val cm = clipboard() ?: return
            val clip = cm.primaryClip ?: return
            if (clip.itemCount == 0) return
            val text = clip.getItemAt(0).coerceToText(this)?.toString()?.trim()
            if (text != pairing) return
            cm.clearPrimaryClip()
        } catch (e: Exception) {
            // Reading the clipboard can be refused; leaving it is not worth a crash.
        }
    }

    private fun connect() {
        messageRow.visibility = View.GONE
        startActivity(Intent(this, SessionActivity::class.java))
    }

    private fun confirmForget() {
        AlertDialog.Builder(this)
            .setTitle(R.string.forget_confirm_title)
            .setMessage(R.string.forget_confirm_message)
            .setPositiveButton(R.string.forget_confirm_yes) { _, _ ->
                val dir = AppDirs.configDir(this)
                NativeGuard.call(Unit) { Native.forgetPairing(dir) }
                AppLog.note("pairing forgotten")
                refresh()
                showMessage(getString(R.string.forgot_done))
            }
            .setNegativeButton(R.string.cancel, null)
            .show()
    }
}
