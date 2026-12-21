package dev.bicycle.app.discovery

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.util.Log
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.NetworkInterface
import java.net.SocketTimeoutException
import org.json.JSONObject

/**
 * A router advertised on the LAN.
 *
 * Identity fields come from the mDNS TXT records or the UDP offer (`id`,
 * `name`, `ver`, `fp`; see `crates/router/src/discovery.rs`). They are only a
 * hint: trust still comes from the paired token and the pinned certificate
 * fingerprint.
 */
data class RouterCandidate(
    val name: String,
    val endpoint: String,
    val routerId: String,
    val fingerprint: String,
    val protocolVersion: Int,
)

/**
 * Finds Bicycle routers on the LAN via mDNS/NSD, with a UDP broadcast fallback
 * for networks that filter multicast (docs/architecture.md §8.5).
 *
 * Discovery keeps reporting until the caller calls [stop]; the caller decides
 * when one candidate is enough (see `WorkerService` and `MainActivity`).
 *
 * [onLost] retracts a candidate reported earlier (mDNS service removed); the
 * UDP fallback may report the same router again on its next announce.
 */
class RouterDiscovery(
    context: Context,
    private val onFound: (RouterCandidate) -> Unit,
    private val onLost: (RouterCandidate) -> Unit = {},
) {
    private val nsd: NsdManager = context.getSystemService(Context.NSD_SERVICE) as NsdManager
    private var listener: NsdManager.DiscoveryListener? = null

    /** NsdManager allows one resolve at a time: found services wait here. */
    private val resolveQueue = ArrayDeque<NsdServiceInfo>()
    private val queuedServices = mutableSetOf<String>()
    private var resolving = false
    private var udpThread: Thread? = null

    @Volatile
    private var udpRunning = false

    @Volatile
    private var udpSocket: DatagramSocket? = null

    /** Last reported candidate per endpoint (either discovery path). */
    private val seen = mutableMapOf<String, RouterCandidate>()

    /** mDNS service name -> candidate last reported for it (for LOST). */
    private val serviceCandidates = mutableMapOf<String, RouterCandidate>()

    /** Invalidates resolve callbacks that were already in flight when stopped. */
    private var generation = 0

    fun start() {
        if (listener != null) return
        val current = ++generation
        val discovery = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(serviceType: String) {}

            override fun onServiceFound(info: NsdServiceInfo) {
                if (current != generation) return
                if (!info.serviceType.contains(SERVICE_TYPE)) return
                // NSD repeats FOUND for the same service; resolve it once.
                if (!queuedServices.add(info.serviceName)) return
                if (resolveQueue.size >= MAX_RESOLVE_QUEUE) {
                    queuedServices.remove(info.serviceName)
                    return
                }
                resolveQueue.addLast(info)
                resolveNext(current)
            }

            override fun onServiceLost(info: NsdServiceInfo) {
                queuedServices.remove(info.serviceName)
                resolveQueue.removeAll { it.serviceName == info.serviceName }
                val candidate = serviceCandidates.remove(info.serviceName)
                if (candidate != null) retract(candidate)
            }

            override fun onDiscoveryStopped(serviceType: String) {}

            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
                Log.w(TAG, "mDNS discovery failed: $errorCode")
                listener = null
            }

            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {}
        }
        listener = discovery
        nsd.discoverServices(SERVICE_TYPE, NsdManager.PROTOCOL_DNS_SD, discovery)
        startUdp()
    }

    /**
     * Resolves the next queued service. Runs one resolve at a time because
     * [NsdManager] rejects concurrent resolves, and every completion --
     * success or failure -- releases the slot for the next service.
     */
    private fun resolveNext(current: Int) {
        if (resolving || current != generation) return
        val info = resolveQueue.removeFirstOrNull() ?: return
        resolving = true
        nsd.resolveService(info, object : NsdManager.ResolveListener {
            override fun onResolveFailed(info: NsdServiceInfo, errorCode: Int) {
                Log.w(TAG, "resolve failed for ${info.serviceName}: $errorCode")
                resolving = false
                // Let a later FOUND event retry this service.
                queuedServices.remove(info.serviceName)
                resolveNext(current)
            }

            override fun onServiceResolved(info: NsdServiceInfo) {
                resolving = false
                if (current != generation) return
                val candidate = candidate(info)
                if (candidate != null) {
                    serviceCandidates[info.serviceName] = candidate
                    emit(candidate)
                }
                resolveNext(current)
            }
        })
    }

    fun stop() {
        generation++
        listener?.let { runCatching { nsd.stopServiceDiscovery(it) } }
        listener = null
        resolving = false
        resolveQueue.clear()
        queuedServices.clear()
        stopUdp()
        synchronized(seen) { seen.clear() }
        serviceCandidates.clear()
    }

    private fun emit(candidate: RouterCandidate) {
        // Re-emit when the endpoint is new *or* its identity got enriched by
        // a later resolve; identical repeats (UDP offers every 2s) are dropped.
        synchronized(seen) {
            if (seen[candidate.endpoint] == candidate) return
            seen[candidate.endpoint] = candidate
        }
        onFound(candidate)
    }

    private fun retract(candidate: RouterCandidate) {
        val wasReported = synchronized(seen) { seen.remove(candidate.endpoint) != null }
        if (wasReported) onLost(candidate)
    }

    // -----------------------------------------------------------------------
    // UDP broadcast fallback
    // -----------------------------------------------------------------------

    private fun startUdp() {
        if (udpThread != null) return
        udpRunning = true
        val thread = Thread({ runUdp() }, "bicycle-udp-discovery")
        thread.isDaemon = true
        udpThread = thread
        thread.start()
    }

    private fun stopUdp() {
        udpRunning = false
        runCatching { udpSocket?.close() }
        udpSocket = null
        udpThread?.interrupt()
        udpThread = null
    }

    /**
     * Broadcasts ANNOUNCE and listens for unicast OFFER replies on the same
     * socket. Runs until [stopUdp] closes the socket.
     */
    private fun runUdp() {
        var socket: DatagramSocket? = null
        try {
            socket = DatagramSocket().apply {
                broadcast = true
                soTimeout = RECEIVE_TIMEOUT_MS
            }
            udpSocket = socket
            val announce = ANNOUNCE.toByteArray(Charsets.UTF_8)
            while (udpRunning) {
                sendAnnounce(socket, announce)
                val deadline = System.currentTimeMillis() + ANNOUNCE_INTERVAL_MS
                while (udpRunning && System.currentTimeMillis() < deadline) {
                    val packet = DatagramPacket(ByteArray(MAX_DATAGRAM), MAX_DATAGRAM)
                    try {
                        socket.receive(packet)
                    } catch (_: SocketTimeoutException) {
                        continue
                    }
                    val host = packet.address?.hostAddress ?: continue
                    val text = String(packet.data, 0, packet.length, Charsets.UTF_8)
                    emit(parseOffer(text, host) ?: continue)
                }
            }
        } catch (err: Exception) {
            if (udpRunning) Log.w(TAG, "UDP discovery stopped", err)
        } finally {
            runCatching { socket?.close() }
            if (udpSocket === socket) udpSocket = null
        }
    }

    private fun sendAnnounce(socket: DatagramSocket, payload: ByteArray) {
        for (address in broadcastTargets()) {
            runCatching {
                socket.send(DatagramPacket(payload, payload.size, address, UDP_PORT))
            }
        }
    }

    /** Subnet broadcast addresses, falling back to limited broadcast. */
    private fun broadcastTargets(): List<InetAddress> {
        val targets = mutableListOf<InetAddress>()
        runCatching {
            NetworkInterface.getNetworkInterfaces()?.toList().orEmpty()
                .filter { it.isUp && !it.isLoopback }
                .flatMap { it.interfaceAddresses }
                .mapNotNull { it.broadcast }
                .forEach { if (!targets.contains(it)) targets.add(it) }
        }
        if (targets.isEmpty()) {
            runCatching { targets.add(InetAddress.getByName("255.255.255.255")) }
        }
        return targets
    }

    private fun parseOffer(text: String, host: String): RouterCandidate? {
        val json = runCatching { JSONObject(text) }.getOrNull() ?: return null
        if (json.optInt("bicycle") != UDP_MAGIC || json.optString("type") != "offer") return null
        val port = json.optInt("port")
        if (port !in 1..65535) return null
        // IPv6 literals need brackets inside a URL.
        val hostPart = if (host.contains(':')) "[$host]" else host
        return RouterCandidate(
            name = json.optString("name").ifBlank { host },
            endpoint = "http://$hostPart:$port",
            routerId = json.optString("id"),
            fingerprint = json.optString("fp"),
            protocolVersion = json.optInt("ver"),
        )
    }

    private companion object {
        const val TAG = "BicycleDiscovery"
        const val SERVICE_TYPE = "_bicycle-router._tcp."

        /** Bound on remembered FOUND events, so a noisy network cannot grow it forever. */
        const val MAX_RESOLVE_QUEUE = 16

        /** Must match `UDP_DISCOVERY_PORT` in `crates/router/src/discovery.rs`. */
        const val UDP_PORT = 37020
        const val UDP_MAGIC = 1
        const val ANNOUNCE = """{"bicycle":1,"type":"announce"}"""
        const val ANNOUNCE_INTERVAL_MS = 2_000L
        const val RECEIVE_TIMEOUT_MS = 500
        const val MAX_DATAGRAM = 1024

        /** Resolved NSD record -> candidate, or null when it is unusable. */
        fun candidate(info: NsdServiceInfo): RouterCandidate? {
            val host = info.host?.hostAddress?.takeIf { it.isNotBlank() } ?: return null
            if (info.port !in 1..65535) return null
            val txt = info.attributes.orEmpty()
                .mapValues { (_, value) -> value.toString(Charsets.UTF_8) }
            // IPv6 literals need brackets inside a URL.
            val hostPart = if (host.contains(':')) "[$host]" else host
            return RouterCandidate(
                name = txt["name"].orEmpty().ifBlank { info.serviceName },
                endpoint = "http://$hostPart:${info.port}",
                routerId = txt["id"].orEmpty(),
                fingerprint = txt["fp"].orEmpty(),
                protocolVersion = txt["ver"]?.toIntOrNull() ?: 0,
            )
        }
    }
}
