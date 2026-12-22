package dev.bicycle.app.ui.screens

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Environment
import android.os.PowerManager
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.Crossfade
import androidx.compose.animation.animateContentSize
import androidx.compose.animation.core.tween
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.BatteryChargingFull
import androidx.compose.material.icons.filled.BatteryFull
import androidx.compose.material.icons.filled.Bolt
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.ChevronRight
import androidx.compose.material.icons.filled.DeveloperBoard
import androidx.compose.material.icons.filled.Forum
import androidx.compose.material.icons.filled.Hub
import androidx.compose.material.icons.filled.Memory
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.QrCodeScanner
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Security
import androidx.compose.material.icons.filled.Speed
import androidx.compose.material.icons.filled.StopCircle
import androidx.compose.material.icons.filled.Storefront
import androidx.compose.material.icons.filled.Tune
import androidx.compose.material.icons.filled.WifiFind
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.core.EnginePrefs
import dev.bicycle.app.pairing.PairingController
import dev.bicycle.app.pairing.PairingStore
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.state.WorkerStatus
import dev.bicycle.app.state.profileOf
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.BentoMetricTile
import dev.bicycle.app.ui.components.BicycleLogoMark
import dev.bicycle.app.ui.components.ConfirmDialog
import dev.bicycle.app.ui.components.LeadingIcon
import dev.bicycle.app.ui.components.LinkDiagnostics
import dev.bicycle.app.ui.components.ModelFamilyLogo
import dev.bicycle.app.ui.components.PollWhileResumed
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.SectionHeader
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.StatusDot
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.components.formatBytes
import dev.bicycle.app.ui.scan.QrScannerActivity
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily
import dev.bicycle.app.worker.WorkerService
import java.util.Locale

/** 概览: real-time inference node instrument panel & onboarding flow. */
@Composable
fun HomeScreen(
    onOpenConnect: () -> Unit,
    onOpenModels: () -> Unit = {},
    onOpenRepo: () -> Unit = {},
    onOpenTuning: () -> Unit = {},
    onOpenPermissions: () -> Unit = {},
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val status by WorkerState.status.collectAsStateWithLifecycle()
    val store = remember { PairingStore(context) }
    val enginePrefs = remember { EnginePrefs(context) }

    var resumeEpoch by remember { mutableIntStateOf(0) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { resumeEpoch++ }

    val clientName = remember(resumeEpoch) { store.clientName }
    val defaultModel = remember(resumeEpoch) { enginePrefs.defaultModel }
    val kvType = remember(resumeEpoch) { enginePrefs.kvType.uppercase() }
    val loadMode = remember(resumeEpoch) { enginePrefs.loadMode }
    val lastNCtx = remember(resumeEpoch) { enginePrefs.lastNCtx }

    val batteryUnrestricted = remember(resumeEpoch) {
        context.getSystemService(PowerManager::class.java)
            ?.isIgnoringBatteryOptimizations(context.packageName) == true
    }
    val notificationGranted = remember(resumeEpoch) {
        Build.VERSION.SDK_INT < 33 ||
            context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) ==
            PackageManager.PERMISSION_GRANTED
    }
    val storageGranted = remember(resumeEpoch) {
        if (Build.VERSION.SDK_INT >= 30) {
            Environment.isExternalStorageManager()
        } else {
            context.checkSelfPermission(Manifest.permission.READ_EXTERNAL_STORAGE) ==
                PackageManager.PERMISSION_GRANTED
        }
    }

    // 1-tap QR scan directly from the unpaired onboarding hero.
    val scanLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        if (result.resultCode != Activity.RESULT_OK) return@rememberLauncherForActivityResult
        val qr = result.data?.getStringExtra(QrScannerActivity.EXTRA_QR)
            ?: return@rememberLauncherForActivityResult
        val controller = PairingController(context)
        store.pairingViaDiscovery = false
        val error = controller.connectScanned(qr, store.clientName, null)
        if (error != null) {
            UiMessages.show(error)
        } else {
            if (WorkerService.running) WorkerService.restart(context) else WorkerService.start(context)
            WorkerState.refreshStatic(context)
            UiMessages.show("配对成功，正在连接路由端…")
        }
    }

    PollWhileResumed(2_000) { WorkerState.refreshStatic(context) }

    Column(
        modifier = modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        if (!status.paired) {
            UnpairedOnboardingHero(
                onScanQr = {
                    scanLauncher.launch(Intent(context, QrScannerActivity::class.java))
                },
                onOpenConnect = onOpenConnect,
            )
            OnboardingStepsCard()
            ReadinessCheckCard(
                notificationGranted = notificationGranted,
                batteryUnrestricted = batteryUnrestricted,
                storageGranted = storageGranted,
                onOpenPermissions = onOpenPermissions,
            )
        } else {
            NodeLinkHeroCard(
                status = status,
                clientName = clientName,
                onOpenConnect = onOpenConnect,
            )

            if (!batteryUnrestricted || (status.batteryPercent in 1..20 && !status.batteryCharging) || status.temperatureC >= 44f) {
                HealthAdvisoryBanner(
                    batteryUnrestricted = batteryUnrestricted,
                    batteryLow = status.batteryPercent in 1..20 && !status.batteryCharging,
                    tempHigh = status.temperatureC >= 44f,
                    onOpenPermissions = onOpenPermissions,
                )
            }

            ActiveEngineCard(
                status = status,
                defaultModel = defaultModel,
                kvType = kvType,
                loadMode = loadMode,
                lastNCtx = lastNCtx,
                onOpenModels = onOpenModels,
                onOpenRepo = onOpenRepo,
                onOpenTuning = onOpenTuning,
            )

            SectionHeader("实时遥测")
            TelemetryBentoGrid(status = status)
        }

        RuntimeFooter(status = status)
        Spacer(Modifier.height(4.dp))
    }
}

