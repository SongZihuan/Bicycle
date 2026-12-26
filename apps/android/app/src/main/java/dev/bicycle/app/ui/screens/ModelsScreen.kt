package dev.bicycle.app.ui.screens

import android.content.ClipData
import android.content.ClipboardManager
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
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
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.ChevronRight
import androidx.compose.material.icons.filled.CloudDownload
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.DeleteOutline
import androidx.compose.material.icons.filled.Memory
import androidx.compose.material.icons.automirrored.filled.Sort
import androidx.compose.material.icons.filled.Star
import androidx.compose.material.icons.filled.StarBorder
import androidx.compose.material.icons.filled.Storage
import androidx.compose.material.icons.filled.Storefront
import androidx.compose.material.icons.filled.SwapHoriz
import androidx.compose.material.icons.filled.Tune
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.material3.rememberModalBottomSheetState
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
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.core.EnginePrefs
import dev.bicycle.app.permissions.PermissionActions
import dev.bicycle.app.state.LocalModel
import dev.bicycle.app.state.ModelCatalog
import dev.bicycle.app.state.ModelSnapshot
import dev.bicycle.app.state.RepoCatalog
import dev.bicycle.app.state.RepoCatalogEntry
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.state.profileOf
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.CompactSearchBar
import dev.bicycle.app.ui.components.ConfirmDialog
import dev.bicycle.app.ui.components.EmptyState
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.LeadingIcon
import dev.bicycle.app.ui.components.ModelFamilyLogo
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.StatusDot
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.components.formatBytes
import dev.bicycle.app.ui.components.formatRelativeTime
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily
import dev.bicycle.app.worker.WorkerService
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

internal enum class LocalModelScope(val label: String) {
    All("全部"),
    Installed("已安装"),
    Unready("未就绪"),
}

internal enum class LocalModelOrder(val label: String) {
    Recent("最近使用优先"),
    Size("体积从大到小"),
    Name("名称"),
}

internal fun visibleLocalModels(
    models: List<LocalModel>,
    catalogMeta: Map<String, RepoCatalogEntry>,
    activeModel: String,
    defaultModel: String,
    query: String,
    scope: LocalModelScope,
    order: LocalModelOrder,
): List<LocalModel> {
    val needle = query.trim()
    val filtered = models.filter { model ->
        val matchesScope = when (scope) {
            LocalModelScope.All -> true
            LocalModelScope.Installed -> model.installed
            LocalModelScope.Unready -> !model.installed
        }
        if (!matchesScope) return@filter false
        if (needle.isEmpty()) return@filter true
        val profile = profileOf(model.id)
        val spec = catalogMeta[model.id]
        model.id.contains(needle, ignoreCase = true) ||
            profile.displayName.contains(needle, ignoreCase = true) ||
            spec?.displayName?.contains(needle, ignoreCase = true) == true ||
            profile.quant.contains(needle, ignoreCase = true) ||
            spec?.quant?.contains(needle, ignoreCase = true) == true ||
            profile.familyNote.contains(needle, ignoreCase = true)
    }
    return when (order) {
        LocalModelOrder.Recent -> filtered.sortedWith(
            compareByDescending<LocalModel> { it.id == activeModel }
                .thenByDescending { it.id == defaultModel }
                .thenByDescending { it.lastUsed },
        )
        LocalModelOrder.Size -> filtered.sortedByDescending { it.sizeBytes }
        LocalModelOrder.Name -> filtered.sortedBy {
            (catalogMeta[it.id]?.displayName?.ifEmpty { null } ?: profileOf(it.id).displayName).lowercase()
        }
    }
}

private fun localDisplayName(modelId: String, meta: RepoCatalogEntry?): String =
    meta?.displayName?.ifEmpty { null } ?: profileOf(modelId).displayName

