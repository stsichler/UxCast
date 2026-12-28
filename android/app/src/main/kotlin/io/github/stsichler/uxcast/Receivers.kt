package io.github.stsichler.uxcast

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.util.Log
import java.util.concurrent.Executor
import org.json.JSONArray
import org.json.JSONObject

/** Searches for AirPlay receivers in the local network; all in the main thread. */
class Receivers(context: Context, private val changed: () -> Unit) {
    class Receiver(info: NsdServiceInfo) {
        val name: String = info.serviceName
        private val port = info.port
        @Suppress("DEPRECATION") // the successor needs Android 14
        private val address = info.host?.hostAddress.orEmpty()
        private val txt = info.attributes.mapValues { (_, v) -> v?.decodeToString().orEmpty() }

        /** Whether it accepts UxCast. */
        val open get() = txt["open"] == "1"

        fun toJson() = JSONObject()
            .put("name", name)
            .put("port", port)
            .put("addresses", JSONArray(listOf(address)))
            .put("txt", JSONObject(txt))
    }

    private val manager = context.getSystemService(NsdManager::class.java)
    private val main: Executor = context.mainExecutor
    private val found = sortedMapOf<String, Receiver>()

    /** Android looks up only one address at a time. */
    private val waiting = ArrayDeque<NsdServiceInfo>()
    private var resolving = false
    private var search: Search? = null

    val all: List<Receiver> get() = found.values.toList()

    fun toJson(): String = JSONArray(all.map { it.toJson() }).toString()

    fun start() {
        if (search != null) return
        val new = Search()
        search = new
        manager.discoverServices(TYPE, NsdManager.PROTOCOL_DNS_SD, new)
    }

    /** Keeps what was found. */
    fun stop() {
        val old = search ?: return
        search = null
        waiting.clear()
        try {
            manager.stopServiceDiscovery(old)
        } catch (e: IllegalArgumentException) {
            Log.w(TAG, "the search had not started", e)
        }
    }

    private fun resolveNext() {
        if (resolving) return
        val next = waiting.removeFirstOrNull() ?: return
        resolving = true
        @Suppress("DEPRECATION") // the successor needs Android 14
        manager.resolveService(next, object : NsdManager.ResolveListener {
            override fun onServiceResolved(info: NsdServiceInfo) = done { found[info.serviceName] = Receiver(info) }

            override fun onResolveFailed(info: NsdServiceInfo, error: Int) = done {
                Log.w(TAG, "no address of ${info.serviceName} (error $error)")
            }

            private fun done(action: () -> Unit) = main.execute {
                action()
                resolving = false
                changed()
                resolveNext()
            }
        })
    }

    private inner class Search : NsdManager.DiscoveryListener {
        /** Unless this search was stopped meanwhile. */
        private fun now(action: () -> Unit) = main.execute { if (search === this) action() }

        override fun onServiceFound(info: NsdServiceInfo) = now {
            waiting.add(info)
            resolveNext()
        }

        override fun onServiceLost(info: NsdServiceInfo) = now {
            waiting.removeAll { it.serviceName == info.serviceName }
            found.remove(info.serviceName)
            changed()
        }

        override fun onStartDiscoveryFailed(type: String, error: Int) = now {
            Log.w(TAG, "cannot search for receivers (error $error)")
            search = null
        }

        override fun onDiscoveryStarted(type: String) = Unit
        override fun onDiscoveryStopped(type: String) = Unit
        override fun onStopDiscoveryFailed(type: String, error: Int) = Unit
    }

    private companion object {
        const val TAG = "UxCast"
        const val TYPE = "_airplay._tcp"
    }
}
