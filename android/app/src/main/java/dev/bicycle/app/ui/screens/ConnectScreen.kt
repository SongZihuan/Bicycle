package dev.bicycle.app.ui.screens

import android.app.Activity
import android.app.Application
import android.content.ClipboardManager
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.ContentPaste
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.QrCodeScanner
import androidx.compose.material.icons.filled.Router
import androidx.compose.material.icons.filled.Wifi
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import dev.bicycle.app.NativeWorker
import dev.bicycle.app.core.DeviceInfo
import dev.bicycle.app.discovery.RouterCandidate
import dev.bicycle.app.discovery.RouterCandidates
import dev.bicycle.app.discovery.RouterDiscovery
import dev.bicycle.app.discovery.RouterMatcher
import dev.bicycle.app.pairing.PairingController
import dev.bicycle.app.pairing.PairingStore
import dev.bicycle.app.state.AppLog
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.state.WorkerStatus
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.ConfirmDialog
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.LeadingIcon
import dev.bicycle.app.ui.components.LinkDiagnostics
import dev.bicycle.app.ui.components.PollWhileResumed
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.scan.QrScannerActivity
import dev.bicycle.app.worker.WorkerService
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

/** 配对与连接: discovery, manual address and QR pairing. */
@Composable
fun ConnectScreen(onDone: () -> Unit, modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val store = remember { PairingStore(context) }
    val controller = remember { PairingController(context) }
    val viewModel: ConnectViewModel = viewModel()
    val discovery by viewModel.discovery.collectAsStateWithLifecycle()
    val status by WorkerState.status.collectAsStateWithLifecycle()

    var endpoint by rememberSaveable { mutableStateOf(store.endpoint) }
    var payload by rememberSaveable { mutableStateOf("") }
    var name by rememberSaveable { mutableStateOf(store.clientName) }
    var formError by remember { mutableStateOf<String?>(null) }
    // Whether the next QR scan was started from a discovered router.
    var scanViaDiscovery by remember { mutableStateOf(false) }

    // Protocol version this APK speaks; 0 when the native library is absent.
    val localProtocol = remember {
        if (NativeWorker.available()) {
            runCatching { NativeWorker.protocolVersion() }.getOrDefault(0)
        } else {
            0
        }
    }

    // Re-read pairing and service state while the page is visible (the worker
    // ticker updates the live fields, not these).
    PollWhileResumed(2_000) { WorkerState.refreshStatic(context) }
    LaunchedEffect(Unit) { viewModel.startDiscovery() }

    /** Starts the worker, or reconnects it when it is already running. */
    fun connectNow() {
        if (WorkerService.running) WorkerService.restart(context) else WorkerService.start(context)
    }

    val clipboard = remember { context.getSystemService(ClipboardManager::class.java) }

    /**
     * Address discovered on the LAN for [routerId].
     *
     * Preferred over the host baked into a pairing link: a PC with several
     * network interfaces may advertise an address the phone cannot reach.
     */
    fun discoveredEndpoint(routerId: String): String? {
        if (routerId.isEmpty()) return null
        return discovery.candidates
            .firstOrNull { it.routerId.isNotEmpty() && it.routerId == routerId }
            ?.endpoint
    }

    /** One tap: paste a pairing link/JSON/token and prefill the address. */
    fun pastePayload() {
        val text = clipboard
            ?.primaryClip
            ?.takeIf { it.itemCount > 0 }
            ?.getItemAt(0)
            ?.coerceToText(context)
            ?.toString()
            ?.trim()
            .orEmpty()
        if (text.isEmpty()) {
            UiMessages.show("剪贴板为空")
            return
        }
        payload = text
        formError = null
        controller.preview(text)?.let { preview ->
            val preferred = discoveredEndpoint(preview.routerId) ?: preview.endpoint
            if (preferred != null) endpoint = preferred
        }
        UiMessages.show("已粘贴配对信息")
    }

    val scanLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        if (result.resultCode != Activity.RESULT_OK) return@rememberLauncherForActivityResult
        val qr = result.data?.getStringExtra(QrScannerActivity.EXTRA_QR)
            ?: return@rememberLauncherForActivityResult
        payload = qr
        // A pairing started from the discovery list may need PC approval.
        store.pairingViaDiscovery = scanViaDiscovery
        val preferred = controller.preview(qr)?.let { discoveredEndpoint(it.routerId) }
        val error = controller.connectScanned(qr, name, preferred)
        if (error != null) {
            formError = error
            UiMessages.show(error)
        } else {
            endpoint = store.endpoint
            formError = null
            // A new pairing replaces the running session's credentials.
            connectNow()
            UiMessages.show("配对成功，正在连接…")
            onDone()
        }
    }

    fun openScanner(viaDiscovery: Boolean = false) {
        scanViaDiscovery = viaDiscovery
        scanLauncher.launch(android.content.Intent(context, QrScannerActivity::class.java))
    }

    // A discovered router that matches the saved pairing fills the address.
    LaunchedEffect(discovery.candidates) {
        if (endpoint.isBlank()) {
            discovery.candidates
                .firstOrNull { RouterMatcher.matches(it, store.routerId, store.fingerprint) }
                ?.let { endpoint = it.endpoint }
        }
    }

    fun saveAndConnect(viaDiscovery: Boolean = false) {
        store.pairingViaDiscovery = viaDiscovery
        val error = controller.save(endpoint, payload, name)
        if (error != null) {
            formError = error
            UiMessages.show(error)
            return
        }
        formError = null
        connectNow()
        UiMessages.show("已保存，正在连接…")
        onDone()
    }

    Column(
        modifier = modifier
            .fillMaxSize()
            .imePadding()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        SectionCard("扫码配对") {
            Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.Center) {
                LeadingIcon(Icons.Filled.QrCodeScanner, boxSize = 64.dp)
            }
            Text(
                "对准 PC 控制台「设备」页上的配对二维码",
                style = MaterialTheme.typography.bodyMedium,
                textAlign = TextAlign.Center,
                modifier = Modifier.fillMaxWidth(),
            )
            Text(
                "扫码后自动保存地址、配对令牌和证书指纹",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedButton(onClick = { openScanner() }, modifier = Modifier.fillMaxWidth()) {
                Icon(Icons.Filled.QrCodeScanner, contentDescription = null, modifier = Modifier.size(18.dp))
                Text("  扫描二维码")
            }
        }

        ConnectionCard(
            status = status,
            paired = store.paired,
            routerName = store.routerName,
            endpoint = store.endpoint,
            hasToken = store.deviceToken.isNotEmpty(),
            fingerprint = store.fingerprint,
            onStart = { connectNow() },
            onReconnect = {
                connectNow()
                UiMessages.show("正在重新连接")
            },
            onStop = {
                WorkerService.stop(context)
                UiMessages.show("正在停止服务")
            },
        )

        SectionCard("手动连接", icon = Icons.Filled.Edit) {
            OutlinedTextField(
                value = endpoint,
                onValueChange = {
                    endpoint = it
                    formError = null
                },
                label = { Text("路由端地址") },
                placeholder = { Text("http://192.168.1.10:8443") },
                singleLine = true,
                keyboardOptions = KeyboardOptions(
                    keyboardType = KeyboardType.Uri,
                    imeAction = ImeAction.Next,
                ),
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = payload,
                onValueChange = {
                    payload = it
                    formError = null
                },
                label = { Text("配对信息") },
                placeholder = { Text("bicycle://pair?payload=… 或二维码 JSON") },
                supportingText = {
                    Text("支持 PC 控制台复制的配对链接、二维码内容或 pairing token")
                },
                minLines = 3,
                maxLines = 6,
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Next),
                trailingIcon = {
                    Row {
                        IconButton(onClick = { pastePayload() }) {
                            Icon(Icons.Filled.ContentPaste, contentDescription = "粘贴配对信息")
                        }
                        if (payload.isNotEmpty()) {
                            IconButton(onClick = {
                                payload = ""
                                formError = null
                            }) {
                                Icon(Icons.Filled.Close, contentDescription = "清除配对信息")
                            }
                        }
                    }
                },
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = name,
                onValueChange = { name = it },
                label = { Text("设备名称") },
                singleLine = true,
                supportingText = { Text("留空自动使用机型：${DeviceInfo.defaultName()}") },
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Done),
                keyboardActions = KeyboardActions(onDone = { saveAndConnect() }),
                modifier = Modifier.fillMaxWidth(),
            )
            formError?.let { error ->
                Text(
                    error,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.error,
                )
            }
        }

        Button(
            onClick = { saveAndConnect() },
            enabled = endpoint.isNotBlank() || payload.isNotBlank(),
            modifier = Modifier.fillMaxWidth(),
        ) {
            Text(if (store.paired) "保存并重连" else "保存并启动")
        }

        SectionCard("路由器发现", icon = Icons.Filled.Wifi) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (discovery.searching) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(14.dp),
                        strokeWidth = 2.dp,
                    )
                }
                Text(
                    when {
                        discovery.searching && discovery.candidates.isEmpty() -> "正在搜索局域网内的路由端…"
                        discovery.candidates.isEmpty() -> "还没有发现路由器。确认手机和 PC 连在同一网络，或手动填写地址。"
                        else -> "发现 ${discovery.candidates.size} 个路由端"
                    },
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            if (!store.paired) {
                Text(
                    "配对信息由 PC 端生成：打开 PC 控制台 →「设备」→ 显示配对二维码，" +
                        "然后用上方「扫描二维码」，或复制「配对链接」粘贴到下方「手动连接」。",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            // Matched routers first, then protocol-compatible ones, then by
            // name: the router this phone already trusts is almost always the
            // one the user wants.
            discovery.candidates
                .sortedWith(
                    compareByDescending<RouterCandidate> {
                        RouterMatcher.matches(it, store.routerId, store.fingerprint)
                    }.thenByDescending {
                        localProtocol == 0 ||
                            it.protocolVersion == 0 ||
                            it.protocolVersion == localProtocol
                    }.thenBy { it.name.lowercase() },
                )
                .forEach { candidate ->
                    CandidateRow(
                        candidate = candidate,
                        matched = RouterMatcher.matches(candidate, store.routerId, store.fingerprint),
                        paired = store.paired,
                        current = endpoint.trimEnd('/') == candidate.endpoint.trimEnd('/'),
                        online = status.online,
                        protocolMismatch = localProtocol != 0 &&
                            candidate.protocolVersion != 0 &&
                            candidate.protocolVersion != localProtocol,
                        onUse = {
                            endpoint = candidate.endpoint
                            formError = null
                            val matched = RouterMatcher.matches(
                                candidate,
                                store.routerId,
                                store.fingerprint,
                            )
                            // A bare-token pairing knows no identity to check:
                            // an explicit tap is then the only trust signal.
                            val identityKnown =
                                store.routerId.isNotEmpty() || store.fingerprint.isNotEmpty()
                            when {
                                !store.paired -> {
                                    if (payload.isNotBlank()) {
                                        // A pasted link carries the secret.
                                        saveAndConnect(viaDiscovery = true)
                                    } else {
                                        // No secret: ask the PC console to
                                        // confirm this device directly. Pin
                                        // the fingerprint the router
                                        // advertises (TOFU) so the TLS link
                                        // can be established; the console
                                        // confirmation is the trust anchor.
                                        store.endpoint = candidate.endpoint
                                        if (store.fingerprint.isEmpty() &&
                                            candidate.fingerprint.isNotEmpty()
                                        ) {
                                            store.fingerprint = candidate.fingerprint
                                        }
                                        if (store.routerId.isEmpty() &&
                                            candidate.routerId.isNotEmpty()
                                        ) {
                                            store.routerId = candidate.routerId
                                        }
                                        store.pairingViaDiscovery = true
                                        store.pairRequest = true
                                        connectNow()
                                        UiMessages.show("已请求配对，请在 PC 控制台确认…")
                                    }
                                }
                                identityKnown && !matched ->
                                    UiMessages.show("该路由端与已保存配对不匹配，建议重新扫码配对")
                                else -> {
                                    // One tap: persist the fresher address and
                                    // (re)connect right away. The saved
                                    // pairing token is kept as-is.
                                    store.endpoint = candidate.endpoint
                                    connectNow()
                                    UiMessages.show("正在连接 ${candidate.name}…")
                                }
                            }
                        },
                    )
                }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                if (discovery.searching) {
                    TextButton(onClick = { viewModel.stopDiscovery() }) { Text("停止搜索") }
                } else {
                    TextButton(onClick = { viewModel.startDiscovery() }) { Text("搜索路由器") }
                }
            }
        }
    }
}