/**
 * 模型: local runtime status and installed GGUF models only. Remote discovery
 * and download queues live in 仓库; storage paths & quota details stay in 存储.
 */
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
    val clipboard = remember { context.getSystemService(ClipboardManager::class.java) }

    var snapshot by remember { mutableStateOf(ModelSnapshot()) }
    var catalogMeta by remember { mutableStateOf<Map<String, RepoCatalogEntry>>(emptyMap()) }
    var refreshing by remember { mutableStateOf(true) }
    var query by rememberSaveable { mutableStateOf("") }
    var scopeFilter by rememberSaveable { mutableStateOf(LocalModelScope.All) }
    var sortOrder by rememberSaveable { mutableStateOf(LocalModelOrder.Recent) }
    var showSortMenu by remember { mutableStateOf(false) }
    val prefs = remember { EnginePrefs(context) }
    var defaultModel by remember { mutableStateOf(prefs.defaultModel) }
    var selectedModel by remember { mutableStateOf<LocalModel?>(null) }
    var pendingDelete by remember { mutableStateOf<LocalModel?>(null) }
    var deleting by remember { mutableStateOf(false) }

    val activeModel = status.activeModel.ifEmpty { snapshot.activeModel.orEmpty() }
    val switchingModel = status.switchingModel
    val syncInFlight = status.sync?.phase in setOf("downloading", "verifying")
    val visibleModels = remember(
        snapshot.models, catalogMeta, activeModel, defaultModel, query, scopeFilter, sortOrder,
    ) {
        visibleLocalModels(
            models = snapshot.models,
            catalogMeta = catalogMeta,
            activeModel = activeModel,
            defaultModel = defaultModel,
            query = query,
            scope = scopeFilter,
            order = sortOrder,
        )
    }
    val installedCount = snapshot.models.count { it.installed }
    val unreadyCount = snapshot.models.size - installedCount

    var reloadJob: kotlinx.coroutines.Job? by remember { mutableStateOf(null) }

    fun reload(showIndicator: Boolean = false) {
        if (showIndicator) refreshing = true
        reloadJob?.cancel()
        reloadJob = scope.launch {
            val (next, meta) = withContext(Dispatchers.IO) {
                ModelCatalog.load(context) to RepoCatalog.loadCachedMetadataMap(context)
            }
            snapshot = next
            catalogMeta = meta
            refreshing = false
        }
    }

    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) {
        defaultModel = prefs.defaultModel
        reload(showIndicator = snapshot.models.isEmpty())
    }
    LaunchedEffect(status.sync?.phase, status.serviceRunning, status.activeModel) { reload() }
    LaunchedEffect(status.switchingModel) {
        if (status.switchingModel.isEmpty()) defaultModel = prefs.defaultModel
        reload()
    }

    fun copyModelId(modelId: String) {
        clipboard?.setPrimaryClip(ClipData.newPlainText("模型 ID", modelId))
        UiMessages.show("已复制模型 ID：$modelId")
    }

    fun switchTo(model: LocalModel) {
        if (status.generating) {
            UiMessages.show("正在生成回复，请稍后再切换模型")
            return
        }
        PermissionActions.switchModel(context, model.id)
    }

    fun toggleDefault(model: LocalModel) {
        val next = if (defaultModel == model.id) "" else model.id
        prefs.defaultModel = next
        defaultModel = next
        if (WorkerService.running) PermissionActions.restartService(context)
        UiMessages.show(
            when {
                next.isEmpty() -> "已取消启动预载模型"
                WorkerService.running -> "已设为启动预载：$next，正在重启本机服务应用"
                else -> "已设为启动预载：$next（下次启动服务时加载）"
            },
        )
    }

    PullToRefreshBox(
        isRefreshing = refreshing,
        onRefresh = { reload(showIndicator = true) },
        modifier = modifier.fillMaxSize(),
    ) {
        LazyColumn(
            modifier = Modifier.fillMaxSize().imePadding(),
            contentPadding = PaddingValues(horizontal = 16.dp, vertical = 14.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            item {
                RuntimeHero(
                    activeModelId = activeModel,
                    activeSpec = catalogMeta[activeModel],
                    activeSizeBytes = snapshot.models.firstOrNull { it.id == activeModel }?.sizeBytes ?: 0L,
                    defaultLabel = defaultModel.takeIf { it.isNotEmpty() }?.let {
                        localDisplayName(it, catalogMeta[it])
                    }.orEmpty(),
                    switchingModel = switchingModel,
                    serviceRunning = status.serviceRunning,
                    generating = status.generating,
                    onOpenTuning = onOpenTuning,
                )
            }

            item {
                StorageStrip(
                    used = snapshot.usedBytes,
                    free = snapshot.freeBytes,
                    quota = snapshot.quotaBytes,
                    installed = installedCount,
                    onClick = onOpenStorage,
                )
            }

            item {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(top = 4.dp, start = 2.dp, end = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text("本机模型", style = MaterialTheme.typography.titleMedium)
                    Spacer(Modifier.width(8.dp))
                    Text(
                        "${visibleModels.size}/${snapshot.models.size}",
                        style = MaterialTheme.typography.labelMedium.copy(fontFamily = MonoFontFamily),
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.weight(1f),
                    )
                    Box {
                        IconButton(onClick = { showSortMenu = true }, modifier = Modifier.size(32.dp)) {
                            Icon(
                                Icons.AutoMirrored.Filled.Sort,
                                contentDescription = "排序方式：${sortOrder.label}",
                                modifier = Modifier.size(19.dp),
                                tint = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        DropdownMenu(expanded = showSortMenu, onDismissRequest = { showSortMenu = false }) {
                            LocalModelOrder.entries.forEach { option ->
                                DropdownMenuItem(
                                    text = { Text(option.label) },
                                    trailingIcon = {
                                        if (sortOrder == option) {
                                            Icon(Icons.Filled.CheckCircle, contentDescription = null, modifier = Modifier.size(16.dp))
                                        }
                                    },
                                    onClick = {
                                        sortOrder = option
                                        showSortMenu = false
                                    },
                                )
                            }
                        }
                    }
                }
            }

            item {
                CompactSearchBar(
                    query = query,
                    onQueryChange = { query = it },
                    placeholder = "搜索本机模型名称、系列或量化…",
                )
            }

            item {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    LocalModelScope.entries.forEach { tab ->
                        val count = when (tab) {
                            LocalModelScope.All -> snapshot.models.size
                            LocalModelScope.Installed -> installedCount
                            LocalModelScope.Unready -> unreadyCount
                        }
                        FilterChip(
                            selected = scopeFilter == tab,
                            onClick = { scopeFilter = tab },
                            label = { Text(if (count > 0) "${tab.label} $count" else tab.label) },
                        )
                    }
                }
            }

            if (!refreshing && visibleModels.isEmpty()) {
                item {
                    EmptyState(
                        icon = Icons.Filled.Memory,
                        title = when {
                            query.isNotBlank() -> "没有匹配的本机模型"
                            scopeFilter == LocalModelScope.Unready -> "没有未就绪的模型记录"
                            else -> "本机还没有安装模型"
                        },
                        detail = if (query.isNotBlank()) {
                            "换个关键词试试，或清空搜索条件。"
                        } else {
                            "前往「仓库」挑选模型，从 PC 局域网一键同步到本机。"
                        },
                        action = {
                            if (query.isNotBlank()) {
                                OutlinedButton(onClick = { query = "" }) { Text("清空搜索") }
                            } else {
                                Button(onClick = onOpenRepo, shape = RoundedCornerShape(12.dp)) {
                                    Icon(Icons.Filled.Storefront, contentDescription = null, modifier = Modifier.size(18.dp))
                                    Spacer(Modifier.width(6.dp))
                                    Text("浏览模型仓库")
                                }
                            }
                        },
                    )
                }
            } else {
                items(visibleModels, key = { it.id }) { model ->
                    val active = model.id == activeModel
                    val modelSyncing = model.state == "syncing" ||
                        (status.sync?.modelId == model.id && syncInFlight)
                    LocalModelCard(
                        modifier = Modifier.animateItem(),
                        model = model,
                        displayName = localDisplayName(model.id, catalogMeta[model.id]),
                        quant = catalogMeta[model.id]?.quant?.ifEmpty { null } ?: profileOf(model.id).quant,
                        paramsText = catalogMeta[model.id]?.formattedParams.orEmpty(),
                        active = active,
                        isDefault = model.id == defaultModel,
                        switching = switchingModel == model.id,
                        syncInFlight = modelSyncing,
                        switchEnabled = switchingModel.isEmpty() && !status.generating && !syncInFlight,
                        onOpenDetail = { selectedModel = model },
                        onSwitch = { switchTo(model) },
                    )
                }
            }

            item { Spacer(Modifier.height(8.dp)) }
        }
    }

    selectedModel?.let { model ->
        LocalModelDetailSheet(
            model = model,
            catalogSpec = catalogMeta[model.id],
            active = model.id == activeModel,
            isDefault = model.id == defaultModel,
            switching = switchingModel == model.id,
            switchEnabled = switchingModel.isEmpty() && !status.generating && !(status.sync?.phase in setOf("downloading", "verifying")),
            canDelete = model.id != activeModel &&
                model.id != switchingModel &&
                switchingModel.isEmpty() &&
                !(status.sync?.modelId == model.id && syncInFlight) &&
                !deleting,
            onDismiss = { selectedModel = null },
            onSwitch = {
                selectedModel = null
                switchTo(model)
            },
            onToggleDefault = { toggleDefault(model) },
            onCopyId = { copyModelId(model.id) },
            onOpenTuning = {
                selectedModel = null
                onOpenTuning()
            },
            onOpenRepo = {
                selectedModel = null
                onOpenRepo()
            },
            onDelete = {
                selectedModel = null
                pendingDelete = model
            },
        )
    }

    pendingDelete?.let { model ->
        val displayTitle = localDisplayName(model.id, catalogMeta[model.id])
        ConfirmDialog(
            title = "删除本地模型？",
            text = "即将从本机移除「$displayTitle」（释放约 ${formatBytes(model.sizeBytes)} 空间）。需要时可随时在「仓库」页重新同步。",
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
                                if (wasDefault && WorkerService.running) "已删除模型并清除启动预载设置"
                                else "已删除模型：$displayTitle",
                            )
                            if (wasDefault && WorkerService.running) PermissionActions.restartService(context)
                        } else {
                            UiMessages.show(result.userMessage)
                        }
                        reload()
                    }
                }
            },
        )
    }
}

