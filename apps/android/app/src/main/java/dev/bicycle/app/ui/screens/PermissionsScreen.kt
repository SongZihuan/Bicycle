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
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.BatteryFull
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Folder
import androidx.compose.material.icons.filled.Notifications
import androidx.compose.material.icons.filled.PowerSettingsNew
import androidx.compose.material.icons.filled.Security
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import dev.bicycle.app.pairing.PairingStore
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.SettingsRow
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.worker.WorkerService

/** 保活与权限: readiness scorecard, auto-start toggle and system background grants. */
@Composable
fun PermissionsScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val store = remember { PairingStore(context) }
    var autoStart by remember { mutableStateOf(store.autoStart) }
    var epoch by remember { mutableIntStateOf(0) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { epoch++ }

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

    val grantedCount = listOf(notificationGranted, batteryUnrestricted, storageGranted).count { it }
    val allGranted = grantedCount == 3

    val notificationLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { epoch++ }
    val storageLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { epoch++ }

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
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        SectionCard(
            title = if (allGranted) "后台运行环境已完全就绪" else "建议完善后台保活权限",
            icon = if (allGranted) Icons.Filled.CheckCircle else Icons.Filled.Security,
            iconTone = if (allGranted) Tone.Ok else Tone.Warn,
            highlighted = !allGranted,
            trailing = {
                StatusChip(
                    "$grantedCount / 3 已开启",
                    tone = if (allGranted) Tone.Ok else Tone.Warn,
                )
            },
        ) {
            Text(
                if (allGranted) {
                    "常驻通知、电池无限制与共享存储权限均已授予，熄屏期间可稳定维持 gRPC 心跳、模型下载与本地推理。"
                } else {
                    "手机作为推理节点需要在锁屏与后台长时间执行高负载计算，未授权的项目可能导致系统休眠断连。"
                },
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }

        SectionCard("服务自启策略", icon = Icons.Filled.PowerSettingsNew) {
            SettingsRow(
                icon = Icons.Filled.PowerSettingsNew,
                title = "自动启动推理服务",
                subtitle = "打开 App、系统开机或应用升级后自动连接已配对的路由端",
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

        SectionCard("系统权限清单", icon = Icons.Filled.Notifications) {
            PermissionRow(
                icon = Icons.Filled.Notifications,
                title = "常驻状态栏通知",
                detail = if (notificationGranted) {
                    "前台服务状态、同步进度及快捷停止/重连按钮显示在通知栏"
                } else {
                    "Android 13+ 前台常驻服务必须开启通知权限"
                },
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
            HorizontalDivider(color = BicycleThemeTokens.colors.cardBorder)
            PermissionRow(
                icon = Icons.Filled.BatteryFull,
                title = "电池优化白名单（无限制）",
                detail = if (batteryUnrestricted) {
                    "已加入省电白名单，锁屏后 CPU / Wi-Fi 不会被系统强制休眠"
                } else {
                    "强烈建议设为“不限制”，防止后台推理或模型同步被系统杀进程"
                },
                granted = batteryUnrestricted,
                action = "去设置",
                onAction = { requestBatteryUnrestricted(context) },
            )
            HorizontalDivider(color = BicycleThemeTokens.colors.cardBorder)
            PermissionRow(
                icon = Icons.Filled.Folder,
                title = "共享存储访问",
                detail = if (storageGranted) {
                    "模型保存在公共目录 /sdcard/Bicycle/models，重装应用不丢失权重"
                } else {
                    "未开启：模型暂存在应用私有目录，卸载 App 时会一并清除"
                },
                granted = storageGranted,
                action = "去授权",
                onAction = {
                    if (Build.VERSION.SDK_INT >= 30) {
                        openAllFilesSettings(context)
                    } else {
                        storageLauncher.launch(Manifest.permission.READ_EXTERNAL_STORAGE)
                    }
                },
            )
        }
    }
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
        iconTone = if (granted) Tone.Ok else Tone.Warn,
        title = title,
        subtitle = detail,
        onClick = if (granted) null else onAction,
        showChevron = false,
        trailing = {
            if (granted) {
                StatusChip("已就绪", Tone.Ok)
            } else {
                FilledTonalButton(
                    onClick = onAction,
                    shape = RoundedCornerShape(10.dp),
                    contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                ) {
                    Text(action, style = MaterialTheme.typography.labelMedium)
                }
            }
        },
    )
}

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
