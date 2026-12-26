package dev.bicycle.app.ui.screens

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CloudDownload
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.DeleteSweep
import androidx.compose.material.icons.filled.Pause
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.permissions.PermissionActions
import dev.bicycle.app.state.SyncTask
import dev.bicycle.app.state.SyncTaskState
import dev.bicycle.app.state.SyncTasks
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.EmptyState
import dev.bicycle.app.ui.components.ModelFamilyLogo
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.components.formatBytes
import dev.bicycle.app.ui.components.formatRelativeTime
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily
import dev.bicycle.app.worker.WorkerService

/** "1.2 MB/s" for a byte-per-second rate. */
fun formatSpeed(bytesPerSecond: Double): String {
    if (bytesPerSecond <= 0.0) return "-"
    return "${formatBytes(bytesPerSecond.toLong())}/s"
}

/** Short ETA text: "剩 3 分 20 秒", "剩 1 小时 4 分". */
fun formatEta(seconds: Long?): String? {
    if (seconds == null || seconds <= 0) return null
    return when {
        seconds < 60 -> "剩 ${seconds} 秒"
        seconds < 3600 -> "剩 ${seconds / 60} 分 ${seconds % 60} 秒"
        else -> "剩 ${seconds / 3600} 小时 ${(seconds % 3600) / 60} 分"
    }
}

/** Copies [text] to the clipboard and confirms with a toast. */
private fun copyToClipboard(context: Context, label: String, text: String) {
    val clipboard = context.getSystemService(ClipboardManager::class.java) ?: return
    clipboard.setPrimaryClip(ClipData.newPlainText(label, text))
    UiMessages.show("已复制$label")
}

private fun SyncTaskState.tone(): Tone = when (this) {
    SyncTaskState.Queued, SyncTaskState.WaitingPc, SyncTaskState.Downloading -> Tone.Brand
    SyncTaskState.Verifying -> Tone.Warn
    SyncTaskState.Paused -> Tone.Neutral
    SyncTaskState.Done -> Tone.Ok
    SyncTaskState.Failed -> Tone.Error
}

/**
 * Single compact transfer card for 仓库. Replaces the old status.sync banner +
 * queue card pair: finished-only history does not take up screen space.
 */
