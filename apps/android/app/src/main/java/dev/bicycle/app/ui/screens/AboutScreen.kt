package dev.bicycle.app.ui.screens

import android.content.ClipData
import android.content.ClipboardManager
import android.os.Build
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.DeveloperBoard
import androidx.compose.material.icons.filled.Info
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.BuildConfig
import dev.bicycle.app.core.DeviceInfo
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.BicycleAppBadge
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.components.formatBytes
import dev.bicycle.app.ui.theme.BicycleThemeTokens

/** 关于: brand identity hero, version/protocol facts and copyable diagnostics. */
@Composable
fun AboutScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val tokens = BicycleThemeTokens.colors
    val status by WorkerState.status.collectAsStateWithLifecycle()
    val appVer = remember { DeviceInfo.appVersion(context).ifEmpty { "-" } }
    val totalRam = remember { DeviceInfo.totalMemoryBytes(context) }

    fun copyDiagnostics() {
        val report = buildString {
            appendLine("Bicycle Worker Android")
            appendLine("App Version: $appVer (${BuildConfig.GIT_HASH})")
            appendLine("Worker Core: ${status.version.ifEmpty { "not loaded" }}")
            appendLine("Protocol: bicycle.v1")
            appendLine("Device: ${DeviceInfo.defaultName()} (${DeviceInfo.primaryAbi()})")
            appendLine("OS: Android ${Build.VERSION.RELEASE} (SDK ${Build.VERSION.SDK_INT})")
            appendLine("CPU Cores: ${DeviceInfo.cpuCores()}")
            if (totalRam > 0) appendLine("Total RAM: ${formatBytes(totalRam)}")
        }.trim()
        context.getSystemService(ClipboardManager::class.java)
            ?.setPrimaryClip(ClipData.newPlainText("Bicycle 诊断信息", report))
        UiMessages.show("已复制诊断信息")
    }

    Column(
        modifier = modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        // Brand Identity Hero Card
        val shape = RoundedCornerShape(20.dp)
        Surface(
            modifier = Modifier.fillMaxWidth(),
            shape = shape,
            color = tokens.cardSurface,
            border = BorderStroke(1.dp, tokens.brandBorder),
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(
                        Brush.horizontalGradient(
                            colors = listOf(tokens.heroGradientStart, tokens.heroGradientEnd),
                        ),
                    )
                    .padding(vertical = 24.dp, horizontal = 20.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                BicycleAppBadge(boxSize = 64.dp)
                Text("Bicycle Worker", style = MaterialTheme.typography.headlineSmall)
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    StatusChip("v$appVer", Tone.Brand, mono = true)
                    StatusChip(BuildConfig.GIT_HASH.ifEmpty { "dev" }, Tone.Neutral, mono = true)
                }
                Text(
                    "把手机变成局域网大模型推理节点，由 PC 路由端统一调度并对外提供 OpenAI / Anthropic 兼容服务。",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    textAlign = TextAlign.Center,
                )
            }
        }

        SectionCard("版本与协议", icon = Icons.Filled.Info) {
            InfoRow("应用版本", appVer, mono = true)
            InfoRow("Git 构建号", BuildConfig.GIT_HASH.ifEmpty { "-" }, mono = true)
            InfoRow("Rust 核心", status.version.ifEmpty { "Rust 库未加载" }, mono = true)
            InfoRow("通信协议", "bicycle.v1 (gRPC + TLS)", mono = true)
        }

        SectionCard("本机硬件规格", icon = Icons.Filled.DeveloperBoard) {
            InfoRow("设备型号", DeviceInfo.defaultName())
            InfoRow("Android 系统", "Android ${Build.VERSION.RELEASE} (SDK ${Build.VERSION.SDK_INT})")
            InfoRow("指令集架构", DeviceInfo.primaryAbi().ifEmpty { "-" }, mono = true)
            InfoRow("CPU 核心数", "${DeviceInfo.cpuCores()} 核")
            if (totalRam > 0) {
                InfoRow("物理内存", formatBytes(totalRam), mono = true)
            }
        }

        FilledTonalButton(
            onClick = { copyDiagnostics() },
            modifier = Modifier.fillMaxWidth().height(44.dp),
            shape = RoundedCornerShape(12.dp),
        ) {
            Icon(Icons.Filled.ContentCopy, contentDescription = null)
            Spacer(Modifier.width(8.dp))
            Text("复制设备与版本诊断信息")
        }

        Spacer(Modifier.height(4.dp))
    }
}