/** Current router link and the actions that apply to it. */
@Composable
private fun ConnectionCard(
    status: WorkerStatus,
    paired: Boolean,
    routerName: String,
    endpoint: String,
    hasToken: Boolean,
    fingerprint: String,
    onStart: () -> Unit,
    onReconnect: () -> Unit,
    onStop: () -> Unit,
) {
    // Stopping interrupts work in flight: confirm it like the 概览 page does.
    var confirmStop by remember { mutableStateOf(false) }
    SectionCard("当前连接", icon = Icons.Filled.Link) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text("状态", style = MaterialTheme.typography.bodyMedium)
            Spacer(Modifier.weight(1f))
            when {
                status.online -> StatusChip("已连接", Tone.Ok)
                status.serviceRunning -> StatusChip("连接中…", Tone.Warn)
                paired -> StatusChip("已配对 · 服务未运行", Tone.Neutral)
                else -> StatusChip("未配对", Tone.Neutral)
            }
        }
        InfoRow("路由端", routerName.ifEmpty { "-" })
        InfoRow("地址", endpoint.ifEmpty { "未配置" })
        if (paired) {
            InfoRow(
                "凭据",
                when {
                    hasToken -> "设备 token"
                    else -> "配对码"
                },
            )
        }
        if (fingerprint.isNotEmpty()) {
            InfoRow("证书指纹", fingerprint.take(19) + "…")
        }
        if (!status.online && status.serviceRunning) {
            LinkDiagnostics(status.failedAttempts, status.linkError, status.retryInMs)
        }
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            when {
                status.serviceRunning -> {
                    OutlinedButton(
                        onClick = { confirmStop = true },
                        modifier = Modifier.weight(1f),
                    ) {
                        Text("断开")
                    }
                    Button(onClick = onReconnect, modifier = Modifier.weight(1f)) {
                        Text("重连")
                    }
                }
                paired -> Button(onClick = onStart, modifier = Modifier.fillMaxWidth()) {
                    Text("启动连接")
                }
            }
        }
    }

    if (confirmStop) {
        ConfirmDialog(
            title = "断开连接？",
            text = "正在进行的生成会中断，手机将不再接受 PC 的推理请求，直到重新启动服务。",
            confirmLabel = "断开",
            destructive = true,
            onConfirm = {
                confirmStop = false
                onStop()
            },
            onDismiss = { confirmStop = false },
        )
    }
}

