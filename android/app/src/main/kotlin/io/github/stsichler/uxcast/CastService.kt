package io.github.stsichler.uxcast

import android.Manifest
import android.app.Activity
import android.app.KeyguardManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.Message
import android.os.Messenger
import android.os.ParcelFileDescriptor
import android.os.RemoteException
import android.system.Os
import android.system.OsConstants
import android.util.DisplayMetrics
import android.util.Log
import android.view.Display
import java.io.FileOutputStream
import java.io.IOException
import kotlin.concurrent.thread
import kotlin.system.exitProcess
import org.json.JSONException
import org.json.JSONObject

/**
 * Streams the screen until stopped. Runs `uxcast cast --json` in a thread, and talks to it through
 * standard input and output like the graphical interface on computers. The process ends with it.
 */
class CastService : Service() {
    private val handler = Handler(Looper.getMainLooper(), ::onMessage)
    private val messenger = Messenger(handler)

    /** The window and the tile, if they are there. */
    private val windows = mutableSetOf<Messenger>()
    private var state = State("", running = true)
    private var receiver = ""
    private var streaming = false
    private var stopping = false

    /** The Rust part told how it ended. */
    private var ended = false

    /** Nothing more to tell. */
    private var finished = false

    /** Android tells the size of what is captured. */
    private var contentSized = false

    /** At the last check, see [hideLockScreen]. */
    private var wasLocked = false
    private var codec = ""
    private var projection: MediaProjection? = null
    private var input: FileOutputStream? = null

