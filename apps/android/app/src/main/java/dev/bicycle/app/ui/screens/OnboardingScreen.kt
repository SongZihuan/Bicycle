package dev.bicycle.app.ui.screens

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.PowerManager
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.BatteryFull
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Folder
import androidx.compose.material.icons.filled.Notifications
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.Security
import androidx.compose.material.icons.filled.Storage
import androidx.compose.material3.Button
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import dev.bicycle.app.ModelStorage
import dev.bicycle.app.core.AppConfig
import dev.bicycle.app.ui.components.BicycleAppBadge
import dev.bicycle.app.ui.components.LeadingIcon
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.SectionHeader
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily

/**
 * First-launch setup guide.
 *
 * Shared storage access is mandatory: models live in public
 * `<volume>/Bicycle/models` so reinstalling/updating the app never loses
 * multi-GB weights, and the app no longer silently falls back to private
 * storage (which split `state.json` between directories and caused repeated
 * downloads / inconsistent model state). Notifications and battery exemption
 * are recommended steps the user may finish later in 设置 → 保活与权限.
 */
@Composable
fun OnboardingScreen(
    alreadyCompleted: Boolean,
    onComplete: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val tokens = BicycleThemeTokens.colors
    var epoch by remember { mutableIntStateOf(0) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { epoch++ }

    val storageGranted = remember(epoch) { ModelStorage.hasPublicAccess(context) }
    val notificationGranted = remember(epoch) {
        Build.VERSION.SDK_INT < 33 ||
            context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) ==
            PackageManager.PERMISSION_GRANTED
    }
    val batteryUnrestricted = remember(epoch) {
        context.getSystemService(PowerManager::class.java)
            ?.isIgnoringBatteryOptimizations(context.packageName) == true
    }
    val storagePath = remember(epoch) { AppConfig.publicDir(context).absolutePath }

    val legacyStorageLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) { epoch++ }
    val notificationLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { epoch++ }

    Box(
        modifier = modifier
            .fillMaxSize()
            .background(
                Brush.verticalGradient(
                    colors = listOf(
                        tokens.heroGradientStart,
                        MaterialTheme.colorScheme.background,
                        MaterialTheme.colorScheme.background,
                    ),
                ),
            ),
    ) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .systemBarsPadding()
                .padding(horizontal = 18.dp, vertical = 18.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            BrandHeader(alreadyCompleted = alreadyCompleted)

            if (alreadyCompleted) {
                SectionCard(
                    title = "共享存储权限已失效",
                    icon = Icons.Filled.Security,
                    iconTone = Tone.Warn,
                    highlighted = true,
                    trailing = { StatusChip("需要重新授权", Tone.Warn) },
                ) {
                    Text(
                        "推理服务已暂停。模型固定保存在公共目录中，重新开启共享存储权限后会自动继续进入应用。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            } else {
                ProgressCard(
                    storageGranted = storageGranted,
                    notificationGranted = notificationGranted,
                    batteryUnrestricted = batteryUnrestricted,
                )
            }

            SectionHeader("必需授权")
            PermissionGuideCard(
                icon = Icons.Filled.Folder,
                title = "共享存储访问（必需）",
                granted = storageGranted,
                grantedLabel = "已授权",
                actionLabel = if (Build.VERSION.SDK_INT >= 30) "去开启所有文件访问" else "授权存储权限",
                detail = if (storageGranted) {
                    "模型将保存在公共目录，更新或卸载重装 App 都不会丢失权重。"
                } else {
                    "模型权重体积很大，需要保存到公共目录。未授权前无法进入应用、启动推理服务或同步模型。"
                },
                extra = {
                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(RoundedCornerShape(10.dp))
                                .background(tokens.cardSurfaceSubtle)
                                .padding(horizontal = 10.dp, vertical = 8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Icon(
                                Icons.Filled.Storage,
                                contentDescription = null,
                                tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                modifier = Modifier.size(15.dp),
                            )
                            Text(
                                storagePath,
                                style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                maxLines = 2,
                            )
                        }
                        Text(
                            if (Build.VERSION.SDK_INT >= 30) {
                                "将打开系统的「所有文件访问权限」页面，请找到 Bicycle Worker 并允许。"
                            } else {
                                "请在系统弹窗中允许读写存储空间。"
                            },
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                },
                onAction = {
                    if (Build.VERSION.SDK_INT >= 30) {
                        ModelStorage.openAllFilesSettings(context)
                    } else {
                        legacyStorageLauncher.launch(
                            arrayOf(
                                Manifest.permission.READ_EXTERNAL_STORAGE,
                                Manifest.permission.WRITE_EXTERNAL_STORAGE,
                            ),
                        )
                    }
                },
                highlighted = !storageGranted,
            )

            if (!alreadyCompleted) {
                SectionHeader("推荐设置（可稍后开启）")
                PermissionGuideCard(
                    icon = Icons.Filled.Notifications,
                    title = "常驻状态栏通知",
                    granted = notificationGranted,
                    grantedLabel = "已开启",
                    actionLabel = "开启通知",
                    detail = if (notificationGranted) {
                        "用于显示模型同步进度、推理状态和快捷停止/重连按钮。"
                    } else {
                        "Android 13+ 需要通知权限，前台推理服务、模型下载进度与快捷操作才会显示在状态栏。"
                    },
                    onAction = {
                        if (Build.VERSION.SDK_INT >= 33) {
                            notificationLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
                        } else {
                            openNotificationSettings(context)
                        }
                    },
                )
                PermissionGuideCard(
                    icon = Icons.Filled.BatteryFull,
                    title = "电池优化白名单",
                    granted = batteryUnrestricted,
                    grantedLabel = "已解除限制",
                    actionLabel = "去设置",
                    detail = if (batteryUnrestricted) {
                        "锁屏后 CPU / Wi-Fi 不会被系统休眠，可稳定维持推理与同步。"
                    } else {
                        "建议设为「不限制」，防止锁屏或高负载推理时被系统省电策略中断。"
                    },
                    onAction = { requestBatteryUnrestricted(context) },
                )
            }

            SectionCard(title = "接下来", icon = Icons.Filled.PlayArrow) {
                Text(
                    "完成存储授权后，即可进入首页扫码或通过局域网发现与 PC 路由器配对；已下载到旧私有目录的模型会自动迁移到公共目录，无需重新下载。",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            Spacer(Modifier.height(2.dp))
            Button(
                onClick = onComplete,
                enabled = storageGranted,
                modifier = Modifier
                    .fillMaxWidth()
                    .height(50.dp),
                shape = RoundedCornerShape(14.dp),
            ) {
                Icon(
                    if (storageGranted) Icons.Filled.CheckCircle else Icons.Filled.Folder,
                    contentDescription = null,
                    modifier = Modifier.size(18.dp),
                )
                Spacer(Modifier.width(8.dp))
                Text(
                    when {
                        !storageGranted -> "请先完成共享存储授权"
                        alreadyCompleted -> "已恢复授权，正在进入应用"
                        else -> "完成设置，进入应用"
                    },
                    style = MaterialTheme.typography.labelLarge,
                )
            }
            if (!storageGranted) {
                Text(
                    "授权完成后回到本页，按钮会自动变为可点击。",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    textAlign = TextAlign.Center,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
            Spacer(Modifier.height(6.dp))
        }
    }
}

@Composable
private fun BrandHeader(alreadyCompleted: Boolean) {
    val tokens = BicycleThemeTokens.colors
    Column(
        modifier = Modifier.fillMaxWidth(),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            BicycleAppBadge(boxSize = 48.dp)
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(
                    if (alreadyCompleted) "Bicycle Worker" else "欢迎使用 Bicycle Worker",
                    style = MaterialTheme.typography.headlineSmall,
                )
                Text(
                    "让手机成为本地推理节点",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(14.dp))
                .background(tokens.brandContainer.copy(alpha = 0.7f))
                .padding(horizontal = 14.dp, vertical = 12.dp),
        ) {
            Text(
                if (alreadyCompleted) {
                    "重新开启共享存储权限后立即恢复使用，已有模型不会丢失或重新下载。"
                } else {
                    "首次使用前请完成下面两步引导：先把模型保存位置授权到公共存储，再按需开启后台保活权限。"
                },
                style = MaterialTheme.typography.bodySmall,
                color = tokens.onBrandContainer,
            )
        }
    }
}

@Composable
private fun ProgressCard(
    storageGranted: Boolean,
    notificationGranted: Boolean,
    batteryUnrestricted: Boolean,
) {
    val tokens = BicycleThemeTokens.colors
    val readyCount = listOf(storageGranted, notificationGranted, batteryUnrestricted).count { it }
    SectionCard(
        title = if (storageGranted) "基础权限已就绪" else "完成初始化设置",
        icon = if (storageGranted) Icons.Filled.CheckCircle else Icons.Filled.Security,
        iconTone = if (storageGranted) Tone.Ok else Tone.Warn,
        trailing = {
            StatusChip(
                "$readyCount / 3 已开启",
                if (readyCount == 3) Tone.Ok else Tone.Warn,
            )
        },
    ) {
        HorizontalDivider(color = tokens.cardBorder)
        GuideStep(
            number = "1",
            title = "共享存储授权",
            detail = if (storageGranted) "已就绪 · 模型保存到公共目录" else "必需 · 未授权无法进入应用",
            done = storageGranted,
            required = true,
        )
        GuideStep(
            number = "2",
            title = "通知与后台保活",
            detail = if (notificationGranted && batteryUnrestricted) {
                "已就绪 · 适合长时间后台推理"
            } else {
                "推荐 · 可稍后在设置中开启"
            },
            done = notificationGranted && batteryUnrestricted,
            required = false,
        )
        GuideStep(
            number = "3",
            title = "配对 PC 路由器",
            detail = "进入首页后扫码或局域网发现",
            done = false,
            required = false,
        )
    }
}

@Composable
private fun GuideStep(
    number: String,
    title: String,
    detail: String,
    done: Boolean,
    required: Boolean,
) {
    val tokens = BicycleThemeTokens.colors
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Box(
            modifier = Modifier
                .size(22.dp)
                .clip(RoundedCornerShape(50))
                .background(if (done) tokens.okContainer else tokens.brandContainer),
            contentAlignment = Alignment.Center,
        ) {
            Text(
                number,
                style = MaterialTheme.typography.labelSmall.copy(
                    fontFamily = MonoFontFamily,
                    fontWeight = FontWeight.Bold,
                ),
                color = if (done) tokens.onOkContainer else tokens.onBrandContainer,
            )
        }
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
            Text(title, style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold))
            Text(
                detail,
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        if (required && !done) StatusChip("必需", Tone.Warn)
        else if (done) StatusChip("完成", Tone.Ok)
    }
}

@Composable
private fun PermissionGuideCard(
    icon: ImageVector,
    title: String,
    granted: Boolean,
    grantedLabel: String,
    actionLabel: String,
    detail: String,
    onAction: () -> Unit,
    highlighted: Boolean = false,
    extra: (@Composable () -> Unit)? = null,
) {
    val tokens = BicycleThemeTokens.colors
    SectionCard(
        title = title,
        icon = icon,
        iconTone = if (granted) Tone.Ok else Tone.Warn,
        highlighted = highlighted,
        trailing = {
            if (granted) StatusChip(grantedLabel, Tone.Ok, withDot = true)
            else StatusChip("待开启", Tone.Warn)
        },
    ) {
        Text(
            detail,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        if (extra != null) extra()
        if (!granted) {
            FilledTonalButton(
                onClick = onAction,
                modifier = Modifier.fillMaxWidth(),
                shape = RoundedCornerShape(12.dp),
                contentPadding = PaddingValues(horizontal = 14.dp, vertical = 10.dp),
            ) {
                LeadingIcon(icon = icon, boxSize = 22.dp, tone = Tone.Brand)
                Spacer(Modifier.width(8.dp))
                Text(actionLabel, style = MaterialTheme.typography.labelLarge)
            }
        } else if (highlighted) {
            HorizontalDivider(color = tokens.cardBorder)
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Icon(
                    Icons.Filled.CheckCircle,
                    contentDescription = null,
                    tint = tokens.ok,
                    modifier = Modifier.size(16.dp),
                )
                Text(
                    "共享存储已就绪，可以继续",
                    style = MaterialTheme.typography.labelMedium,
                    color = tokens.onOkContainer,
                )
            }
        }
    }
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
