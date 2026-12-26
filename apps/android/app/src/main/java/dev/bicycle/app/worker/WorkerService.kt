package dev.bicycle.app.worker

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.util.Log
import dev.bicycle.app.MainActivity
import dev.bicycle.app.ModelStorage
import dev.bicycle.app.NativeWorker
import dev.bicycle.app.core.AppConfig
import dev.bicycle.app.core.DeviceInfo
import dev.bicycle.app.core.EnginePrefs
import dev.bicycle.app.core.ModelQuota
import dev.bicycle.app.discovery.RouterCandidate
import dev.bicycle.app.discovery.RouterDiscovery
import dev.bicycle.app.discovery.RouterMatcher
import dev.bicycle.app.pairing.PairingStore
import dev.bicycle.app.state.AppLog
import dev.bicycle.app.state.DeleteModelResult
import dev.bicycle.app.state.ModelSourceInfo
import dev.bicycle.app.state.RepoModelInfo
import dev.bicycle.app.state.RepoSnapshot
import dev.bicycle.app.state.SyncStatus
import dev.bicycle.app.state.SyncTaskState
import dev.bicycle.app.state.SyncTasks
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.state.profileOf
import dev.bicycle.app.ui.UiMessages
import org.json.JSONArray
import org.json.JSONObject

/**
 * Foreground service that keeps the Rust worker session alive while the app
 * is in the background or the screen is off.
 *
 * It owns the JNI handle: starting the service starts the session, stopping
 * (or the OS killing the service) cancels it. The wake lock is held only while
 * a session is running.
 */
