package dev.bicycle.app.ui.screens

import android.content.ClipData
import android.content.ClipboardManager
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ChevronRight
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.CloudDownload
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.DeleteOutline
import androidx.compose.material.icons.filled.FolderOpen
import androidx.compose.material.icons.filled.Memory
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Search
import androidx.compose.material.icons.filled.Star
import androidx.compose.material.icons.filled.StarBorder
import androidx.compose.material.icons.filled.Storage
import androidx.compose.material.icons.filled.Storefront
import androidx.compose.material.icons.filled.SwapHoriz
import androidx.compose.material.icons.filled.Tune
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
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
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.text.font.FontWeight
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
import dev.bicycle.app.state.RepoCatalog
import dev.bicycle.app.state.RepoCatalogEntry
import dev.bicycle.app.state.SyncStatus
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.state.profileOf
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.ConfirmDialog
import dev.bicycle.app.ui.components.EmptyState
import dev.bicycle.app.ui.components.LeadingIcon
import dev.bicycle.app.ui.components.ModelFamilyLogo
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.components.formatBytes
import dev.bicycle.app.ui.components.formatRelativeTime
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily
import dev.bicycle.app.worker.WorkerService
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

private enum class ModelSort(val label: String) {
    Recent("最近使用"),
    Size("按体积"),
    Name("按名称"),
}

