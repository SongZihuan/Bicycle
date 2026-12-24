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
    /** URL the download comes from (router file server or a mirror). */
    val url: String = "",
) {
    val percent: Int
        get() = if (totalBytes <= 0) 0
        else ((receivedBytes * 100) / totalBytes).toInt().coerceIn(0, 100)
}

/**
 * One manifest source of a repository model: where the PC can fetch the
 * weights from (`lan` / `hf` / `local`), in priority order.
 */
data class ModelSourceInfo(
    val kind: String,
    val url: String,
    val priority: Int,
) {
    /** Short Chinese label for the source kind. */
    val label: String
        get() = when (kind) {
            "lan" -> "局域网"
            "hf" -> "HuggingFace"
            "local" -> "本地"
            else -> kind
        }
}

/** One model of the PC repository, as pushed by the router. */
data class RepoModelInfo(
    val id: String,
    val displayName: String,
    val quant: String,
    val sizeBytes: Long,
    val nCtxMax: Int,
    val nCtxDefault: Int,
    val downloaded: Boolean,
    val installed: Boolean,
    val downloadState: String,
    val downloadError: String,
    val sources: List<ModelSourceInfo> = emptyList(),
    val file: String = "",
    val sha256: String = "",
    /** Bytes the PC downloader has fetched so far for this model. */
    val pcReceivedBytes: Long = 0L,
)

/** Router repository listing plus the error it carried (empty on success). */
data class RepoSnapshot(
    val models: List<RepoModelInfo> = emptyList(),
    val error: String = "",
)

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
    /** Model currently being switched to in the UI, or empty when idle. */
    val switchingModel: String = "",
    /** Load parameters resolved by the `:llm` engine (JSON); empty when unloaded. */
    val engineConfig: String = "",
    /** CPU calibration running in this process. */
    val calibrating: Boolean = false,
    /** Last calibration result (JSON); empty when none. */
    val calibrationResult: String = "",
    /** Why the last calibration failed; empty on success. */
    val calibrationError: String = "",
    val sync: SyncStatus? = null,
    val syncFailed: Boolean = false,
    /** PC model repository, after the page asked the router for it. */
    val repo: RepoSnapshot? = null,
    val nativeAvailable: Boolean = false,
    val version: String = "",
    val endpoint: String = "",
    val routerName: String = "",
    val paired: Boolean = false,
    val batteryPercent: Int = 0,
    val batteryCharging: Boolean = false,
    val temperatureC: Float = 0f,
    val ramFreeBytes: Long = 0L,
    val ramTotalBytes: Long = 0L,
    val cpuCores: Int = 0,
    /** Live generation telemetry reported by [LlmBridge]. */
    val generating: Boolean = false,
    val generatingTokens: Int = 0,
    val lastTokPerSec: Double = 0.0,
    val lastTtftMs: Int = 0,
    val totalRequests: Int = 0,
    val totalTokensGenerated: Long = 0L,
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
                batteryCharging = DeviceInfo.isCharging(context),
                temperatureC = DeviceInfo.batteryTemperature(context),
                ramFreeBytes = DeviceInfo.availableMemoryBytes(context),
                ramTotalBytes = DeviceInfo.totalMemoryBytes(context),
                cpuCores = DeviceInfo.cpuCores(),
            )
        }
    }

    /** Publishes a manual model switch in progress ("" clears it). */
    fun publishSwitching(modelId: String) {
        publish { it.copy(switchingModel = modelId) }
    }

    /** Publishes the parameters the `:llm` engine resolved for the resident model. */
    fun publishEngineConfig(json: String) {
        publish { it.copy(engineConfig = json) }
    }

    /** Publishes CPU calibration progress, result or error. */
    fun publishCalibration(
        running: Boolean = false,
        resultJson: String = "",
        error: String = "",
    ) {
        publish {
            it.copy(
                calibrating = running,
                calibrationResult = resultJson,
                calibrationError = error,
            )
        }
    }

    /** Marks the start of a streaming inference task. */
    fun publishGenerationStart() {
        publish {
            it.copy(
                generating = true,
                generatingTokens = 0,
            )
        }
    }

    /** Updates the in-flight streamed token counter. */
    fun publishGenerationProgress(tokens: Int) {
        publish {
            if (!it.generating) it else it.copy(generatingTokens = tokens)
        }
    }

    /** Records completion stats for a finished inference request. */
    fun publishGenerationDone(completionTokens: Int, ttftMs: Int, tokPerSec: Double) {
        publish {
            it.copy(
                generating = false,
                generatingTokens = 0,
                lastTokPerSec = if (tokPerSec > 0.0) tokPerSec else it.lastTokPerSec,
                lastTtftMs = if (ttftMs > 0) ttftMs else it.lastTtftMs,
                totalRequests = it.totalRequests + 1,
                totalTokensGenerated = it.totalTokensGenerated + completionTokens.coerceAtLeast(0),
            )
        }
    }

    /** Clears active generation flag on cancellation or error. */
    fun publishGenerationEnd() {
        publish {
            it.copy(
                generating = false,
                generatingTokens = 0,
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
        repo: RepoSnapshot? = null,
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
                repo = repo,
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
                switchingModel = "",
                sync = null,
                syncFailed = false,
                repo = null,
                generating = false,
                generatingTokens = 0,
            )
        }
    }
}