class WorkerService : Service() {
    companion object {
        private const val TAG = "BicycleWorker"
        private const val CHANNEL_ID = "worker"
        private const val NOTIFICATION_ID = 1
        private const val STATUS_INTERVAL_MS = 1_000L
        /// Set when the service is started by [BootReceiver].
        const val EXTRA_FROM_BOOT = "dev.bicycle.app.extra.FROM_BOOT"
        const val ACTION_START = "dev.bicycle.app.action.START"
        const val ACTION_STOP = "dev.bicycle.app.action.STOP"
        const val ACTION_RESTART = "dev.bicycle.app.action.RESTART"
        const val ACTION_CALIBRATE = "dev.bicycle.app.action.CALIBRATE"
        const val ACTION_SWITCH_MODEL = "dev.bicycle.app.action.SWITCH_MODEL"
        private const val EXTRA_MODEL_ID = "dev.bicycle.app.extra.MODEL_ID"

        @Volatile
        var running: Boolean = false
            private set

        /** Native session handle while the service is running (0 = stopped). */
        @Volatile
        private var handle = 0L

        /** Shared storage must be granted and public dir ready before any service work. */
        private fun storageReady(context: Context): Boolean =
            ModelStorage.hasPublicAccess(context) && ModelStorage.isReady(context)

        fun start(context: Context, fromBoot: Boolean = false) {
            if (!storageReady(context)) {
                AppLog.warn(TAG, "共享存储未就绪，无法启动推理服务")
                return
            }
            PairingStore(context).wantsRunning = true
            val intent = Intent(context, WorkerService::class.java).setAction(ACTION_START)
            if (fromBoot) intent.putExtra(EXTRA_FROM_BOOT, true)
            context.startForegroundService(intent)
        }

        /** Runs CPU thread calibration on the resident model. */
        fun calibrate(context: Context) {
            context.startService(
                Intent(context, WorkerService::class.java).setAction(ACTION_CALIBRATE),
            )
        }

        /**
         * Loads [modelId] into the `:llm` engine immediately without tearing
         * down the router session. Starts the foreground service first when
         * it is not running yet.
         */
        fun switchModel(context: Context, modelId: String) {
            if (!storageReady(context)) {
                AppLog.warn(TAG, "共享存储未就绪，无法切换模型：$modelId")
                return
            }
            val intent = Intent(context, WorkerService::class.java)
                .setAction(ACTION_SWITCH_MODEL)
                .putExtra(EXTRA_MODEL_ID, modelId)
            context.startForegroundService(intent)
        }

        /** Tear the current session down and connect again (re-pairing). */
        fun restart(context: Context) {
            if (!storageReady(context)) {
                AppLog.warn(TAG, "共享存储未就绪，无法重启推理服务")
                return
            }
            context.startForegroundService(
                Intent(context, WorkerService::class.java).setAction(ACTION_RESTART),
            )
        }

        fun stop(context: Context) {
            PairingStore(context).wantsRunning = false
            context.stopService(Intent(context, WorkerService::class.java))
        }

        /**
         * Deletes a synced model (files + `state.json` record) on this phone.
         *
         * Uses the running session when present so active/sync checks apply;
         * when the service is stopped it deletes directly from the model store
         * on disk (no model is loaded or syncing then). Blocking disk IO: call
         * from a background thread.
         */
        fun deleteLocalModel(context: Context, modelId: String): DeleteModelResult {
            if (!NativeWorker.available()) {
                return DeleteModelResult(false, "no_library", "Rust 库未加载（只构建了 Kotlin）")
            }
            if (!storageReady(context)) {
                return DeleteModelResult(false, "no_store", "共享存储未就绪")
            }
            val current = handle
            val json = runCatching {
                if (current != 0L) {
                    NativeWorker.deleteModel(current, modelId)
                } else {
                    NativeWorker.deleteModelAt(AppConfig.modelsDir(context).absolutePath, modelId)
                }
            }.getOrElse { err ->
                return DeleteModelResult(false, "internal", err.message.orEmpty())
            }
            return DeleteModelResult.parse(json)
        }

        /**
         * Asks the router for its model repository. The reply arrives
         * asynchronously in the session status (`repo`) and is published to
         * [WorkerState] by the ticker.
         */
        fun requestRepoModels() {
            val current = handle
            if (current != 0L && NativeWorker.available()) NativeWorker.listRepoModels(current)
        }

        /** Asks the router to download (if needed) and sync [modelId] here. */
        fun wantModel(modelId: String) {
            val current = handle
            if (current != 0L && NativeWorker.available()) NativeWorker.wantModel(current, modelId)
        }
        /**
         * Queues a model sync and makes sure the foreground service runs it.
         *
         * The queue is persisted by [SyncTasks]: when the service is stopped
         * it is started here, and the task is dispatched as soon as the worker
         * is online (the session also flushes the queue after a reconnect).
         */
        fun requestModelSync(
            context: Context,
            modelId: String,
            displayName: String,
            sizeBytes: Long,
        ): Boolean {
            if (!storageReady(context)) {
                AppLog.warn(TAG, "共享存储未就绪，无法开始模型下载：$modelId")
                return false
            }
            SyncTasks.ensureLoaded(context)
            SyncTasks.enqueue(context, modelId, displayName, sizeBytes)
            if (!running) {
                if (PairingStore(context).paired) start(context)
            } else {
                dispatchNextSync(context)
            }
            return true
        }

        /**
         * Pauses a queued or running sync. A running download is cancelled
         * through the native session; its `.part` file is kept for resume.
         */
        fun pauseSync(context: Context, modelId: String) {
            when (SyncTasks.find(modelId)?.state) {
                SyncTaskState.Downloading, SyncTaskState.Verifying -> {
                    val cancelled = cancelActiveSync()
                    SyncTasks.markPaused(context, modelId)
                    if (cancelled.isEmpty()) {
                        AppLog.warn(TAG, "无法暂停同步（原生会话未响应）：$modelId")
                    }
                }
                SyncTaskState.Queued, SyncTaskState.WaitingPc -> SyncTasks.markPaused(context, modelId)
                else -> Unit
            }
        }

        /** Re-queues a paused or failed task and dispatches it when possible. */
        fun resumeSync(context: Context, modelId: String) {
            if (!storageReady(context)) {
                AppLog.warn(TAG, "共享存储未就绪，无法继续模型同步：$modelId")
                return
            }
            SyncTasks.markQueued(context, modelId)
            if (!running) {
                if (PairingStore(context).paired) start(context)
            } else {
                dispatchNextSync(context)
            }
        }

        /** Pauses (when needed) and forgets one task. */
        fun removeSyncTask(context: Context, modelId: String) {
            if (SyncTasks.find(modelId)?.waiting == true) pauseSync(context, modelId)
            SyncTasks.remove(context, modelId)
        }

        /** Drops finished and failed sync records. */
        fun clearFinishedSyncs(context: Context) = SyncTasks.clearFinished(context)

        /** Cancels the running download; returns its model id. */
        fun cancelActiveSync(): String {
            val current = handle
            if (current == 0L || !NativeWorker.available()) return ""
            return runCatching { NativeWorker.cancelSync(current) }.getOrDefault("")
        }

        /**
         * Sends `ModelWanted` for the next queued task when the worker is
         * online and no sync is running. Called from the ticker thread.
         */
        fun dispatchNextSync(context: Context) {
            val current = handle
            if (current == 0L || !NativeWorker.available()) return
            val status = WorkerState.status.value
            if (!status.online) return
            val running = status.sync
            if (running != null && running.phase in setOf("downloading", "verifying")) {
                // Only block on real transfers; a task already failed/paused
                // locally must not deadlock the queue on a stale status frame.
                val tracked = SyncTasks.find(running.modelId)
                if (tracked == null || tracked.active) return
            }
            val next = SyncTasks.nextQueued() ?: return
            val queued = runCatching { NativeWorker.wantModel(current, next.modelId) }.getOrDefault(0) == 1
            if (queued) {
                SyncTasks.markDispatched(context, next.modelId)
            } else {
                AppLog.warn(TAG, "同步请求暂未发出（会话队列已满或已断开）：${next.modelId}")
            }
        }
    }

