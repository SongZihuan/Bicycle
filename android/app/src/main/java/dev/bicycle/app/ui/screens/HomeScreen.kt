package dev.bicycle.app.ui.screens

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.state.WorkerStatus
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.ConfirmDialog
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.LinkDiagnostics
import dev.bicycle.app.ui.components.PollWhileResumed
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusDot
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
        HeroCard(status)
        if (!status.paired) {
            SectionCard("开始使用") {
                Text(
                    "手机还没有配对。扫描 PC 端二维码，或手动填写路由端地址和配对信息。",
                    style = MaterialTheme.typography.bodyMedium,
                )
                Button(onClick = onOpenConnect, modifier = Modifier.fillMaxWidth()) {
                    Text("配对与连接")
                }
            }
        } else {
            RouterCard(status, onOpenConnect)
            ServiceCard(status)
        }
        DeviceCard(status)
        Spacer(Modifier.height(8.dp))
    }
}

@Composable
private fun HeroCard(status: WorkerStatus) {
    val sync = status.sync
    val failed = sync?.phase == "failed"
    val container = if (failed) {
        MaterialTheme.colorScheme.errorContainer
    } else {
        MaterialTheme.colorScheme.primaryContainer
    }
    val onContainer = if (failed) {
        MaterialTheme.colorScheme.onErrorContainer
    } else {
        MaterialTheme.colorScheme.onPrimaryContainer
    }
    val headline = when {
        sync?.phase == "downloading" -> "正在同步模型"
        sync?.phase == "verifying" -> "正在校验模型"
        failed -> "模型同步失败"
        status.online && status.llmConnected -> "运行中"
        status.online -> "已连接路由端"
        status.serviceRunning && !status.sessionRunning -> "推理服务未运行"
        status.serviceRunning && status.failedAttempts > 0 -> "正在重连路由端…"
        status.serviceRunning -> "正在连接路由端…"
        status.paired -> "已停止"
        else -> "尚未配对"
    }
    val detail = when {
        sync?.phase == "downloading" -> "${sync.modelId} · ${sync.percent}%"
        sync?.phase == "verifying" -> "${sync.modelId} · 校验文件完整性"
        failed -> sync.error.ifEmpty { "请稍后重试，或在 PC 端重新发起同步" }
        status.online && status.llmConnected -> status.activeModel.ifEmpty { "等待模型加载" }
        status.online -> "等待 :llm 推理进程"
        status.serviceRunning && !status.sessionRunning -> "点「重连」重新启动推理会话"
        status.serviceRunning && status.failedAttempts > 0 ->
            "第 ${status.failedAttempts} 次重试 · ${status.endpoint.ifEmpty { "未配置地址" }}"
        status.serviceRunning -> status.endpoint.ifEmpty { "未配置地址" }
        status.paired -> "启动服务后开始接受 PC 的推理任务"
        else -> "扫描 PC 端二维码即可配对"
    }
    Card(
        modifier = Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = container),
    ) {
        Column(Modifier.padding(20.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                StatusDot(connectionColor(status))
                Text(
                    headline,
                    style = MaterialTheme.typography.headlineSmall,
                    color = onContainer,
                )
            }
            Text(
                detail,
                style = MaterialTheme.typography.bodyMedium,
                color = onContainer.copy(alpha = 0.8f),
            )
            when (sync?.phase) {
                "downloading" -> LinearProgressIndicator(
                    progress = { sync.percent / 100f },
                    modifier = Modifier.fillMaxWidth().padding(top = 4.dp),
                )
                "verifying" -> LinearProgressIndicator(
                    modifier = Modifier.fillMaxWidth().padding(top = 4.dp),
                )
            }
        }
    }
}

@Composable
private fun RouterCard(status: WorkerStatus, onOpenConnect: () -> Unit) {
    SectionCard("路由端") {
        InfoRow("名称", status.routerName.ifEmpty { "未知" })
        InfoRow("地址", status.endpoint.ifEmpty { "未配置" })
        Row(verticalAlignment = Alignment.CenterVertically) {
            StatusDot(connectionColor(status))
            Text(
                if (status.online) "在线" else "离线或未连接",
                style = MaterialTheme.typography.bodyMedium,
                modifier = Modifier.padding(start = 8.dp),
            )
            Spacer(Modifier.weight(1f))
            TextButton(onClick = onOpenConnect) { Text("修改") }
        }
        if (!status.online && status.serviceRunning) {
            LinkDiagnostics(status.failedAttempts, status.linkError, status.retryInMs)
        }
    }
}

@Composable
private fun ServiceCard(status: WorkerStatus) {
    val context = LocalContext.current
    var confirmStop by remember { mutableStateOf(false) }
    SectionCard("推理服务") {
        InfoRow("服务", if (status.serviceRunning) "运行中" else "未运行")
        InfoRow("模型", status.activeModel.ifEmpty { "-" })
        InfoRow(":llm 进程", if (status.llmConnected) "已连接" else "未连接")

        val sync = status.sync
        if (sync != null) {
            HorizontalDivider()
            Text(
                when (sync.phase) {
                    "downloading" ->
                        "同步 ${sync.modelId} · ${formatBytes(sync.receivedBytes)} / ${formatBytes(sync.totalBytes)}"
                    "verifying" -> "校验 ${sync.modelId}…"
                    "done" -> "模型同步完成：${sync.modelId}"
                    "failed" -> "模型同步失败：${sync.error.ifEmpty { sync.modelId }}"
                    else -> "同步：${sync.phase}"
                },
                style = MaterialTheme.typography.bodySmall,
                color = if (sync.phase == "failed") {
                    MaterialTheme.colorScheme.error
                } else {
                    MaterialTheme.colorScheme.onSurfaceVariant
                },
            )
            if (sync.phase == "downloading") {
                LinearProgressIndicator(
                    progress = { sync.percent / 100f },
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        }

        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            if (status.serviceRunning) {
                OutlinedButton(
                    onClick = { confirmStop = true },
                    modifier = Modifier.weight(1f),
                ) { Text("停止") }
                Button(
                    onClick = {
                        WorkerService.restart(context)
                        UiMessages.show("正在重新连接")
                    },
                    modifier = Modifier.weight(1f),
                ) { Text("重连") }
            } else {
                Button(
                    onClick = {
                        WorkerService.start(context)
                        UiMessages.show("正在启动服务")
                    },
                    modifier = Modifier.weight(1f),
                ) { Text("启动服务") }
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
    SectionCard("设备") {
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
