package io.github.stsichler.uxcast

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.content.ComponentName
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.Message
import android.os.Messenger
import android.os.RemoteException
import android.text.InputType
import android.widget.Button
import android.widget.EditText
import android.widget.TextView

/** Asks for the receiver, starts and stops [CastService] and shows what it does. */
class MainActivity : Activity() {
    private lateinit var receiver: EditText
    private lateinit var button: Button
    private lateinit var status: TextView

    private var service: Messenger? = null
    private var state = State("", running = false)
    private var dialog: AlertDialog? = null

    private val replies = Messenger(
        Handler(Looper.getMainLooper()) { message ->
            if (message.what == CastService.MESSAGE_STATE) show(State.from(message.data))
            true
        }
    )

    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = Messenger(binder)
            tell(Message.obtain(null, CastService.MESSAGE_WINDOW).apply { replyTo = replies })
        }

        override fun onServiceDisconnected(name: ComponentName) {
            service = null
            if (state.running) show(State(getString(R.string.failed), running = false))
        }

        // Always follows when the service has ended; this one never connects again
        override fun onBindingDied(name: ComponentName) {
            unbindService(this)
            bind()
        }
    }

    override fun onCreate(saved: Bundle?) {
        super.onCreate(saved)
        setContentView(R.layout.main)
        receiver = findViewById(R.id.receiver)
        button = findViewById(R.id.button)
        status = findViewById(R.id.status)
        receiver.setText(getPreferences(MODE_PRIVATE).getString(RECEIVER, ""))
        button.setOnClickListener { if (state.running) stop() else ask() }
        bind()
        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 0)
        }
    }

    override fun onDestroy() {
        dialog?.dismiss()
        unbindService(connection)
        super.onDestroy()
    }

    /** Connects whenever the service runs, but does not start it. */
    private fun bind() {
        bindService(Intent(this, CastService::class.java), connection, 0)
    }

    private fun ask() {
        val name = receiver.text.toString().trim()
        if (name.isEmpty()) {
            receiver.requestFocus()
            return
        }
        getPreferences(MODE_PRIVATE).edit().putString(RECEIVER, name).apply()
        val manager = getSystemService(MediaProjectionManager::class.java)
        @Suppress("DEPRECATION") // the successor needs a library
        startActivityForResult(manager.createScreenCaptureIntent(), REQUEST_CAPTURE)
    }

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(request: Int, result: Int, data: Intent?) {
        if (request != REQUEST_CAPTURE) return
        if (result != RESULT_OK || data == null) {
            show(State(getString(R.string.not_allowed), running = false))
            return
        }
        val name = receiver.text.toString().trim()
        show(State(getString(R.string.connecting, name), running = true))
        CastService.start(this, name, data)
    }

    private fun stop() {
        startService(Intent(this, CastService::class.java).setAction(CastService.ACTION_STOP))
    }

    private fun show(new: State) {
        val asked = state.question
        state = new
        status.text = new.text
        receiver.isEnabled = !new.running
        button.setText(if (new.running) R.string.stop else R.string.start)
        if (new.question == asked && dialog?.isShowing == true) return
        dialog?.dismiss()
        dialog = when (new.question) {
            State.Question.NONE -> null
            State.Question.TRUST -> AlertDialog.Builder(this)
                .setTitle(R.string.trust_title)
                .setMessage(getString(R.string.trust, new.receiver, new.key.chunked(4).joinToString(" ")))
                .setPositiveButton(R.string.yes) { _, _ -> answer("yes") }
                .setNegativeButton(R.string.no) { _, _ -> stop() }
                .setCancelable(false)
                .show()
            State.Question.PIN -> {
                val pin = EditText(this).apply { inputType = InputType.TYPE_CLASS_NUMBER }
                AlertDialog.Builder(this)
                    .setTitle(R.string.pin_title)
                    .setView(pin)
                    .setPositiveButton(R.string.ok) { _, _ -> answer(pin.text.toString()) }
                    .setNegativeButton(R.string.no) { _, _ -> stop() }
                    .setCancelable(false)
                    .show()
            }
        }
    }

    private fun answer(text: String) {
        val message = Message.obtain(null, CastService.MESSAGE_ANSWER)
        message.data = Bundle().apply { putString(CastService.EXTRA_ANSWER, text) }
        tell(message)
    }

    private fun tell(message: Message) {
        try {
            service?.send(message)
        } catch (_: RemoteException) {
            // onServiceDisconnected follows
        }
    }

    private companion object {
        const val RECEIVER = "receiver"
        const val REQUEST_CAPTURE = 1
    }
}