@Composable
private fun CandidateRow(
    candidate: RouterCandidate,
    matched: Boolean,
    paired: Boolean,
    current: Boolean,
    online: Boolean,
    protocolMismatch: Boolean,
    onUse: () -> Unit,
) {
    OutlinedCard(modifier = Modifier.fillMaxWidth()) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            LeadingIcon(Icons.Filled.Router, boxSize = 36.dp)
            Column(Modifier.weight(1f)) {
                Text(candidate.name, style = MaterialTheme.typography.titleSmall)
                Text(
                    candidate.endpoint +
                        if (candidate.protocolVersion > 0) " · v${candidate.protocolVersion}" else "",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Text(
                    when {
                        protocolMismatch ->
                            "协议版本 v${candidate.protocolVersion} 与本机不一致 · 请升级 App 或 PC 端"
                        matched && current -> "与已保存配对匹配 · 当前地址"
                        matched -> "与已保存配对匹配"
                        paired -> "与已保存配对不匹配"
                        else -> "尚未配对"
                    },
                    style = MaterialTheme.typography.labelSmall,
                    color = when {
                        protocolMismatch -> MaterialTheme.colorScheme.error
                        matched -> MaterialTheme.colorScheme.primary
                        else -> MaterialTheme.colorScheme.onSurfaceVariant
                    },
                )
            }
            if (current) StatusChip("当前", Tone.Brand)
            val (label, enabled) = when {
                protocolMismatch -> "版本不符" to false
                !paired -> "配对" to true
                matched -> (if (current && online) "已连接" else "连接") to !(current && online)
                else -> "填入" to true
            }
            TextButton(onClick = onUse, enabled = enabled) {
                Text(label)
            }
        }
    }
}

