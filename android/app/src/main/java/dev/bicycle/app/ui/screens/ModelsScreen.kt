package dev.bicycle.app.ui.screens

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.core.EnginePrefs
import dev.bicycle.app.state.LocalModel
import dev.bicycle.app.state.ModelCatalog
import dev.bicycle.app.state.ModelSnapshot
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.EmptyState
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.components.formatBytes
import dev.bicycle.app.ui.components.formatRelativeTime
import dev.bicycle.app.worker.WorkerService
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** 模型: synced models, storage usage and the active model. */
@Composable
fun ModelsScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val status by WorkerState.status.collectAsStateWithLifecycle()
    val scope = rememberCoroutineScope()
    var snapshot by remember { mutableStateOf(ModelSnapshot()) }
    var loading by remember { mutableStateOf(true) }
    val prefs = remember { EnginePrefs(context) }
    var defaultModel by remember { mutableStateOf(prefs.defaultModel) }
    // Live model wins; the store's active_model covers a fresh start.
    val activeModel = status.activeModel.ifEmpty { snapshot.activeModel.orEmpty() }

    // state.json lives on disk: parse it off the main thread so a big
    // catalog never stalls the first frame or a scroll.
    fun reload() {
        scope.launch {
            val next = withContext(Dispatchers.IO) { ModelCatalog.load(context) }
            snapshot = next
            loading = false
        }
    }

    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { reload() }
    // Reload when a sync starts, finishes or fails.
    LaunchedEffect(status.sync?.phase, status.serviceRunning) { reload() }

    LazyColumn(
        modifier = modifier.fillMaxSize(),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item { StorageCard(snapshot.usedBytes, snapshot.freeBytes, snapshot.quotaBytes) }

        status.sync?.let { sync ->
            item {
                SectionCard("同步进度") {
                    Text(
                        sync.modelId,
                        style = MaterialTheme.typography.titleSmall,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        when (sync.phase) {
                            "downloading" ->
                                "${formatBytes(sync.receivedBytes)} / ${formatBytes(sync.totalBytes)} · ${sync.percent}%"
                            "verifying" -> "正在校验文件完整性…"
                            "done" -> "同步完成"
                            "failed" -> "同步失败：${sync.error.ifEmpty { "未知错误" }}"
                            else -> sync.phase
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
            }
        }

        item {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    "已安装模型",
                    style = MaterialTheme.typography.titleMedium,
                    modifier = Modifier.weight(1f),
                )
                IconButton(onClick = { reload() }, enabled = !loading) {
                    Icon(Icons.Filled.Refresh, contentDescription = "刷新模型列表")
                }
            }
        }

        if (loading) {
            item {
                LinearProgressIndicator(Modifier.fillMaxWidth())
            }
        }

        if (!loading && snapshot.models.isEmpty()) {
            item {
                EmptyState(
                    title = "还没有模型",
                    detail = "在 PC 端为这台手机选择模型后，会自动同步到这里。",
                )
            }
        } else {
            items(snapshot.models, key = { it.id }) { model ->
                ModelRow(
                    model = model,
                    active = model.id == activeModel,
                    isDefault = model.id == defaultModel,
                    onToggleDefault = {
                        val next = if (defaultModel == model.id) "" else model.id
                        prefs.defaultModel = next
                        defaultModel = next
                        if (WorkerService.running) {
                            // The default is read at session start and reported
                            // to the router in Hello: reconnect so it applies.
                            WorkerService.restart(context)
                        }
                        UiMessages.show(
                            when {
                                next.isEmpty() -> "已取消默认模型"
                                WorkerService.running -> "已设为默认：$next，正在重新连接"
                                else -> "已设为默认：$next"
                            },
                        )
                    },
                )
            }
        }
    }
}

@Composable
private fun StorageCard(used: Long, free: Long, quota: Long) {
    SectionCard("存储") {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text(
                "${formatBytes(used)} / ${formatBytes(quota)}",
                style = MaterialTheme.typography.titleSmall,
            )
            Text(
                "  已用",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        LinearProgressIndicator(
            progress = { if (quota <= 0) 0f else (used.toFloat() / quota).coerceIn(0f, 1f) },
            modifier = Modifier.fillMaxWidth(),
        )
        Text(
            "可用空间 ${formatBytes(free)}",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun ModelRow(
    model: LocalModel,
    active: Boolean,
    isDefault: Boolean,
    onToggleDefault: () -> Unit,
) {
    OutlinedCard(modifier = Modifier.fillMaxWidth()) {
        Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Text(
                    model.id,
                    style = MaterialTheme.typography.titleSmall,
                    modifier = Modifier.weight(1f),
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
                if (active) StatusChip("当前", Tone.Brand)
                if (isDefault) StatusChip("默认", Tone.Ok)
            }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    formatBytes(model.sizeBytes),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Text(
                    "· ${formatRelativeTime(model.lastUsed)}",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            HorizontalDivider()
            Row(verticalAlignment = Alignment.CenterVertically) {
                when (model.state) {
                    "present" -> StatusChip(if (model.verified) "已就绪" else "已下载", Tone.Ok)
                    "syncing" -> StatusChip("同步中", Tone.Warn)
                    "failed" -> StatusChip("同步失败", Tone.Error)
                    "evicted" -> StatusChip("已淘汰", Tone.Neutral)
                    else -> StatusChip(model.state, Tone.Neutral)
                }
                Spacer(Modifier.weight(1f))
                if (model.installed) {
                    TextButton(onClick = onToggleDefault) {
                        Text(if (isDefault) "取消默认" else "设为默认")
                    }
                }
            }
        }
    }
}
