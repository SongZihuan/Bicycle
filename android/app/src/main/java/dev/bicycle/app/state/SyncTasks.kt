package dev.bicycle.app.state

import android.content.Context
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONArray
import org.json.JSONObject

/** One entry of the model-sync queue shown on the 仓库 / 同步任务 pages. */
enum class SyncTaskState(val label: String) {
    Queued("排队中"),
    Downloading("下载中"),
    Verifying("校验中"),
    Paused("已暂停"),
    Done("已完成"),
    Failed("失败"),
}

/** One persisted model-sync task with live progress and throughput. */
data class SyncTask(
    val modelId: String,
    val displayName: String,
    val state: SyncTaskState = SyncTaskState.Queued,
    val receivedBytes: Long = 0L,
    val totalBytes: Long = 0L,
    /** Download URL reported by the worker (router file server or mirror). */
    val url: String = "",
    /** Smoothed download speed, bytes per second (0 when idle). */
    val speedBps: Double = 0.0,
    val error: String = "",
    /** Paused by the user: a cancelled sync shows as paused, not failed. */
    val userPaused: Boolean = false,
    val requestedAt: Long = 0L,
    val lastProgressAt: Long = 0L,
    val updatedAt: Long = 0L,
) {
    val percent: Int
        get() = if (totalBytes <= 0) 0
        else ((receivedBytes * 100) / totalBytes).toInt().coerceIn(0, 100)

    /** Remaining time in seconds at the current speed, null when unknown. */
    val etaSeconds: Long?
        get() = if (speedBps > 0 && totalBytes > receivedBytes) {
            ((totalBytes - receivedBytes) / speedBps).toLong().coerceAtLeast(1)
        } else {
            null
        }

    val active: Boolean
        get() = state == SyncTaskState.Downloading || state == SyncTaskState.Verifying

    val waiting: Boolean
        get() = state == SyncTaskState.Queued || active
}

/**
 * Process-wide model-sync queue and history.
 *
 * The Rust worker performs the actual HTTPS Range download (resumable, with
 * SHA-256 verification) inside the foreground [dev.bicycle.app.worker.WorkerService].
 * This registry decides what is dispatched next, tracks speed/ETA for the UI
 * and persists every task, so a service restart or reboot continues the queue.
 */
object SyncTasks {
    private const val PREFS = "sync_tasks"
    private const val KEY_TASKS = "tasks"
    /** Wait after a terminal frame before starting the next sync. */
    private const val DISPATCH_HOLD_MS = 2_000L
    /** A download without any progress frame for this long is marked failed. */
    private const val STALL_TIMEOUT_MS = 60_000L

    private val lock = Any()
    private var loaded = false
    private var lastPersistAt = 0L

    @Volatile
    private var holdUntil = 0L

    private val _tasks = MutableStateFlow<List<SyncTask>>(emptyList())
    val tasks: StateFlow<List<SyncTask>> = _tasks.asStateFlow()

    fun ensureLoaded(context: Context) {
        synchronized(lock) {
            if (loaded) return
            loaded = true
            _tasks.value = read(context)
        }
    }

    fun find(modelId: String): SyncTask? = _tasks.value.firstOrNull { it.modelId == modelId }

    /** Adds a model to the queue (a finished/failed entry is retried). */
    fun enqueue(context: Context, modelId: String, displayName: String, sizeBytes: Long) {
        ensureLoaded(context)
        update(context, forcePersist = true) { list ->
            val index = list.indexOfFirst { it.modelId == modelId }
            val now = System.currentTimeMillis()
            if (index < 0) {
                list + SyncTask(
                    modelId = modelId,
                    displayName = displayName,
                    totalBytes = sizeBytes,
                    updatedAt = now,
                )
            } else {
                val old = list[index]
                val next = when (old.state) {
                    SyncTaskState.Done, SyncTaskState.Failed -> SyncTask(
                        modelId = modelId,
                        displayName = displayName.ifEmpty { old.displayName },
                        totalBytes = if (sizeBytes > 0) sizeBytes else old.totalBytes,
                        updatedAt = now,
                    )
                    else -> old.copy(
                        displayName = displayName.ifEmpty { old.displayName },
                        totalBytes = if (sizeBytes > 0) sizeBytes else old.totalBytes,
                    )
                }
                list.toMutableList().apply { this[index] = next }
            }
        }
    }

    /** Marks a task paused by the user. */
    fun markPaused(context: Context, modelId: String) {
        update(context, forcePersist = true) { list ->
            list.map {
                if (it.modelId == modelId) {
                    it.copy(
                        state = SyncTaskState.Paused,
                        speedBps = 0.0,
                        userPaused = true,
                        updatedAt = System.currentTimeMillis(),
                    )
                } else {
                    it
                }
            }
        }
    }

