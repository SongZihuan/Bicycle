package dev.bicycle.app.ui.screens

import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.CloudDownload
import androidx.compose.material.icons.filled.Memory
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Search
import androidx.compose.material.icons.filled.Storage
import androidx.compose.material3.ElevatedCard
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.core.EnginePrefs
import dev.bicycle.app.state.LocalModel
import dev.bicycle.app.state.ModelCatalog
import dev.bicycle.app.state.ModelSnapshot
import dev.bicycle.app.state.SyncStatus
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.state.profileOf
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.EmptyState
import dev.bicycle.app.ui.components.LeadingIcon
import dev.bicycle.app.ui.components.PageTitle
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
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ModelsScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val status by WorkerState.status.collectAsStateWithLifecycle()
    val scope = rememberCoroutineScope()
    val focusManager = LocalFocusManager.current
    var snapshot by remember { mutableStateOf(ModelSnapshot()) }
    var loading by remember { mutableStateOf(true) }
    var query by rememberSaveable { mutableStateOf("") }
    val prefs = remember { EnginePrefs(context) }
    var defaultModel by remember { mutableStateOf(prefs.defaultModel) }
    // Live model wins; the store's active_model covers a fresh start.
    val activeModel = status.activeModel.ifEmpty { snapshot.activeModel.orEmpty() }

    val needle = query.trim()
    val visibleModels = remember(snapshot.models, needle) {
        if (needle.isEmpty()) {
            snapshot.models
        } else {
            snapshot.models.filter { model ->
                val profile = profileOf(model.id)
                model.id.contains(needle, ignoreCase = true) ||
                    profile.displayName.contains(needle, ignoreCase = true) ||
                    profile.familyNote.contains(needle, ignoreCase = true)
            }
        }
    }

    // state.json lives on disk: parse it off the main thread so a big
    // catalog never stalls the first frame or a scroll.
    fun reload() {
        loading = true
        scope.launch {
            val next = withContext(Dispatchers.IO) { ModelCatalog.load(context) }
            snapshot = next
            loading = false
        }
    }

    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { reload() }
    // Reload when a sync starts, finishes or fails.
    LaunchedEffect(status.sync?.phase, status.serviceRunning) { reload() }

    // Pull down to refresh the on-disk catalog, like any list screen.
    PullToRefreshBox(
        isRefreshing = loading,
        onRefresh = { reload() },
        modifier = modifier.fillMaxSize(),
    ) {
        LazyColumn(
            modifier = Modifier.fillMaxSize().imePadding(),
            contentPadding = PaddingValues(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            item { PageTitle("模型", "本机模型与存储") }
            item {
                StorageCard(
                    used = snapshot.usedBytes,
                    free = snapshot.freeBytes,
                    quota = snapshot.quotaBytes,
                    installed = snapshot.models.count { it.installed },
                    total = snapshot.models.size,
                )
            }

            status.sync?.let { sync ->
                item { SyncCard(sync) }
            }

            item {
                OutlinedTextField(
                    value = query,
                    onValueChange = { query = it },
                    placeholder = { Text("搜索模型名称、系列或量化…") },
                    leadingIcon = { Icon(Icons.Filled.Search, contentDescription = null) },
                    trailingIcon = {
                        if (query.isNotEmpty()) {
                            IconButton(onClick = { query = "" }) {
                                Icon(Icons.Filled.Close, contentDescription = "清空搜索")
                            }
                        }
                    },
                    singleLine = true,
                    keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
                    keyboardActions = KeyboardActions(onSearch = { focusManager.clearFocus() }),
                    modifier = Modifier.fillMaxWidth(),
                )
            }

            item {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        "本地模型",
                        style = MaterialTheme.typography.titleMedium,
                        modifier = Modifier.weight(1f),
                    )
                    if (snapshot.models.isNotEmpty()) {
                        StatusChip("${snapshot.models.size} 个", Tone.Neutral)
                    }
                    IconButton(onClick = { reload() }, enabled = !loading) {
                        Icon(Icons.Filled.Refresh, contentDescription = "刷新模型列表")
                    }
                }
            }

            if (!loading && visibleModels.isEmpty()) {
                item {
                    EmptyState(
                        title = if (needle.isEmpty()) "还没有模型" else "没有匹配的模型",
                        detail = if (needle.isEmpty()) {
                            "在 PC 端为这台手机选择模型后，会自动同步到这里。"
                        } else {
                            "换个关键词试试，或清空搜索。"
                        },
                    )
                }
            } else {
                items(visibleModels, key = { it.id }) { model ->
                    ModelCard(
                        modifier = Modifier.animateItem(),
                        model = model,
                        active = model.id == activeModel,
                        isDefault = model.id == defaultModel,
                        onToggleDefault = {
                            val next = if (defaultModel == model.id) "" else model.id
                            prefs.defaultModel = next
                            defaultModel = next
                            if (WorkerService.running) {
                                // The default is read at session start and
                                // reported to the router in Hello: reconnect
                                // so it applies.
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

            if (snapshot.models.isNotEmpty()) {
                item {
                    Text(
                        "共 ${snapshot.models.size} 个本地模型 · 支持 GGUF 格式，由 PC 端仓库同步",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.padding(vertical = 4.dp),
                    )
                }
            }
        }
    }
}

@Composable
private fun StorageCard(used: Long, free: Long, quota: Long, installed: Int, total: Int) {
    val percent = if (quota <= 0) 0 else ((used * 100) / quota).toInt().coerceIn(0, 100)
    val remaining = (quota - used).coerceAtLeast(0)
    SectionCard("本地存储", icon = Icons.Filled.Storage) {
        Row(verticalAlignment = Alignment.Bottom) {
            Text(formatBytes(used), style = MaterialTheme.typography.headlineSmall)
            Text(
                " / ${formatBytes(quota)}",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(bottom = 3.dp),
            )
        }
        LinearProgressIndicator(
            progress = { if (quota <= 0) 0f else (used.toFloat() / quota).coerceIn(0f, 1f) },
            modifier = Modifier
                .fillMaxWidth()
                .height(8.dp)
                .clip(RoundedCornerShape(50)),
        )
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text(
                "剩余 ${formatBytes(remaining)}",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.weight(1f))
            Text(
                "已安装 $installed / $total 个模型",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Text(
            "磁盘可用 ${formatBytes(free)} · 已用 $percent%",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun SyncCard(sync: SyncStatus) {
    SectionCard("同步进度", icon = Icons.Filled.CloudDownload) {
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

@Composable
private fun ModelCard(
    model: LocalModel,
    active: Boolean,
    isDefault: Boolean,
    onToggleDefault: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val profile = remember(model.id) { profileOf(model.id) }
    val meta = listOfNotNull(
        "GGUF",
        profile.quant.ifEmpty { null },
        formatBytes(model.sizeBytes),
    ).joinToString(" · ")
    val detail = listOfNotNull(
        profile.familyNote.ifEmpty { null },
        if (model.lastUsed > 0) "最近使用 ${formatRelativeTime(model.lastUsed)}" else null,
    ).joinToString(" · ")
    val (stateLabel, stateTone) = when (model.state) {
        "present" -> (if (model.verified) "已就绪" else "已下载") to Tone.Ok
        "syncing" -> "同步中" to Tone.Warn
        "failed" -> "同步失败" to Tone.Error
        "evicted" -> "已淘汰" to Tone.Neutral
        else -> model.state to Tone.Neutral
    }

    ElevatedCard(
        modifier = modifier
            .fillMaxWidth()
            // The model in memory gets an outline: "当前" is easy to miss
            // when scrolling a long list.
            .then(
                if (active) {
                    Modifier.border(
                        1.dp,
                        MaterialTheme.colorScheme.primary,
                        RoundedCornerShape(12.dp),
                    )
                } else {
                    Modifier
                },
            ),
    ) {
        Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                LeadingIcon(Icons.Filled.Memory)
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Text(
                            profile.displayName,
                            style = MaterialTheme.typography.titleMedium,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f),
                        )
                        StatusChip(stateLabel, stateTone)
                    }
                    Text(
                        meta,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    if (detail.isNotEmpty()) {
                        Text(
                            detail,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                if (active) StatusChip("当前", Tone.Brand)
                if (isDefault) StatusChip("默认", Tone.Ok)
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
