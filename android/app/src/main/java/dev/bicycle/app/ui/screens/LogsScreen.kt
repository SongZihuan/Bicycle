package dev.bicycle.app.ui.screens

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.Info
import androidx.compose.material.icons.filled.KeyboardArrowDown
import androidx.compose.material.icons.filled.Search
import androidx.compose.material3.ElevatedCard
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SmallFloatingActionButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.state.AppLog
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.ConfirmDialog
import dev.bicycle.app.ui.components.EmptyState
import dev.bicycle.app.ui.components.PageTitle
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import kotlinx.coroutines.launch

/**
 * 日志: in-app event ring (the Rust worker logs to logcat).
 *
 * Filterable by level and text; follows new entries only while the reader is
 * already at the bottom, so scrolling back does not get yanked away.
 */
@Composable
fun LogsScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val entries by AppLog.entries.collectAsStateWithLifecycle()
    var level by rememberSaveable { mutableStateOf<AppLog.Level?>(null) }
    var query by rememberSaveable { mutableStateOf("") }
    var confirmClear by remember { mutableStateOf(false) }
    val scope = rememberCoroutineScope()
    val needle = query.trim()
    val filtered = remember(entries, level, needle) {
        entries.filter { entry ->
            (level == null || entry.level == level) &&
                (needle.isEmpty() ||
                    entry.message.contains(needle, ignoreCase = true) ||
                    entry.tag.contains(needle, ignoreCase = true))
        }
    }
    // Counted once per log change instead of once per chip on every recomposition.
    val levelCounts = remember(entries) {
        AppLog.Level.entries.associateWith { item -> entries.count { it.level == item } }
    }

    val listState = rememberLazyListState()
    val atBottom by remember {
        derivedStateOf {
            val info = listState.layoutInfo
            val last = info.visibleItemsInfo.lastOrNull()?.index ?: -1
            last >= info.totalItemsCount - 1
        }
    }
    LaunchedEffect(filtered.size) {
        // Instant, not animated: entries can arrive faster than an animation.
        if (atBottom && filtered.isNotEmpty()) listState.scrollToItem(filtered.lastIndex)
    }
    // A new filter starts from the newest entry.
    LaunchedEffect(level, needle) {
        if (filtered.isNotEmpty()) listState.scrollToItem(filtered.lastIndex)
    }

    Column(modifier.fillMaxSize().imePadding()) {
        Column(Modifier.padding(start = 16.dp, end = 16.dp, top = 8.dp)) {
            PageTitle("日志", "本机事件记录")
        }
        Row(
            modifier = Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp, top = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            OutlinedTextField(
                value = query,
                onValueChange = { query = it },
                placeholder = { Text("搜索日志") },
                leadingIcon = { Icon(Icons.Filled.Search, contentDescription = null) },
                trailingIcon = {
                    if (query.isNotEmpty()) {
                        IconButton(onClick = { query = "" }) {
                            Icon(Icons.Filled.Close, contentDescription = "清空搜索")
                        }
                    }
                },
                singleLine = true,
                modifier = Modifier.weight(1f),
            )
            IconButton(
                onClick = { copyLogs(context, filtered) },
                enabled = filtered.isNotEmpty(),
            ) { Icon(Icons.Filled.ContentCopy, contentDescription = "复制日志") }
        }

        Row(
            modifier = Modifier
                .fillMaxWidth()
                .horizontalScroll(rememberScrollState())
                .padding(horizontal = 16.dp, vertical = 4.dp),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            LevelChip("全部", entries.size, level == null) { level = null }
            AppLog.Level.entries.forEach { item ->
                LevelChip(
                    label = levelName(item),
                    count = levelCounts[item] ?: 0,
                    selected = level == item,
                ) { level = item }
            }
        }

        if (filtered.isEmpty()) {
            EmptyState(
                if (entries.isEmpty()) "暂无日志" else "没有匹配的日志",
                if (entries.isEmpty()) {
                    "配对、连接、模型交互和同步时会出现记录；Rust worker 的日志也会同步到这里。"
                } else {
                    "换个关键词或筛选条件试试。"
                },
            )
        } else {
            Box(Modifier.weight(1f).fillMaxWidth()) {
                LazyColumn(
                    state = listState,
                    modifier = Modifier.fillMaxSize(),
                    contentPadding = PaddingValues(horizontal = 16.dp, vertical = 8.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    items(filtered, key = { it.id }) { entry -> LogLine(entry) }
                    item {
                        SectionCard {
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Icon(
                                    Icons.Filled.Info,
                                    contentDescription = null,
                                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                                Spacer(Modifier.weight(1f))
                                TextButton(onClick = { confirmClear = true }) { Text("清空日志") }
                            }
                            Text(
                                "日志只保存在本机内存，最多保留最近 ${AppLog.CAPACITY} 条，清空后无法恢复。",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                }
                if (!atBottom) {
                    SmallFloatingActionButton(
                        onClick = {
                            scope.launch { listState.animateScrollToItem(filtered.lastIndex) }
                        },
                        modifier = Modifier
                            .align(Alignment.BottomEnd)
                            .padding(16.dp),
                    ) {
                        Icon(Icons.Filled.KeyboardArrowDown, contentDescription = "跳到最新日志")
                    }
                }
            }
        }
    }

    if (confirmClear) {
        ConfirmDialog(
            title = "清空日志？",
            text = "会删除当前内存中的 ${entries.size} 条日志，无法恢复。",
            confirmLabel = "清空",
            destructive = true,
            onConfirm = {
                confirmClear = false
                AppLog.clear()
            },
            onDismiss = { confirmClear = false },
        )
    }
}

@Composable
private fun LevelChip(label: String, count: Int, selected: Boolean, onClick: () -> Unit) {
    FilterChip(
        selected = selected,
        onClick = onClick,
        label = { Text(if (count > 0) "$label $count" else label) },
    )
}

private fun levelName(level: AppLog.Level): String = when (level) {
    AppLog.Level.INFO -> "信息"
    AppLog.Level.WARN -> "警告"
    AppLog.Level.ERROR -> "错误"
}

private fun copyLogs(context: Context, entries: List<AppLog.Entry>) {
    if (entries.isEmpty()) return
    val text = entries.joinToString("\n") { it.line() }
    context.getSystemService(ClipboardManager::class.java)
        ?.setPrimaryClip(ClipData.newPlainText("Bicycle 日志", text))
    UiMessages.show("已复制 ${entries.size} 条日志")
}

@Composable
private fun LogLine(entry: AppLog.Entry) {
    val tone = when (entry.level) {
        AppLog.Level.INFO -> Tone.Brand
        AppLog.Level.WARN -> Tone.Warn
        AppLog.Level.ERROR -> Tone.Error
    }
    ElevatedCard(modifier = Modifier.fillMaxWidth()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                StatusChip(entry.level.name, tone)
                Spacer(Modifier.weight(1f))
                Text(
                    entry.time(),
                    style = MaterialTheme.typography.labelSmall,
                    fontFamily = FontFamily.Monospace,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            SelectionContainer {
                Text(entry.message, style = MaterialTheme.typography.bodyMedium)
            }
            Text(
                entry.tag,
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}
