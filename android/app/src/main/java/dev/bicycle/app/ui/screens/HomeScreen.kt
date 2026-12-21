package dev.bicycle.app.ui.screens

import androidx.compose.animation.Crossfade
import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.animateContentSize
import androidx.compose.animation.core.tween
import androidx.compose.foundation.clickable
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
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
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.BatteryFull
import androidx.compose.material.icons.filled.ChevronRight
import androidx.compose.material.icons.filled.CloudDownload
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.Memory
import androidx.compose.material.icons.filled.PhoneAndroid
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.StopCircle
import androidx.compose.material.icons.filled.Thermostat
import androidx.compose.material3.Button
import androidx.compose.material3.ElevatedCard
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.state.SyncStatus
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.state.WorkerStatus
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.ConfirmDialog
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.LeadingIcon
import dev.bicycle.app.ui.components.LinkDiagnostics
import dev.bicycle.app.ui.components.Metric
import dev.bicycle.app.ui.components.PageTitle
import dev.bicycle.app.ui.components.PollWhileResumed
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.StatusDot
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.components.formatBytes
import dev.bicycle.app.worker.WorkerService
import java.util.Locale

/** 概览: connection state, model sync and service controls. */
@Composable
fun HomeScreen(onOpenConnect: () -> Unit, modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val status by WorkerState.status.collectAsStateWithLifecycle()

    // Battery, temperature and the service flag change outside the session
    // ticker; poll them only while this page is actually visible.
    PollWhileResumed(2_000) { WorkerState.refreshStatic(context) }

    Column(
        modifier = modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        PageTitle("概览", "连接、模型与设备状态")
        ConnectionHero(status, onOpenConnect)
        if (!status.paired) {
            SectionCard("开始使用", icon = Icons.Filled.Link) {
                Text(
                    "手机还没有配对。扫描 PC 端二维码，或手动填写路由端地址和配对信息。",
                    style = MaterialTheme.typography.bodyMedium,
                )
                Button(onClick = onOpenConnect, modifier = Modifier.fillMaxWidth()) {
                    Text("配对与连接")
                }
            }
        } else {
            ModelCard(status)
            ServiceActions(status)
            DeviceCard(status)
        }
        Spacer(Modifier.height(8.dp))
    }
}