    @Volatile
    private var bridge: LlmBridge? = null

    private val switchInProgress = java.util.concurrent.atomic.AtomicBoolean(false)

    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private lateinit var store: PairingStore

    /** Notification refresher runs off the main thread: it calls Binder. */
    private var tickerThread: HandlerThread? = null
    private var tickerHandler: Handler? = null
    /** Last notification content, so identical refreshes are skipped. */
    private data class NotificationState(val text: String, val progress: Int?, val reconnect: Boolean)

    private var lastNotification: NotificationState? = null

    /** mDNS rediscovery, driven by network changes while the session is offline. */
    @Volatile
    private var discovery: RouterDiscovery? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private val mainHandler = Handler(Looper.getMainLooper())
    private val discoverCheck = Runnable { maybeDiscover() }

    override fun onCreate() {
        super.onCreate()
        store = PairingStore(this)
        createChannel()
        registerNetworkCallback()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                store.wantsRunning = false
                stopDiscovery()
                teardownWorker()
                stopSelf()
                return START_NOT_STICKY
            }

            ACTION_RESTART -> {
                promoteToForeground("正在重新连接…")
                // Keep the model resident across the reconnect.
                teardownWorker(keepModel = true)
                if (!startWorker()) {
                    stopSelf()
                    return START_NOT_STICKY
                }
                scheduleDiscoverCheck(1_000)
                return START_STICKY
            }

            ACTION_CALIBRATE -> {
                calibrateThreads()
                return START_NOT_STICKY
            }

            ACTION_SWITCH_MODEL -> {
                val modelId = intent.getStringExtra(EXTRA_MODEL_ID).orEmpty()
                if (modelId.isEmpty()) {
                    UiMessages.show("模型 ID 为空，无法切换")
                    return START_NOT_STICKY
                }
                promoteToForeground("正在切换模型：$modelId…")
                WorkerState.publishSwitching(modelId)
                if (handle == 0L && !startWorker()) {
                    WorkerState.publishSwitching("")
                    UiMessages.show("推理服务启动失败，无法切换模型")
                    stopSelf()
                    return START_NOT_STICKY
                }
                scheduleDiscoverCheck(1_000)
                switchModelInternal(modelId)
                return START_STICKY
            }

