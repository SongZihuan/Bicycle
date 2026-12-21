package dev.bicycle.app.ui.screens

import android.os.Build
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Info
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.BuildConfig
import dev.bicycle.app.core.DeviceInfo
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.SectionCard

/** 关于: version, build and device facts. */
@Composable
fun AboutScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val status by WorkerState.status.collectAsStateWithLifecycle()

    Column(
        modifier = modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        SectionCard("Bicycle Worker", icon = Icons.Filled.Info) {
            InfoRow("设备", DeviceInfo.defaultName())
            InfoRow("系统", "Android ${Build.VERSION.RELEASE} (SDK ${Build.VERSION.SDK_INT})")
            InfoRow("应用版本", DeviceInfo.appVersion(context).ifEmpty { "-" })
            InfoRow("构建", BuildConfig.GIT_HASH.ifEmpty { "-" })
            InfoRow("Worker", status.version.ifEmpty { "Rust 库未加载" })
            InfoRow("协议", "bicycle.v1")
        }

        Text(
            "手机端推理 worker：从 PC 路由端同步模型，在本地运行 llama.cpp。",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}