/** Router link summary; tapping it opens the pairing page. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ConnectionHero(status: WorkerStatus, onOpenConnect: () -> Unit) {
    val headline = when {
        status.online && status.llmConnected -> "已连接"
        status.online -> "已连接路由端"
        status.serviceRunning && !status.sessionRunning -> "推理服务未运行"
        status.serviceRunning && status.failedAttempts > 0 -> "正在重连路由端…"
        status.serviceRunning -> "正在连接路由端…"
        status.paired -> "服务已停止"
        else -> "尚未配对"
    }
    val detail = when {
        status.online && status.llmConnected ->
            "${status.routerName.ifEmpty { "路由端" }} · 推理就绪"
        status.online ->
            "${status.routerName.ifEmpty { "路由端" }} · 等待 :llm 推理进程"
        status.serviceRunning && !status.sessionRunning -> "点「重连」重新启动推理会话"
        status.serviceRunning && status.failedAttempts > 0 ->
            "第 ${status.failedAttempts} 次重试 · ${status.endpoint.ifEmpty { "未配置地址" }}"
        status.serviceRunning -> status.endpoint.ifEmpty { "未配置地址" }
        status.paired -> "启动服务后开始接受 PC 的推理任务"
        else -> "扫描 PC 端二维码即可配对"
    }
    val chip = when {
        status.online -> "已连接" to Tone.Ok
        status.serviceRunning -> "连接中" to Tone.Warn
        status.paired -> "已停止" to Tone.Neutral
        else -> "未配对" to Tone.Neutral
    }
    val dotColor by animateColorAsState(
        targetValue = connectionColor(status),
        animationSpec = tween(300),
        label = "connection-dot",
    )
    ElevatedCard(
        modifier = Modifier.fillMaxWidth().clickable(onClick = onOpenConnect),
    ) {
        Column(
            // Diagnostics appear and disappear with the link state: animate
            // the height so the page below does not jump.
            Modifier.padding(18.dp).animateContentSize(),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                LeadingIcon(
                    icon = if (status.online) Icons.Filled.Link else Icons.Filled.PhoneAndroid,
                    tint = if (status.online) {
                        MaterialTheme.colorScheme.onPrimaryContainer
                    } else {
                        MaterialTheme.colorScheme.onSurfaceVariant
                    },
                    container = if (status.online) {
                        MaterialTheme.colorScheme.primaryContainer
                    } else {
                        MaterialTheme.colorScheme.surfaceVariant
                    },
                )
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        StatusDot(dotColor)
                        // Fade between states (连接中 -> 已连接) instead of
                        // swapping the text abruptly.
                        Crossfade(
                            targetState = headline,
                            animationSpec = tween(180),
                            label = "headline",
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
                        detail,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                Icon(
                    Icons.Filled.ChevronRight,
                    contentDescription = null,
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            // Wraps instead of clipping on narrow screens or with large fonts.
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                StatusChip(chip.first, chip.second)
                if (status.online) {
                    StatusChip("${status.batteryPercent}% 电量", Tone.Neutral)
                    if (status.temperatureC > 0f) {
                        StatusChip(
                            String.format(Locale.US, "%.0f°C", status.temperatureC),
                            Tone.Neutral,
                        )
                    }
                }
            }
            if (!status.online && status.serviceRunning) {
                LinkDiagnostics(status.failedAttempts, status.linkError, status.retryInMs)
            }
        }
    }
}

/** Loaded model, live metrics and the sync progress of the active transfer. */
@Composable
private fun ModelCard(status: WorkerStatus) {
    val sync = status.sync
    val loaded = status.activeModel.isNotEmpty() && status.llmConnected
    val chip = when {
        sync?.phase == "downloading" -> "同步中" to Tone.Warn
        sync?.phase == "verifying" -> "校验中" to Tone.Warn
        sync?.phase == "failed" -> "同步失败" to Tone.Error
        loaded -> "已加载" to Tone.Ok
        else -> "未加载" to Tone.Neutral
    }
    SectionCard(
        title = "当前模型",
        icon = Icons.Filled.Memory,
        trailing = { StatusChip(chip.first, chip.second) },
    ) {
        Text(
            status.activeModel.ifEmpty { "未加载模型" },
            style = MaterialTheme.typography.titleLarge,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
        )
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceEvenly) {
            Metric(
                Icons.Filled.Memory,
                if (status.llmConnected) "已连接" else "未连接",
                ":llm 进程",
            )
            Metric(Icons.Filled.BatteryFull, "${status.batteryPercent}%", "电量")
            Metric(
                Icons.Filled.Thermostat,
                if (status.temperatureC > 0f) {
                    String.format(Locale.US, "%.0f°C", status.temperatureC)
                } else {
                    "-"
                },
                "电池温度",
            )
        }
        if (sync != null) {
            HorizontalDivider()
            SyncProgress(sync)
        }
    }
}

