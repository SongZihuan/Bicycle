package dev.bicycle.app.ui.screens

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.Storage
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import dev.bicycle.app.core.AppConfig
import dev.bicycle.app.state.ModelCatalog
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.formatBytes

/** 存储: where models live and how much room they take. */
@Composable
fun StorageScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    // Bumped on resume: syncs may have changed the files while we were away.
    var epoch by remember { mutableIntStateOf(0) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { epoch++ }
    val modelsDir = remember(epoch) { AppConfig.modelsDir(context).absolutePath }
    val storage = remember(epoch) { ModelCatalog.load(context) }

    Column(
        modifier = modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        SectionCard("模型存储", icon = Icons.Filled.Storage) {
            InfoRow(
                "模型目录",
                modelsDir,
                trailing = {
                    IconButton(
                        onClick = {
                            copyToClipboard(context, modelsDir)
                            UiMessages.show("已复制模型目录")
                        },
                    ) {
                        Icon(
                            Icons.Filled.ContentCopy,
                            contentDescription = "复制模型目录",
                            modifier = Modifier.size(18.dp),
                        )
                    }
                },
            )
            InfoRow("已下载模型", "${storage.models.count { it.installed }} 个")
            InfoRow("已用空间", formatBytes(storage.usedBytes))
            InfoRow("可用空间", formatBytes(storage.freeBytes))
            InfoRow("模型配额", formatBytes(storage.quotaBytes))
        }

        Text(
            "配额是软限制：同步新模型前会按 LRU 淘汰最久未使用的模型。",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

private fun copyToClipboard(context: Context, text: String) {
    val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        ?: return
    clipboard.setPrimaryClip(ClipData.newPlainText("模型目录", text))
}