@Composable
private fun RuntimeHero(
    activeModelId: String,
    activeSpec: RepoCatalogEntry?,
    activeSizeBytes: Long,
    defaultLabel: String,
    switchingModel: String,
    serviceRunning: Boolean,
    generating: Boolean,
    onOpenTuning: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(20.dp)
    val hasActive = activeModelId.isNotEmpty()
    val profile = remember(activeModelId) { if (activeModelId.isEmpty()) null else profileOf(activeModelId) }
    val title = if (hasActive) {
        activeSpec?.displayName?.ifEmpty { null } ?: profile?.displayName.orEmpty()
    } else {
        "当前未加载模型"
    }
    val quant = activeSpec?.quant?.ifEmpty { null } ?: profile?.quant.orEmpty()
    val detail = if (hasActive) {
        listOf(quant, activeSpec?.formattedParams.orEmpty(), if (activeSizeBytes > 0) formatBytes(activeSizeBytes) else "")
            .filter { it.isNotEmpty() }
            .joinToString(" · ")
            .ifEmpty { activeModelId }
    } else {
        if (serviceRunning) "在下方已安装模型中选择一个立即加载" else "启动本机服务后，可加载模型承接推理任务"
    }

    val (stateLabel, stateTone) = when {
        switchingModel.isNotEmpty() -> "正在切换模型" to Tone.Warn
        hasActive && generating -> "推理生成中" to Tone.Ok
        hasActive -> "运行中" to Tone.Ok
        serviceRunning -> "空闲待命" to Tone.Brand
        else -> "服务未运行" to Tone.Neutral
    }

    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(1.dp, if (hasActive) tokens.okBorder else tokens.cardBorder),
    ) {
        Column(
            modifier = Modifier
                .background(
                    Brush.linearGradient(
                        listOf(
                            tokens.heroGradientStart.copy(alpha = 0.8f),
                            tokens.heroGradientEnd.copy(alpha = 0.8f),
                            tokens.cardSurface,
                        ),
                    ),
                )
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                StatusDot(
                    color = when (stateTone) {
                        Tone.Ok -> tokens.ok
                        Tone.Warn -> tokens.warn
                        Tone.Brand -> MaterialTheme.colorScheme.primary
                        else -> MaterialTheme.colorScheme.onSurfaceVariant
                    },
                    size = 7.dp,
                )
                Spacer(Modifier.width(7.dp))
                Text(
                    stateLabel,
                    style = MaterialTheme.typography.labelLarge,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.weight(1f),
                )
                TextButton(
                    onClick = onOpenTuning,
                    contentPadding = PaddingValues(horizontal = 8.dp, vertical = 0.dp),
                ) {
                    Icon(Icons.Filled.Tune, contentDescription = null, modifier = Modifier.size(15.dp))
                    Spacer(Modifier.width(4.dp))
                    Text("推理参数", style = MaterialTheme.typography.labelMedium)
                }
            }

            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                if (hasActive) {
                    ModelFamilyLogo(
                        modelId = activeModelId,
                        logo = activeSpec?.logo.orEmpty(),
                        family = activeSpec?.family.orEmpty(),
                        size = 50.dp,
                    )
                } else {
                    LeadingIcon(Icons.Filled.Memory, boxSize = 50.dp, tone = Tone.Neutral)
                }
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                    Text(
                        title,
                        style = MaterialTheme.typography.titleLarge,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        detail,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }

            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(10.dp))
                    .background(tokens.cardSurface.copy(alpha = 0.78f))
                    .padding(horizontal = 10.dp, vertical = 7.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Icon(
                    if (defaultLabel.isNotEmpty()) Icons.Filled.Star else Icons.Filled.StarBorder,
                    contentDescription = null,
                    modifier = Modifier.size(15.dp),
                    tint = if (defaultLabel.isNotEmpty()) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Text(
                    if (defaultLabel.isNotEmpty()) "启动预载：$defaultLabel" else "启动预载：未指定（在模型详情中设置）",
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}

@Composable
private fun StorageStrip(
    used: Long,
    free: Long,
    quota: Long,
    installed: Int,
    onClick: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(16.dp)
    val ratio = if (quota <= 0) 0f else (used.toFloat() / quota).coerceIn(0f, 1f)
    val percent = (ratio * 100).toInt()
    val remaining = (quota - used).coerceAtLeast(0)

    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .clip(shape)
            .clickable(onClick = onClick),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(1.dp, tokens.cardBorder),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 14.dp, vertical = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(11.dp),
        ) {
            LeadingIcon(
                Icons.Filled.Storage,
                boxSize = 36.dp,
                tone = if (percent >= 85) Tone.Warn else Tone.Brand,
            )
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(5.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        "存储配额",
                        style = MaterialTheme.typography.titleSmall,
                        modifier = Modifier.weight(1f),
                    )
                    Text(
                        "${formatBytes(used)} / ${formatBytes(quota)}",
                        style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                        color = MaterialTheme.colorScheme.onSurface,
                    )
                }
                LinearProgressIndicator(
                    progress = { ratio },
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(4.dp)
                        .clip(RoundedCornerShape(50)),
                    color = if (percent >= 85) tokens.warn else MaterialTheme.colorScheme.primary,
                    trackColor = MaterialTheme.colorScheme.surfaceVariant,
                )
                Text(
                    "已装 $installed 个 · 配额剩余 ${formatBytes(remaining)} · 磁盘可用 ${formatBytes(free)}",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Icon(
                Icons.Filled.ChevronRight,
                contentDescription = "存储详情",
                modifier = Modifier.size(20.dp),
                tint = MaterialTheme.colorScheme.outline,
            )
        }
    }
}

