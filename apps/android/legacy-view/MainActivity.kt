package dev.bicycle.app

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.ViewGroup
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import org.json.JSONArray
import org.json.JSONObject

/**
 * Minimal control surface: paste the pairing payload from the PC, start or
 * stop the foreground worker service, see the connection state.
 */
class MainActivity : Activity() {
    private lateinit var store: PairingStore
    private lateinit var endpointInput: EditText
    private lateinit var payloadInput: EditText
    private lateinit var nameInput: EditText
    private lateinit var status: TextView
    private lateinit var discoveryStatus: TextView
    private lateinit var useFoundButton: Button
    private lateinit var storageStatus: TextView
    private lateinit var storageButton: Button
    private lateinit var modelsStatus: TextView
    private lateinit var modelsList: LinearLayout
    private val modelRows = mutableMapOf<String, ModelRow>()
    private var lastStatusJson: String? = null
    private var lastSyncPhase: String = ""
    private var migrating = false
    private var discovery: RouterDiscovery? = null
    private var lastCandidate: RouterCandidate? = null
    private val handler = Handler(Looper.getMainLooper())

    /** Single status loop; restarted from onResume, stopped in onPause. */
    private val statusTicker = object : Runnable {
        override fun run() {
            refreshStatus()
            handler.postDelayed(this, 1000)
        }
    }

