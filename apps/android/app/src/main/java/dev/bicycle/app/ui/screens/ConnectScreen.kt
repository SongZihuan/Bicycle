package dev.bicycle.app.ui.screens

import android.app.Activity
import android.app.Application
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.ContentPaste
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.ExpandLess
import androidx.compose.material.icons.filled.ExpandMore
import androidx.compose.material.icons.filled.Hub
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.QrCodeScanner
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Router
import androidx.compose.material.icons.filled.StopCircle
import androidx.compose.material.icons.filled.Wifi
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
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
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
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
import dev.bicycle.app.permissions.PermissionActions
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
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily
import dev.bicycle.app.worker.WorkerService
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

/** 配对与连接: context-aware QR pairing, LAN discovery and manual configuration. */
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
    var manualExpanded by rememberSaveable { mutableStateOf(false) }
    var scanViaDiscovery by remember { mutableStateOf(false) }

    val localProtocol = remember {
        if (NativeWorker.available()) {
            runCatching { NativeWorker.protocolVersion() }.getOrDefault(0)
        } else {
            0
        }
    }

    PollWhileResumed(2_000) { WorkerState.refreshStatic(context) }
    LaunchedEffect(Unit) { viewModel.startDiscovery() }

    fun connectNow() {
        PermissionActions.startOrRestartService(context)
    }

    val clipboard = remember { context.getSystemService(ClipboardManager::class.java) }

    fun copyText(label: String, value: String) {
        clipboard?.setPrimaryClip(ClipData.newPlainText(label, value))
        UiMessages.show("已复制$label")
    }

    fun discoveredEndpoint(routerId: String): String? {
        if (routerId.isEmpty()) return null
        return discovery.candidates
            .firstOrNull { it.routerId.isNotEmpty() && it.routerId == routerId }
            ?.endpoint
    }

    fun pastePayload(expandForm: Boolean = true) {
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
        if (expandForm) manualExpanded = true
        controller.preview(text)?.let { preview ->
            val preferred = discoveredEndpoint(preview.routerId) ?: preview.endpoint
            if (preferred != null) endpoint = preferred
        }
        UiMessages.show("已填入剪贴板配对信息，确认后点击保存连接")
    }

    val scanLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        if (result.resultCode != Activity.RESULT_OK) return@rememberLauncherForActivityResult
        val qr = result.data?.getStringExtra(QrScannerActivity.EXTRA_QR)
            ?: return@rememberLauncherForActivityResult
        payload = qr
        store.pairingViaDiscovery = scanViaDiscovery
        val preferred = controller.preview(qr)?.let { discoveredEndpoint(it.routerId) }
        val error = controller.connectScanned(qr, name, preferred)
        if (error != null) {
            formError = error
            manualExpanded = true
            UiMessages.show(error)
        } else {
            endpoint = store.endpoint
            formError = null
            connectNow()
            UiMessages.show("配对成功，正在连接…")
            onDone()
        }
    }

    fun openScanner(viaDiscovery: Boolean = false) {
        scanViaDiscovery = viaDiscovery
        scanLauncher.launch(Intent(context, QrScannerActivity::class.java))
    }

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
            manualExpanded = true
            UiMessages.show(error)
            return
        }
        formError = null
        connectNow()
        UiMessages.show("已保存配置，正在连接…")
        onDone()
    }

    val isPaired = store.paired

    Column(
        modifier = modifier
            .fillMaxSize()
            .imePadding()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        if (isPaired) {
            // Paired priority: Current Connection -> Quick Re-pair Actions -> LAN Discovery -> Collapsible Manual
            ConnectionCard(
                status = status,
                paired = true,
                routerName = store.routerName,
                endpoint = store.endpoint,
                hasToken = store.deviceToken.isNotEmpty(),
                fingerprint = store.fingerprint,
                onCopyEndpoint = { if (store.endpoint.isNotEmpty()) copyText("路由地址", store.endpoint) },
                onCopyFingerprint = { if (store.fingerprint.isNotEmpty()) copyText("证书指纹", store.fingerprint) },
                onStart = { connectNow() },
                onReconnect = {
                    connectNow()
                    UiMessages.show("正在重新连接路由端…")
                },
                onStop = {
                    WorkerService.stop(context)
                    UiMessages.show("已断开连接并停止服务")
                },
            )

            QuickRepairActionsRow(
                onScan = { openScanner() },
                onPaste = { pastePayload(expandForm = true) },
            )
        } else {
            // Unpaired priority: Prominent QR Pairing Hero -> LAN Discovery -> Manual Form
            QrPairingHeroCard(
                onScan = { openScanner() },
                onPaste = { pastePayload(expandForm = true) },
            )
        }

        // LAN Auto-Discovery Section (immediately visible without scrolling past manual inputs)
        SectionCard(
            title = "局域网路由发现",
            subtitle = "自动扫描同一 Wi-Fi 下的 PC 控制台",
            icon = Icons.Filled.Wifi,
            trailing = {
                if (discovery.searching) {
                    TextButton(onClick = { viewModel.stopDiscovery() }) {
                        CircularProgressIndicator(
                            modifier = Modifier.size(13.dp),
                            strokeWidth = 2.dp,
                        )
                        Spacer(Modifier.width(6.dp))
                        Text("停止")
                    }
                } else {
                    TextButton(onClick = { viewModel.startDiscovery() }) {
                        Icon(Icons.Filled.Refresh, contentDescription = null, modifier = Modifier.size(15.dp))
                        Spacer(Modifier.width(4.dp))
                        Text("重新扫描")
                    }
                }
            },
        ) {
            if (discovery.candidates.isEmpty()) {
                Text(
                    if (discovery.searching) {
                        "正在通过 mDNS 与 UDP 广播搜索路由端…"
                    } else {
                        "暂未发现路由端。请确认手机与 PC 处于同一局域网，且 PC 端已启动。"
                    },
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            } else {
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
                                val identityKnown =
                                    store.routerId.isNotEmpty() || store.fingerprint.isNotEmpty()
                                when {
                                    !store.paired -> {
                                        if (payload.isNotBlank()) {
                                            saveAndConnect(viaDiscovery = true)
                                        } else {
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
                                            UiMessages.show("已发起配对请求，请在 PC 控制台点击确认…")
                                        }
                                    }
                                    identityKnown && !matched -> {
                                        manualExpanded = true
                                        UiMessages.show("已填入新路由地址，请扫码或粘贴新路由的配对信息")
                                    }
                                    else -> {
                                        store.endpoint = candidate.endpoint
                                        connectNow()
                                        UiMessages.show("正在连接 ${candidate.name}…")
                                    }
                                }
                            },
                        )
                    }
            }
        }

        // Collapsible Manual Configuration Card
        ManualConnectCard(
            expanded = manualExpanded || formError != null,
            onToggleExpand = { manualExpanded = !manualExpanded },
            paired = isPaired,
            endpoint = endpoint,
            onEndpointChange = {
                endpoint = it
                formError = null
            },
            payload = payload,
            onPayloadChange = {
                payload = it
                formError = null
            },
            name = name,
            onNameChange = { name = it },
            formError = formError,
            onPaste = { pastePayload(expandForm = false) },
            onSave = { saveAndConnect() },
        )

        Spacer(Modifier.height(4.dp))
    }
}

