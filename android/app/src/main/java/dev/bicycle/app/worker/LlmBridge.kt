package dev.bicycle.app.worker

import android.app.Service
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import dev.bicycle.app.core.EnginePrefs
import dev.bicycle.app.state.AppLog
import dev.bicycle.app.state.ModelCatalog
import dev.bicycle.app.state.WorkerState
import org.json.JSONObject
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong

/**
 * App-process client of the `:llm` AIDL service, called from Rust through JNI
 * by `RemoteEngine`.
 *
 * `startGenerate` runs the blocking AIDL call on its own thread and forwards
 * streamed tokens into a queue; `pollEvent` drains that queue from the Rust
 * runner without ever blocking on Binder from the runner thread.
 */
class LlmBridge(context: Context) {
    companion object {
        /** Whether the `:llm` service is currently bound (shown in the UI). */
        @Volatile
        var connected: Boolean = false
            private set

        private const val TAG = "模型"
        private const val CONNECT_TIMEOUT_MS = 5_000L
        private const val EVENT_QUEUE_CAPACITY = 4096
        private const val REBIND_MIN_MS = 1_000L
        private const val REBIND_MAX_MS = 30_000L
    }

    private val app = context.applicationContext
    private val lock = Object()
    private var service: ILlmService? = null
    private val queues = ConcurrentHashMap<Long, LinkedBlockingQueue<String>>()
    private val nextHandle = AtomicLong(1)

    // Handle of the generation currently running in `:llm`. A late stop from an
    // older request (session torn down while the next one already started) must
    // not abort the new generation.
    private val activeHandle = AtomicLong(0)

    // Model currently resident in the `:llm` engine, as requested here:
    // lets the startup preload satisfy the router's first load for free.
    private var loadedModel: String? = null
    private var loadedNCtx: Int = 0
    // Model the worker wants kept resident. It survives a `:llm` process
    // death so the service can reload it instead of answering the next task
    // with `model_not_present`.
    private var desiredModel: String? = null
    private var desiredNCtx: Int = 0

    @Volatile
    private var bound = false

    @Volatile
    private var closed = false

    private val mainHandler = Handler(Looper.getMainLooper())

    /** Backoff for rebinding after the `:llm` process died. */
    private var rebindDelayMs = REBIND_MIN_MS