    private companion object {
        const val REQUEST_SCAN = 100

        /** Same minimum as `protocol::pairing::MIN_TOKEN_LEN`. */
        const val MIN_PAIRING_TOKEN = 32
        val FINGERPRINT = Regex("^sha256:[0-9a-f]{64}$")

        /** PC downloader states where the phone cannot start another pull. */
        val PC_ACTIVE = setOf("queued", "downloading", "verifying")
        val SYNC_ACTIVE = setOf("downloading", "verifying")
    }

    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        store = PairingStore(this)
        setContentView(buildUi())
        refreshStorage()
        requestNotificationPermission()
        // Reconnect automatically when the worker was left running.
        if (!WorkerService.running && store.wantsRunning && store.paired) {
            WorkerService.start(this)
        }
    }

    private fun buildUi(): ScrollView {
        val layout = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(20), dp(20), dp(20), dp(20))
        }

        fun label(text: String) = TextView(this).apply {
            this.text = text
            textSize = 14f
            setPadding(0, dp(12), 0, dp(4))
        }

        layout.addView(TextView(this).apply {
            text = "Bicycle Worker"
            textSize = 24f
        })
        layout.addView(TextView(this).apply {
            text = "手机推理节点 · 连接到同一局域网内的 PC 路由端"
            textSize = 13f
        })

        layout.addView(label("模型存储（卸载后保留）"))
        storageStatus = TextView(this).apply { textSize = 13f }
        layout.addView(storageStatus)
        storageButton = Button(this).apply {
            text = "授予存储权限"
            setOnClickListener { ModelStorage.requestAccess(this@MainActivity) }
        }
        layout.addView(storageButton)

        layout.addView(label("模型仓库（来自 PC）"))
        modelsStatus = TextView(this).apply {
            textSize = 13f
            text = "启动服务后可浏览"
        }
        layout.addView(modelsStatus)
        modelsList = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        layout.addView(modelsList)
        layout.addView(Button(this).apply {
            text = "刷新模型列表"
            setOnClickListener { requestRepoList() }
        })

        layout.addView(label("路由端地址"))
        endpointInput = EditText(this).apply {
            hint = "http://192.168.1.10:8444"
            inputType = InputType.TYPE_TEXT_VARIATION_URI
            setText(store.endpoint)
        }
        layout.addView(endpointInput)

        discoveryStatus = TextView(this).apply {
            text = "路由器发现：等待搜索"
            textSize = 13f
            setPadding(0, dp(4), 0, dp(4))
        }
        layout.addView(discoveryStatus)

        useFoundButton = Button(this).apply {
            text = "使用发现的地址"
            isEnabled = false
            setOnClickListener {
                lastCandidate?.let { candidate ->
                    endpointInput.setText(candidate.endpoint)
                    toast("已填入 ${candidate.endpoint}")
                }
            }
        }
        layout.addView(useFoundButton)

        layout.addView(label("配对信息（粘贴 PC 端二维码内容，或 pairing token）"))
        payloadInput = EditText(this).apply {
            hint = "{\"v\":1,\"host\":\"…\",\"port\":8444,\"token\":\"…\"}"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
            minLines = 3
            gravity = android.view.Gravity.TOP or android.view.Gravity.START
        }
        layout.addView(payloadInput)

        layout.addView(label("设备名称（留空自动使用机型）"))
        nameInput = EditText(this).apply {
            hint = DeviceInfo.defaultName()
            setText(store.clientName)
        }
        layout.addView(nameInput)

        layout.addView(Button(this).apply {
            text = "扫描二维码"
            setOnClickListener {
                startActivityForResult(
                    Intent(this@MainActivity, QrScannerActivity::class.java),
                    REQUEST_SCAN,
                )
            }
        })

        layout.addView(Button(this).apply {
            text = "重新搜索路由器"
            setOnClickListener { startDiscovery() }
        })

        layout.addView(Button(this).apply {
            text = "保存并启动"
            setOnClickListener {
                if (save()) {
                    WorkerService.start(this@MainActivity)
                }
            }
        })

        layout.addView(Button(this).apply {
            text = "停止"
            setOnClickListener { WorkerService.stop(this@MainActivity) }
        })

        layout.addView(label("状态"))
        status = TextView(this).apply { textSize = 14f }
        layout.addView(status)

        val scroll = ScrollView(this).apply {
            addView(layout, ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)
            setOnApplyWindowInsetsListener { view, insets ->
                @Suppress("DEPRECATION")
                view.setPadding(0, insets.systemWindowInsetTop, 0, insets.systemWindowInsetBottom)
                insets
            }
        }
        return scroll
    }

    private fun save(): Boolean {
        val endpoint = endpointInput.text.toString().trim().trimEnd('/')
        if (endpoint.isEmpty()) {
            toast("请填写路由端地址")
            return false
        }
        val payload = payloadInput.text.toString().trim()
        if (payload.isNotEmpty() && !applyPayload(payload)) {
            return false
        }
        if (store.pairingSecret.isEmpty() && store.deviceToken.isEmpty()) {
            toast("请先填写配对信息")
            return false
        }
        store.endpoint = endpoint
        store.clientName = nameInput.text.toString().trim().ifEmpty { DeviceInfo.defaultName() }
        payloadInput.setText("")
        toast("已保存")
        return true
    }

    /** Validates a pairing payload; returns the normalized JSON or null. */
    private fun validatePayload(payload: String): JSONObject? {
        val text = payload.trim()
        return try {
            if (NativeWorker.available()) {
                // The protocol crate is the single source of truth: version,
                // required fields, token strength and fingerprint format.
                JSONObject(NativeWorker.parsePairing(text))
            } else {
                // Dev builds without the Rust library: same rules, simplified.
                val json = JSONObject(text)
                val problem = localProblem(json)
                if (problem != null) {
                    toast("配对信息无效：$problem")
                    null
                } else {
                    json
                }
            }
        } catch (err: Exception) {
            toast("配对信息无效：${err.message}")
            null
        }
    }

    /** Field checks used when the Rust library is not loaded. */
    private fun localProblem(json: JSONObject): String? {
        val version = json.optInt("v", -1)
        if (version != 1) return "不支持的协议版本 $version"
        if (json.optString("host").isBlank()) return "缺少 host"
        if (json.optInt("port") !in 1..65535) return "端口无效"
        if (json.optString("token").length < MIN_PAIRING_TOKEN) return "token 太短"
        val fingerprint = json.optString("fingerprint")
        if (fingerprint.isNotEmpty() && !FINGERPRINT.matches(fingerprint)) return "证书指纹格式错误"
        return null
    }

    /** Validates the payload (or a bare token) and stores it. */
    private fun applyPayload(payload: String): Boolean {
        val text = payload.trim()
        if (!text.startsWith("{")) {
            if (text.length < MIN_PAIRING_TOKEN) {
                toast("配对 token 至少 $MIN_PAIRING_TOKEN 个字符")
                return false
            }
            store.pairingSecret = text
            return true
        }
        val json = validatePayload(text) ?: return false
        endpointInput.setText("http://${json.optString("host")}:${json.optInt("port")}")
        store.pairingSecret = json.optString("token")
        store.fingerprint = json.optString("fingerprint")
        store.routerName = json.optString("router_name")
        store.routerId = json.optString("router_id")
        store.clearToken()
        // The identity changed: let the next discovery update the hint again.
        lastCandidate = null
        return true
    }

    /**
     * Applies a scanned pairing payload and connects right away, without
     * asking the user to press "保存并启动".
     */
    private fun connectAfterScan(qr: String) {
        if (!applyPayload(qr)) return
        val endpoint = endpointInput.text.toString().trim().trimEnd('/')
        if (endpoint.isEmpty()) {
            toast("二维码缺少路由端地址，请手动填写")
            return
        }
        store.endpoint = endpoint
        store.clientName = nameInput.text.toString().trim().ifEmpty { DeviceInfo.defaultName() }
        payloadInput.setText("")
        toast("配对成功，正在连接 ${store.routerName.ifEmpty { endpoint }}…")
        startDiscovery()

        if (WorkerService.running) {
            // Re-pairing: the service tears the old session down first.
            WorkerService.restart(this)
        } else {
            WorkerService.start(this)
        }
    }

    /** One browse at a time while the activity is visible. */
    private fun startDiscovery() {
        if (discovery != null) return
        discoveryStatus.text = "路由器发现：正在搜索…"
        discovery = RouterDiscovery(this) { candidate ->
            runOnUiThread { onRouterFound(candidate) }
        }.also { it.start() }
    }

    private fun stopDiscovery() {
        discovery?.stop()
        discovery = null
    }

    /**
     * Shows the latest router; only a candidate whose identity matches the
     * saved pairing overwrites the endpoint field automatically.
     */
    private fun onRouterFound(candidate: RouterCandidate) {
        if (candidate == lastCandidate) return
        lastCandidate = candidate
        val matched = RouterMatcher.matches(candidate, store.routerId, store.fingerprint)
        val hint = when {
            matched -> "与已保存配对匹配"
            store.paired -> "与已保存配对不匹配"
            else -> "尚未配对"
        }
        discoveryStatus.text = "路由器发现：${candidate.name}\n${candidate.endpoint} · $hint"
        useFoundButton.isEnabled = true
        if (endpointInput.text.isEmpty() || matched) {
            endpointInput.setText(candidate.endpoint)
        }
    }

    private fun refreshStatus() {
        val native = if (NativeWorker.available()) "已加载" else "未加载"
        val running = if (WorkerService.running) "运行中" else "未运行"
        val llm = if (LlmBridge.connected) "已连接" else "未连接"
        val version = runCatching {
            if (NativeWorker.available()) NativeWorker.version() else ""
        }.getOrDefault("")
        status.text = "路由端：${store.endpoint.ifEmpty { "未配置" }}\n" +
            "服务：$running\n:llm 进程：$llm\nRust 库：$native\n$version"
        refreshModels()
    }

    /**
     * Renders the PC repository listing carried in the native status JSON.
     * Rows are reused by model id, so progress updates do not rebuild the view.
     */
    private fun refreshModels() {
        val handle = WorkerService.currentHandle
        if (handle == 0L || !NativeWorker.available()) {
            modelsStatus.text = "启动服务后可浏览 PC 模型仓库"
            return
        }
        val json = runCatching { NativeWorker.status(handle) }.getOrNull() ?: return
        if (json == lastStatusJson) return
        lastStatusJson = json
        val obj = runCatching { JSONObject(json) }.getOrNull() ?: return

        val sync = obj.optJSONObject("sync")
        val syncModel = sync?.optString("model_id").orEmpty()
        val syncPhase = sync?.optString("phase").orEmpty()
        // A finished sync changes the installed flags: ask for a fresh listing.
        if (lastSyncPhase in SYNC_ACTIVE && syncPhase !in SYNC_ACTIVE) {
            requestRepoList()
        }
        lastSyncPhase = syncPhase

        val repo = obj.optJSONObject("repo")
        if (repo == null) {
            modelsStatus.text = "等待模型仓库…"
            return
        }
        val error = repo.optString("error")
        val models = repo.optJSONArray("models") ?: JSONArray()
        modelsStatus.text = if (error.isNotEmpty()) {
            "模型仓库：$error"
        } else {
            "共 ${models.length()} 个模型"
        }

        val seen = mutableSetOf<String>()
        for (i in 0 until models.length()) {
            val model = models.getJSONObject(i)
            val id = model.optString("id")
            if (id.isEmpty()) continue
            seen += id
            modelRows.getOrPut(id) { ModelRow(id) }.update(model, syncModel, syncPhase)
        }
        for (id in modelRows.keys - seen) {
            modelsList.removeView(modelRows.getValue(id).view)
            modelRows.remove(id)
        }
    }

    /** One repository entry: name, metadata and the download button. */
    private inner class ModelRow(val id: String) {
        val view = LinearLayout(this@MainActivity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, dp(8), 0, dp(8))
        }
        private val title = TextView(this@MainActivity).apply { textSize = 15f }
        private val meta = TextView(this@MainActivity).apply { textSize = 12f }
        private val action = Button(this@MainActivity)

        init {
            view.addView(title)
            view.addView(meta)
            view.addView(action)
            action.setOnClickListener { triggerModel(id) }
        }

        fun update(model: JSONObject, syncModel: String, syncPhase: String) {
            title.text = model.optString("display_name").ifEmpty { id }
            val size = formatBytes(model.optLong("size_bytes"))
            val quant = model.optString("quant")
            val installed = model.optBoolean("installed")
            val downloaded = model.optBoolean("downloaded")
            val pcState = model.optString("download_state")
            val pcError = model.optString("download_error")
            val syncing = syncModel == id && syncPhase in SYNC_ACTIVE

            meta.text = buildString {
                append(size)
                if (quant.isNotEmpty()) append(" · ").append(quant)
                when {
                    installed -> append(" · 已安装")
                    syncing -> append(" · 同步中")
                    downloaded -> append(" · PC 已下载")
                    pcState.isNotEmpty() -> append(" · PC ").append(pcState)
                }
                if (pcError.isNotEmpty()) append(" · ").append(pcError)
            }

            action.text = when {
                installed -> "已安装"
                syncing -> "下载中…"
                downloaded -> "下载到手机"
                pcState in PC_ACTIVE -> "PC 下载中…"
                pcState == "failed" -> "重试下载"
                else -> "下载（PC 先下载）"
            }
            action.isEnabled =
                !installed && !syncing && pcState !in PC_ACTIVE && WorkerService.currentHandle != 0L
        }
    }

    private fun triggerModel(id: String) {
        val handle = WorkerService.currentHandle
        if (handle == 0L) {
            toast("请先启动服务")
            return
        }
        runCatching { NativeWorker.wantModel(handle, id) }
            .onSuccess {
                toast("已请求下载 $id")
                lastStatusJson = null
            }
            .onFailure { toast("触发失败：${it.message}") }
    }

    private fun requestRepoList() {
        val handle = WorkerService.currentHandle
        if (handle == 0L || !NativeWorker.available()) {
            modelsStatus.text = "启动服务后可浏览 PC 模型仓库"
            return
        }
        lastStatusJson = null
        runCatching { NativeWorker.listRepoModels(handle) }
    }

    private fun formatBytes(bytes: Long): String = when {
        bytes >= 1L shl 30 -> "%.2f GB".format(bytes / (1L shl 30).toDouble())
        bytes >= 1L shl 20 -> "%.1f MB".format(bytes / (1L shl 20).toDouble())
        bytes >= 1L shl 10 -> "%.1f KB".format(bytes / (1L shl 10).toDouble())
        else -> "$bytes B"
    }

    /** Shows where models live and whether an uninstall keeps them. */
    private fun refreshStorage() {
        val shared = ModelStorage.hasPublicAccess(this)
        val dir = ModelStorage.modelsDir(this)
        storageStatus.text = if (shared) {
            "公共目录：${dir.absolutePath}\n卸载应用不会删除模型"
        } else {
            "私有目录：${dir.absolutePath}\n未授权，卸载应用会删除模型"
        }
        storageButton.isEnabled = !shared
    }

    /**
     * Moves models out of the app-specific dir once public access is granted.
     * Skipped while the worker runs: a sync in flight holds paths in the old
     * dir, and the service migrates by itself at its next start.
     */
    private fun migrateModels() {
        if (migrating || WorkerService.running) return
        if (!ModelStorage.hasPublicAccess(this)) return
        migrating = true
        Thread {
            val moved = ModelStorage.migrateLegacy(this, allowCopy = true)
            runOnUiThread {
                migrating = false
                if (moved > 0) toast("已迁移 $moved 个模型条目到公共目录")
                refreshStorage()
            }
        }.start()
    }

    override fun onResume() {
        super.onResume()
        handler.removeCallbacks(statusTicker)
        handler.post(statusTicker)
        // Coming back from the "All files access" page: pick up the grant.
        refreshStorage()
        migrateModels()
        // Paired devices reconnect on their own; discovery just refreshes the
        // address shown here (the service does the same in the background).
        if (store.paired) startDiscovery()
        if (WorkerService.running) requestRepoList()
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == ModelStorage.REQUEST_STORAGE) {
            refreshStorage()
            migrateModels()
        }
    }

    @Suppress("DEPRECATION")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode == REQUEST_SCAN && resultCode == RESULT_OK) {
            val qr = data?.getStringExtra(QrScannerActivity.EXTRA_QR) ?: return
            payloadInput.setText(qr)
            connectAfterScan(qr)
        }
    }

    override fun onPause() {
        super.onPause()
        handler.removeCallbacks(statusTicker)
        stopDiscovery()
    }

    override fun onDestroy() {
        stopDiscovery()
        super.onDestroy()
    }

    private fun requestNotificationPermission() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
        }
    }

    private fun toast(message: String) {
        Toast.makeText(this, message, Toast.LENGTH_SHORT).show()
    }
}
