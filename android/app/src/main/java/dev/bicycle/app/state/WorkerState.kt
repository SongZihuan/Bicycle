package dev.bicycle.app.state

import android.content.Context
import dev.bicycle.app.NativeWorker
import dev.bicycle.app.core.DeviceInfo
import dev.bicycle.app.pairing.PairingStore
import dev.bicycle.app.worker.LlmBridge
import dev.bicycle.app.worker.WorkerService
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

/** Model-sync progress reported by the Rust session. */
data class SyncStatus(
    val modelId: String,
    val receivedBytes: Long,
    val totalBytes: Long,
    val phase: String,
    val error: String = "",
) {
    val percent: Int
        get() = if (totalBytes <= 0) 0
        else ((receivedBytes * 100) / totalBytes).toInt().coerceIn(0, 100)
}

/**
 * One snapshot of everything the UI knows about the worker.
 *
 * The foreground service owns the live session fields and publishes them on
 * its ticker; stateless fields (pairing, device, library) are refreshed by the
 * screens when they resume.
 */
data class WorkerStatus(
    val serviceRunning: Boolean = false,
    val sessionRunning: Boolean = false,
    val online: Boolean = false,
    val llmConnected: Boolean = false,
    /** Why the last connect attempt failed; empty once online. */
    val linkError: String = "",
    /** Consecutive failed attempts since the last successful connection. */
    val failedAttempts: Int = 0,
    /** Milliseconds until the next automatic reconnect (0 = none). */
    val retryInMs: Long = 0,
    val activeModel: String = "",
    val sync: SyncStatus? = null,
    val syncFailed: Boolean = false,
    val nativeAvailable: Boolean = false,
    val version: String = "",
    val endpoint: String = "",
    val routerName: String = "",
    val paired: Boolean = false,
    val batteryPercent: Int = 0,
    val temperatureC: Float = 0f,
    val updatedAt: Long = 0L,
)

/**
 * Process-wide observable status: the service writes, Compose collects.
 *
 * A single StateFlow keeps every screen consistent and survives activity
 * recreation without binding to the service.
 */
object WorkerState {
    private val _status = MutableStateFlow(WorkerStatus())
    val status: StateFlow<WorkerStatus> = _status.asStateFlow()

    /** The native version cannot change while the process is alive. */
    private var cachedVersion: String? = null

    fun update(transform: (WorkerStatus) -> WorkerStatus) {
        _status.update(transform)
    }

    /**
     * Publishes [next] only when something besides [WorkerStatus.updatedAt]
     * changed. The service ticker runs every second; without this every tick
     * emitted a new value and recomposed every screen even when nothing on
     * screen had changed.
     */
    private fun publish(transform: (WorkerStatus) -> WorkerStatus) {
        _status.update { old ->
            val next = transform(old).copy(updatedAt = System.currentTimeMillis())
            if (next.sameContentAs(old)) old else next
        }
    }

    private fun WorkerStatus.sameContentAs(other: WorkerStatus): Boolean =
        copy(updatedAt = 0L) == other.copy(updatedAt = 0L)

    /** Refreshes the fields that do not need a running session. */
    fun refreshStatic(context: Context) {
        val store = PairingStore(context)
        val native = NativeWorker.available()
        val version = if (!native) {
            ""
        } else {
            cachedVersion ?: runCatching { NativeWorker.version() }
                .getOrDefault("")
                .also { cachedVersion = it }
        }
        publish {
            it.copy(
                serviceRunning = WorkerService.running,
                llmConnected = LlmBridge.connected,
                nativeAvailable = native,
                version = version,
                endpoint = store.endpoint,
                routerName = store.routerName,
                paired = store.paired,
                batteryPercent = DeviceInfo.batteryPercent(context),
                temperatureC = DeviceInfo.batteryTemperature(context),
            )
        }
    }

    /** Called from the service ticker with the live session snapshot. */
    fun publishSession(
        running: Boolean,
        online: Boolean,
        activeModel: String,
        sync: SyncStatus?,
        syncFailed: Boolean,
        linkError: String = "",
        failedAttempts: Int = 0,
        retryInMs: Long = 0,
    ) {
        publish {
            it.copy(
                serviceRunning = true,
                sessionRunning = running,
                online = online,
                llmConnected = LlmBridge.connected,
                linkError = if (online) "" else linkError,
                failedAttempts = if (online) 0 else failedAttempts,
                retryInMs = if (online) 0 else retryInMs,
                activeModel = activeModel,
                sync = sync,
                syncFailed = syncFailed,
            )
        }
    }

    /** The foreground service is gone: clear everything session-specific. */
    fun publishStopped() {
        publish {
            it.copy(
                serviceRunning = false,
                sessionRunning = false,
                online = false,
                linkError = "",
                failedAttempts = 0,
                retryInMs = 0,
                activeModel = "",
                sync = null,
                syncFailed = false,
            )
        }
    }
}
