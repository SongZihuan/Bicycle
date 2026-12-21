package dev.bicycle.app.ui.screens

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Info
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.Notifications
import androidx.compose.material.icons.filled.Palette
import androidx.compose.material.icons.filled.PhoneAndroid
import androidx.compose.material.icons.filled.Storage
import androidx.compose.material.icons.filled.Tune
import androidx.compose.material3.HorizontalDivider
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.pairing.PairingStore
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.ConfirmDialog
import dev.bicycle.app.ui.components.PageTitle
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.SettingsRow
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.worker.WorkerService

/**
 * 设置: a pure menu. Every entry opens its own detail page so each concern
 * (appearance, permissions, storage…) keeps its own state and layout.
 */
@Composable
fun SettingsScreen(
    onOpenDeviceName: () -> Unit,
    onOpenAppearance: () -> Unit,
    onOpenConnect: () -> Unit,
    onOpenTuning: () -> Unit,
    onOpenPermissions: () -> Unit,
    onOpenStorage: () -> Unit,
    onOpenAbout: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val store = remember { PairingStore(context) }
    val status by WorkerState.status.collectAsStateWithLifecycle()
    // Re-read on resume: the name may have been edited on its detail page.
    var clientName by remember { mutableStateOf(store.clientName) }
    var confirmClear by remember { mutableStateOf(false) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) {
        clientName = store.clientName
        WorkerState.refreshStatic(context)
    }

    Column(
        modifier = modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        PageTitle("设置", "设备、外观、权限与模型优化")

        SectionCard("设备", icon = Icons.Filled.PhoneAndroid) {
            SettingsRow(
                icon = Icons.Filled.PhoneAndroid,
                title = "设备名称",
                subtitle = clientName,
                onClick = onOpenDeviceName,
            )
            HorizontalDivider()
            SettingsRow(
                icon = Icons.Filled.Palette,
                title = "外观",
                subtitle = "主题与深色模式",
                onClick = onOpenAppearance,
            )
        }

        SectionCard("服务", icon = Icons.Filled.Link) {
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
                icon = Icons.Filled.Tune,
                title = "模型优化",
                subtitle = "线程、KV 缓存、加载方式与上下文上限",
                onClick = onOpenTuning,
            )
            HorizontalDivider()
            SettingsRow(
                icon = Icons.Filled.Notifications,
                title = "保活与权限",
                subtitle = "自动启动、通知、电池优化与存储访问",
                onClick = onOpenPermissions,
            )
        }

        SectionCard("信息", icon = Icons.Filled.Info) {
            SettingsRow(
                icon = Icons.Filled.Storage,
                title = "存储",
                subtitle = "模型目录、已用与可用空间",
                onClick = onOpenStorage,
            )
            HorizontalDivider()
            SettingsRow(
                icon = Icons.Filled.Info,
                title = "关于",
                subtitle = "版本、设备与协议信息",
                onClick = onOpenAbout,
            )
        }

        SectionCard {
            SettingsRow(
                icon = Icons.Filled.Delete,
                title = "清除配对",
                subtitle = "删除地址、token 和证书指纹",
                onClick = { confirmClear = true },
            )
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
                clientName = store.clientName
                WorkerState.refreshStatic(context)
                UiMessages.show("已清除配对")
            },
            onDismiss = { confirmClear = false },
        )
    }
}