/** Discovery lives in a ViewModel so it survives rotation and stops with the route. */
class ConnectViewModel(application: Application) : AndroidViewModel(application) {
    data class DiscoveryState(
        val searching: Boolean = false,
        val candidates: List<RouterCandidate> = emptyList(),
    )

    private val _discovery = MutableStateFlow(DiscoveryState())
    val discovery: StateFlow<DiscoveryState> = _discovery.asStateFlow()

    private var browse: RouterDiscovery? = null

    fun startDiscovery() {
        if (browse != null) return
        _discovery.update { it.copy(searching = true) }
        AppLog.info(TAG, "开始搜索局域网内的路由端")
        browse = RouterDiscovery(
            getApplication(),
            onFound = { candidate ->
                _discovery.update {
                    it.copy(candidates = RouterCandidates.merge(it.candidates, candidate))
                }
            },
            onLost = { candidate ->
                _discovery.update {
                    it.copy(candidates = RouterCandidates.remove(it.candidates, candidate))
                }
            },
        ).also { it.start() }
    }

    fun stopDiscovery() {
        browse?.stop()
        browse = null
        _discovery.update { it.copy(searching = false) }
    }

    override fun onCleared() {
        stopDiscovery()
    }

    private companion object {
        const val TAG = "发现"
    }
}