    /** Re-queues a paused/failed task. */
    fun markQueued(context: Context, modelId: String) {
        update(context, forcePersist = true) { list ->
            list.map {
                if (it.modelId == modelId) {
                    it.copy(
                        state = SyncTaskState.Queued,
                        speedBps = 0.0,
                        userPaused = false,
                        error = "",
                        updatedAt = System.currentTimeMillis(),
                    )
                } else {
                    it
                }
            }
        }
    }

    /** Records that `ModelWanted` was sent for this task. */
    fun markDispatched(context: Context, modelId: String) {
        val now = System.currentTimeMillis()
        update(context, forcePersist = true) { list ->
            list.map {
                if (it.modelId == modelId && it.state == SyncTaskState.Queued) {
                    it.copy(
                        state = SyncTaskState.Downloading,
                        requestedAt = now,
                        lastProgressAt = now,
                        updatedAt = now,
                    )
                } else {
                    it
                }
            }
        }
    }

    fun markFailed(context: Context, modelId: String, error: String) {
        update(context, forcePersist = true) { list ->
            list.map {
                if (it.modelId == modelId) {
                    it.copy(
                        state = SyncTaskState.Failed,
                        speedBps = 0.0,
                        error = error,
                        updatedAt = System.currentTimeMillis(),
                    )
                } else {
                    it
                }
            }
        }
    }

    /** Removes a non-active task from the list. */
    fun remove(context: Context, modelId: String) {
        update(context, forcePersist = true) { list ->
            list.filterNot {
                it.modelId == modelId && !it.active
            }
        }
    }

    /** Drops finished and failed entries; paused tasks stay. */
    fun clearFinished(context: Context) {
        update(context, forcePersist = true) { list ->
            list.filter { it.state != SyncTaskState.Done && it.state != SyncTaskState.Failed }
        }
    }

    /** Drops every task (used when the pairing is cleared). */
    fun clearAll(context: Context) {
        update(context, forcePersist = true) { emptyList() }
    }

    /** The service stopped: active downloads become queued (or stay paused). */
    fun onSessionStopped(context: Context) {
        update(context, forcePersist = true) { list ->
            list.map {
                if (it.active) {
                    it.copy(
                        state = if (it.userPaused) SyncTaskState.Paused else SyncTaskState.Queued,
                        speedBps = 0.0,
                        updatedAt = System.currentTimeMillis(),
                    )
                } else {
                    it
                }
            }
        }
    }

    /**
     * Folds one Rust `SyncProgress` frame into the matching task (or creates
     * one for a router-initiated sync this phone did not queue).
     */
    fun observe(context: Context, sync: SyncStatus?) {
        if (sync == null || sync.modelId.isEmpty()) return
        val now = System.currentTimeMillis()
        val terminal = sync.phase == "done" || sync.phase == "failed"
        if (terminal) holdUntil = now + DISPATCH_HOLD_MS

        update(context, forcePersist = terminal) { list ->
            val index = list.indexOfFirst { it.modelId == sync.modelId }
            if (index < 0) {
                if (sync.phase == "downloading" || sync.phase == "verifying") {
                    list + SyncTask(
                        modelId = sync.modelId,
                        displayName = profileOf(sync.modelId).displayName,
                        state = if (sync.phase == "downloading") {
                            SyncTaskState.Downloading
                        } else {
                            SyncTaskState.Verifying
                        },
                        receivedBytes = sync.receivedBytes,
                        totalBytes = sync.totalBytes,
                        url = sync.url,
                        requestedAt = now,
                        lastProgressAt = now,
                        updatedAt = now,
                    )
                } else {
                    list
                }
            } else {
                val task = list[index]
                val updated = when (sync.phase) {
                    "downloading" -> {
                        val dt = now - task.lastProgressAt
                        val delta = sync.receivedBytes - task.receivedBytes
                        val instant = if (dt in 200..5_000 && delta > 0) {
                            delta * 1000.0 / dt
                        } else {
                            0.0
                        }
                        val speed = when {
                            instant <= 0.0 -> task.speedBps
                            task.speedBps <= 0.0 -> instant
                            else -> task.speedBps * 0.6 + instant * 0.4
                        }
                        task.copy(
                            state = SyncTaskState.Downloading,
                            receivedBytes = sync.receivedBytes,
                            totalBytes = if (sync.totalBytes > 0) sync.totalBytes else task.totalBytes,
                            speedBps = speed,
                            lastProgressAt = if (delta > 0) now else task.lastProgressAt,
                            error = "",
                            updatedAt = now,
                        )
                    }
                    "verifying" -> task.copy(
                        state = SyncTaskState.Verifying,
                        speedBps = 0.0,
                        lastProgressAt = now,
                        error = "",
                        updatedAt = now,
                    )
                    "done" -> task.copy(
                        state = SyncTaskState.Done,
                        receivedBytes = maxOf(task.receivedBytes, sync.receivedBytes),
                        totalBytes = if (sync.totalBytes > 0) sync.totalBytes else task.totalBytes,
                        speedBps = 0.0,
                        error = "",
                        updatedAt = now,
                    )
                    "failed" -> {
                        if (sync.error == "cancelled" && task.userPaused) {
                            task.copy(
                                state = SyncTaskState.Paused,
                                speedBps = 0.0,
                                updatedAt = now,
                            )
                        } else {
                            task.copy(
                                state = SyncTaskState.Failed,
                                speedBps = 0.0,
                                error = sync.error.ifEmpty { "同步失败" },
                                updatedAt = now,
                            )
                        }
                    }
                    else -> task
                }
                // Frames that do not carry a URL (e.g. a router disconnect)
                // keep the last one the worker reported.
                val next = updated.copy(url = sync.url.ifEmpty { task.url })
                list.toMutableList().apply { this[index] = next }
            }
        }
    }

