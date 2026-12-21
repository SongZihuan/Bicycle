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
import dev.bicycle.app.state.SyncStatus
import dev.bicycle.app.state.WorkerState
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

        @Volatile
        var running: Boolean = false
            private set

        fun start(context: Context, fromBoot: Boolean = false) {
            PairingStore(context).wantsRunning = true
            val intent = Intent(context, WorkerService::class.java).setAction(ACTION_START)
            if (fromBoot) intent.putExtra(EXTRA_FROM_BOOT, true)
            context.startForegroundService(intent)
        }

        /** Tear the current session down and connect again (re-pairing). */
        fun restart(context: Context) {
            context.startForegroundService(
                Intent(context, WorkerService::class.java).setAction(ACTION_RESTART),
            )
        }

        fun stop(context: Context) {
            PairingStore(context).wantsRunning = false
            context.stopService(Intent(context, WorkerService::class.java))
        }
    }

    @Volatile
    private var handle = 0L

    @Volatile
    private var bridge: LlmBridge? = null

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

        // Models live on shared storage; move anything left in the old
        // app-specific dir before the session starts writing.
        ModelStorage.migrateLegacy(this)
        val modelDir = AppConfig.modelsDir(this)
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
        lastOnline = null
        lastSyncPhase = null
        lastModel = null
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
                refreshNotification()
                handler.postDelayed(this, STATUS_INTERVAL_MS)
            }
        }
        handler.postDelayed(tick, STATUS_INTERVAL_MS)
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
        WorkerState.publishSession(
            running = status?.running == true,
            online = status?.online == true,
            activeModel = model,
            sync = status?.sync,
            syncFailed = status?.sync?.phase == "failed",
            linkError = status?.linkError.orEmpty(),
            failedAttempts = status?.failedAttempts ?: 0,
            retryInMs = status?.retryInMs ?: 0,
        )
        logTransitions(status, model)

        val sync = status?.sync
        val text = when {
            handle == 0L -> "已停止"
            status == null || !status.running -> "服务已退出"
            sync?.phase == "downloading" -> "同步模型 ${sync.modelId} (${sync.percent}%)"
            sync?.phase == "verifying" -> "校验模型 ${sync.modelId}"
            sync?.phase == "failed" -> "运行中 · 模型同步失败"
            !status.online ->
                if (status.failedAttempts > 0) {
                    "重连路由端中…（第 ${status.failedAttempts} 次）"
                } else {
                    "连接路由端中…"
                }
            !LlmBridge.connected -> "已连接路由端 · 等待 :llm 进程"
            model.isEmpty() -> "运行中 · 等待模型加载"
            else -> "运行中 · $model"
        }
        updateNotification(text, sync?.takeIf { it.phase == "downloading" }?.percent, reconnect = handle != 0L && status?.online != true)
    }

    // Last values logged, so the log only records transitions.
    private var lastOnline: Boolean? = null
    private var lastSyncPhase: String? = null
    private var lastModel: String? = null

    private fun logTransitions(status: NativeStatus?, model: String) {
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

        val sync = status?.sync
        if (sync?.phase != lastSyncPhase) {
            lastSyncPhase = sync?.phase
            when (sync?.phase) {
                "downloading" -> AppLog.info(TAG, "开始同步模型 ${sync.modelId}")
                "verifying" -> AppLog.info(TAG, "校验模型 ${sync.modelId}")
                "done" -> AppLog.info(TAG, "模型同步完成：${sync.modelId}")
                "failed" -> AppLog.error(TAG, "模型同步失败：${sync.error.ifEmpty { sync.modelId }}")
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
        /** Why the last connect attempt failed; empty once online. */
        val linkError: String = "",
        /** Consecutive failed connect attempts since the last success. */
        val failedAttempts: Int = 0,
        /** Milliseconds until the next automatic reconnect (0 = none). */
        val retryInMs: Long = 0,
    )

    private fun sessionStatus(): NativeStatus? {
        val json = runCatching { NativeWorker.status(handle) }.getOrNull() ?: return null
        return runCatching {
            val obj = JSONObject(json)
            val sync = obj.optJSONObject("sync")?.let {
                SyncStatus(
                    modelId = it.optString("model_id"),
                    receivedBytes = it.optLong("received_bytes"),
                    totalBytes = it.optLong("total_bytes"),
                    phase = it.optString("phase"),
                    error = it.optString("error"),
                )
            }
            NativeStatus(
                running = obj.optBoolean("running"),
                online = obj.optBoolean("online"),
                sync = sync,
                linkError = obj.optString("link_error"),
                failedAttempts = obj.optInt("failed_attempts"),
                retryInMs = obj.optLong("retry_in_ms"),
            )
        }.getOrNull()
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