@Composable
fun SyncTasksSummaryCard(
    tasks: List<SyncTask>,
    onOpenAll: () -> Unit,
    onPause: (String) -> Unit,
    onResume: (String) -> Unit,
) {
    val visible = tasks.filter { it.state != SyncTaskState.Done }
    if (visible.isEmpty()) return
    val tokens = BicycleThemeTokens.colors
    val active = visible.firstOrNull { it.active }
        ?: visible.firstOrNull { it.state == SyncTaskState.WaitingPc }
        ?: visible.firstOrNull { it.state == SyncTaskState.Queued }
        ?: visible.firstOrNull { it.state == SyncTaskState.Paused }
        ?: visible.firstOrNull { it.state == SyncTaskState.Failed }
        ?: visible.first()
    val waiting = visible.count { it.state == SyncTaskState.Queued || it.state == SyncTaskState.WaitingPc }
    val failedCount = visible.count { it.state == SyncTaskState.Failed }
    val shape = RoundedCornerShape(18.dp)

    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .clip(shape)
            .clickable(onClick = onOpenAll),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(
            width = if (active.active) 1.5.dp else 1.dp,
            color = when {
                active.active -> MaterialTheme.colorScheme.primary.copy(alpha = 0.6f)
                active.state == SyncTaskState.Failed -> MaterialTheme.colorScheme.error.copy(alpha = 0.45f)
                else -> tokens.cardBorder
            },
        ),
    ) {
        Column(
            modifier = Modifier.padding(horizontal = 14.dp, vertical = 12.dp),
            verticalArrangement = Arrangement.spacedBy(9.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    "传输与同步",
                    style = MaterialTheme.typography.titleSmall,
                    modifier = Modifier.weight(1f),
                )
                StatusChip(active.state.label, active.state.tone(), withDot = active.active)
                if (visible.size > 1) {
                    Spacer(Modifier.width(6.dp))
                    Text(
                        "共 ${visible.size} 项",
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                TextButton(
                    onClick = onOpenAll,
                    contentPadding = PaddingValues(horizontal = 8.dp, vertical = 0.dp),
                ) {
                    Text("全部", style = MaterialTheme.typography.labelMedium)
                }
            }

            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                ModelFamilyLogo(modelId = active.modelId, size = 34.dp)
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(
                        active.displayName.ifEmpty { active.modelId },
                        style = MaterialTheme.typography.titleSmall.copy(fontWeight = FontWeight.Bold),
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    val detail = buildString {
                        if (active.state == SyncTaskState.Failed) {
                            append(active.error.ifEmpty { "同步失败，点右侧重试" })
                            return@buildString
                        }
                        if (active.totalBytes > 0) {
                            append("${active.percent}% · ${formatBytes(active.receivedBytes)}/${formatBytes(active.totalBytes)}")
                        }
                        if (active.state == SyncTaskState.WaitingPc && active.pcPercent > 0) {
                            if (isNotEmpty()) append(" · ")
                            append("PC 已下载 ${active.pcPercent}%")
                        }
                        if (active.active) {
                            formatSpeed(active.speedBps).takeIf { it != "-" }?.let {
                                if (isNotEmpty()) append(" · ")
                                append(it)
                            }
                            formatEta(active.etaSeconds)?.let {
                                if (isNotEmpty()) append(" · ")
                                append(it)
                            }
                        }
                        if (waiting > 1 || (waiting == 1 && active.state != SyncTaskState.Queued && active.state != SyncTaskState.WaitingPc)) {
                            if (isNotEmpty()) append(" · ")
                            append("排队 $waiting")
                        }
                        if (failedCount > 0) {
                            if (isNotEmpty()) append(" · ")
                            append("失败 $failedCount")
                        }
                    }.ifEmpty { active.error.ifEmpty { active.state.label } }
                    Text(
                        detail,
                        style = MaterialTheme.typography.labelSmall,
                        color = if (active.state == SyncTaskState.Failed) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                when {
                    active.waiting -> IconButton(
                        onClick = { onPause(active.modelId) },
                        modifier = Modifier.size(34.dp),
                    ) {
                        Icon(Icons.Filled.Pause, contentDescription = "暂停同步", modifier = Modifier.size(20.dp))
                    }
                    active.state == SyncTaskState.Paused || active.state == SyncTaskState.Failed -> IconButton(
                        onClick = { onResume(active.modelId) },
                        modifier = Modifier.size(34.dp),
                    ) {
                        Icon(
                            if (active.state == SyncTaskState.Failed) Icons.Filled.Refresh else Icons.Filled.PlayArrow,
                            contentDescription = if (active.state == SyncTaskState.Failed) "重试同步" else "继续同步",
                            modifier = Modifier.size(20.dp),
                            tint = MaterialTheme.colorScheme.primary,
                        )
                    }
                }
            }

            when {
                active.totalBytes > 0 -> LinearProgressIndicator(
                    progress = { active.percent / 100f },
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(4.dp)
                        .clip(RoundedCornerShape(50)),
                    color = if (active.state == SyncTaskState.Failed) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.primary,
                    trackColor = MaterialTheme.colorScheme.surfaceVariant,
                )
                active.active -> LinearProgressIndicator(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(4.dp)
                        .clip(RoundedCornerShape(50)),
                    trackColor = MaterialTheme.colorScheme.surfaceVariant,
                )
            }
        }
    }
}

/**
 * 同步任务: full sync queue and history with pause / resume / retry / remove.
 *
 * Downloads run inside the foreground worker service and resume from the
 * `.part` file, so pausing never loses transferred bytes.
 */
@Composable
fun SyncTasksScreen(
    tasks: List<SyncTask>,
    onPause: (String) -> Unit,
    onResume: (String) -> Unit,
    onRemove: (String) -> Unit,
    onClearFinished: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val tokens = BicycleThemeTokens.colors
    val activeOrQueued = tasks.filter { it.waiting }
    val resumable = tasks.filter { it.state == SyncTaskState.Paused || it.state == SyncTaskState.Failed }
    val finished = tasks.count { it.state == SyncTaskState.Done || it.state == SyncTaskState.Failed }

    Column(modifier.fillMaxSize()) {
        if (tasks.isNotEmpty()) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                if (activeOrQueued.isNotEmpty()) {
                    TextButton(
                        onClick = { activeOrQueued.forEach { onPause(it.modelId) } },
                        contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
                    ) {
                        Icon(Icons.Filled.Pause, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(Modifier.width(4.dp))
                        Text("全部暂停")
                    }
                }
                if (resumable.isNotEmpty()) {
                    TextButton(
                        onClick = { resumable.forEach { onResume(it.modelId) } },
                        contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
                    ) {
                        Icon(Icons.Filled.PlayArrow, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(Modifier.width(4.dp))
                        Text("全部继续")
                    }
                }
                Spacer(Modifier.weight(1f))
                if (finished > 0) {
                    TextButton(
                        onClick = onClearFinished,
                        contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
                    ) {
                        Icon(Icons.Filled.DeleteSweep, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(Modifier.width(4.dp))
                        Text("清理已结束")
                    }
                }
            }
            HorizontalDivider(color = tokens.cardBorder.copy(alpha = 0.6f))
        }

        if (tasks.isEmpty()) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(16.dp),
                contentAlignment = Alignment.TopCenter,
            ) {
                EmptyState(
                    icon = Icons.Filled.CloudDownload,
                    title = "暂无同步任务",
                    detail = "在「仓库」页选择模型并点击同步后，任务会显示在这里，并可在后台持续下载。",
                )
            }
        } else {
            LazyColumn(
                modifier = Modifier.fillMaxSize(),
                contentPadding = PaddingValues(horizontal = 16.dp, vertical = 12.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                items(tasks, key = { it.modelId }) { task ->
                    SyncTaskCard(
                        modifier = Modifier.animateItem(),
                        task = task,
                        onPause = { onPause(task.modelId) },
                        onResume = { onResume(task.modelId) },
                        onRemove = { onRemove(task.modelId) },
                    )
                }
                item {
                    Text(
                        "同步由前台推理服务在后台执行：暂停会取消当前传输并保留 .part 断点文件，继续时从断点续传；下载完成后自动校验 SHA-256。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.padding(horizontal = 4.dp, vertical = 6.dp),
                    )
                }
            }
        }
    }
}

/** Route wrapper: observes the registry and drives the worker service. */
@Composable
fun SyncTasksRoute(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val tasks by SyncTasks.tasks.collectAsStateWithLifecycle()
    LaunchedEffect(Unit) { SyncTasks.ensureLoaded(context) }
    SyncTasksScreen(
        tasks = tasks,
        onPause = { WorkerService.pauseSync(context, it) },
        onResume = { PermissionActions.resumeSync(context, it) },
        onRemove = { WorkerService.removeSyncTask(context, it) },
        onClearFinished = { WorkerService.clearFinishedSyncs(context) },
        modifier = modifier,
    )
}

@Composable
private fun SyncTaskCard(
    task: SyncTask,
    onPause: () -> Unit,
    onResume: () -> Unit,
    onRemove: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val tokens = BicycleThemeTokens.colors
    val tone = task.state.tone()
    val shape = RoundedCornerShape(16.dp)
    val context = LocalContext.current

    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(
            width = if (task.active) 1.5.dp else 1.dp,
            color = when {
                task.active -> MaterialTheme.colorScheme.primary.copy(alpha = 0.6f)
                task.state == SyncTaskState.Failed -> MaterialTheme.colorScheme.error.copy(alpha = 0.4f)
                else -> tokens.cardBorder
            },
        ),
    ) {
        Column(
            modifier = Modifier.padding(14.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                ModelFamilyLogo(modelId = task.modelId, size = 36.dp)
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(
                        task.displayName,
                        style = MaterialTheme.typography.titleSmall.copy(fontWeight = FontWeight.Bold),
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        task.modelId,
                        style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                StatusChip(task.state.label, tone, withDot = task.active)
            }

            if (task.totalBytes > 0) {
                val showPcProgress = task.state == SyncTaskState.WaitingPc
                val progress = if (showPcProgress) task.pcPercent / 100f else task.percent / 100f
                LinearProgressIndicator(
                    progress = { progress },
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(6.dp)
                        .clip(RoundedCornerShape(50)),
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    buildString {
                        if (task.state == SyncTaskState.WaitingPc) {
                            append("手机等待接收")
                            if (task.pcReceivedBytes > 0 && task.totalBytes > 0) {
                                append(" · PC ${task.pcPercent}% ${formatBytes(task.pcReceivedBytes)} / ${formatBytes(task.totalBytes)}")
                            } else if (task.pcReceivedBytes > 0) {
                                append(" · PC 已下载 ${formatBytes(task.pcReceivedBytes)}")
                            } else if (task.totalBytes > 0) {
                                append(" · PC 下载中")
                            }
                        } else {
                            append("${task.percent}%")
                            append(" · ${formatBytes(task.receivedBytes)} / ${formatBytes(task.totalBytes)}")
                        }
                    },
                    style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.weight(1f))
                if (task.active) {
                    Text(
                        buildString {
                            append(formatSpeed(task.speedBps))
                            formatEta(task.etaSeconds)?.let {
                                append(" · ")
                                append(it)
                            }
                        },
                        style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                        color = MaterialTheme.colorScheme.primary,
                    )
                } else if (task.updatedAt > 0) {
                    Text(
                        formatRelativeTime(task.updatedAt / 1000),
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }

            if (task.url.isNotEmpty()) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Text(
                        task.url,
                        modifier = Modifier.weight(1f),
                        style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    IconButton(
                        onClick = { copyToClipboard(context, "同步地址", task.url) },
                        modifier = Modifier.size(28.dp),
                    ) {
                        Icon(
                            Icons.Filled.ContentCopy,
                            contentDescription = "复制同步地址",
                            modifier = Modifier.size(14.dp),
                        )
                    }
                }
            }

            if (task.error.isNotEmpty()) {
                Text(
                    task.error,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.error,
                    maxLines = 3,
                    overflow = TextOverflow.Ellipsis,
                )
            }

            HorizontalDivider(color = tokens.cardBorder)

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                when {
                    task.waiting -> OutlinedButton(
                        onClick = onPause,
                        shape = RoundedCornerShape(10.dp),
                        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                    ) {
                        Icon(Icons.Filled.Pause, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(Modifier.width(5.dp))
                        Text("暂停", style = MaterialTheme.typography.labelMedium)
                    }
                    task.state == SyncTaskState.Paused || task.state == SyncTaskState.Failed ->
                        FilledTonalButton(
                            onClick = onResume,
                            shape = RoundedCornerShape(10.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            Icon(
                                if (task.state == SyncTaskState.Failed) {
                                    Icons.Filled.Refresh
                                } else {
                                    Icons.Filled.PlayArrow
                                },
                                contentDescription = null,
                                modifier = Modifier.size(16.dp),
                            )
                            Spacer(Modifier.width(5.dp))
                            Text(
                                if (task.state == SyncTaskState.Failed) "重试" else "继续",
                                style = MaterialTheme.typography.labelMedium,
                            )
                        }
                    else -> Unit
                }
                Spacer(Modifier.weight(1f))
                if (!task.active) {
                    TextButton(
                        onClick = onRemove,
                        colors = ButtonDefaults.textButtonColors(
                            contentColor = MaterialTheme.colorScheme.error,
                        ),
                        contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
                    ) {
                        Text("移除记录", style = MaterialTheme.typography.labelMedium)
                    }
                }
            }
        }
    }
}