    /** Marks downloads that stopped sending progress as failed. */
    fun tick(context: Context) {
        val now = System.currentTimeMillis()
        update(context) { list ->
            list.map {
                if (it.state == SyncTaskState.Downloading &&
                    now - maxOf(it.requestedAt, it.lastProgressAt) > STALL_TIMEOUT_MS
                ) {
                    it.copy(
                        state = SyncTaskState.Failed,
                        speedBps = 0.0,
                        error = "长时间没有收到进度，路由端可能已取消该同步",
                        updatedAt = now,
                    )
                } else {
                    it
                }
            }
        }
    }

    /** Next task the service should request, honoring the queue and hold. */
    fun nextQueued(now: Long = System.currentTimeMillis()): SyncTask? {
        if (now < holdUntil) return null
        val list = _tasks.value
        if (list.any { it.active }) return null
        return list.firstOrNull { it.state == SyncTaskState.Queued }
    }

    fun queuedCount(): Int = _tasks.value.count {
        it.state == SyncTaskState.Queued || it.state == SyncTaskState.Downloading || it.state == SyncTaskState.Verifying
    }

    private fun update(
        context: Context,
        forcePersist: Boolean = false,
        transform: (List<SyncTask>) -> List<SyncTask>,
    ) {
        synchronized(lock) {
            val old = _tasks.value
            val next = transform(old)
            if (next == old) return
            _tasks.value = next
            persist(context, forcePersist)
        }
    }

    private fun persist(context: Context, force: Boolean) {
        val now = System.currentTimeMillis()
        if (!force && now - lastPersistAt < 3_000) return
        lastPersistAt = now
        val json = JSONArray().apply {
            _tasks.value.forEach { task -> put(task.toJson()) }
        }.toString()
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_TASKS, json)
            .apply()
    }

    private fun read(context: Context): List<SyncTask> {
        val raw = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .getString(KEY_TASKS, null)
            ?: return emptyList()
        return runCatching {
            val array = JSONArray(raw)
            buildList {
                for (index in 0 until array.length()) {
                    val obj = array.optJSONObject(index) ?: continue
                    val modelId = obj.optString("model_id")
                    if (modelId.isEmpty()) continue
                    add(
                        SyncTask(
                            modelId = modelId,
                            displayName = obj.optString("display_name")
                                .ifEmpty { profileOf(modelId).displayName },
                            state = runCatching {
                                SyncTaskState.valueOf(obj.optString("state"))
                            }.getOrDefault(SyncTaskState.Failed),
                            receivedBytes = obj.optLong("received_bytes"),
                            totalBytes = obj.optLong("total_bytes"),
                            url = obj.optString("url"),
                            speedBps = 0.0,
                            error = obj.optString("error"),
                            userPaused = obj.optBoolean("user_paused"),
                            requestedAt = obj.optLong("requested_at"),
                            lastProgressAt = obj.optLong("last_progress_at"),
                            updatedAt = obj.optLong("updated_at"),
                        ),
                    )
                }
            }
        }.getOrDefault(emptyList())
    }

    private fun SyncTask.toJson(): JSONObject = JSONObject().apply {
        put("model_id", modelId)
        put("display_name", displayName)
        put("state", state.name)
        put("received_bytes", receivedBytes)
        put("total_bytes", totalBytes)
        put("url", url)
        put("error", error)
        put("user_paused", userPaused)
        put("requested_at", requestedAt)
        put("last_progress_at", lastProgressAt)
        put("updated_at", updatedAt)
    }
}