@Composable
private fun LocalModelCard(
    model: LocalModel,
    displayName: String,
    quant: String,
    paramsText: String,
    active: Boolean,
    isDefault: Boolean,
    switching: Boolean,
    syncInFlight: Boolean,
    switchEnabled: Boolean,
    onOpenDetail: () -> Unit,
    onSwitch: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(18.dp)
    val specLine = listOf(
        quant.ifEmpty { "GGUF" },
        paramsText,
        if (model.sizeBytes > 0) formatBytes(model.sizeBytes) else "",
    ).filter { it.isNotEmpty() }.joinToString(" · ")

    val stateLabel = when {
        active -> "运行中"
        switching -> "切换中"
        model.state == "syncing" || syncInFlight -> "同步中"
        model.state == "failed" -> "同步失败"
        model.state == "evicted" -> "已淘汰"
        model.installed -> "已就绪"
        else -> model.state
    }
    val stateTone = when {
        active -> Tone.Ok
        switching || model.state == "syncing" || syncInFlight -> Tone.Brand
        model.state == "failed" -> Tone.Error
        model.installed -> Tone.Ok
        else -> Tone.Neutral
    }

    Surface(
        modifier = modifier
            .fillMaxWidth()
            .clip(shape)
            .clickable(onClick = onOpenDetail),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(
            width = if (active || switching) 1.5.dp else 1.dp,
            color = when {
                active -> tokens.okBorder
                switching -> MaterialTheme.colorScheme.primary.copy(alpha = 0.65f)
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
                horizontalArrangement = Arrangement.spacedBy(11.dp),
            ) {
                ModelFamilyLogo(modelId = model.id, size = 42.dp)
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(
                        displayName,
                        style = MaterialTheme.typography.titleMedium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        model.id,
                        style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                if (active || switching || !model.installed) {
                    StatusChip(stateLabel, stateTone, withDot = active || switching)
                } else {
                    FilledTonalButton(
                        onClick = onSwitch,
                        enabled = switchEnabled,
                        shape = RoundedCornerShape(10.dp),
                        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 5.dp),
                    ) {
                        Icon(Icons.Filled.SwapHoriz, contentDescription = null, modifier = Modifier.size(15.dp))
                        Spacer(Modifier.width(4.dp))
                        Text("加载", style = MaterialTheme.typography.labelMedium)
                    }
                }
                Icon(
                    Icons.Filled.ChevronRight,
                    contentDescription = "模型详情",
                    modifier = Modifier.size(18.dp),
                    tint = MaterialTheme.colorScheme.outline,
                )
            }

            Row(
                modifier = Modifier.padding(start = 53.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Text(
                    specLine,
                    style = MaterialTheme.typography.bodySmall.copy(fontFamily = MonoFontFamily),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f, fill = false),
                )
                if (isDefault) {
                    Icon(
                        Icons.Filled.Star,
                        contentDescription = null,
                        modifier = Modifier.size(13.dp),
                        tint = MaterialTheme.colorScheme.primary,
                    )
                    Text("启动预载", style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.primary)
                } else if (model.lastUsed > 0 && model.installed) {
                    Text(
                        "· ${formatRelativeTime(model.lastUsed)}使用",
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                    )
                }
            }

            if (model.state == "syncing" && syncInFlight) {
                LinearProgressIndicator(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(4.dp)
                        .clip(RoundedCornerShape(50)),
                )
            } else if (model.state == "failed") {
                Text(
                    "模型文件未就绪，可在「仓库」页重新同步",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.error,
                )
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun LocalModelDetailSheet(
    model: LocalModel,
    catalogSpec: RepoCatalogEntry?,
    active: Boolean,
    isDefault: Boolean,
    switching: Boolean,
    switchEnabled: Boolean,
    canDelete: Boolean,
    onDismiss: () -> Unit,
    onSwitch: () -> Unit,
    onToggleDefault: () -> Unit,
    onCopyId: () -> Unit,
    onOpenTuning: () -> Unit,
    onOpenRepo: () -> Unit,
    onDelete: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    val profile = remember(model.id) { profileOf(model.id) }
    val title = catalogSpec?.displayName?.ifEmpty { null } ?: profile.displayName
    val quant = catalogSpec?.quant?.ifEmpty { null } ?: profile.quant

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        containerColor = tokens.cardSurface,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                ModelFamilyLogo(
                    modelId = model.id,
                    logo = catalogSpec?.logo.orEmpty(),
                    family = catalogSpec?.family.orEmpty(),
                    size = 48.dp,
                )
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                    Text(title, style = MaterialTheme.typography.titleLarge)
                    Row(
                        modifier = Modifier
                            .clip(RoundedCornerShape(6.dp))
                            .clickable(onClick = onCopyId),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(5.dp),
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
                            modifier = Modifier.size(13.dp),
                            tint = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
                StatusChip(
                    text = if (active) "运行中" else if (model.installed) "已安装" else "未就绪",
                    tone = if (active || model.installed) Tone.Ok else Tone.Neutral,
                )
            }

            when {
                active -> Button(
                    onClick = onOpenTuning,
                    modifier = Modifier.fillMaxWidth().height(44.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.Tune, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(6.dp))
                    Text("模型正在运行 · 查看推理参数与优化")
                }
                model.installed -> Button(
                    onClick = onSwitch,
                    enabled = switchEnabled,
                    modifier = Modifier.fillMaxWidth().height(44.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    if (switching) {
                        CircularProgressIndicator(modifier = Modifier.size(16.dp), strokeWidth = 2.dp, color = MaterialTheme.colorScheme.onPrimary)
                    } else {
                        Icon(Icons.Filled.SwapHoriz, contentDescription = null, modifier = Modifier.size(18.dp))
                    }
                    Spacer(Modifier.width(6.dp))
                    Text(if (switching) "正在加载模型…" else "立即加载并切换到此模型")
                }
                else -> Button(
                    onClick = onOpenRepo,
                    modifier = Modifier.fillMaxWidth().height(44.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.CloudDownload, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(6.dp))
                    Text("前往仓库同步此模型")
                }
            }

            Surface(
                shape = RoundedCornerShape(14.dp),
                color = tokens.cardSurfaceSubtle,
                border = BorderStroke(1.dp, tokens.cardBorder),
            ) {
                Column(
                    modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    InfoRow("模型体积", formatBytes(model.sizeBytes), mono = true)
                    if (quant.isNotEmpty()) InfoRow("量化精度", quant, mono = true)
                    if (catalogSpec?.formattedParams?.isNotEmpty() == true) {
                        InfoRow("参数规模", catalogSpec.formattedParams, mono = true)
                    }
                    if (catalogSpec?.formattedCtxMax?.isNotEmpty() == true) {
                        InfoRow("上下文窗口", catalogSpec.formattedCtxMax, mono = true)
                    }
                    InfoRow(
                        label = "SHA-256 校验",
                        value = if (model.verified) "已通过" else "未校验",
                        valueColor = if (model.verified) tokens.ok else MaterialTheme.colorScheme.onSurface,
                    )
                    InfoRow(
                        label = "最近使用",
                        value = if (model.lastUsed > 0) formatRelativeTime(model.lastUsed) else "尚未使用",
                    )
                    if (profile.familyNote.isNotEmpty()) InfoRow("模型系列", profile.familyNote)
                }
            }

            if (model.installed) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(14.dp))
                        .background(tokens.brandContainer.copy(alpha = 0.45f))
                        .padding(horizontal = 14.dp, vertical = 8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text("启动时预载此模型", style = MaterialTheme.typography.titleSmall)
                        Text(
                            if (isDefault) "已开启 · 修改设置将重启本机服务以应用" else "Worker 服务启动时自动加载（应用时会重启本机服务）",
                            style = MaterialTheme.typography.labelSmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Switch(
                        checked = isDefault,
                        onCheckedChange = { onToggleDefault() },
                        enabled = !switching,
                    )
                }
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                OutlinedButton(
                    onClick = onCopyId,
                    shape = RoundedCornerShape(12.dp),
                    modifier = Modifier.weight(1f),
                ) {
                    Icon(Icons.Filled.ContentCopy, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.width(6.dp))
                    Text("复制 ID")
                }
                TextButton(
                    onClick = onDelete,
                    enabled = canDelete,
                    colors = ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.error),
                    modifier = Modifier.weight(1f),
                ) {
                    Icon(Icons.Filled.DeleteOutline, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(5.dp))
                    Text("删除模型")
                }
            }
            if (!canDelete) {
                Text(
                    "运行中、正在切换或正在同步的模型不可删除。",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(bottom = 20.dp),
                )
            } else {
                Spacer(Modifier.height(16.dp))
            }
        }
    }
}
