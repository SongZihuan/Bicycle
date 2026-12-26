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
    WaitingPc("等待电脑下发"),
    Downloading("下载中"),
    Verifying("校验中"),
    Paused("已暂停"),
    Done("已完成"),
    Failed("失败"),
}

private val PC_ACTIVE_STATES = setOf("queued", "downloading", "verifying")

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
    /** Bytes already downloaded on the PC for this model (0 when unknown). */
    val pcReceivedBytes: Long = 0L,
) {
    val percent: Int
        get() = if (totalBytes <= 0) 0
        else ((receivedBytes * 100) / totalBytes).toInt().coerceIn(0, 100)

    /** Progress of the PC's own download while this task waits for it. */
    val pcPercent: Int
        get() = if (totalBytes <= 0) 0
        else ((pcReceivedBytes * 100) / totalBytes).toInt().coerceIn(0, 100)

    /** Remaining time in seconds at the current speed, null when unknown. */
    val etaSeconds: Long?
        get() = if (speedBps > 0 && totalBytes > receivedBytes) {
            ((totalBytes - receivedBytes) / speedBps).toLong().coerceAtLeast(1)
        } else {
            null
        }

    /** Bytes are flowing to this phone (or being hashed) right now. */
    val active: Boolean
        get() = state == SyncTaskState.Downloading || state == SyncTaskState.Verifying

    /** Occupies a slot of the single-file-at-a-time phone queue. */
    val waiting: Boolean
        get() = state == SyncTaskState.Queued || inFlight

    /** Already dispatched to the router and awaiting completion. */
    val inFlight: Boolean
        get() = state == SyncTaskState.WaitingPc || active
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
    /**
     * A download with no new bytes for this long is marked failed. Resuming a
     * multi-GB `.part` file re-hashes or checks sources before bytes move.
     */
    internal const val STALL_TIMEOUT_MS = 180_000L
    /**
     * Safety net for `ModelWanted` requests that never got a SyncRequest back.
     * Longer than the router's own PC download wait (60 min); refreshed while
     * the PC is actively downloading or already has the file.
     */
    internal const val PC_WAIT_TIMEOUT_MS = 65L * 60L * 1000L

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
                        state = SyncTaskState.WaitingPc,
                        requestedAt = now,
                        lastProgressAt = now,
                        speedBps = 0.0,
                        error = "",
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

    /** The service stopped: queued, waiting and active tasks become queued (or stay paused). */
    fun onSessionStopped(context: Context) {
        update(context, forcePersist = true) { list ->
            list.map {
                if (it.waiting && it.state != SyncTaskState.Queued) {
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
            foldProgress(list, sync, now)
        }
    }

    internal fun foldProgress(list: List<SyncTask>, sync: SyncStatus, now: Long): List<SyncTask> {
        if (sync.modelId.isEmpty()) return list
        val index = list.indexOfFirst { it.modelId == sync.modelId }
        if (index < 0) {
            if (sync.phase == "downloading" || sync.phase == "verifying") {
                return list + SyncTask(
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
            }
            return list
        }

        val task = list[index]
        val updated = when (sync.phase) {
            "downloading" -> {
                // The user paused locally: a late push from an earlier request
                // must not silently restart the download.
                if (task.userPaused && task.state == SyncTaskState.Paused) {
                    task
                } else {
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
            }
            "verifying" -> {
                if (task.userPaused && task.state == SyncTaskState.Paused) {
                    task
                } else {
                    task.copy(
                        state = SyncTaskState.Verifying,
                        speedBps = 0.0,
                        lastProgressAt = now,
                        error = "",
                        updatedAt = now,
                    )
                }
            }
            "done" -> task.copy(
                state = SyncTaskState.Done,
                receivedBytes = maxOf(task.receivedBytes, sync.receivedBytes),
                totalBytes = if (sync.totalBytes > 0) sync.totalBytes else task.totalBytes,
                speedBps = 0.0,
                error = "",
                updatedAt = now,
            )
            "failed" -> {
                when {
                    sync.error == "cancelled" && task.userPaused -> task.copy(
                        state = SyncTaskState.Paused,
                        speedBps = 0.0,
                        updatedAt = now,
                    )
                    sync.error == "cancelled" -> task.copy(
                        // Session dropped or router restarted: resume from the
                        // `.part` file automatically once back online.
                        state = SyncTaskState.Queued,
                        speedBps = 0.0,
                        error = "",
                        updatedAt = now,
                    )
                    else -> task.copy(
                        state = SyncTaskState.Failed,
                        speedBps = 0.0,
                        error = sync.error.ifEmpty { "同步失败" },
                        updatedAt = now,
                    )
                }
            }
            else -> task
        }
        if (updated == task) return list
        // Frames that do not carry a URL (e.g. a router disconnect) keep the
        // last one the worker reported.
        val next = updated.copy(url = sync.url.ifEmpty { task.url })
        return list.toMutableList().apply { this[index] = next }
    }

    /** Marks downloads that stopped sending progress as failed. */
    fun tick(context: Context) {
        val now = System.currentTimeMillis()
        update(context) { list -> tickList(list, now) }
    }

    internal fun tickList(list: List<SyncTask>, now: Long): List<SyncTask> = list.map {
        val lastProgress = maxOf(it.requestedAt, it.lastProgressAt)
        when {
            (it.state == SyncTaskState.Downloading || it.state == SyncTaskState.Verifying) &&
                now - lastProgress > STALL_TIMEOUT_MS -> {
                it.copy(
                    state = SyncTaskState.Failed,
                    speedBps = 0.0,
                    error = "长时间没有收到进度，可能断网或路由端已取消该同步（重试会断点续传）",
                    updatedAt = now,
                )
            }
            it.state == SyncTaskState.WaitingPc &&
                now - lastProgress > PC_WAIT_TIMEOUT_MS -> {
                it.copy(
                    state = SyncTaskState.Failed,
                    speedBps = 0.0,
                    error = "等待电脑端下发超时，请检查路由端下载状态后重试",
                    updatedAt = now,
                )
            }
            else -> it
        }
    }

    /**
     * Overlays PC download progress/failures reported in `RepoModels` onto the
     * queue, so a `ModelWanted` task waiting on the PC shows live progress and
     * fails with the PC's real error reason instead of a blind timeout.
     */
    fun mergePcState(
        context: Context,
        models: List<RepoModelInfo>?,
        repoError: String = "",
    ) {
        val now = System.currentTimeMillis()
        update(context) { list ->
            mergePcStateList(list, models, repoError, now)
        }
    }

    internal fun mergePcStateList(
        list: List<SyncTask>,
        models: List<RepoModelInfo>?,
        repoError: String,
        now: Long,
    ): List<SyncTask> = list.map { task ->
        val pc = models?.firstOrNull { it.id == task.modelId }
        val withBytes = if (pc != null && pc.pcReceivedBytes > 0) {
            task.copy(pcReceivedBytes = pc.pcReceivedBytes)
        } else {
            task
        }
        if (task.state != SyncTaskState.WaitingPc) {
            withBytes
        } else when {
            pc?.downloadState == "failed" -> withBytes.copy(
                state = SyncTaskState.Failed,
                speedBps = 0.0,
                error = "电脑端下载失败：${pc.downloadError.ifEmpty { "未知原因" }}",
                updatedAt = now,
            )
            pc?.downloadState == "cancelled" -> withBytes.copy(
                state = SyncTaskState.Failed,
                speedBps = 0.0,
                error = "电脑端下载已取消，请重试",
                updatedAt = now,
            )
            pc != null && pc.downloadState in PC_ACTIVE_STATES -> {
                // PC is still working: keep the wait alive, but don't mask the
                // case where PC is already done and this phone missed SyncRequest.
                if (now - withBytes.lastProgressAt >= 10_000L) {
                    withBytes.copy(lastProgressAt = now)
                } else {
                    withBytes
                }
            }
            pc != null && pc.downloaded -> {
                val waited = now - maxOf(withBytes.requestedAt, withBytes.updatedAt)
                if (waited > 30_000L) {
                    withBytes.copy(
                        state = SyncTaskState.Queued,
                        speedBps = 0.0,
                        error = "",
                        updatedAt = now,
                    )
                } else {
                    withBytes
                }
            }
            repoError.isNotEmpty() -> withBytes.copy(
                state = SyncTaskState.Failed,
                speedBps = 0.0,
                error = repoError,
                updatedAt = now,
            )
            else -> withBytes
        }
    }

    /**
     * Drops stale `Done` history for models that are absent from the canonical
     * model store (e.g. a sync completed into the old private directory before
     * the shared-storage grant/migration), so history never claims a model is
     * installed while 模型/仓库 show it missing.
     */
    fun reconcileInstalled(context: Context, installedIds: Set<String>) {
        ensureLoaded(context)
        val now = System.currentTimeMillis()
        update(context, forcePersist = true) { list ->
            reconcileInstalledList(list, installedIds, now)
        }
    }

    internal fun reconcileInstalledList(
        list: List<SyncTask>,
        installedIds: Set<String>,
        now: Long,
    ): List<SyncTask> = list.map { task ->
        if (task.state == SyncTaskState.Done && task.modelId !in installedIds) {
            task.copy(
                state = SyncTaskState.Failed,
                speedBps = 0.0,
                error = "本机模型文件缺失（存储目录已变化或未完成迁移），请重新同步",
                updatedAt = now,
            )
        } else {
            task
        }
    }

    /** Next task the service should request, honoring the queue and hold. */
    fun nextQueued(now: Long = System.currentTimeMillis()): SyncTask? =
        nextQueuedFrom(_tasks.value, holdUntil, now)

    internal fun nextQueuedFrom(
        list: List<SyncTask>,
        holdUntilMs: Long,
        now: Long,
    ): SyncTask? {
        if (now < holdUntilMs) return null
        if (list.any { it.inFlight }) return null
        return list.firstOrNull { it.state == SyncTaskState.Queued }
    }

    fun queuedCount(): Int = _tasks.value.count { it.waiting }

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
                            pcReceivedBytes = obj.optLong("pc_received_bytes"),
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
        put("pc_received_bytes", pcReceivedBytes)
    }
}