@Composable
private fun UnpairedOnboardingHero(
    onScanQr: () -> Unit,
    onOpenConnect: () -> Unit,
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
                    .padding(horizontal = 20.dp, vertical = 22.dp),
            ) {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        BicycleLogoMark(size = 42.dp)
                        StatusChip("等待接入局域网路由", Tone.Brand, withDot = true)
                    }
                    Text(
                        "将手机接入 Bicycle 推理集群",
                        style = MaterialTheme.typography.headlineSmall,
                    )
                    Text(
                        "与 PC 控制台配对后，自动在局域网同步 GGUF 模型并在本地运行 llama.cpp 推理服务。",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
            Column(
                modifier = Modifier.padding(16.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Button(
                    onClick = onScanQr,
                    modifier = Modifier.fillMaxWidth().height(48.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.QrCodeScanner, contentDescription = null, modifier = Modifier.size(19.dp))
                    Spacer(Modifier.width(8.dp))
                    Text("扫描 PC 配对二维码", style = MaterialTheme.typography.labelLarge)
                }
                OutlinedButton(
                    onClick = onOpenConnect,
                    modifier = Modifier.fillMaxWidth().height(44.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.WifiFind, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(8.dp))
                    Text("局域网发现 / 手动输入配对")
                }
            }
        }
    }
}

@Composable
private fun OnboardingStepsCard() {
    SectionCard(title = "三步快速开始", icon = Icons.Filled.Hub) {
        StepItem("1", "打开 PC 端控制台", "进入「设备」页，点击显示配对二维码或确保同一 Wi-Fi 在线。")
        StepItem("2", "扫码或局域网一键绑定", "自动交换设备令牌并固定 TLS 证书指纹，后续断线自动重连。")
        StepItem("3", "分配模型并开始推理", "在 PC 端选择模型下发到本机，对外提供 OpenAI / Anthropic 接口。")
    }
}