    // Declared before init: bind() runs during construction and needs it.
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, binder: IBinder?) {
            val svc = binder?.let { ILlmService.Stub.asInterface(it) }
            synchronized(lock) {
                service = svc
                connected = svc != null
                lock.notifyAll()
            }
            if (svc != null) {
                // The process may be a fresh one with an empty engine: put
                // the model the worker had back in memory.
                forgetLoaded()
                restoreDesired()
            }
        }

        override fun onServiceDisconnected(name: ComponentName?) {
            // Keep the desired model: it is reloaded once the service is back.
            lost(rebind = true)
        }

        override fun onNullBinding(name: ComponentName?) {
            // The service started but returned no binder: stop waiting.
            lost(rebind = false)
        }

        override fun onBindingDied(name: ComponentName?) {
            // The process behind the binding died: unbind and bind again so
            // later calls reach a fresh instance.
            lost(rebind = true)
        }
    }

    /** Handles a lost binding: drop cached state and optionally rebind. */
    private fun lost(rebind: Boolean) {
        forgetLoaded()
        WorkerState.publishEngineConfig("")
        synchronized(lock) {
            service = null
            connected = false
            lock.notifyAll()
        }
        if (!rebind) {
            unbind()
            return
        }
        mainHandler.post {
            if (closed) return@post
            unbind()
            scheduleRebind()
        }
    }

    /** The engine process is gone: nothing is loaded anymore. */
    private fun forgetLoaded() {
        synchronized(this) {
            loadedModel = null
            loadedNCtx = 0
        }
    }

    init {
        bind()
    }

    private fun bind(): Boolean = synchronized(lock) {
        if (bound || closed) return bound
        val intent = Intent(app, LlmService::class.java)
        bound = app.bindService(intent, connection, Context.BIND_AUTO_CREATE)
        bound
    }

    private fun unbind() {
        synchronized(lock) {
            if (!bound) return
            bound = false
            runCatching { app.unbindService(connection) }
        }
    }

    /** Binds again after a crash, backing off so a crash loop stays cheap. */
    private fun scheduleRebind() {
        if (closed) return
        mainHandler.postDelayed({
            if (closed || bound) return@postDelayed
            if (!bind()) scheduleRebind()
        }, rebindDelayMs)
        rebindDelayMs = (rebindDelayMs * 2).coerceAtMost(REBIND_MAX_MS)
    }

    fun close() {
        closed = true
        mainHandler.removeCallbacksAndMessages(null)
        unbind()
        connected = false
        synchronized(lock) {
            service = null
            lock.notifyAll()
        }
        synchronized(this) {
            desiredModel = null
            desiredNCtx = 0
        }
        forgetLoaded()
        // Wake producers blocked on backpressure and drop buffered events.
        queues.values.forEach { it.clear() }
        queues.clear()
    }

    private fun awaitService(): ILlmService {
        // The binding callback is delivered on the main thread, so waiting
        // for it there can only end at the timeout (and freezes the UI).
        check(Looper.myLooper() != Looper.getMainLooper()) {
            ":llm calls must not run on the main thread"
        }
        // A dead `:llm` process unbinds the bridge: bind again so a task that
        // arrives later still finds a service.
        bind()
        synchronized(lock) {
            val deadline = SystemClock.uptimeMillis() + CONNECT_TIMEOUT_MS
            while (service == null) {
                if (closed) error(":llm service is closed")
                val left = deadline - SystemClock.uptimeMillis()
                if (left <= 0) error(":llm service is not connected")
                // The binding can be dropped while a rebind is pending: bind
                // again here instead of failing the task outright.
                if (!bound && !bind()) error(":llm service is not bound")
                lock.wait(left)
            }
            return service!!
        }
    }

    fun load(modelId: String, nCtx: Int) = load(modelId, nCtx, "")

    /**
     * Loads [modelId] applying the app's persisted tuning plus optional router
     * overrides ([overridesJson] uses the same keys as `optionsJson`, e.g.
     * `n_threads`, `kv_type`, `load_mode`, `n_gpu_layers`).
     */
    fun load(modelId: String, nCtx: Int, overridesJson: String) {
        val overrides = if (overridesJson.isBlank()) {
            null
        } else {
            runCatching { JSONObject(overridesJson) }.getOrNull()
        }
        val svc = awaitService()
        synchronized(this) {
            // The startup preload may already hold this exact model+context.
            if (loadedModel == modelId && loadedNCtx == nCtx && overrides == null) {
                publishResolvedConfig(svc)
                return
            }
        }
        // After a rebind the cache is empty but the process may still hold
        // the model: adopt it instead of paying a full reload.
        if (overrides == null &&
            runCatching { svc.activeModel() }.getOrDefault("") == modelId
        ) {
            remember(modelId, nCtx)
            publishResolvedConfig(svc)
            return
        }
        // Persisted app-side tuning is the base, router overrides win on the
        // keys the router explicitly set; survives service restarts via remember.
        val merged = JSONObject(EnginePrefs(app).optionsJson(modelId))
        if (overrides != null) {
            for (key in overrides.keys()) {
                merged.put(key, overrides.get(key))
            }
        }
        svc.load(modelId, nCtx, merged.toString())
        publishResolvedConfig(svc)
        if (nCtx > 0) EnginePrefs(app).lastNCtx = nCtx
        remember(modelId, nCtx)
    }

    /** Mirrors the engine's resolved parameters into the UI state. */
    private fun publishResolvedConfig(svc: ILlmService) {
        val json = runCatching { svc.resolvedConfig() }.getOrDefault("")
        WorkerState.publishEngineConfig(json)
    }

    /** Records the resident model and keeps it as the reload target. */
    private fun remember(modelId: String, nCtx: Int) {
        synchronized(this) {
            loadedModel = modelId
            loadedNCtx = nCtx
            desiredModel = modelId
            desiredNCtx = nCtx
            // A load that worked resets the rebind backoff.
            rebindDelayMs = REBIND_MIN_MS
        }
    }

    /** Reloads the desired model after the `:llm` process restarted. */
    private fun restoreDesired() {
        val model: String
        val nCtx: Int
        synchronized(this) {
            model = desiredModel ?: return
            nCtx = desiredNCtx
        }
        Thread({
            try {
                load(model, nCtx)
                AppLog.info(TAG, "已恢复常驻模型：$model")
            } catch (err: Exception) {
                AppLog.error(TAG, "恢复常驻模型失败：${err.message ?: err}")
            }
        }, "model-restore").start()
    }

    /**
     * Loads the user's default model when the worker service starts, so the
     * first router request does not pay the model load.
     *
     * The router still decides what runs: [load] is a no-op when it asks for
     * the same model, and anything else simply unloads the preloaded model.
     */
    fun preloadDefault() {
        // A resident model is never replaced by the preload: keeping it
        // loaded is what lets a sudden task succeed.
        if (activeModel().isNotEmpty()) return
        // A manual switch already in flight decides which model to load.
        if (WorkerState.status.value.switchingModel.isNotEmpty()) return
        val prefs = EnginePrefs(app)
        val model = prefs.defaultModel
        if (model.isEmpty()) return
        val installed = ModelCatalog.load(app).models.any { it.id == model && it.installed }
        if (!installed) {
            AppLog.warn(TAG, "默认模型未安装，跳过预加载：$model")
            return
        }
        try {
            load(model, prefs.lastNCtx)
            AppLog.info(TAG, "已预加载默认模型：$model")
        } catch (err: Exception) {
            AppLog.error(TAG, "预加载默认模型失败：${err.message ?: err}")
        }
    }

    fun warmup() {
        awaitService().warmup()
    }

    /** Measures CPU thread throughput on the resident model. */
    fun calibrate(): String = awaitService().calibrate()

    /** Current resolved inference parameters JSON of the resident model. */
    fun currentEngineConfig(): String =
        runCatching { awaitService().resolvedConfig() }.getOrDefault("")

    fun unload() {
        synchronized(this) {
            // Explicit unload: do not reload it behind the router's back.
            desiredModel = null
            desiredNCtx = 0
        }
        runCatching { awaitService().unload() }
        WorkerState.publishEngineConfig("")
        forgetLoaded()
    }

    fun activeModel(): String = runCatching { awaitService().activeModel() }.getOrDefault("")

    /**
     * A task can arrive after the `:llm` process was killed or the model was
     * dropped: load the model the request names instead of letting the engine
     * answer with `model_not_present`.
     */
    private fun ensureModelLoaded(svc: ILlmService, request: JSONObject?) {
        val model = request?.optString("model_id").orEmpty()
        if (model.isEmpty()) return
        if (runCatching { svc.activeModel() }.getOrDefault("") == model) {
            synchronized(this) {
                if (loadedModel != model) {
                    loadedModel = model
                    desiredModel = model
                }
            }
            return
        }
        val nCtx = synchronized(this) {
            if (desiredModel == model) desiredNCtx else 0
        }.takeIf { it > 0 } ?: EnginePrefs(app).lastNCtx
        AppLog.warn(TAG, "模型不在内存，任务到达时自动加载：$model")
        svc.load(model, nCtx, EnginePrefs(app).optionsJson(model))
        publishResolvedConfig(svc)
        if (nCtx > 0) EnginePrefs(app).lastNCtx = nCtx
        remember(model, nCtx)
    }

    /** Starts a generation; returns a handle for [pollEvent] / [stop]. */
    fun startGenerate(requestJson: String): Long {
        val handle = nextHandle.getAndIncrement()
        activeHandle.set(handle)
        val request = runCatching { JSONObject(requestJson) }.getOrNull()
        val model = request?.optString("model_id").orEmpty().ifEmpty { "未知模型" }
        val messages = request?.optJSONArray("messages")?.length() ?: 0
        val maxTokens = request?.optJSONObject("sampling")?.optInt("max_tokens") ?: 0
        AppLog.info(TAG, "开始生成 · $model · $messages 条消息 · 上限 $maxTokens tokens")
        WorkerState.publishGenerationStart()
        val startedAt = SystemClock.elapsedRealtime()
        // Bounded: a slow consumer applies backpressure to the :llm process.
        val queue = LinkedBlockingQueue<String>(EVENT_QUEUE_CAPACITY)
        queues[handle] = queue
        Thread({
            var streamedTokens = 0
            var lastUiReportAt = 0L
            // Deliver with backpressure, but stop as soon as release() drops
            // the queue so the thread cannot block forever.
            fun emit(text: String) {
                while (queues[handle] === queue) {
                    if (queue.offer(text, 250, TimeUnit.MILLISECONDS)) return
                }
            }
            try {
                // Re-acquire inside the thread: the binding may have died
                // since the request was queued.
                val svc = awaitService()
                ensureModelLoaded(svc, request)
                val result = svc.generate(
                    requestJson,
                    object : ILlmCallback.Stub() {
                        override fun onToken(text: String, tokenId: Int) {
                            streamedTokens += 1
                            val now = SystemClock.elapsedRealtime()
                            if (streamedTokens == 1 || now - lastUiReportAt >= 120L) {
                                lastUiReportAt = now
                                WorkerState.publishGenerationProgress(streamedTokens)
                            }
                            emit(
                                JSONObject()
                                    .put("type", "token")
                                    .put("text", text)
                                    .put("token_id", tokenId)
                                    .toString(),
                            )
                        }

                        override fun onStart(promptTokens: Int, reusedTokens: Int) {
                            emit(
                                JSONObject()
                                    .put("type", "started")
                                    .put("prompt_tokens", promptTokens)
                                    .put("reused_tokens", reusedTokens)
                                    .toString(),
                            )
                        }
                    },
                )
                logFinished(model, result, SystemClock.elapsedRealtime() - startedAt)
                emit(result)
            } catch (err: Exception) {
                WorkerState.publishGenerationEnd()
                AppLog.error(TAG, "生成失败 · $model：${err.message ?: "llm call failed"}")
                emit(
                    JSONObject()
                        .put("type", "error")
                        .put("code", "internal")
                        .put("message", err.message ?: "llm call failed")
                        .toString(),
                )
            }
        }, "llm-generate-$handle").start()
        return handle
    }

    /** Records the outcome of one generation in the in-app log and UI state. */
    private fun logFinished(model: String, resultJson: String, elapsedMs: Long) {
        val event = runCatching { JSONObject(resultJson) }.getOrNull()
        if (event == null) {
            WorkerState.publishGenerationEnd()
            return
        }
        when (event.optString("type")) {
            "done" -> {
                val prompt = event.optInt("prompt_tokens")
                val completion = event.optInt("completion_tokens")
                val ttft = event.optDouble("ttft_ms")
                val decode = event.optDouble("decode_ms")
                val tps = if (decode > 0) completion * 1000.0 / decode else 0.0
                WorkerState.publishGenerationDone(
                    completionTokens = completion,
                    ttftMs = ttft.toInt(),
                    tokPerSec = tps,
                )
                val reason = when (event.optInt("finish_reason")) {
                    1 -> "stop"
                    2 -> "length"
                    3 -> "cancelled"
                    4 -> "error"
                    else -> "unknown"
                }
                AppLog.info(
                    TAG,
                    String.format(
                        Locale.US,
                        "生成完成 · %s · 提示 %d tok + 回复 %d tok · 首字 %d ms · %.1f tok/s · 用时 %.1f s · %s",
                        model,
                        prompt,
                        completion,
                        ttft.toInt(),
                        tps,
                        elapsedMs / 1000.0,
                        reason,
                    ),
                )
            }

            "error" -> {
                WorkerState.publishGenerationEnd()
                val message = event.optString("message").ifEmpty { "未知错误" }
                val code = event.optString("code")
                AppLog.error(
                    TAG,
                    "生成失败 · $model · ${if (code.isEmpty()) message else "$code: $message"}",
                )
            }

            else -> WorkerState.publishGenerationEnd()
        }
    }

    /** Next event for [handle], or null when the timeout expires. */
    fun pollEvent(handle: Long, timeoutMs: Int): String? =
        queues[handle]?.poll(timeoutMs.toLong(), TimeUnit.MILLISECONDS)

    fun stop(handle: Long) {
        // Stale stop from a request that already ended: the engine is serving
        // a newer generation now, so leave it alone.
        if (activeHandle.get() != handle) return
        AppLog.info(TAG, "停止生成")
        runCatching { awaitService().stop() }
    }

    fun release(handle: Long) {
        activeHandle.compareAndSet(handle, 0)
        // Drop buffered events so a producer blocked on backpressure wakes up.
        queues.remove(handle)?.clear()
    }
}
