package dev.bicycle.app.ui.screens

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.PowerManager
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.BatteryFull
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Folder
import androidx.compose.material.icons.filled.Info
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.Notifications
import androidx.compose.material.icons.filled.PhoneAndroid
import androidx.compose.material.icons.filled.PowerSettingsNew
import androidx.compose.material.icons.filled.Storage
import androidx.compose.material.icons.filled.Tune
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.core.AppConfig
import dev.bicycle.app.core.DeviceInfo
import dev.bicycle.app.core.EnginePrefs
import dev.bicycle.app.pairing.PairingStore
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.ConfirmDialog
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.PageTitle
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.SettingsRow
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.components.formatBytes
import dev.bicycle.app.worker.WorkerService

/** Editable engine settings, compared as text to detect unsaved changes. */
private data class EngineDraft(
    val threads: String,
    val kvType: String,
    val loadMode: String,
    val ctxCap: String,
    val gpuLayers: String,
)

/** 设置: name, pairing summary, keep-alive permissions and about. */
@Composable
fun SettingsScreen(
    onOpenConnect: () -> Unit,
    onOpenModels: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val store = remember { PairingStore(context) }
    val status by WorkerState.status.collectAsStateWithLifecycle()

    var name by rememberSaveable { mutableStateOf(store.clientName) }
    var savedName by remember { mutableStateOf(store.clientName) }
    var confirmClear by remember { mutableStateOf(false) }
    // Mirrors the persisted service preference; the switch writes through.
    var autoStart by remember { mutableStateOf(store.autoStart) }
    // Engine tuning is persisted in EnginePrefs; the fields below are edits
    // that only take effect after "保存优化设置".
    val engine = remember { EnginePrefs(context) }
    var threads by rememberSaveable { mutableStateOf(engine.threads.toString()) }
    var kvType by rememberSaveable { mutableStateOf(engine.kvType) }
    var loadMode by rememberSaveable { mutableStateOf(engine.loadMode) }
    var ctxCap by rememberSaveable { mutableStateOf(engine.ctxCap.toString()) }
    var gpuLayers by rememberSaveable { mutableStateOf(engine.gpuLayers.toString()) }
    var engineBaseline by remember {
        mutableStateOf(
            EngineDraft(
                threads = engine.threads.toString(),
                kvType = engine.kvType,
                loadMode = engine.loadMode,
                ctxCap = engine.ctxCap.toString(),
                gpuLayers = engine.gpuLayers.toString(),
            ),
        )
    }
    // Set on the 模型 page; refreshed on resume because this screen may be
    // restored from the back stack with a stale value.
    var defaultModel by remember { mutableStateOf(engine.defaultModel) }
    var lastNCtx by remember { mutableStateOf(engine.lastNCtx) }
    val engineDraft = EngineDraft(threads, kvType, loadMode, ctxCap, gpuLayers)
    val engineDirty = engineDraft != engineBaseline
    // Bumped on resume so permission rows re-read the system state.
    var epoch by remember { mutableIntStateOf(0) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) {
        epoch++
        defaultModel = engine.defaultModel
        lastNCtx = engine.lastNCtx
        // Pairing and connection state live outside this screen: re-read them
        // when coming back from the connect flow or the system settings.
        WorkerState.refreshStatic(context)
    }

    val notificationGranted = remember(epoch) {
        Build.VERSION.SDK_INT < 33 ||
            context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) ==
            PackageManager.PERMISSION_GRANTED
    }
    val batteryUnrestricted = remember(epoch) {
        val power = context.getSystemService(PowerManager::class.java)
        power?.isIgnoringBatteryOptimizations(context.packageName) == true
    }
    val storageGranted = remember(epoch) {
        if (Build.VERSION.SDK_INT >= 30) {
            Environment.isExternalStorageManager()
        } else {
            context.checkSelfPermission(Manifest.permission.READ_EXTERNAL_STORAGE) ==
                PackageManager.PERMISSION_GRANTED
        }
    }

    val notificationLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { epoch++ }
    val storageLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { epoch++ }

    /** Applies the auto-start preference now, not only at the next launch. */
    fun setAutoStart(enabled: Boolean) {
        autoStart = enabled
        store.autoStart = enabled
        if (enabled && store.paired && !WorkerService.running) {
            WorkerService.start(context)
        }
    }

    Column(
        modifier = modifier
            .fillMaxSize()
            .imePadding()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        PageTitle("设置", "设备、权限与模型优化")

        SectionCard("设备名称", icon = Icons.Filled.PhoneAndroid) {
            OutlinedTextField(
                value = name,
                onValueChange = { name = it },
                singleLine = true,
                label = { Text("在 PC 上显示的名称") },
                modifier = Modifier.fillMaxWidth(),
            )
            Button(
                onClick = {
                    store.clientName = name.trim()
                    name = store.clientName
                    savedName = store.clientName
                    if (WorkerService.running) WorkerService.restart(context)
                    UiMessages.show("已保存")
                },
                enabled = name.trim() != savedName,
            ) { Text("保存名称") }
        }

        SectionCard("连接与配对", icon = Icons.Filled.Link) {
            SettingsRow(
                icon = Icons.Filled.Link,
                title = "配对与连接",
                subtitle = status.endpoint.ifEmpty { "未配置地址" },
                onClick = onOpenConnect,
                trailing = {
                    when {
                        status.online -> StatusChip("已连接", Tone.Ok)
                        status.serviceRunning -> StatusChip("连接中…", Tone.Warn)
                        status.paired -> StatusChip("未运行", Tone.Neutral)
                        else -> StatusChip("未配对", Tone.Neutral)
                    }
                },
            )
            HorizontalDivider()
            SettingsRow(
                icon = Icons.Filled.PowerSettingsNew,
                title = "自动启动服务",
                subtitle = "打开 App 或开机后自动运行并连接路由端",
                // The whole row toggles, not only the small switch.
                onClick = { setAutoStart(!autoStart) },
                showChevron = false,
                trailing = {
                    Switch(
                        checked = autoStart,
                        onCheckedChange = { setAutoStart(it) },
                    )
                },
            )
        }

        SectionCard("保活与权限", icon = Icons.Filled.Notifications) {
            PermissionRow(
                icon = Icons.Filled.Notifications,
                title = "通知",
                detail = if (notificationGranted) "服务状态会显示在通知栏" else "前台服务需要通知权限",
                granted = notificationGranted,
                action = "开启",
                onAction = {
                    if (Build.VERSION.SDK_INT >= 33) {
                        notificationLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
                    } else {
                        openNotificationSettings(context)
                    }
                },
            )
            HorizontalDivider()
            PermissionRow(
                icon = Icons.Filled.BatteryFull,
                title = "电池优化",
                detail = if (batteryUnrestricted) "不会被系统休眠" else "建议设为“不限制”，避免后台被杀",
                granted = batteryUnrestricted,
                action = "设置",
                onAction = { requestBatteryUnrestricted(context) },
            )
            HorizontalDivider()
            PermissionRow(
                icon = Icons.Filled.Folder,
                title = "存储访问",
                detail = if (storageGranted) "可读写共享存储" else "仅当需要访问 /sdcard 文件时开启",
                granted = storageGranted,
                action = "设置",
                onAction = {
                    if (Build.VERSION.SDK_INT >= 30) {
                        openAllFilesSettings(context)
                    } else {
                        storageLauncher.launch(Manifest.permission.READ_EXTERNAL_STORAGE)
                    }
                },
            )
        }

        SectionCard(
            "模型优化",
            icon = Icons.Filled.Tune,
            trailing = { if (engineDirty) StatusChip("未保存", Tone.Warn) },
        ) {
            Text(
                "保存在本机，每次加载模型时应用，重启 App 后仍然有效。",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            InfoRow("当前模型", status.activeModel.ifEmpty { "未加载" })
            InfoRow("上次上下文", if (lastNCtx > 0) lastNCtx.toString() else "-")
            InfoRow("默认模型", defaultModel.ifEmpty { "未设置" })
            TextButton(onClick = onOpenModels) { Text("在模型页设置默认模型") }
            HorizontalDivider()

            OutlinedTextField(
                value = threads,
                onValueChange = { value -> threads = value.filter(Char::isDigit).take(2) },
                label = { Text("线程数") },
                supportingText = {
                    Text("0 = 自动（${DeviceInfo.cpuCores()} 核 - 1）；超过核心数不会更快")
                },
                singleLine = true,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                modifier = Modifier.fillMaxWidth(),
            )

            Text("KV 缓存精度", style = MaterialTheme.typography.bodyMedium)
            Row(
                modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                TuningChip("F16", kvType == EnginePrefs.KV_F16) { kvType = EnginePrefs.KV_F16 }
                TuningChip("Q8_0", kvType == EnginePrefs.KV_Q8_0) { kvType = EnginePrefs.KV_Q8_0 }
                TuningChip("Q4_0", kvType == EnginePrefs.KV_Q4_0) { kvType = EnginePrefs.KV_Q4_0 }
            }
            TuningHint(
                when (kvType) {
                    EnginePrefs.KV_F16 -> "精度最高、最占内存；大上下文时更容易内存不足。"
                    EnginePrefs.KV_Q4_0 -> "最省内存，长上下文也能放下，回答质量略降。"
                    else -> "默认值：质量与内存平衡，推荐。"
                },
            )

            Text("模型加载方式", style = MaterialTheme.typography.bodyMedium)
            Row(
                modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                TuningChip("自动", loadMode == EnginePrefs.LOAD_AUTO) { loadMode = EnginePrefs.LOAD_AUTO }
                TuningChip("mmap", loadMode == EnginePrefs.LOAD_MMAP) { loadMode = EnginePrefs.LOAD_MMAP }
                TuningChip("mlock", loadMode == EnginePrefs.LOAD_MLOCK) { loadMode = EnginePrefs.LOAD_MLOCK }
                TuningChip("mmap + mlock", loadMode == EnginePrefs.LOAD_MMAP_MLOCK) {
                    loadMode = EnginePrefs.LOAD_MMAP_MLOCK
                }
            }
            TuningHint(
                when (loadMode) {
                    EnginePrefs.LOAD_AUTO -> "由引擎决定：能映射就映射。"
                    EnginePrefs.LOAD_MMAP -> "省内存，但共享存储上的页面会被回收，解码可能变慢。"
                    EnginePrefs.LOAD_MLOCK -> "默认：模型常驻内存，解码最快，占用内存也最多。"
                    else -> "映射并锁定：兼顾按需读取与常驻。"
                },
            )

            OutlinedTextField(
                value = ctxCap,
                onValueChange = { value -> ctxCap = value.filter(Char::isDigit).take(6) },
                label = { Text("上下文上限") },
                supportingText = {
                    Text("0 = 不限制。路由端默认请求 8192；调小可省内存但会截断上下文。")
                },
                singleLine = true,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = gpuLayers,
                onValueChange = { value -> gpuLayers = value.filter(Char::isDigit).take(3) },
                label = { Text("GPU 层数") },
                supportingText = { Text("0 = 仅 CPU；GPU 加速版本可填 99 全部卸载。") },
                singleLine = true,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                modifier = Modifier.fillMaxWidth(),
            )
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(
                    onClick = {
                        engine.threads = threads.toIntOrNull() ?: 0
                        engine.kvType = kvType
                        engine.loadMode = loadMode
                        engine.ctxCap = ctxCap.toIntOrNull() ?: 0
                        engine.gpuLayers = gpuLayers.toIntOrNull() ?: 0
                        engineBaseline = engineDraft
                        UiMessages.show("已保存，下次加载模型时生效")
                    },
                    enabled = engineDirty,
                ) { Text("保存优化设置") }
                TextButton(
                    onClick = {
                        threads = "0"
                        kvType = EnginePrefs.KV_Q8_0
                        loadMode = EnginePrefs.LOAD_MLOCK
                        ctxCap = "0"
                        gpuLayers = "0"
                    },
                ) { Text("恢复默认值") }
            }
        }

        SectionCard("存储", icon = Icons.Filled.Storage) {
            InfoRow("模型目录", AppConfig.modelsDir(context).absolutePath)
            InfoRow("模型配额", formatBytes(AppConfig.MODEL_QUOTA_BYTES))
        }

        SectionCard("关于", icon = Icons.Filled.Info) {
            InfoRow("应用版本", appVersion(context))
            InfoRow("Worker", status.version.ifEmpty { "Rust 库未加载" })
            InfoRow("协议", "bicycle.v1")
        }

        OutlinedButton(
            onClick = { confirmClear = true },
            modifier = Modifier.fillMaxWidth(),
            colors = ButtonDefaults.outlinedButtonColors(
                contentColor = MaterialTheme.colorScheme.error,
            ),
        ) {
            Icon(Icons.Filled.Delete, contentDescription = null)
            Text("  清除配对")
        }
    }

    if (confirmClear) {
        ConfirmDialog(
            title = "清除配对？",
            text = "会停止服务并删除已保存的地址、token 和证书指纹。已同步的模型文件不会被删除。",
            confirmLabel = "清除",
            destructive = true,
            onConfirm = {
                confirmClear = false
                WorkerService.stop(context)
                store.clearPairing()
                name = store.clientName
                savedName = store.clientName
                WorkerState.refreshStatic(context)
                UiMessages.show("已清除配对")
            },
            onDismiss = { confirmClear = false },
        )
    }
}

