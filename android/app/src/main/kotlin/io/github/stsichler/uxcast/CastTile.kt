package io.github.stsichler.uxcast

import android.annotation.SuppressLint
import android.app.PendingIntent
import android.content.ComponentName
import android.content.Intent
import android.content.ServiceConnection
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.Message
import android.os.Messenger
import android.os.RemoteException
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService

/** The tile in the quick settings: asks for the receiver in [TileActivity], or stops. */
class CastTile : TileService() {
    private var service: Messenger? = null
    private var running = false
    private var bound = false

    private val replies = Messenger(
        Handler(Looper.getMainLooper()) { message ->
            if (message.what == CastService.MESSAGE_STATE) {
                val state = State.from(message.data)
                show(state.running, state.receiver)
            }
            true
        }
    )

    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            service = Messenger(binder)
            tell(CastService.MESSAGE_WINDOW)
        }

        override fun onServiceDisconnected(name: ComponentName) {
            service = null
            show(false)
        }

        // This one never connects again
        override fun onBindingDied(name: ComponentName) {
            unbind()
            bind()
        }
    }

    override fun onStartListening() {
        show(false)
        bind()
    }

    override fun onStopListening() {
        tell(CastService.MESSAGE_WINDOW_GONE)
        unbind()
    }

    override fun onClick() {
        if (running) {
            tell(CastService.MESSAGE_STOP)
        } else if (isLocked) {
            unlockAndRun(::start)
        } else {
            start()
        }
    }

    /** Android asks each time whether the screen may be captured, and only a window can do that. */
    @SuppressLint("StartActivityAndCollapseDeprecated") // the successor needs Android 14
    private fun start() {
        val intent = Intent(this, TileActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        if (Build.VERSION.SDK_INT >= 34) {
            startActivityAndCollapse(PendingIntent.getActivity(this, 0, intent, PendingIntent.FLAG_IMMUTABLE))
        } else {
            @Suppress("DEPRECATION")
            startActivityAndCollapse(intent)
        }
    }

    /** Connects whenever the service runs, but does not start it. */
    private fun bind() {
        if (bound) return
        bindService(Intent(this, CastService::class.java), connection, 0)
        bound = true
    }

    private fun unbind() {
        service = null
        if (bound) unbindService(connection)
        bound = false
    }

    private fun tell(what: Int) {
        try {
            service?.send(Message.obtain(null, what).apply { replyTo = replies })
        } catch (_: RemoteException) {
            // onServiceDisconnected follows
        }
    }

    private fun show(running: Boolean, receiver: String = "") {
        this.running = running
        val tile = qsTile ?: return
        tile.state = if (running) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
        // Like the one of the Wi-Fi, which shows the network
        tile.label = receiver.ifEmpty { getString(R.string.app_name) }
        tile.updateTile()
    }
}
