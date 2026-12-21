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
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.BatteryFull
import androidx.compose.material.icons.filled.Folder
import androidx.compose.material.icons.filled.Notifications
import androidx.compose.material.icons.filled.PowerSettingsNew
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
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
import dev.bicycle.app.worker.WorkerService

/** 保活与权限: auto-start plus the system grants the foreground worker needs. */
@Composable
fun PermissionsScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val store = remember { PairingStore(context) }
    var autoStart by remember { mutableStateOf(store.autoStart) }
    // Bumped on resume so the rows re-read the system state after a trip to
    // the system settings or a permission dialog.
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
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        SectionCard("后台服务", icon = Icons.Filled.PowerSettingsNew) {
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

        SectionCard("系统权限", icon = Icons.Filled.Notifications) {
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
                detail = if (storageGranted) {
                    "模型写入共享存储 /sdcard/Bicycle/models"
                } else {
                    "未开启：模型存放在应用专属目录，卸载后会被删除"
                },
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