@Composable
private fun QrPairingHeroCard(
    onScan: () -> Unit,
    onPaste: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(20.dp)
    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(1.dp, tokens.brandBorder),
    ) {
        Column {
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(
                        Brush.horizontalGradient(
                            colors = listOf(tokens.heroGradientStart, tokens.heroGradientEnd),
                        ),
                    )
                    .padding(18.dp),
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(14.dp),
                ) {
                    LeadingIcon(Icons.Filled.QrCodeScanner, boxSize = 52.dp, tone = Tone.Brand)
                    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text("扫码一键配对", style = MaterialTheme.typography.titleLarge)
                        Text(
                            "对准 PC 控制台「设备」页二维码，自动完成地址、令牌与 TLS 证书绑定。",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
            Column(
                modifier = Modifier.padding(16.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Button(
                    onClick = onScan,
                    modifier = Modifier.fillMaxWidth().height(46.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.QrCodeScanner, contentDescription = null, modifier = Modifier.size(19.dp))
                    Spacer(Modifier.width(8.dp))
                    Text("启动相机扫描二维码", style = MaterialTheme.typography.labelLarge)
                }
                OutlinedButton(
                    onClick = onPaste,
                    modifier = Modifier.fillMaxWidth().height(42.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.ContentPaste, contentDescription = null, modifier = Modifier.size(17.dp))
                    Spacer(Modifier.width(8.dp))
                    Text("从剪贴板粘贴配对链接")
                }
            }
        }
    }
}

@Composable
private fun QuickRepairActionsRow(
    onScan: () -> Unit,
    onPaste: () -> Unit,
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        FilledTonalButton(
            onClick = onScan,
            modifier = Modifier.weight(1f).height(44.dp),
            shape = RoundedCornerShape(12.dp),
        ) {
            Icon(Icons.Filled.QrCodeScanner, contentDescription = null, modifier = Modifier.size(18.dp))
            Spacer(Modifier.width(6.dp))
            Text("扫码重新配对")
        }
        OutlinedButton(
            onClick = onPaste,
            modifier = Modifier.weight(1f).height(44.dp),
            shape = RoundedCornerShape(12.dp),
        ) {
            Icon(Icons.Filled.ContentPaste, contentDescription = null, modifier = Modifier.size(17.dp))
            Spacer(Modifier.width(6.dp))
            Text("粘贴配对链接")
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
    onCopyEndpoint: () -> Unit,
    onCopyFingerprint: () -> Unit,
    onStart: () -> Unit,
    onReconnect: () -> Unit,
    onStop: () -> Unit,
) {
    var confirmStop by remember { mutableStateOf(false) }
    val statusBadge = when {
        status.online -> "已连接" to Tone.Ok
        status.serviceRunning -> "连接中…" to Tone.Warn
        paired -> "服务未运行" to Tone.Neutral
        else -> "未配对" to Tone.Neutral
    }

    SectionCard(
        title = "当前路由连接",
        icon = Icons.Filled.Hub,
        iconTone = statusBadge.second,
        highlighted = status.online,
        trailing = {
            StatusChip(statusBadge.first, statusBadge.second, withDot = true)
        },
    ) {
        InfoRow("路由端名称", routerName.ifEmpty { "Bicycle Router" })
        InfoRow(
            label = "gRPC 地址",
            value = endpoint.ifEmpty { "未配置" },
            mono = endpoint.isNotEmpty(),
            onCopy = if (endpoint.isNotEmpty()) onCopyEndpoint else null,
        )
        if (paired) {
            InfoRow(
                "鉴权凭据",
                if (hasToken) "长期设备令牌 (Device Token)" else "一次性配对密钥",
            )
        }
        if (fingerprint.isNotEmpty()) {
            InfoRow(
                label = "TLS 证书指纹",
                value = fingerprint.take(22) + "…",
                mono = true,
                onCopy = onCopyFingerprint,
            )
        }
        if (!status.online && status.serviceRunning) {
            LinkDiagnostics(status.failedAttempts, status.linkError, status.retryInMs)
        }

        HorizontalDivider(color = BicycleThemeTokens.colors.cardBorder)

        Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
            when {
                status.serviceRunning -> {
                    OutlinedButton(
                        onClick = { confirmStop = true },
                        modifier = Modifier.weight(1f),
                        shape = RoundedCornerShape(12.dp),
                    ) {
                        Icon(
                            Icons.Filled.StopCircle,
                            contentDescription = null,
                            modifier = Modifier.size(17.dp),
                            tint = MaterialTheme.colorScheme.error,
                        )
                        Spacer(Modifier.width(6.dp))
                        Text("断开服务")
                    }
                    Button(
                        onClick = onReconnect,
                        modifier = Modifier.weight(1f),
                        shape = RoundedCornerShape(12.dp),
                    ) {
                        Icon(Icons.Filled.Refresh, contentDescription = null, modifier = Modifier.size(17.dp))
                        Spacer(Modifier.width(6.dp))
                        Text("立即重连")
                    }
                }
                paired -> Button(
                    onClick = onStart,
                    modifier = Modifier.fillMaxWidth().height(44.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.PlayArrow, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(6.dp))
                    Text("启动连接")
                }
            }
        }
    }

    if (confirmStop) {
        ConfirmDialog(
            title = "断开路由连接？",
            text = "正在进行的生成会中断，手机将下线并不再接受 PC 的推理请求，直到重新启动服务。",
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
private fun ManualConnectCard(
    expanded: Boolean,
    onToggleExpand: () -> Unit,
    paired: Boolean,
    endpoint: String,
    onEndpointChange: (String) -> Unit,
    payload: String,
    onPayloadChange: (String) -> Unit,
    name: String,
    onNameChange: (String) -> Unit,
    formError: String?,
    onPaste: () -> Unit,
    onSave: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(18.dp)
    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(1.dp, tokens.cardBorder),
    ) {
        Column {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clickable(onClick = onToggleExpand)
                    .padding(16.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                LeadingIcon(Icons.Filled.Edit, boxSize = 34.dp, tone = Tone.Neutral)
                Column(Modifier.weight(1f)) {
                    Text("手动配置地址与凭据", style = MaterialTheme.typography.titleMedium)
                    Text(
                        "适用于无界面服务器部署或跨网段直连",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Icon(
                    if (expanded) Icons.Filled.ExpandLess else Icons.Filled.ExpandMore,
                    contentDescription = if (expanded) "收起" else "展开",
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            AnimatedVisibility(visible = expanded) {
                Column(
                    modifier = Modifier
                        .padding(start = 16.dp, end = 16.dp, bottom = 16.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    HorizontalDivider(color = tokens.cardBorder)
                    OutlinedTextField(
                        value = endpoint,
                        onValueChange = onEndpointChange,
                        label = { Text("路由端地址") },
                        placeholder = { Text("http://192.168.1.10:8444") },
                        singleLine = true,
                        keyboardOptions = KeyboardOptions(
                            keyboardType = KeyboardType.Uri,
                            imeAction = ImeAction.Next,
                        ),
                        shape = RoundedCornerShape(12.dp),
                        modifier = Modifier.fillMaxWidth(),
                    )
                    OutlinedTextField(
                        value = payload,
                        onValueChange = onPayloadChange,
                        label = { Text("配对信息 / Token") },
                        placeholder = { Text("bicycle://pair?payload=… 或 pairing.json token") },
                        supportingText = {
                            Text("支持配对链接、二维码 JSON 或无界面路由端的 pairing token")
                        },
                        minLines = 2,
                        maxLines = 5,
                        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Next),
                        shape = RoundedCornerShape(12.dp),
                        trailingIcon = {
                            Row {
                                IconButton(onClick = onPaste) {
                                    Icon(Icons.Filled.ContentPaste, contentDescription = "粘贴配对信息")
                                }
                                if (payload.isNotEmpty()) {
                                    IconButton(onClick = { onPayloadChange("") }) {
                                        Icon(Icons.Filled.Close, contentDescription = "清除配对信息")
                                    }
                                }
                            }
                        },
                        modifier = Modifier.fillMaxWidth(),
                    )
                    OutlinedTextField(
                        value = name,
                        onValueChange = onNameChange,
                        label = { Text("本机显示名称") },
                        singleLine = true,
                        supportingText = { Text("留空则使用默认机型：${DeviceInfo.defaultName()}") },
                        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Done),
                        keyboardActions = KeyboardActions(onDone = { onSave() }),
                        shape = RoundedCornerShape(12.dp),
                        modifier = Modifier.fillMaxWidth(),
                    )
                    formError?.let { error ->
                        Text(
                            error,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.error,
                        )
                    }
                    Button(
                        onClick = onSave,
                        enabled = endpoint.isNotBlank() || payload.isNotBlank(),
                        modifier = Modifier.fillMaxWidth().height(44.dp),
                        shape = RoundedCornerShape(12.dp),
                    ) {
                        Text(if (paired) "保存并重新连接" else "保存并启动服务")
                    }
                }
            }
        }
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
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(14.dp)
    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = shape,
        color = tokens.cardSurfaceSubtle,
        border = BorderStroke(
            1.dp,
            if (matched) tokens.brandBorder else tokens.cardBorder,
        ),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            LeadingIcon(
                Icons.Filled.Router,
                boxSize = 36.dp,
                tone = when {
                    protocolMismatch -> Tone.Error
                    matched -> Tone.Ok
                    else -> Tone.Brand
                },
            )
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Text(
                        candidate.name,
                        style = MaterialTheme.typography.titleSmall,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    if (current) StatusChip("当前", Tone.Brand)
                }
                Text(
                    candidate.endpoint +
                        if (candidate.protocolVersion > 0) " · v${candidate.protocolVersion}" else "",
                    style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    when {
                        protocolMismatch ->
                            "协议版本 v${candidate.protocolVersion} 不一致 · 请升级两端"
                        matched && current -> "已信任路由 · 当前使用地址"
                        matched -> "已信任路由 · 可直接切换地址"
                        paired -> "与已保存身份不同"
                        else -> "可请求 PC 控制台一键确认配对"
                    },
                    style = MaterialTheme.typography.labelSmall,
                    color = when {
                        protocolMismatch -> MaterialTheme.colorScheme.error
                        matched -> tokens.ok
                        else -> MaterialTheme.colorScheme.onSurfaceVariant
                    },
                )
            }
            val (label, enabled) = when {
                protocolMismatch -> "版本不符" to false
                !paired -> "请求配对" to true
                matched -> (if (current && online) "已连接" else "连接") to !(current && online)
                else -> "填入" to true
            }
            FilledTonalButton(
                onClick = onUse,
                enabled = enabled,
                shape = RoundedCornerShape(10.dp),
            ) {
                Text(label, style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold))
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