@Composable
private fun SyncProgress(sync: SyncStatus) {
    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Icon(
                Icons.Filled.CloudDownload,
                contentDescription = null,
                modifier = Modifier.size(16.dp),
                tint = MaterialTheme.colorScheme.primary,
            )
            Spacer(Modifier.width(6.dp))
            Text("同步模型", style = MaterialTheme.typography.titleSmall, modifier = Modifier.weight(1f))
            if (sync.totalBytes > 0) {
                Text(
                    "${sync.percent}%",
                    style = MaterialTheme.typography.titleSmall,
                    color = MaterialTheme.colorScheme.primary,
                )
            }
        }
        Text(
            sync.modelId,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        when (sync.phase) {
            "downloading" -> {
                LinearProgressIndicator(
                    progress = { sync.percent / 100f },
                    modifier = Modifier.fillMaxWidth(),
                )
                Text(
                    "${formatBytes(sync.receivedBytes)} / ${formatBytes(sync.totalBytes)}",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            "verifying" -> {
                LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
                Text(
                    "正在校验文件完整性…",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            "failed" -> Text(
                sync.error.ifEmpty { "同步失败，请在 PC 端重新发起" },
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.error,
            )
            "done" -> Text(
                "同步完成",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

/** Start / stop / reconnect, the primary actions of this page. */
@Composable
private fun ServiceActions(status: WorkerStatus) {
    val context = LocalContext.current
    var confirmStop by remember { mutableStateOf(false) }
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        if (status.serviceRunning) {
            OutlinedButton(
                onClick = { confirmStop = true },
                modifier = Modifier.weight(1f),
            ) {
                Icon(Icons.Filled.StopCircle, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(6.dp))
                Text("停止")
            }
            Button(
                onClick = {
                    WorkerService.restart(context)
                    UiMessages.show("正在重新连接")
                },
                modifier = Modifier.weight(1f),
            ) {
                Icon(Icons.Filled.Refresh, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(6.dp))
                Text("重连")
            }
        } else {
            Button(
                onClick = {
                    WorkerService.start(context)
                    UiMessages.show("正在启动服务")
                },
                modifier = Modifier.fillMaxWidth(),
            ) {
                Icon(Icons.Filled.PlayArrow, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(Modifier.width(6.dp))
                Text("启动服务")
            }
        }
    }

    if (confirmStop) {
        ConfirmDialog(
            title = "停止推理服务？",
            text = "正在进行的生成会中断，手机将不再接受 PC 的推理请求，直到重新启动服务。",
            confirmLabel = "停止",
            destructive = true,
            onConfirm = {
                confirmStop = false
                WorkerService.stop(context)
                UiMessages.show("正在停止服务")
            },
            onDismiss = { confirmStop = false },
        )
    }
}

@Composable
private fun DeviceCard(status: WorkerStatus) {
    val batteryLow = status.batteryPercent in 1..20
    val batteryWarn = status.batteryPercent in 21..40
    val tempHigh = status.temperatureC >= 45f
    val tempWarn = status.temperatureC >= 40f
    SectionCard("设备", icon = Icons.Filled.PhoneAndroid) {
        InfoRow(
            "电量",
            "${status.batteryPercent}%",
            valueColor = when {
                batteryLow -> MaterialTheme.colorScheme.error
                batteryWarn -> MaterialTheme.colorScheme.tertiary
                else -> Color.Unspecified
            },
        )
        InfoRow(
            "电池温度",
            if (status.temperatureC > 0f) {
                String.format(Locale.US, "%.1f °C", status.temperatureC)
            } else {
                "-"
            },
            valueColor = when {
                tempHigh -> MaterialTheme.colorScheme.error
                tempWarn -> MaterialTheme.colorScheme.tertiary
                else -> Color.Unspecified
            },
        )
        if (batteryLow) {
            Text(
                "电量偏低，长时间推理可能被系统中断。",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.error,
            )
        }
        if (tempHigh) {
            Text(
                "电池温度偏高，建议降低负载或让手机散热。",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.error,
            )
        }
        InfoRow("Rust 库", if (status.nativeAvailable) "已加载" else "未加载")
        if (status.version.isNotEmpty()) InfoRow("版本", status.version)
    }
}

@Composable
private fun connectionColor(status: WorkerStatus): Color {
    val dark = isSystemInDarkTheme()
    return when {
        status.online -> if (dark) Color(0xFF9BE7A8) else Color(0xFF2E7D32)
        status.serviceRunning -> MaterialTheme.colorScheme.tertiary
        else -> MaterialTheme.colorScheme.outline
    }
}