@Composable
private fun StepItem(number: String, title: String, detail: String) {
    val tokens = BicycleThemeTokens.colors
    Row(
        verticalAlignment = Alignment.Top,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Box(
            modifier = Modifier
                .size(24.dp)
                .clip(CircleShape)
                .background(tokens.brandContainer)
                .border(1.dp, tokens.brandBorder, CircleShape),
            contentAlignment = Alignment.Center,
        ) {
            Text(
                number,
                style = MaterialTheme.typography.labelMedium.copy(
                    fontFamily = MonoFontFamily,
                    fontWeight = FontWeight.Bold,
                ),
                color = tokens.onBrandContainer,
            )
        }
        Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(title, style = MaterialTheme.typography.titleSmall)
            Text(
                detail,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
private fun ReadinessCheckCard(
    notificationGranted: Boolean,
    batteryUnrestricted: Boolean,
    storageGranted: Boolean,
    onOpenPermissions: () -> Unit,
) {
    val readyCount = listOf(notificationGranted, batteryUnrestricted, storageGranted).count { it }
    val allReady = readyCount == 3
    SectionCard(
        title = "后台常驻准备度",
        icon = Icons.Filled.Security,
        iconTone = if (allReady) Tone.Ok else Tone.Warn,
        trailing = {
            StatusChip(
                text = "$readyCount / 3 已就绪",
                tone = if (allReady) Tone.Ok else Tone.Warn,
            )
        },
    ) {
        Text(
            if (allReady) {
                "通知、电池无限制与共享存储权限均已就绪，熄屏后台也能稳定执行长时推理。"
            } else {
                "建议开启通知与电池“不限制”权限，避免锁屏后系统休眠中断大模型生成。"
            },
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        if (!allReady) {
            FilledTonalButton(
                onClick = onOpenPermissions,
                modifier = Modifier.fillMaxWidth(),
                shape = RoundedCornerShape(12.dp),
            ) {
                Text("配置后台保活与权限")
            }
        }
    }
}

/** Primary connection topology & service control card for a paired phone. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun NodeLinkHeroCard(
    status: WorkerStatus,
    clientName: String,
    onOpenConnect: () -> Unit,
) {
    val context = LocalContext.current
    val tokens = BicycleThemeTokens.colors
    var confirmStop by remember { mutableStateOf(false) }

    val headline = when {
        status.generating -> "正在执行推理任务"
        status.online && status.llmConnected -> "已连接 · 推理就绪"
        status.online -> "已连接路由端"
        status.serviceRunning && !status.sessionRunning -> "推理会话未运行"
        status.serviceRunning && status.failedAttempts > 0 -> "正在重连路由端…"
        status.serviceRunning -> "正在连接路由端…"
        else -> "推理服务已停止"
    }
    val subline = when {
        status.generating ->
            "流式输出中（已生成 ${status.generatingTokens} tokens）· ${status.routerName.ifEmpty { "Bicycle Router" }}"
        status.online && status.llmConnected ->
            "与 ${status.routerName.ifEmpty { "Bicycle Router" }} 保持加密连接，随时响应调度"
        status.online ->
            "已连上 ${status.routerName.ifEmpty { "Bicycle Router" }} · 正在等待 :llm 引擎绑定"
        status.serviceRunning && status.failedAttempts > 0 ->
            "目标地址 ${status.endpoint.ifEmpty { "未配置" }}"
        status.serviceRunning ->
            "正在握手 ${status.endpoint.ifEmpty { "未配置地址" }}"
        else ->
            "点击下方「启动推理服务」以重新上线接单"
    }

    val tone = when {
        status.online -> Tone.Ok
        status.serviceRunning -> Tone.Warn
        else -> Tone.Neutral
    }
    val dotColor = when (tone) {
        Tone.Ok -> tokens.ok
        Tone.Warn -> tokens.warn
        else -> MaterialTheme.colorScheme.outline
    }

    val shape = RoundedCornerShape(20.dp)
    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(
            width = if (status.generating) 1.5.dp else 1.dp,
            color = when {
                status.generating -> tokens.ok.copy(alpha = 0.7f)
                status.online -> tokens.okBorder
                status.serviceRunning -> tokens.warnBorder
                else -> tokens.cardBorder
            },
        ),
    ) {
        Column(
            modifier = Modifier.animateContentSize(),
        ) {
            // Clickable topology header -> opens ConnectScreen
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .then(
                        if (status.online) {
                            Modifier.background(
                                Brush.horizontalGradient(
                                    colors = listOf(
                                        tokens.heroGradientStart.copy(alpha = 0.55f),
                                        tokens.heroGradientEnd.copy(alpha = 0.55f),
                                    ),
                                ),
                            )
                        } else {
                            Modifier
                        },
                    )
                    .clickable(onClick = onOpenConnect)
                    .padding(16.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    LeadingIcon(
                        icon = if (status.generating) Icons.Filled.Bolt else Icons.Filled.Hub,
                        boxSize = 42.dp,
                        tone = tone,
                    )
                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            StatusDot(
                                color = dotColor,
                                pulsing = status.generating || (status.serviceRunning && !status.online),
                            )
                            Crossfade(
                                targetState = headline,
                                animationSpec = tween(180),
                                label = "hero-headline",
                            ) { text ->
                                Text(
                                    text,
                                    style = MaterialTheme.typography.titleLarge,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                        Text(
                            subline,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    Icon(
                        Icons.Filled.ChevronRight,
                        contentDescription = "配对与连接详情",
                        tint = MaterialTheme.colorScheme.outline,
                    )
                }

                // Topology summary strip
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    StatusChip("本机 · $clientName", Tone.Neutral)
                    if (status.endpoint.isNotEmpty()) {
                        StatusChip(
                            status.endpoint.removePrefix("http://").removePrefix("https://"),
                            Tone.Brand,
                            mono = true,
                        )
                    }
                }

                if (!status.online && status.serviceRunning) {
                    LinkDiagnostics(status.failedAttempts, status.linkError, status.retryInMs)
                }
            }

            HorizontalDivider(color = tokens.cardBorder)

            // Integrated Service Action Bar
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 14.dp, vertical = 10.dp),
                horizontalArrangement = Arrangement.spacedBy(10.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                if (status.serviceRunning) {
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
                        Text("停止服务")
                    }
                    FilledTonalButton(
                        onClick = {
                            WorkerService.restart(context)
                            UiMessages.show("正在重新连接路由端…")
                        },
                        modifier = Modifier.weight(1f),
                        shape = RoundedCornerShape(12.dp),
                    ) {
                        Icon(Icons.Filled.Refresh, contentDescription = null, modifier = Modifier.size(17.dp))
                        Spacer(Modifier.width(6.dp))
                        Text("重新连接")
                    }
                } else {
                    Button(
                        onClick = {
                            WorkerService.start(context)
                            UiMessages.show("正在启动推理服务…")
                        },
                        modifier = Modifier.fillMaxWidth().height(44.dp),
                        shape = RoundedCornerShape(12.dp),
                    ) {
                        Icon(Icons.Filled.PlayArrow, contentDescription = null, modifier = Modifier.size(19.dp))
                        Spacer(Modifier.width(6.dp))
                        Text("启动推理服务", style = MaterialTheme.typography.labelLarge)
                    }
                }
            }
        }
    }

    if (confirmStop) {
        ConfirmDialog(
            title = "停止推理服务？",
            text = "正在进行的生成会中断，手机将下线并不再接受 PC 端的调度请求，直到重新启动服务。",
            confirmLabel = "停止服务",
            destructive = true,
            onConfirm = {
                confirmStop = false
                WorkerService.stop(context)
                UiMessages.show("推理服务已停止")
            },
            onDismiss = { confirmStop = false },
        )
    }
}

/** Active model resident in `:llm`, engine tuning pills and quick actions. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ActiveEngineCard(
    status: WorkerStatus,
    defaultModel: String,
    kvType: String,
    loadMode: String,
    lastNCtx: Int,
    onOpenModels: () -> Unit,
    onOpenRepo: () -> Unit,
    onOpenTuning: () -> Unit,
) {
    val loaded = status.activeModel.isNotEmpty() && status.llmConnected
    val chip = when {
        status.generating -> "生成中" to Tone.Ok
        loaded -> "已驻留内存" to Tone.Ok
        status.llmConnected -> "引擎待命" to Tone.Neutral
        else -> ":llm 未就绪" to Tone.Neutral
    }

    SectionCard(
        title = "推理引擎与模型",
        icon = Icons.Filled.Memory,
        iconTone = if (loaded) Tone.Ok else Tone.Brand,
        trailing = { StatusChip(chip.first, chip.second, withDot = status.generating || loaded) },
    ) {
        if (status.activeModel.isNotEmpty()) {
            val profile = remember(status.activeModel) { profileOf(status.activeModel) }
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    ModelFamilyLogo(modelId = status.activeModel, size = 44.dp)
                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(
                            profile.displayName,
                            style = MaterialTheme.typography.titleLarge,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                        Text(
                            status.activeModel,
                            style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    if (profile.quant.isNotEmpty()) {
                        StatusChip(profile.quant, Tone.Brand, mono = true)
                    }
                    StatusChip("KV $kvType", Tone.Neutral, mono = true)
                    StatusChip(loadMode, Tone.Neutral, mono = true)
                    if (lastNCtx > 0) {
                        StatusChip("CTX $lastNCtx", Tone.Neutral, mono = true)
                    }
                }
            }
        } else {
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(
                    "当前未加载模型",
                    style = MaterialTheme.typography.titleMedium,
                )
                val defaultHint = if (defaultModel.isNotEmpty()) {
                    "默认预载模型：${profileOf(defaultModel).displayName}（服务启动后自动装入内存）"
                } else {
                    "可在「仓库」拉取新模型、在「模型」页设为默认预载，或由 PC 控制台按需下发。"
                }
                Text(
                    defaultHint,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }

        HorizontalDivider(color = BicycleThemeTokens.colors.cardBorder)

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            TextButton(
                onClick = onOpenModels,
                contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
            ) {
                Icon(Icons.Filled.Memory, contentDescription = null, modifier = Modifier.size(16.dp))
                Spacer(Modifier.width(5.dp))
                Text("本机模型")
            }
            TextButton(
                onClick = onOpenRepo,
                contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
            ) {
                Icon(Icons.Filled.Storefront, contentDescription = null, modifier = Modifier.size(16.dp))
                Spacer(Modifier.width(5.dp))
                Text("模型仓库")
            }
            TextButton(
                onClick = onOpenTuning,
                contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
            ) {
                Icon(Icons.Filled.Tune, contentDescription = null, modifier = Modifier.size(16.dp))
                Spacer(Modifier.width(5.dp))
                Text("参数调优")
            }
        }
    }
}

/** 2x2 Bento grid presenting inference throughput, session count, RAM and thermal/battery. */
@Composable
private fun TelemetryBentoGrid(status: WorkerStatus) {
    val speedValue = when {
        status.generating -> "⚡ ${status.generatingTokens} tok"
        status.lastTokPerSec > 0.0 -> String.format(Locale.US, "%.1f tok/s", status.lastTokPerSec)
        else -> "待命"
    }
    val speedDetail = when {
        status.generating -> "正在流式解码输出…"
        status.lastTtftMs > 0 -> "上次首字延迟 ${status.lastTtftMs} ms"
        status.online -> "等待 PC 路由调度任务"
        else -> "连接路由后开始统计"
    }

    val ramUsed = (status.ramTotalBytes - status.ramFreeBytes).coerceAtLeast(0L)
    val ramRatio = if (status.ramTotalBytes > 0L) {
        (ramUsed.toFloat() / status.ramTotalBytes.toFloat()).coerceIn(0f, 1f)
    } else {
        null
    }
    val ramValue = if (status.ramTotalBytes > 0L) {
        "${formatBytes(status.ramFreeBytes)} 可用"
    } else {
        "${status.cpuCores} 核"
    }
    val ramDetail = if (status.ramTotalBytes > 0L) {
        "总计 ${formatBytes(status.ramTotalBytes)} · ${status.cpuCores} 核 CPU"
    } else {
        "本地 CPU 推理后端"
    }

    val batteryLow = status.batteryPercent in 1..20 && !status.batteryCharging
    val tempHigh = status.temperatureC >= 44f
    val tempWarn = status.temperatureC >= 39f
    val powerTone = when {
        batteryLow || tempHigh -> Tone.Error
        tempWarn || status.batteryPercent in 21..35 -> Tone.Warn
        else -> Tone.Ok
    }
    val powerValue = buildString {
        append("${status.batteryPercent}%")
        if (status.batteryCharging) append(" 充电中")
    }
    val powerDetail = if (status.temperatureC > 0f) {
        String.format(Locale.US, "电池温度 %.1f °C", status.temperatureC)
    } else {
        "电池状态正常"
    }

    Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            BentoMetricTile(
                icon = Icons.Filled.Speed,
                label = "推理速率",
                value = speedValue,
                detail = speedDetail,
                tone = if (status.generating || status.lastTokPerSec > 0) Tone.Ok else Tone.Brand,
                monoValue = status.lastTokPerSec > 0.0 || status.generating,
                modifier = Modifier.weight(1f),
            )
            BentoMetricTile(
                icon = Icons.Filled.Forum,
                label = "本次会话生成",
                value = "${status.totalRequests} 次",
                detail = "累计输出 ${status.totalTokensGenerated} tokens",
                tone = Tone.Brand,
                monoValue = true,
                modifier = Modifier.weight(1f),
            )
        }
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            BentoMetricTile(
                icon = Icons.Filled.DeveloperBoard,
                label = "可用内存",
                value = ramValue,
                detail = ramDetail,
                tone = if ((ramRatio ?: 0f) > 0.88f) Tone.Warn else Tone.Brand,
                progress = ramRatio,
                modifier = Modifier.weight(1f),
            )
            BentoMetricTile(
                icon = if (status.batteryCharging) Icons.Filled.BatteryChargingFull else Icons.Filled.BatteryFull,
                label = "电量与温控",
                value = powerValue,
                detail = powerDetail,
                tone = powerTone,
                progress = (status.batteryPercent / 100f).coerceIn(0f, 1f),
                modifier = Modifier.weight(1f),
            )
        }
    }
}

@Composable
private fun HealthAdvisoryBanner(
    batteryUnrestricted: Boolean,
    batteryLow: Boolean,
    tempHigh: Boolean,
    onOpenPermissions: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    val isUrgent = batteryLow || tempHigh
    val bg = if (isUrgent) MaterialTheme.colorScheme.errorContainer else tokens.warnContainer
    val fg = if (isUrgent) MaterialTheme.colorScheme.onErrorContainer else tokens.onWarnContainer
    val border = if (isUrgent) MaterialTheme.colorScheme.error.copy(alpha = 0.35f) else tokens.warnBorder
    val shape = RoundedCornerShape(14.dp)

    val message = when {
        tempHigh -> "电池温度偏高（≥44°C），建议取下保护壳改善散热或暂停高负载生成。"
        batteryLow -> "电量低于 20% 且未连接充电器，长时推理可能被系统省电策略中断。"
        else -> "尚未解除系统「电池优化」，锁屏后后台推理与局域网同步可能被挂起。"
    }

    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(shape)
            .background(bg)
            .border(1.dp, border, shape)
            .then(if (!batteryUnrestricted) Modifier.clickable(onClick = onOpenPermissions) else Modifier)
            .padding(horizontal = 14.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Icon(
            Icons.Filled.Security,
            contentDescription = null,
            tint = fg,
            modifier = Modifier.size(18.dp),
        )
        Text(
            message,
            style = MaterialTheme.typography.bodySmall,
            color = fg,
            modifier = Modifier.weight(1f),
        )
        if (!batteryUnrestricted) {
            Text(
                "去开启",
                style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.Bold),
                color = fg,
            )
        }
    }
}

@Composable
private fun RuntimeFooter(status: WorkerStatus) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 4.dp, vertical = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.Center,
    ) {
        Icon(
            Icons.Filled.CheckCircle,
            contentDescription = null,
            modifier = Modifier.size(13.dp),
            tint = if (status.nativeAvailable) {
                BicycleThemeTokens.colors.ok
            } else {
                MaterialTheme.colorScheme.outline
            },
        )
        Spacer(Modifier.width(6.dp))
        val runtimeText = buildString {
            append(if (status.nativeAvailable) "Rust 引擎已加载" else "仅 UI 预览模式（未编译 Rust 库）")
            if (status.version.isNotEmpty()) {
                append(" · ")
                append(status.version)
            }
        }
        Text(
            runtimeText,
            style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}