            else -> {
                // A null intent means the system restarted the service after
                // killing the process: reconnect with the stored pairing.
                val fromBoot = intent?.getBooleanExtra(EXTRA_FROM_BOOT, false) == true
                promoteToForeground(
                    if (handle == 0L) "正在连接路由端…" else "推理服务运行中",
                    fromBoot,
                )
                if (handle == 0L && !startWorker()) {
                    stopSelf()
                    return START_NOT_STICKY
                }
                scheduleDiscoverCheck(1_000)
                return START_STICKY
            }
        }
    }

    /**
     * Benchmarks CPU thread counts on the resident model and stores the
     * result.
     *
     * Runs on its own thread: the Binder call blocks and [LlmBridge] refuses
     * to run on the main thread. [EnginePrefs] applies a calibration only to
     * parameters the user has not pinned.
     */
    private fun calibrateThreads() {
        val bridge = this.bridge
        if (bridge == null) {
            WorkerState.publishCalibration(error = "推理服务未运行")
            return
        }
        if (WorkerState.status.value.generating) {
            WorkerState.publishCalibration(error = "生成中，请稍后再校准")
            return
        }
        WorkerState.publishCalibration(running = true)
        Thread({
            runCatching { bridge.calibrate() }
                .onSuccess { json ->
                    val model = runCatching { bridge.activeModel() }.getOrDefault("")
                    EnginePrefs(this@WorkerService).saveCalibration(model, json)
                    WorkerState.publishCalibration(resultJson = json)
                    AppLog.info(TAG, "CPU 校准完成：$json")
                }
                .onFailure { err ->
                    WorkerState.publishCalibration(error = err.message ?: "校准失败")
                    AppLog.warn(TAG, "CPU 校准失败：${err.message}")
                }
        }, "thread-calibration").start()
    }

    /**
     * Switches the resident model on a background thread via [LlmBridge.load].
     *
     * Keeping the session alive means `activeModel` on the router updates on
     * the next status report, and a later router load for another model still
     * works normally. On success the switched model also becomes the startup
     * preload default so a restart keeps it.
     */
    private fun switchModelInternal(modelId: String) {
        val bridge = this.bridge
        if (bridge == null) {
            WorkerState.publishSwitching("")
            UiMessages.show("推理引擎未就绪，请稍后再试")
            return
        }
        if (WorkerState.status.value.generating) {
            WorkerState.publishSwitching("")
            UiMessages.show("正在生成回复，请稍后再切换模型")
            return
        }
        if (!switchInProgress.compareAndSet(false, true)) {
            // Another switch thread owns clearing `switchingModel`.
            UiMessages.show("正在切换模型，请稍候…")
            return
        }
        WorkerState.publishSwitching(modelId)
        val displayName = profileOf(modelId).displayName
        Thread({
            try {
                val prefs = EnginePrefs(this@WorkerService)
                bridge.load(modelId, prefs.lastNCtx)
                prefs.defaultModel = modelId
                AppLog.info(TAG, "已手动切换模型：$modelId")
                UiMessages.show("已切换模型：$displayName")
                // Push the switched model and its inference parameters to the
                // router right away instead of waiting for the next tick.
                val config = bridge.currentEngineConfig().ifEmpty {
                    WorkerState.status.value.engineConfig
                }
                if (config.isNotEmpty()) WorkerState.publishEngineConfig(config)
                lastReportedEngine = modelId to config
                val currentHandle = handle
                if (currentHandle != 0L) {
                    runCatching { NativeWorker.reportEngineState(currentHandle, modelId, config) }
                }
            } catch (err: Exception) {
                AppLog.error(TAG, "切换模型失败：${err.message ?: err}")
                UiMessages.show("切换模型失败：${err.message ?: "加载异常"}")
            } finally {
                WorkerState.publishSwitching("")
                switchInProgress.set(false)
                tickerHandler?.post { refreshNotification() }
            }
        }, "model-switch").start()
    }

    /** Starts the worker session; returns false when it cannot start. */
    private fun startWorker(): Boolean {
        if (!NativeWorker.available()) {
            updateNotification("Rust 库未加载（只构建了 Kotlin）")
            return false
        }
        // Without a credential the worker may still ask the router to pair it
        // (the router console confirms the device).
        val pairRequest = !store.paired && store.pairRequest && store.endpoint.isNotEmpty()
        if (!store.paired && !pairRequest) {
            updateNotification("未配对：请先在应用里填写路由地址和配对信息")
            return false
        }

        // Shared storage is mandatory: never let a session start on the old
        // app-private dir, otherwise the UI catalog and Rust store split.
        // allowCopy=false keeps a large cross-volume migration off this main
        // thread; the onboarding gate already copied legacy models there.
        val storage = ModelStorage.prepare(this, allowCopy = false)
        if (!storage.ready) {
            val message = storage.error.ifEmpty { "共享存储未就绪，请先在应用内完成授权" }
            AppLog.warn(TAG, message)
            updateNotification(message)
            return false
        }
        val modelDir = storage.dir
        val token = store.deviceToken
        // Registration uplink: identity and limits are collected from the
        // platform, never typed by the user.
        val device = DeviceInfo.collect(this)
        val config = JSONObject().apply {
            put("endpoint", store.endpoint)
            put("device_id", store.deviceId)
            put("device_token", token)
            // Once the router has issued a token the pairing secret is spent.
            put("pairing_secret", if (token.isEmpty()) store.pairingSecret else "")
            // Lets the router require console approval for discovery pairing.
            put("discovered", store.pairingViaDiscovery)
            // No secret: ask the router console to confirm this device.
            put("pair_request", pairRequest)
            put("device_token_file", store.tokenPath())
            if (store.fingerprint.isNotEmpty()) {
                put("tls_fingerprint", store.fingerprint)
            }
            put("client_name", store.clientName)
            // The model the user picked in the app; the router shows it as
            // this phone's default even while nothing is loaded.
            put("default_model", EnginePrefs(this@WorkerService).defaultModel)
            put("model_dir", modelDir.absolutePath)
            put("quota_bytes", ModelQuota.forDirectory(modelDir))
            put("installed_models", JSONArray())
            put("battery_percent", DeviceInfo.batteryPercent(this@WorkerService))
            put("temp_c", DeviceInfo.batteryTemperature(this@WorkerService))
            for (key in device.keys()) {
                put(key, device.get(key))
            }
        }

        // Reuse the bridge kept across a reconnect so the model stays loaded.
        val bridge = this.bridge ?: LlmBridge(this).also { this.bridge = it }
        val newHandle = runCatching {
            NativeWorker.startRemote(config.toString(), bridge)
        }.getOrElse { err ->
            Log.e(TAG, "remote start failed, falling back to in-process engine", err)
            runCatching { NativeWorker.start(config.toString()) }.getOrDefault(0L)
        }
        if (newHandle == 0L) {
            runCatching { bridge.close() }
            this.bridge = null
            updateNotification("启动失败，请查看 logcat")
            return false
        }
        handle = newHandle
        running = true
        acquireWakeLock()
        startTicker()
        // Notification refresh crosses Binder, so it must stay off the main
        // thread: the :llm binding callback is delivered there too.
        tickerHandler?.post { refreshNotification() }
        // Preload the user's default model in the background: the router's
        // first load for the same model then becomes a no-op.
        Thread({ bridge.preloadDefault() }, "model-preload").start()
        AppLog.info(TAG, "推理服务已启动")
        Log.i(TAG, "worker started: handle=$newHandle ${NativeWorker.version()}")
        return true
    }

    /**
     * Stops the session and releases everything it held.
     *
     * With [keepModel] the `:llm` binding stays open, so the resident model
     * survives a reconnect or a router address change and a task arriving
     * right after does not fail with `model_not_present`.
     */
    private fun teardownWorker(keepModel: Boolean = false) {
        stopTicker()
        running = false
        val hadSession = handle != 0L
        if (handle != 0L) {
            NativeWorker.stop(handle)
            handle = 0L
        }
        if (!keepModel) {
            // Unbinding lets the :llm process exit, which frees model memory.
            bridge?.let { runCatching { it.close() } }
            bridge = null
        }
        releaseWakeLock()
        // Keep the queue consistent: an interrupted download is re-queued (or
        // stays paused) and resumes from its .part file on the next run.
        SyncTasks.onSessionStopped(this)
        lastOnline = null
        lastSyncPhase = null
        lastModel = null
        lastReportedEngine = null
        WorkerState.publishCalibration()
        WorkerState.publishStopped()
        if (hadSession) AppLog.info(TAG, "推理服务已停止")
    }

    private fun acquireWakeLock() {
        if (wakeLock?.isHeld == true) return
        val power = getSystemService(POWER_SERVICE) as PowerManager
        wakeLock = power
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "Bicycle::worker")
            .apply {
                setReferenceCounted(false)
                acquire()
            }
        // The CPU wake lock does not stop Wi-Fi power saving; without this the
        // model download drops to a fraction of the link speed when the screen
        // is off.
        runCatching {
            val wifi = applicationContext.getSystemService(WIFI_SERVICE) as WifiManager
            val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            } else {
                @Suppress("DEPRECATION")
                WifiManager.WIFI_MODE_FULL_HIGH_PERF
            }
            wifiLock = wifi.createWifiLock(mode, "Bicycle::worker").apply {
                setReferenceCounted(false)
                acquire()
            }
        }.onFailure { err -> Log.w(TAG, "wifi lock unavailable", err) }
    }

    private fun releaseWakeLock() {
        wifiLock?.let { if (it.isHeld) it.release() }
        wifiLock = null
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
    }

    // ---------------------------------------------------------------------
    // Automatic rediscovery
    // ---------------------------------------------------------------------

    /**
     * Watches the default network. A Wi-Fi switch or a new DHCP lease is the
     * moment the cached router address can be stale; docs/worker-protocol.md
     * §4.4 asks for an immediate retry that ignores the session backoff.
     */
    private fun registerNetworkCallback() {
        if (networkCallback != null) return
        val manager = getSystemService(CONNECTIVITY_SERVICE) as ConnectivityManager
        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                // A LAN-only Wi-Fi without internet never becomes the system
                // default network, but the worker only talks to the router on
                // the LAN: pin the process to it so its sockets have a route.
                runCatching { manager.bindProcessToNetwork(network) }
                mainHandler.post {
                    stopDiscovery()
                    scheduleDiscoverCheck(1_000)
                }
            }

            override fun onLost(network: Network) {
                runCatching { manager.bindProcessToNetwork(null) }
            }
        }
        // Not the default-network callback: that one never fires while the
        // Wi-Fi is unvalidated, which is the normal case on a LAN-only setup.
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET)
            .build()
        runCatching { manager.registerNetworkCallback(request, callback) }
            .onSuccess { networkCallback = callback }
            .onFailure { Log.w(TAG, "network callback unavailable", it) }
    }

    private fun unregisterNetworkCallback() {
        networkCallback?.let { callback ->
            runCatching {
                (getSystemService(CONNECTIVITY_SERVICE) as ConnectivityManager)
                    .unregisterNetworkCallback(callback)
            }
        }
        networkCallback = null
    }

    private fun scheduleDiscoverCheck(delayMs: Long) {
        mainHandler.removeCallbacks(discoverCheck)
        mainHandler.postDelayed(discoverCheck, delayMs)
    }

    /** Starts one mDNS browse when paired and not connected. */
    private fun maybeDiscover() {
        if (!store.paired || discovery != null) return
        if (handle != 0L && sessionStatus()?.online == true) return
        Log.i(TAG, "browsing for the paired router")
        discovery = RouterDiscovery(
            this,
            onFound = { candidate -> mainHandler.post { onCandidate(candidate) } },
        ).also { it.start() }
    }

    private fun stopDiscovery() {
        discovery?.stop()
        discovery = null
    }

    /**
     * Adopts a discovered address only when it matches the saved pairing and
     * the session is offline; an online session keeps its working address.
     */
    private fun onCandidate(candidate: RouterCandidate) {
        if (!RouterMatcher.matches(candidate, store.routerId, store.fingerprint)) {
            Log.d(TAG, "ignoring unmatched router ${candidate.name} (${candidate.endpoint})")
            return
        }
        val endpoint = candidate.endpoint.trimEnd('/')
        if (endpoint == store.endpoint.trimEnd('/')) return
        if (handle != 0L && sessionStatus()?.online == true) return

        Log.i(TAG, "router ${candidate.name} moved to $endpoint")
        AppLog.info("发现", "路由器地址更新：$endpoint")
        store.endpoint = endpoint
        // This address came from discovery: the router may ask its console to
        // approve a first pairing.
        store.pairingViaDiscovery = true
        stopDiscovery()

        if (handle != 0L) {
            promoteToForeground("正在重新连接…")
            // The router moved, not the model: keep it loaded.
            teardownWorker(keepModel = true)
        }
        if (!startWorker()) stopSelf()
    }

    override fun onDestroy() {
        unregisterNetworkCallback()
        mainHandler.removeCallbacksAndMessages(null)
        stopDiscovery()
        teardownWorker()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    // ---------------------------------------------------------------------
    // Status ticker
    // ---------------------------------------------------------------------

    private fun startTicker() {
        stopTicker()
        val thread = HandlerThread("bicycle-status").also { it.start() }
        tickerThread = thread
        val handler = Handler(thread.looper)
        tickerHandler = handler
        val tick = object : Runnable {
            override fun run() {
                drainWorkerLogs()
                pushDeviceFacts()
                refreshNotification()
                handler.postDelayed(this, STATUS_INTERVAL_MS)
            }
        }
        handler.postDelayed(tick, STATUS_INTERVAL_MS)
    }

    /**
     * Feeds battery, thermal, memory and disk facts to the Rust status
     * reporter. It throttles the frames itself and pushes immediately when a
     * value crosses a scheduling threshold, so this runs on the plain tick.
     */
    private fun pushDeviceFacts() {
        val current = handle
        if (current == 0L || !NativeWorker.available()) return
        runCatching {
            NativeWorker.updateFacts(
                current,
                DeviceInfo.batteryPercent(this),
                DeviceInfo.batteryTemperature(this),
                DeviceInfo.availableMemoryBytes(this),
                DeviceInfo.freeDiskBytes(this),
            )
        }
    }

    /**
     * Moves Rust tracing events into the in-app log ring. Runs on the ticker
     * thread: the JNI call is cheap and AppLog is thread-safe.
     */
    private fun drainWorkerLogs() {
        if (!NativeWorker.available()) return
        val json = runCatching { NativeWorker.drainLogs() }.getOrNull().orEmpty()
        if (json.isEmpty() || json == "[]") return
        runCatching {
            val entries = JSONArray(json)
            for (index in 0 until entries.length()) {
                val entry = entries.getJSONObject(index)
                val level = when (entry.optString("level")) {
                    "ERROR" -> AppLog.Level.ERROR
                    "WARN" -> AppLog.Level.WARN
                    else -> AppLog.Level.INFO
                }
                val module = entry.optString("target").substringAfterLast("::")
                AppLog.record(
                    level,
                    if (module.isEmpty()) "worker" else "worker·$module",
                    entry.optString("message"),
                )
            }
        }
    }

    private fun stopTicker() {
        tickerHandler?.removeCallbacksAndMessages(null)
        tickerHandler = null
        tickerThread?.quitSafely()
        tickerThread = null
    }

    /**
     * Rebuilds the notification text from the current state and publishes the
     * same snapshot to [WorkerState] for the UI. Runs on the ticker thread
     * because `activeModel` crosses Binder.
     */
    private fun refreshNotification() {
        val status = sessionStatus()
        // Connected: no need to keep browsing for the router.
        if (status?.online == true && discovery != null) mainHandler.post { stopDiscovery() }
        val model = runCatching { bridge?.activeModel() }.getOrNull().orEmpty()
        reportEngineToRouter(status, model)
        WorkerState.publishSession(
            running = status?.running == true,
            online = status?.online == true,
            activeModel = model,
            sync = status?.sync,
            syncFailed = status?.sync?.phase == "failed",
            repo = status?.repo,
            linkError = status?.linkError.orEmpty(),
            failedAttempts = status?.failedAttempts ?: 0,
            retryInMs = status?.retryInMs ?: 0,
        )
        // Fold every progress frame (not just the latest one) into the sync
        // queue, overlay PC download progress/errors, expire stalled tasks
        // and start the next queued download once the worker is online.
        val syncEvents = status?.syncEvents?.takeIf { it.isNotEmpty() } ?: listOfNotNull(status?.sync)
        for (event in syncEvents) SyncTasks.observe(this, event)
        SyncTasks.mergePcState(this, status?.repo?.models, status?.repo?.error.orEmpty())
        SyncTasks.tick(this)
        dispatchNextSync(this)
        logTransitions(status, model, syncEvents)

        val sync = status?.sync
        val queued = SyncTasks.queuedCount()
        val text = when {
            handle == 0L -> "已停止"
            status == null || !status.running -> "服务已退出"
            sync?.phase == "downloading" -> "同步模型 ${sync.modelId} (${sync.percent}%)"
            sync?.phase == "verifying" -> "校验模型 ${sync.modelId}"
            sync?.phase == "failed" && sync.error != "cancelled" -> "运行中 · 模型同步失败"
            !status.online ->
                if (status.failedAttempts > 0) {
                    "重连路由端中…（第 ${status.failedAttempts} 次）"
                } else {
                    "连接路由端中…"
                }
            !LlmBridge.connected -> "已连接路由端 · 等待 :llm 进程"
            model.isEmpty() ->
                if (queued > 0) "运行中 · 同步队列 $queued 个模型" else "运行中 · 等待模型加载"
            else -> "运行中 · $model"
        }
        updateNotification(text, sync?.takeIf { it.phase == "downloading" }?.percent, reconnect = handle != 0L && status?.online != true)
    }

    // Last values logged, so the log only records transitions.
    private var lastOnline: Boolean? = null
    private var lastSyncPhase: String? = null
    private var lastModel: String? = null
    /** Last (activeModel, engineConfigJson) pair pushed to the Rust session. */
    private var lastReportedEngine: Pair<String, String>? = null

    /**
     * Reconciles the model actually resident in `:llm` (and its resolved
     * inference parameters) into the Rust session whenever connected.
     *
     * Covers states the Rust runner did not itself initiate: startup
     * `preloadDefault`, local switches, and reloads after a `:llm` restart.
     * Reconnects re-push from a clean baseline because offline resets
     * `lastReportedEngine`.
     */
    private fun reportEngineToRouter(status: NativeStatus?, model: String) {
        val currentHandle = handle
        if (currentHandle == 0L || status?.online != true || !NativeWorker.available()) {
            lastReportedEngine = null
            return
        }
        val config = if (model.isEmpty()) {
            ""
        } else {
            WorkerState.status.value.engineConfig.ifEmpty {
                bridge?.currentEngineConfig().orEmpty().also {
                    if (it.isNotEmpty()) WorkerState.publishEngineConfig(it)
                }
            }
        }
        val next = model to config
        if (next == lastReportedEngine) return
        runCatching { NativeWorker.reportEngineState(currentHandle, model, config) }
            .onSuccess { lastReportedEngine = next }
    }

    private fun logTransitions(status: NativeStatus?, model: String, syncEvents: List<SyncStatus>) {
        val online = status?.online == true
        val previousOnline = lastOnline
        lastOnline = online
        if (previousOnline != null && previousOnline != online) {
            if (online) {
                AppLog.info(TAG, "已连接路由端")
            } else {
                AppLog.info(TAG, "与路由端的连接断开")
            }
        }

        // Non-terminal phases from the latest frame; terminal frames are
        // logged once each from the full event list below.
        val sync = status?.sync
        if (sync?.phase != lastSyncPhase) {
            lastSyncPhase = sync?.phase
            when (sync?.phase) {
                "downloading" -> AppLog.info(TAG, "开始同步模型 ${sync.modelId}")
                "verifying" -> AppLog.info(TAG, "校验模型 ${sync.modelId}")
            }
        }
        for (event in syncEvents) {
            when (event.phase) {
                "done" -> AppLog.info(TAG, "模型同步完成：${event.modelId}")
                "failed" -> if (event.error != "cancelled") {
                    AppLog.error(TAG, "模型同步失败（${event.modelId}）：${event.error.ifEmpty { "未知错误" }}")
                } else {
                    AppLog.warn(TAG, "模型同步已取消（将断点续传）：${event.modelId}")
                }
            }
        }

        if (lastModel == null) {
            lastModel = model
        } else if (model != lastModel) {
            lastModel = model
            if (model.isNotEmpty()) {
                AppLog.info(TAG, "已加载模型：$model")
            } else {
                AppLog.info(TAG, "模型已卸载")
            }
        }
    }

    /** Status snapshot of the native session, parsed from the JNI JSON. */
    private data class NativeStatus(
        val running: Boolean,
        val online: Boolean,
        val sync: SyncStatus?,
        /** Ordered progress events since the previous status poll. */
        val syncEvents: List<SyncStatus> = emptyList(),
        /** PC model repository, present after a repository request. */
        val repo: RepoSnapshot? = null,
        /** Why the last connect attempt failed; empty once online. */
        val linkError: String = "",
        /** Consecutive failed connect attempts since the last success. */
        val failedAttempts: Int = 0,
        /** Milliseconds until the next automatic reconnect (0 = none). */
        val retryInMs: Long = 0,
    )

    private fun parseSync(obj: JSONObject): SyncStatus = SyncStatus(
        modelId = obj.optString("model_id"),
        receivedBytes = obj.optLong("received_bytes"),
        totalBytes = obj.optLong("total_bytes"),
        phase = obj.optString("phase"),
        error = obj.optString("error"),
        url = obj.optString("url"),
    )

    private fun sessionStatus(): NativeStatus? {
        val json = runCatching { NativeWorker.status(handle) }.getOrNull() ?: return null
        return runCatching {
            val obj = JSONObject(json)
            val sync = obj.optJSONObject("sync")?.let(::parseSync)
            val eventsJson = obj.optJSONArray("sync_events")
            val syncEvents = buildList {
                if (eventsJson != null) {
                    for (index in 0 until eventsJson.length()) {
                        val item = eventsJson.optJSONObject(index) ?: continue
                        add(parseSync(item))
                    }
                }
            }
            NativeStatus(
                running = obj.optBoolean("running"),
                online = obj.optBoolean("online"),
                sync = sync,
                syncEvents = syncEvents,
                repo = parseRepo(obj),
                linkError = obj.optString("link_error"),
                failedAttempts = obj.optInt("failed_attempts"),
                retryInMs = obj.optLong("retry_in_ms"),
            )
        }.getOrNull()
    }

    /** Parses the `repo` object of the status JSON (absent until requested). */
    private fun parseRepo(status: JSONObject): RepoSnapshot? {
        val repo = status.optJSONObject("repo") ?: return null
        val modelsJson = repo.optJSONArray("models") ?: JSONArray()
        val models = buildList {
            for (index in 0 until modelsJson.length()) {
                val model = modelsJson.optJSONObject(index) ?: continue
                val sourcesJson = model.optJSONArray("sources") ?: JSONArray()
                val sources = buildList {
                    for (sourceIndex in 0 until sourcesJson.length()) {
                        val source = sourcesJson.optJSONObject(sourceIndex) ?: continue
                        add(
                            ModelSourceInfo(
                                kind = source.optString("kind"),
                                url = source.optString("url"),
                                priority = source.optInt("priority"),
                            ),
                        )
                    }
                }
                add(
                    RepoModelInfo(
                        id = model.optString("id"),
                        displayName = model.optString("display_name"),
                        quant = model.optString("quant"),
                        sizeBytes = model.optLong("size_bytes"),
                        nCtxMax = model.optInt("n_ctx_max"),
                        nCtxDefault = model.optInt("n_ctx_default"),
                        downloaded = model.optBoolean("downloaded"),
                        installed = model.optBoolean("installed"),
                        downloadState = model.optString("download_state"),
                        downloadError = model.optString("download_error"),
                        sources = sources,
                        file = model.optString("file"),
                        sha256 = model.optString("sha256"),
                        pcReceivedBytes = model.optLong("pc_received_bytes"),
                    ),
                )
            }
        }
        return RepoSnapshot(models = models, error = repo.optString("error"))
    }

    // ---------------------------------------------------------------------
    // Notification
    // ---------------------------------------------------------------------

    private fun createChannel() {
        val manager = getSystemService(NOTIFICATION_SERVICE) as NotificationManager
        val channel = NotificationChannel(
            CHANNEL_ID,
            "推理服务",
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = "手机作为推理节点运行时的常驻通知"
        }
        manager.createNotificationChannel(channel)
    }

    private fun promoteToForeground(text: String, fromBoot: Boolean = false) {
        val notification = buildNotification(text)
        lastNotification = NotificationState(text, null, false)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            // Android 15+ cannot launch a dataSync FGS from BOOT_COMPLETED;
            // specialUse is still allowed there.
            val dataSync =
                if (fromBoot) 0 else ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC
            startForeground(
                NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE or dataSync,
            )
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
    }

    private fun buildNotification(
        text: String,
        progress: Int? = null,
        reconnect: Boolean = false,
    ): Notification {
        val open = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val stop = PendingIntent.getService(
            this,
            1,
            Intent(this, WorkerService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val restart = PendingIntent.getService(
            this,
            2,
            Intent(this, WorkerService::class.java).setAction(ACTION_RESTART),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val builder = Notification.Builder(this, CHANNEL_ID)
            .setContentTitle("Bicycle Worker")
            .setContentText(text)
            .setSmallIcon(android.R.drawable.stat_notify_sync)
            .setContentIntent(open)
            .setOngoing(true)
        // While the router is unreachable, offer a manual retry next to stop.
        if (reconnect) {
            builder.addAction(Notification.Action.Builder(null, "重连", restart).build())
        }
        builder.addAction(Notification.Action.Builder(null, "停止", stop).build())
        if (progress != null) {
            builder.setProgress(100, progress.coerceIn(0, 100), false)
        }
        return builder.build()
    }

    @Synchronized
    private fun updateNotification(text: String, progress: Int? = null, reconnect: Boolean = false) {
        val state = NotificationState(text, progress, reconnect)
        if (state == lastNotification) return
        lastNotification = state
        val manager = getSystemService(NOTIFICATION_SERVICE) as NotificationManager
        manager.notify(NOTIFICATION_ID, buildNotification(text, progress, reconnect))
    }
}