@Composable
private fun TuningChip(label: String, selected: Boolean, onClick: () -> Unit) {
    FilterChip(selected = selected, onClick = onClick, label = { Text(label) })
}

/** One-line explanation of the currently selected tuning option. */
@Composable
private fun TuningHint(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@Composable
private fun PermissionRow(
    icon: ImageVector,
    title: String,
    detail: String,
    granted: Boolean,
    action: String,
    onAction: () -> Unit,
) {
    SettingsRow(
        icon = icon,
        title = title,
        subtitle = detail,
        // Tapping anywhere on the row opens the same settings as the button.
        onClick = if (granted) null else onAction,
        showChevron = false,
        trailing = {
            if (granted) {
                StatusChip("已允许", Tone.Ok)
            } else {
                TextButton(onClick = onAction) { Text(action) }
            }
        },
    )
}

private fun appVersion(context: Context): String = runCatching {
    val info = context.packageManager.getPackageInfo(context.packageName, 0)
    val code = if (Build.VERSION.SDK_INT >= 28) {
        info.longVersionCode
    } else {
        @Suppress("DEPRECATION")
        info.versionCode.toLong()
    }
    "${info.versionName ?: "?"} ($code)"
}.getOrDefault("-")

private fun openNotificationSettings(context: Context) {
    val intent = Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS)
        .putExtra(Settings.EXTRA_APP_PACKAGE, context.packageName)
    runCatching { context.startActivity(intent) }
}

private fun requestBatteryUnrestricted(context: Context) {
    val intent = Intent(
        Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
        Uri.parse("package:${context.packageName}"),
    )
    runCatching { context.startActivity(intent) }.onFailure {
        runCatching { context.startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)) }
    }
}

private fun openAllFilesSettings(context: Context) {
    val intent = Intent(
        Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
        Uri.parse("package:${context.packageName}"),
    )
    runCatching { context.startActivity(intent) }.onFailure {
        runCatching { context.startActivity(Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION)) }
    }
}
