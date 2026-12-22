package dev.bicycle.app.ui.screens

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Folder
import androidx.compose.material.icons.filled.Storage
import androidx.compose.material3.HorizontalDivider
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
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import dev.bicycle.app.core.AppConfig
import dev.bicycle.app.state.ModelCatalog
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.components.formatBytes
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily

/** 存储: visual capacity meter, directory path and LRU quota facts. */
@Composable
fun StorageScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val tokens = BicycleThemeTokens.colors
    var epoch by remember { mutableIntStateOf(0) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { epoch++ }

    val modelsDir = remember(epoch) { AppConfig.modelsDir(context).absolutePath }
    val storage = remember(epoch) { ModelCatalog.load(context) }
    val percent = if (storage.quotaBytes <= 0) 0 else {
        ((storage.usedBytes * 100) / storage.quotaBytes).toInt().coerceIn(0, 100)
    }
    val ratio = if (storage.quotaBytes <= 0) 0f else {
        (storage.usedBytes.toFloat() / storage.quotaBytes).coerceIn(0f, 1f)
    }

    Column(
        modifier = modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        SectionCard(
            title = "配额与容量占用",
            icon = Icons.Filled.Storage,
            trailing = { StatusChip("$percent% 配额已用", Tone.Brand, mono = true) },
        ) {
            Row(
                verticalAlignment = Alignment.Bottom,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Text(
                    formatBytes(storage.usedBytes),
                    style = MaterialTheme.typography.headlineMedium.copy(fontFamily = MonoFontFamily),
                )
                Text(
                    "/ ${formatBytes(storage.quotaBytes)}",
                    style = MaterialTheme.typography.bodyMedium.copy(fontFamily = MonoFontFamily),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(bottom = 3.dp),
                )
            }

            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(10.dp)
                    .clip(RoundedCornerShape(50))
                    .background(MaterialTheme.colorScheme.surfaceVariant),
            ) {
                if (ratio > 0f) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth(ratio.coerceAtLeast(0.02f))
                            .height(10.dp)
                            .clip(RoundedCornerShape(50))
                            .background(
                                Brush.horizontalGradient(
                                    colors = listOf(tokens.wheelBlue, tokens.wheelGreen),
                                ),
                            ),
                    )
                }
            }

            HorizontalDivider(color = tokens.cardBorder)

            InfoRow("已就绪模型数", "${storage.models.count { it.installed }} 个")
            InfoRow("模型已占空间", formatBytes(storage.usedBytes), mono = true)
            InfoRow("模型存储配额", formatBytes(storage.quotaBytes), mono = true)
            InfoRow("磁盘剩余可用", formatBytes(storage.freeBytes), mono = true)
        }

        SectionCard(
            title = "本地存储目录",
            icon = Icons.Filled.Folder,
        ) {
            InfoRow(
                label = "路径",
                value = modelsDir,
                mono = true,
                onCopy = {
                    copyToClipboard(context, modelsDir)
                    UiMessages.show("已复制模型目录路径")
                },
            )
            Text(
                "配额为软上限：当 PC 端下发新模型导致超出配额时，存储引擎会按照最近最少使用 (LRU) 顺序自动淘汰未驻留内存的旧模型。",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

private fun copyToClipboard(context: Context, text: String) {
    val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        ?: return
    clipboard.setPrimaryClip(ClipData.newPlainText("模型目录", text))
}