    override fun onBind(intent: Intent): IBinder = messenger.binder

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when {
            intent == null -> stopSelf()
            intent.action == ACTION_STOP -> stopCast()
            projection == null -> start(intent)
        }
        return START_NOT_STICKY
    }

    private fun start(intent: Intent) {
        receiver = intent.getStringExtra(EXTRA_RECEIVER).orEmpty()
        state = State(getString(R.string.connecting, receiver), running = true, receiver = receiver)
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL, getString(R.string.channel), NotificationManager.IMPORTANCE_LOW)
        )
        val sound = intent.getBooleanExtra(EXTRA_SOUND, false) &&
            checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
        var types = ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
        // Without it Android mutes the captured sound while another app is in front
        if (sound && Build.VERSION.SDK_INT >= 30) types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        // Android wants this before the projection
        startForeground(NOTIFICATION, notification(), types)
        @Suppress("DEPRECATION")
        val permission: Intent? = intent.getParcelableExtra(EXTRA_PERMISSION)
        val projection = permission?.let {
            getSystemService(MediaProjectionManager::class.java)
                .getMediaProjection(Activity.RESULT_OK, it)
        }
        if (projection == null) {
            show(State(getString(R.string.not_allowed), running = false))
            stopSelf()
            return
        }
        this.projection = projection
        projection.registerCallback(
            object : MediaProjection.Callback() {
                // By the user or the system, e.g. when the device is locked
                override fun onStop() = stopCast()

                // Android 14: the user may choose a single app
                override fun onCapturedContentResize(width: Int, height: Int) {
                    contentSized = true
                    Native.setScreenSize(width, height)
                }
            },
            handler,
        )
        followScreenSize()
        hideLockScreen()
        connectStandardStreams()
        Os.setenv("XDG_CONFIG_HOME", filesDir.path, true)
        Os.setenv(Native.SERVICES, intent.getStringExtra(EXTRA_SERVICES) ?: "[]", true)
        // Each extra has the name of its option
        val settings = Setting.entries.associate { it to intent.getStringExtra(it.option).orEmpty() }
        val delay = if (sound) SoundDelay(projection) else null
        if (delay != null) {
            val (samples, pipe) = ParcelFileDescriptor.createPipe()
            Os.setenv(Native.SOUND, samples.detachFd().toString(), true)
            thread(name = "sound", isDaemon = true) { Sound(projection, delay).run(pipe) }
            thread(name = "delay", isDaemon = true) { delay.run() }
        }
        thread(name = "cast") {
            // Everything is played later by what the sound comes late
            val late = delay?.run { first().coerceAtLeast(0) / 1_000_000 } ?: 0
            val arguments = listOf("cast", "--json") +
                settings.flatMap { (setting, value) ->
                    listOf("--${setting.option}", if (setting == Setting.LATENCY) "${value.toLong() + late}" else value)
                } +
                (if (delay == null) listOf("--no-audio") else emptyList()) +
                listOf("--", receiver)
            Os.setenv(Native.ARGUMENTS, arguments.joinToString("\n"), true)
            Native.run()
            closeOutput()
        }
        thread(name = "surfaces", isDaemon = true) { provideScreen(projection) }
    }

    /** The Rust part cuts out what is wanted, for which it has to know the shape of the screen. */
    private fun followScreenSize() {
        val manager = getSystemService(DisplayManager::class.java)
        fun update() {
            if (contentSized) return
            val size = DisplayMetrics()
            @Suppress("DEPRECATION") // the successor is for windows, not for services
            manager.getDisplay(Display.DEFAULT_DISPLAY)?.getRealMetrics(size)
            Native.setScreenSize(size.widthPixels, size.heightPixels)
        }
        update()
        manager.registerDisplayListener(
            object : DisplayManager.DisplayListener {
                override fun onDisplayChanged(id: Int) {
                    if (id == Display.DEFAULT_DISPLAY) update()
                }

                override fun onDisplayAdded(id: Int) = Unit
                override fun onDisplayRemoved(id: Int) = Unit
            },
            handler,
        )
    }

    /** Others must not see how the device is unlocked. Goes on until the process ends. */
    private fun hideLockScreen() {
        val locked = getSystemService(KeyguardManager::class.java).isKeyguardLocked
        // Once more after it: the last digit may still be fading out
        Native.setHidden(locked || wasLocked)
        wasLocked = locked
        handler.postDelayed(::hideLockScreen, LOCK_CHECK_MILLIS)
    }

    /** Draw the screen into the surface of each new capture. */
    private fun provideScreen(projection: MediaProjection) {
        var display: VirtualDisplay? = null
        while (true) {
            val surface = Native.nextSurface() ?: continue
            val size = Native.surfaceSize()
            try {
                // Android allows only one display for each permission
                display?.surface = surface
                display = display ?: projection.createVirtualDisplay(
                    "UxCast", size ushr 16, size and 0xffff, resources.displayMetrics.densityDpi,
                    DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, surface, null, null,
                )
            } catch (e: SecurityException) {
                // The projection has just ended
                Log.w(TAG, "cannot capture", e)
            }
        }
    }

    /** Make this side's ends of two pipes the standard input, output and error of the process. */
    private fun connectStandardStreams() {
        val (stdin, answers) = ParcelFileDescriptor.createPipe()
        val (events, stdout) = ParcelFileDescriptor.createPipe()
        Os.dup2(stdin.fileDescriptor, OsConstants.STDIN_FILENO)
        Os.dup2(stdout.fileDescriptor, OsConstants.STDOUT_FILENO)
        Os.dup2(stdout.fileDescriptor, OsConstants.STDERR_FILENO)
        stdin.close()
        stdout.close()
        input = ParcelFileDescriptor.AutoCloseOutputStream(answers)
        thread(name = "events") {
            ParcelFileDescriptor.AutoCloseInputStream(events).bufferedReader().forEachLine { line ->
                Log.i(TAG, line)
                val event = try {
                    JSONObject(line)
                } catch (_: JSONException) {
                    return@forEachLine
                }
                handler.post { onEvent(event) }
            }
            handler.post(::finish)
        }
    }

    /** Lets the thread that reads the events come to an end. */
    private fun closeOutput() {
        val nothing = Os.open("/dev/null", OsConstants.O_WRONLY, 0)
        Os.dup2(nothing, OsConstants.STDOUT_FILENO)
        Os.dup2(nothing, OsConstants.STDERR_FILENO)
        Os.close(nothing)
    }

    private fun onEvent(event: JSONObject) {
        when (event.optString("event")) {
            // For an address this has the name that the receiver tells
            "connecting" -> receiver = event.optString("receiver", receiver)
            "ask_trust" -> show(state.copy(question = State.Question.TRUST, key = event.optString("key")))
            "ask_pin" -> show(state.copy(question = State.Question.PIN))
            "video" -> codec = event.optString("codec")
            "streaming" -> {
                streaming = true
                if (!stopping) show(State(getString(R.string.streaming, codec), running = true, streaming = true))
            }
            "stopping" -> show(State(getString(R.string.stopping), running = true))
            "stopped" -> {
                ended = true
                val pictures = event.optJSONObject("video")?.optInt("frames") ?: 0
                val seconds = event.optDouble("seconds", 0.0).toInt()
                show(State(getString(R.string.stopped, seconds, pictures), running = true))
            }
            "error" -> {
                ended = true
                show(State(event.optString("message"), running = true))
            }
        }
    }

    private fun onMessage(message: Message): Boolean {
        when (message.what) {
            MESSAGE_WINDOW -> {
                windows.add(message.replyTo)
                show(state)
            }
            MESSAGE_WINDOW_GONE -> windows.remove(message.replyTo)
            MESSAGE_STOP -> stopCast()
            MESSAGE_ANSWER -> {
                show(state.copy(question = State.Question.NONE))
                send(message.data.getString(EXTRA_ANSWER).orEmpty())
            }
            else -> return false
        }
        return true
    }

    private fun send(line: String) {
        try {
            input?.write("${line.replace("\n", "")}\n".toByteArray())
        } catch (e: IOException) {
            Log.w(TAG, "cannot answer", e)
        }
    }

    private fun stopCast() {
        if (stopping || finished) return
        stopping = true
        show(State(getString(R.string.stopping), running = true))
        send("stop")
        // It may hang, e.g. while connecting
        handler.postDelayed(::finish, if (streaming) 6000 else 1000)
    }

    private fun finish() {
        if (finished) return
        val text = when {
            stopping && !streaming -> getString(R.string.ready)
            ended -> state.text
            else -> getString(R.string.failed)
        }
        show(State(text, running = false))
        finished = true
        projection?.stop()
        stopSelf()
    }

    override fun onDestroy() {
        super.onDestroy()
        exitProcess(0)
    }

    private fun show(new: State) {
        if (finished) return
        state = new.copy(receiver = receiver)
        windows.removeAll { window ->
            try {
                window.send(Message.obtain(null, MESSAGE_STATE).apply { data = state.toBundle() })
                false
            } catch (_: RemoteException) {
                true
            }
        }
        if (new.running) {
            getSystemService(NotificationManager::class.java).notify(NOTIFICATION, notification())
        }
    }

    private fun notification(): Notification {
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val stop = PendingIntent.getService(
            this, 0, Intent(this, CastService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.symbol)
            .setContentTitle(state.text)
            .setContentIntent(open)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .addAction(Notification.Action.Builder(null, getString(R.string.stop), stop).build())
            .apply {
                if (Build.VERSION.SDK_INT >= 31) {
                    setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
                }
            }
            .build()
    }

    companion object {
        private const val TAG = "UxCast"
        private const val CHANNEL = "cast"
        private const val NOTIFICATION = 1

        /** Much less than it takes to enter anything. */
        private const val LOCK_CHECK_MILLIS = 200L

        const val ACTION_STOP = "stop"
        const val EXTRA_RECEIVER = "receiver"
        const val EXTRA_PERMISSION = "permission"

        /** The receivers found, for [Native.SERVICES]. */
        const val EXTRA_SERVICES = "services"

        const val EXTRA_SOUND = "sound"
        const val EXTRA_ANSWER = "answer"

        /** From the window: tell the state from now on. */
        const val MESSAGE_WINDOW = 1

        /** From the window: the answer to a question. */
        const val MESSAGE_ANSWER = 2

        /** To the window. */
        const val MESSAGE_STATE = 3

        /** From the window: do not tell the state any more. */
        const val MESSAGE_WINDOW_GONE = 4
        const val MESSAGE_STOP = 5
    }
}