/** 模型: local GGUF models enriched with repository JSON metadata + storage quota. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ModelsScreen(
    onOpenRepo: () -> Unit = {},
    onOpenTuning: () -> Unit = {},
    onOpenStorage: () -> Unit = {},
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val status by WorkerState.status.collectAsStateWithLifecycle()
    val scope = rememberCoroutineScope()
    val focusManager = LocalFocusManager.current
    val clipboard = remember { context.getSystemService(ClipboardManager::class.java) }

    var snapshot by remember { mutableStateOf(ModelSnapshot()) }
    var catalogMeta by remember { mutableStateOf<Map<String, RepoCatalogEntry>>(emptyMap()) }
    var loading by remember { mutableStateOf(true) }
    var query by rememberSaveable { mutableStateOf("") }
    var sortMode by rememberSaveable { mutableStateOf(ModelSort.Recent) }
    val prefs = remember { EnginePrefs(context) }
    var defaultModel by remember { mutableStateOf(prefs.defaultModel) }
    var pendingDelete by remember { mutableStateOf<LocalModel?>(null) }
    var deleting by remember { mutableStateOf(false) }

    val activeModel = status.activeModel.ifEmpty { snapshot.activeModel.orEmpty() }
    val switchingModel = status.switchingModel

    val needle = query.trim()
    val visibleModels = remember(snapshot.models, needle, sortMode, activeModel, defaultModel, catalogMeta) {
        val filtered = if (needle.isEmpty()) {
            snapshot.models
        } else {
            snapshot.models.filter { model ->
                val profile = profileOf(model.id)
                val spec = catalogMeta[model.id]
                model.id.contains(needle, ignoreCase = true) ||
                    profile.displayName.contains(needle, ignoreCase = true) ||
                    (spec?.displayName?.contains(needle, ignoreCase = true) == true) ||
                    profile.quant.contains(needle, ignoreCase = true) ||
                    profile.familyNote.contains(needle, ignoreCase = true)
            }
        }
        when (sortMode) {
            ModelSort.Recent -> filtered.sortedWith(
                compareByDescending<LocalModel> { it.id == activeModel }
                    .thenByDescending { it.id == defaultModel }
                    .thenByDescending { it.lastUsed },
            )
            ModelSort.Size -> filtered.sortedByDescending { it.sizeBytes }
            ModelSort.Name -> filtered.sortedBy {
                (catalogMeta[it.id]?.displayName ?: profileOf(it.id).displayName).lowercase()
            }
        }
    }

    fun reload() {
        loading = true
        scope.launch {
            val (next, meta) = withContext(Dispatchers.IO) {
                ModelCatalog.load(context) to RepoCatalog.loadCachedMetadataMap(context)
            }
            snapshot = next
            catalogMeta = meta
            loading = false
        }
    }

    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) {
        defaultModel = prefs.defaultModel
        reload()
    }
    LaunchedEffect(status.sync?.phase, status.serviceRunning, status.activeModel) { reload() }
    LaunchedEffect(status.switchingModel) { defaultModel = prefs.defaultModel }

    PullToRefreshBox(
        isRefreshing = loading,
        onRefresh = { reload() },
        modifier = modifier.fillMaxSize(),
    ) {
        LazyColumn(
            modifier = Modifier.fillMaxSize().imePadding(),
            contentPadding = PaddingValues(horizontal = 16.dp, vertical = 14.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            item {
                StorageCard(
                    used = snapshot.usedBytes,
                    free = snapshot.freeBytes,
                    quota = snapshot.quotaBytes,
                    installed = snapshot.models.count { it.installed },
                    total = snapshot.models.size,
                    onOpenStorage = onOpenStorage,
                    onOpenTuning = onOpenTuning,
                )
            }

            // Quick jump banner to the Repository tab
            item {
                BrowseRepoBanner(
                    repoTotalCount = catalogMeta.size,
                    onClick = onOpenRepo,
                )
            }

            status.sync?.let { sync ->
                item { SyncCard(sync) }
            }

            item {
                OutlinedTextField(
                    value = query,
                    onValueChange = { query = it },
                    placeholder = { Text("搜索本机模型、系列或量化（如 Q4_K_M）…") },
                    leadingIcon = { Icon(Icons.Filled.Search, contentDescription = null) },
                    trailingIcon = {
                        if (query.isNotEmpty()) {
                            IconButton(onClick = { query = "" }) {
                                Icon(Icons.Filled.Close, contentDescription = "清空搜索")
                            }
                        }
                    },
                    singleLine = true,
                    shape = RoundedCornerShape(14.dp),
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
                    Row(
                        modifier = Modifier
                            .weight(1f)
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        ModelSort.entries.forEach { mode ->
                            FilterChip(
                                selected = sortMode == mode,
                                onClick = { sortMode = mode },
                                label = { Text(mode.label) },
                            )
                        }
                    }
                    Spacer(Modifier.width(6.dp))
                    if (snapshot.models.isNotEmpty()) {
                        StatusChip("${visibleModels.size}/${snapshot.models.size}", Tone.Neutral, mono = true)
                    }
                    IconButton(onClick = { reload() }, enabled = !loading) {
                        Icon(Icons.Filled.Refresh, contentDescription = "刷新模型列表")
                    }
                }
            }

            if (!loading && visibleModels.isEmpty()) {
                item {
                    EmptyState(
                        icon = Icons.Filled.Memory,
                        title = if (needle.isEmpty()) "本机暂无已同步模型" else "没有匹配的本机模型",
                        detail = if (needle.isEmpty()) {
                            "打开「仓库」页面浏览路由端 JSON 模型清单，即可一键拉取并同步 GGUF 模型到手机。"
                        } else {
                            "请尝试更换关键词，或前往「仓库」查找更多模型。"
                        },
                        action = {
                            if (needle.isEmpty()) {
                                Button(
                                    onClick = onOpenRepo,
                                    shape = RoundedCornerShape(12.dp),
                                ) {
                                    Icon(Icons.Filled.Storefront, contentDescription = null, modifier = Modifier.size(18.dp))
                                    Spacer(Modifier.width(6.dp))
                                    Text("浏览模型仓库")
                                }
                            } else {
                                OutlinedButton(onClick = { query = "" }) {
                                    Text("清空搜索条件")
                                }
                            }
                        },
                    )
                }
            } else {
                items(visibleModels, key = { it.id }) { model ->
                    ModelItemCard(
                        modifier = Modifier.animateItem(),
                        model = model,
                        catalogSpec = catalogMeta[model.id],
                        active = model.id == activeModel,
                        isDefault = model.id == defaultModel,
                        switching = switchingModel == model.id,
                        switchEnabled = switchingModel.isEmpty() && !status.generating,
                        canDelete = model.id != activeModel &&
                            model.id != switchingModel &&
                            switchingModel.isEmpty() &&
                            !deleting,
                        onCopyId = {
                            clipboard?.setPrimaryClip(ClipData.newPlainText("模型 ID", model.id))
                            UiMessages.show("已复制模型 ID：${model.id}")
                        },
                        onDelete = { pendingDelete = model },
                        onSwitch = {
                            if (status.generating) {
                                UiMessages.show("正在生成回复，请稍后再切换模型")
                            } else {
                                WorkerService.switchModel(context, model.id)
                            }
                        },
                        onToggleDefault = {
                            val next = if (defaultModel == model.id) "" else model.id
                            prefs.defaultModel = next
                            defaultModel = next
                            if (WorkerService.running) {
                                WorkerService.restart(context)
                            }
                            UiMessages.show(
                                when {
                                    next.isEmpty() -> "已取消默认预载模型"
                                    WorkerService.running -> "已设为默认：$next，正在同步状态…"
                                    else -> "已设为默认预载：$next"
                                },
                            )
                        },
                    )
                }
            }

            if (snapshot.models.isNotEmpty()) {
                item {
                    Text(
                        "模型支持断点续传与 SHA-256 完整性校验；超出存储配额时按最近最少使用 (LRU) 自动淘汰未驻留模型。",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.padding(horizontal = 4.dp, vertical = 4.dp),
                    )
                }
            }
        }
    }

    pendingDelete?.let { model ->
        val displayTitle = catalogMeta[model.id]?.displayName ?: profileOf(model.id).displayName
        ConfirmDialog(
            title = "删除本地模型？",
            text = "即将从本机移除「$displayTitle」（释放 ${formatBytes(model.sizeBytes)} 空间）。需要时仍可在「仓库」页重新同步。",
            confirmLabel = if (deleting) "删除中…" else "确认删除",
            dismissLabel = "取消",
            destructive = true,
            onDismiss = { if (!deleting) pendingDelete = null },
            onConfirm = {
                if (!deleting) {
                    deleting = true
                    val wasDefault = prefs.defaultModel == model.id
                    scope.launch {
                        val result = withContext(Dispatchers.IO) {
                            WorkerService.deleteLocalModel(context, model.id)
                        }
                        deleting = false
                        pendingDelete = null
                        if (result.ok) {
                            if (wasDefault) {
                                prefs.defaultModel = ""
                                defaultModel = ""
                            }
                            UiMessages.show(
                                when {
                                    wasDefault && WorkerService.running ->
                                        "已删除模型并清除原默认设置"
                                    else -> "已删除模型：$displayTitle"
                                },
                            )
                            if (wasDefault && WorkerService.running) {
                                WorkerService.restart(context)
                            }
                            reload()
                        } else {
                            UiMessages.show(result.userMessage)
                            reload()
                        }
                    }
                }
            },
        )
    }
}

@Composable
private fun BrowseRepoBanner(
    repoTotalCount: Int,
    onClick: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(16.dp)
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .clip(shape)
            .clickable(onClick = onClick),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(1.dp, tokens.brandBorder.copy(alpha = 0.7f)),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .background(
                    Brush.horizontalGradient(
                        colors = listOf(
                            tokens.heroGradientStart.copy(alpha = 0.5f),
                            tokens.heroGradientEnd.copy(alpha = 0.5f),
                        ),
                    ),
                )
                .padding(horizontal = 14.dp, vertical = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            LeadingIcon(Icons.Filled.Storefront, boxSize = 36.dp, tone = Tone.Brand)
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
                Text(
                    "浏览 PC 路由端模型仓库",
                    style = MaterialTheme.typography.titleSmall.copy(fontWeight = FontWeight.Bold),
                )
                Text(
                    if (repoTotalCount > 0) {
                        "路由端仓库共 $repoTotalCount 个模型，支持手机一键拉取并同步"
                    } else {
                        "通过路由端 API 实时读取仓库模型清单，一键下发同步到本机"
                    },
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            Icon(
                Icons.Filled.ChevronRight,
                contentDescription = "前往仓库",
                tint = MaterialTheme.colorScheme.primary,
            )
        }
    }
}

@Composable
private fun StorageCard(
    used: Long,
    free: Long,
    quota: Long,
    installed: Int,
    total: Int,
    onOpenStorage: () -> Unit,
    onOpenTuning: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    val percent = if (quota <= 0) 0 else ((used * 100) / quota).toInt().coerceIn(0, 100)
    val ratio = if (quota <= 0) 0f else (used.toFloat() / quota).coerceIn(0f, 1f)
    val remaining = (quota - used).coerceAtLeast(0)

    SectionCard(
        title = "本机存储配额",
        icon = Icons.Filled.Storage,
        trailing = {
            StatusChip(
                "$percent% 已用",
                tone = if (percent >= 85) Tone.Warn else Tone.Brand,
                mono = true,
            )
        },
    ) {
        Row(
            verticalAlignment = Alignment.Bottom,
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Text(
                formatBytes(used),
                style = MaterialTheme.typography.headlineMedium.copy(fontFamily = MonoFontFamily),
            )
            Text(
                "/ ${formatBytes(quota)}",
                style = MaterialTheme.typography.bodyMedium.copy(fontFamily = MonoFontFamily),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(bottom = 3.dp),
            )
        }

        Box(
            modifier = Modifier
                .fillMaxWidth()
                .height(9.dp)
                .clip(RoundedCornerShape(50))
                .background(MaterialTheme.colorScheme.surfaceVariant),
        ) {
            if (ratio > 0f) {
                Box(
                    modifier = Modifier
                        .fillMaxWidth(ratio.coerceAtLeast(0.02f))
                        .height(9.dp)
                        .clip(RoundedCornerShape(50))
                        .background(
                            Brush.horizontalGradient(
                                colors = listOf(tokens.wheelBlue, tokens.wheelGreen),
                            ),
                        ),
                )
            }
        }

        Row(verticalAlignment = Alignment.CenterVertically) {
            Text(
                "配额剩余 ${formatBytes(remaining)} · 磁盘可用 ${formatBytes(free)}",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.weight(1f),
            )
            Text(
                "已就绪 $installed / $total",
                style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }

        HorizontalDivider(color = tokens.cardBorder)

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            TextButton(
                onClick = onOpenStorage,
                contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
            ) {
                Icon(Icons.Filled.FolderOpen, contentDescription = null, modifier = Modifier.size(16.dp))
                Spacer(Modifier.width(6.dp))
                Text("存储路径详情")
            }
            TextButton(
                onClick = onOpenTuning,
                contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
            ) {
                Icon(Icons.Filled.Tune, contentDescription = null, modifier = Modifier.size(16.dp))
                Spacer(Modifier.width(6.dp))
                Text("加载与缓存设置")
            }
        }
    }
}

@Composable
private fun SyncCard(sync: SyncStatus) {
    val isFailed = sync.phase == "failed"
    SectionCard(
        title = "正在同步新模型",
        icon = Icons.Filled.CloudDownload,
        iconTone = if (isFailed) Tone.Error else Tone.Brand,
        highlighted = !isFailed,
        trailing = {
            if (sync.phase == "downloading" && sync.totalBytes > 0) {
                StatusChip("${sync.percent}%", Tone.Brand, mono = true)
            }
        },
    ) {
        Text(
            sync.modelId,
            style = MaterialTheme.typography.titleSmall.copy(fontFamily = MonoFontFamily),
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        Text(
            when (sync.phase) {
                "downloading" ->
                    "${formatBytes(sync.receivedBytes)} / ${formatBytes(sync.totalBytes)}"
                "verifying" -> "正在计算并核对 SHA-256 校验值…"
                "done" -> "同步完成"
                "failed" -> "同步失败：${sync.error.ifEmpty { "未知传输错误" }}"
                else -> sync.phase
            },
            style = MaterialTheme.typography.bodySmall,
            color = if (isFailed) {
                MaterialTheme.colorScheme.error
            } else {
                MaterialTheme.colorScheme.onSurfaceVariant
            },
        )
        when (sync.phase) {
            "downloading" -> LinearProgressIndicator(
                progress = { sync.percent / 100f },
                modifier = Modifier
                    .fillMaxWidth()
                    .height(6.dp)
                    .clip(RoundedCornerShape(50)),
            )
            "verifying" -> LinearProgressIndicator(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(6.dp)
                    .clip(RoundedCornerShape(50)),
            )
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ModelItemCard(
    model: LocalModel,
    catalogSpec: RepoCatalogEntry?,
    active: Boolean,
    isDefault: Boolean,
    switching: Boolean,
    switchEnabled: Boolean,
    canDelete: Boolean,
    onCopyId: () -> Unit,
    onDelete: () -> Unit,
    onSwitch: () -> Unit,
    onToggleDefault: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val tokens = BicycleThemeTokens.colors
    val profile = remember(model.id) { profileOf(model.id) }
    val displayTitle = catalogSpec?.displayName?.ifEmpty { profile.displayName } ?: profile.displayName
    val quant = catalogSpec?.quant?.ifEmpty { profile.quant } ?: profile.quant

    val (stateLabel, stateTone) = when {
        active -> "运行中" to Tone.Ok
        model.state == "present" -> (if (model.verified) "已就绪" else "已下载") to Tone.Ok
        model.state == "syncing" -> "同步中" to Tone.Warn
        model.state == "failed" -> "同步失败" to Tone.Error
        model.state == "evicted" -> "已淘汰" to Tone.Neutral
        else -> model.state to Tone.Neutral
    }

    val shape = RoundedCornerShape(18.dp)
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(
            width = if (active) 1.5.dp else 1.dp,
            color = when {
                active -> tokens.ok.copy(alpha = 0.75f)
                isDefault -> tokens.brandBorder
                else -> tokens.cardBorder
            },
        ),
    ) {
        Column(
            modifier = Modifier.padding(15.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Row(
                verticalAlignment = Alignment.Top,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                ModelFamilyLogo(
                    modelId = model.id,
                    logo = catalogSpec?.logo.orEmpty(),
                    family = catalogSpec?.family.orEmpty(),
                    size = 42.dp,
                )
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            displayTitle,
                            style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.Bold),
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f),
                        )
                        StatusChip(stateLabel, stateTone, withDot = active)
                    }

                    Row(
                        modifier = Modifier
                            .clip(RoundedCornerShape(6.dp))
                            .clickable(onClick = onCopyId)
                            .padding(vertical = 1.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Text(
                            model.id,
                            style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f, fill = false),
                        )
                        Icon(
                            Icons.Filled.ContentCopy,
                            contentDescription = "复制模型 ID",
                            modifier = Modifier.size(12.dp),
                            tint = MaterialTheme.colorScheme.outline,
                        )
                    }
                }
            }

            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                StatusChip("GGUF", Tone.Neutral, mono = true)
                if (catalogSpec?.formattedParams?.isNotEmpty() == true) {
                    StatusChip(catalogSpec.formattedParams, Tone.Neutral, mono = true)
                }
                if (quant.isNotEmpty()) {
                    StatusChip(quant, Tone.Brand, mono = true)
                }
                StatusChip(formatBytes(model.sizeBytes), Tone.Neutral, mono = true)
                if (catalogSpec?.formattedCtxMax?.isNotEmpty() == true) {
                    StatusChip("CTX ${catalogSpec.formattedCtxMax}", Tone.Neutral, mono = true)
                }
                if (model.verified) {
                    StatusChip("SHA-256 ✓", Tone.Ok, mono = true)
                }
                if (isDefault) {
                    StatusChip("默认预载", Tone.Brand)
                }
            }

            val notes = listOfNotNull(
                profile.familyNote.ifEmpty { null },
                if (model.lastUsed > 0) "上次使用 ${formatRelativeTime(model.lastUsed)}" else null,
            ).joinToString(" · ")
            if (notes.isNotEmpty()) {
                Text(
                    notes,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            HorizontalDivider(color = tokens.cardBorder)

            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                TextButton(
                    onClick = onDelete,
                    enabled = canDelete,
                    colors = ButtonDefaults.textButtonColors(
                        contentColor = MaterialTheme.colorScheme.error,
                    ),
                    contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
                ) {
                    Icon(
                        Icons.Filled.DeleteOutline,
                        contentDescription = null,
                        modifier = Modifier.size(17.dp),
                    )
                    Spacer(Modifier.width(4.dp))
                    Text(if (active) "使用中" else "删除")
                }

                Spacer(Modifier.weight(1f))

                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    if (model.installed && !active) {
                        Button(
                            onClick = onSwitch,
                            enabled = switchEnabled,
                            shape = RoundedCornerShape(10.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            if (switching) {
                                CircularProgressIndicator(
                                    modifier = Modifier.size(14.dp),
                                    strokeWidth = 2.dp,
                                    color = MaterialTheme.colorScheme.onPrimary,
                                )
                            } else {
                                Icon(
                                    Icons.Filled.SwapHoriz,
                                    contentDescription = null,
                                    modifier = Modifier.size(16.dp),
                                )
                            }
                            Spacer(Modifier.width(5.dp))
                            Text(
                                if (switching) "切换中…" else "切换",
                                style = MaterialTheme.typography.labelMedium,
                            )
                        }
                    }

                    if (model.installed) {
                        if (isDefault) {
                            OutlinedButton(
                                onClick = onToggleDefault,
                                shape = RoundedCornerShape(10.dp),
                                contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                            ) {
                                Icon(
                                    Icons.Filled.Star,
                                    contentDescription = null,
                                    modifier = Modifier.size(16.dp),
                                    tint = MaterialTheme.colorScheme.primary,
                                )
                                Spacer(Modifier.width(5.dp))
                                Text("取消默认", style = MaterialTheme.typography.labelMedium)
                            }
                        } else {
                            FilledTonalButton(
                                onClick = onToggleDefault,
                                shape = RoundedCornerShape(10.dp),
                                contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                            ) {
                                Icon(
                                    Icons.Filled.StarBorder,
                                    contentDescription = null,
                                    modifier = Modifier.size(16.dp),
                                )
                                Spacer(Modifier.width(5.dp))
                                Text("设为默认", style = MaterialTheme.typography.labelMedium)
                            }
                        }
                    }
                }
            }
        }
    }
}
