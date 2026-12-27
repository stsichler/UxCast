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
import android.view.View
import android.widget.AdapterView
import android.text.method.LinkMovementMethod
import android.text.util.Linkify
import android.widget.Button
import android.widget.EditText
import android.widget.PopupMenu
import android.widget.Spinner
import android.widget.Switch
import android.widget.TextView

/** Asks for the receiver, starts and stops [CastService] and shows what it does. */
class MainActivity : Activity() {
    private lateinit var chooser: Spinner
    private lateinit var address: EditText
    private lateinit var sound: Switch
    private lateinit var button: Button
    private lateinit var status: TextView

    private var service: Messenger? = null
    private var state = State("", running = false)
    private var dialog: AlertDialog? = null

    /** Opened from the menu. */
    private var menuDialog: AlertDialog? = null

    /** The tile was tapped: start as soon as the receiver is found. */
    private var startWanted = false
    private val handler = Handler(Looper.getMainLooper())

    private val settings get() = getPreferences(MODE_PRIVATE)
    private lateinit var receivers: Receivers

    /** Names of the receivers that [chooser] offers, before the last item: an address. */
    private var names = emptyList<String>()

    /** What the user chose last: the name of a receiver, or null for an address. */
    private var chosen: String? = null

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
        chooser = findViewById(R.id.receiver)
        address = findViewById(R.id.address)
        sound = findViewById(R.id.sound)
        button = findViewById(R.id.button)
        status = findViewById(R.id.status)
        findViewById<View>(R.id.menu).setOnClickListener(::showMenu)
        chosen = settings.getString(RECEIVER, null)
        address.setText(settings.getString(ADDRESS, ""))
        sound.isChecked = settings.getBoolean(SOUND, true)
        receivers = Receivers(this, ::showReceivers)
        showReceivers()
        chooser.onItemSelectedListener = object : AdapterView.OnItemSelectedListener {
            override fun onItemSelected(parent: AdapterView<*>?, view: View?, position: Int, id: Long) {
                val byAddress = position == names.size
                address.visibility = if (byAddress) View.VISIBLE else View.GONE
                // The only choice is none
                if (names.isNotEmpty()) chosen = names.getOrNull(position)
            }

            override fun onNothingSelected(parent: AdapterView<*>?) = Unit
        }
        button.setOnClickListener { if (state.running) stop() else ask() }
        bind()
        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 0)
        }
        // Not again when Android restores the window
        if (saved == null) onNewIntent(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        if (intent.action != ACTION_START || state.running) return
        startWanted = true
        chosen?.let { status.text = getString(R.string.searching, it) }
        handler.removeCallbacks(giveUp)
        handler.postDelayed(giveUp, SEARCH_LIMIT)
        startIfFound()
    }

    private fun startIfFound() {
        val found = if (chosen == null) receiver().isNotEmpty() else chosen in names
        if (!startWanted || !found) return
        startWanted = false
        status.setText(R.string.ready)
        ask()
    }

    private val giveUp = Runnable {
        if (!startWanted) return@Runnable
        startWanted = false
        status.text = getString(R.string.not_found, chosen ?: getString(R.string.receiver))
    }

    private fun showMenu(button: View) {
        val menu = PopupMenu(this, button)
        menu.inflate(R.menu.main)
        menu.setOnMenuItemClickListener { item ->
            menuDialog = when (item.itemId) {
                R.id.settings -> Setting.showDialog(this, settings)
                else -> showAbout()
            }
            true
        }
        menu.show()
    }

    private fun showAbout(): AlertDialog {
        val version = packageManager.getPackageInfo(packageName, 0).versionName
        val dialog = AlertDialog.Builder(this)
            .setTitle("${getString(R.string.app_name)} $version")
            .setMessage(R.string.about_text)
            .setPositiveButton(R.string.close, null)
            .show()
        dialog.findViewById<TextView>(android.R.id.message).apply {
            autoLinkMask = Linkify.WEB_URLS
            movementMethod = LinkMovementMethod.getInstance()
            setText(R.string.about_text)
        }
        return dialog
    }

    override fun onStart() {
        super.onStart()
        receivers.start()
    }

    override fun onStop() {
        receivers.stop()
        super.onStop()
    }

    private fun showReceivers() {
        val all = receivers.all
        val texts = all.map { if (it.open) it.name else getString(R.string.not_open, it.name) }
        names = all.map { it.name }
        chooser.adapter = choices(this, texts + getString(R.string.enter_address))
        // An unknown one may still be found
        val usable = names.indexOf(chosen).takeIf { it >= 0 }
            ?: all.indexOfFirst { it.open }.takeIf { it >= 0 && chosen == null && address.text.isEmpty() }
        chooser.setSelection(usable ?: names.size)
        startIfFound()
    }

    override fun onDestroy() {
        handler.removeCallbacks(giveUp)
        dialog?.dismiss()
        menuDialog?.dismiss()
        unbindService(connection)
        super.onDestroy()
    }

    /** Connects whenever the service runs, but does not start it. */
    private fun bind() {
        bindService(Intent(this, CastService::class.java), connection, 0)
    }

    /** What to cast to: a name, or an address. */
    private fun receiver(): String =
        names.getOrNull(chooser.selectedItemPosition) ?: address.text.toString().trim()

    private fun ask() {
        if (receiver().isEmpty()) {
            address.requestFocus()
            return
        }
        settings.edit()
            .putString(RECEIVER, names.getOrNull(chooser.selectedItemPosition))
            .putString(ADDRESS, address.text.toString().trim())
            .putBoolean(SOUND, sound.isChecked)
            .apply()
        val permission = Manifest.permission.RECORD_AUDIO
        if (sound.isChecked && checkSelfPermission(permission) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(arrayOf(permission), REQUEST_SOUND)
        } else {
            askForScreen()
        }
    }

    override fun onRequestPermissionsResult(request: Int, permissions: Array<String>, results: IntArray) {
        // Empty if the question was interrupted
        if (request != REQUEST_SOUND || results.isEmpty()) return
        // Without the permission there is only no sound, and the switch shows it
        sound.isChecked = results[0] == PackageManager.PERMISSION_GRANTED
        askForScreen()
    }

    private fun askForScreen() {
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
        show(State(getString(R.string.connecting, receiver()), running = true))
        val intent = Intent(this, CastService::class.java)
            .putExtra(CastService.EXTRA_RECEIVER, receiver())
            .putExtra(CastService.EXTRA_SERVICES, receivers.toJson())
            .putExtra(CastService.EXTRA_SOUND, sound.isChecked)
            .putExtra(CastService.EXTRA_PERMISSION, data)
        for (setting in Setting.entries) intent.putExtra(setting.option, setting.get(settings))
        startForegroundService(intent)
    }

    private fun stop() {
        startService(Intent(this, CastService::class.java).setAction(CastService.ACTION_STOP))
    }

    private fun show(new: State) {
        val asked = state.question
        state = new
        status.text = new.text
        for (view in listOf(chooser, address, sound)) view.isEnabled = !new.running
        button.setText(if (new.running) R.string.stop else R.string.start)
        button.isActivated = new.running
        if (new.question == asked && dialog?.isShowing == true) return
        dialog?.dismiss()
        dialog = when (new.question) {
            State.Question.NONE -> null
            State.Question.TRUST -> AlertDialog.Builder(this)
                .setTitle(R.string.trust_title)
                .setMessage(getString(R.string.trust, new.receiver, lines(new.key)))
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

    /** A key in lines of eight bytes each. */
    private fun lines(key: String) = key.split(":").chunked(8).joinToString("\n") { it.joinToString(":") }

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

    companion object {
        /** From the tile: cast to the last receiver. */
        const val ACTION_START = "start"

        /** For the search after [ACTION_START], in ms. */
        private const val SEARCH_LIMIT = 8000L
        private const val RECEIVER = "receiver"
        private const val ADDRESS = "address"
        private const val SOUND = "sound"
        private const val REQUEST_CAPTURE = 1
        private const val REQUEST_SOUND = 2
    }
}
