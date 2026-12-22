package dev.bicycle.app.ui.screens

import android.content.ClipData
import android.content.ClipboardManager
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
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
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.CloudDownload
import androidx.compose.material.icons.filled.Code
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.DataObject
import androidx.compose.material.icons.filled.Download
import androidx.compose.material.icons.filled.Hub
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Search
import androidx.compose.material.icons.filled.Storefront
import androidx.compose.material3.AlertDialog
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
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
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
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.bicycle.app.core.DeviceInfo
import dev.bicycle.app.core.UiPrefs
import dev.bicycle.app.pairing.PairingStore
import dev.bicycle.app.state.ModelCatalog
import dev.bicycle.app.state.RepoCatalog
import dev.bicycle.app.state.RepoCatalogEntry
import dev.bicycle.app.state.RepoCatalogSnapshot
import dev.bicycle.app.state.RepoSourceOrigin
import dev.bicycle.app.state.SyncStatus
import dev.bicycle.app.state.SyncTask
import dev.bicycle.app.state.SyncTaskState
import dev.bicycle.app.state.SyncTasks
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.state.providerBadge
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.ui.components.EmptyState
import dev.bicycle.app.ui.components.InfoRow
import dev.bicycle.app.ui.components.ModelFamilyLogo
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.StatusChip
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.components.formatBytes
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily
import dev.bicycle.app.worker.WorkerService
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

private enum class RepoFilter(val label: String) {
    All("全部"),
    Chat("对话推理"),
    Embedding("向量嵌入"),
    Runnable("本机可跑"),
    PcReady("PC 已缓存"),
    Installed("本机已装"),
}

/**
 * 仓库: browses the model repository JSON (router `GET /models`, custom JSON
 * catalog URL, or offline `catalog.json`), inspects manifest JSON & mirror
 * sources, and triggers 1-tap LAN/cloud model sync to this phone.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun RepositoryScreen(
    onOpenModels: () -> Unit = {},
    onOpenConnect: () -> Unit = {},
    onOpenSyncTasks: () -> Unit = {},
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val status by WorkerState.status.collectAsStateWithLifecycle()
    val scope = rememberCoroutineScope()
    val focusManager = LocalFocusManager.current
    val clipboard = remember { context.getSystemService(ClipboardManager::class.java) }
    val uiPrefs = remember { UiPrefs(context) }
    val store = remember { PairingStore(context) }
    val phoneRamMb = remember {
        val total = DeviceInfo.totalMemoryBytes(context)
        if (total > 0) total / (1024 * 1024) else 0L
    }
    // The PC file server address shown as the first download source.
    val routerBase = remember(store.endpoint) { RepoCatalog.deriveRouterHttpBase(store.endpoint) }

    var catalogSnapshot by remember { mutableStateOf(RepoCatalogSnapshot()) }
    var localDiskModels by remember { mutableStateOf(ModelCatalog.load(context)) }
    var loading by remember { mutableStateOf(true) }
    var query by rememberSaveable { mutableStateOf("") }
    var filter by rememberSaveable { mutableStateOf(RepoFilter.All) }
    var selectedEntry by remember { mutableStateOf<RepoCatalogEntry?>(null) }
    var showRawJsonSheet by remember { mutableStateOf(false) }
    var showSourceDialog by remember { mutableStateOf(false) }
    val syncTasks by SyncTasks.tasks.collectAsStateWithLifecycle()
    LaunchedEffect(Unit) { SyncTasks.ensureLoaded(context) }

    // Re-merge live gRPC RepoSnapshot & sync completions instantaneously without blocking on network.
    val entries = remember(catalogSnapshot.entries, status.repo, localDiskModels) {
        RepoCatalog.mergeLiveState(catalogSnapshot.entries, status.repo, localDiskModels)
    }

    val needle = query.trim()
    val visibleEntries = remember(entries, needle, filter, phoneRamMb) {
        entries.filter { item ->
            val matchesFilter = when (filter) {
                RepoFilter.All -> true
                RepoFilter.Chat -> !item.isEmbedding
                RepoFilter.Embedding -> item.isEmbedding
                RepoFilter.Runnable -> phoneRamMb <= 0L || item.minRamMb <= 0L || item.minRamMb <= phoneRamMb
                RepoFilter.PcReady -> item.downloadedOnPc
                RepoFilter.Installed -> item.installedOnPhone
            }
            val matchesQuery = needle.isEmpty() ||
                item.id.contains(needle, ignoreCase = true) ||
                item.displayName.contains(needle, ignoreCase = true) ||
                item.family.contains(needle, ignoreCase = true) ||
                item.quant.contains(needle, ignoreCase = true) ||
                item.formattedParams.contains(needle, ignoreCase = true)
            matchesFilter && matchesQuery
        }
    }

    fun reload() {
        loading = true
        if (WorkerService.running) {
            WorkerService.requestRepoModels()
        }
        scope.launch {
            val (local, loaded) = withContext(Dispatchers.IO) {
                val disk = ModelCatalog.load(context)
                val repo = RepoCatalog.load(context, status.repo, disk)
                disk to repo
            }
            localDiskModels = local
            catalogSnapshot = loaded
            loading = false
        }
    }

    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { reload() }
    LaunchedEffect(status.online, status.sync?.phase) {
        if (status.online) WorkerService.requestRepoModels()
        if (status.sync?.phase == "done") reload()
    }

    fun copyText(label: String, text: String) {
        clipboard?.setPrimaryClip(ClipData.newPlainText(label, text))
        UiMessages.show("已复制$label")
    }

    fun requestModelSync(item: RepoCatalogEntry) {
        if (!store.paired) {
            UiMessages.show("请先配对并连接 PC 路由端")
            onOpenConnect()
            return
        }
        WorkerService.requestModelSync(context, item.id, item.displayName, item.sizeBytes)
        WorkerService.requestRepoModels()
        UiMessages.show(
            if (item.downloadedOnPc) {
                "已加入同步队列：${item.displayName}"
            } else {
                "已通知 PC 端下载「${item.displayName}」，完成后将自动同步到手机"
            },
        )
    }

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
                RepoSourceHeaderCard(
                    snapshot = catalogSnapshot,
                    entries = entries,
                    online = status.online,
                    onOpenSourceConfig = { showSourceDialog = true },
                    onOpenRawJson = { showRawJsonSheet = true },
                    onRefresh = { reload() },
                    loading = loading,
                )
            }

            status.sync?.let { sync ->
                item { RepoSyncBanner(sync) }
            }

            if (syncTasks.isNotEmpty()) {
                item {
                    SyncTasksSummaryCard(
                        tasks = syncTasks,
                        onOpenAll = onOpenSyncTasks,
                        onPause = { WorkerService.pauseSync(context, it) },
                        onResume = { WorkerService.resumeSync(context, it) },
                    )
                }
            }

            if (!status.repo?.error.isNullOrEmpty()) {
                item {
                    SectionCard(
                        title = "路由端仓库提示",
                        iconTone = Tone.Error,
                    ) {
                        Text(
                            status.repo?.error.orEmpty(),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.error,
                        )
                    }
                }
            }

            item {
                RepoSearchField(
                    query = query,
                    onQueryChange = { query = it },
                    onSearch = { focusManager.clearFocus() },
                )
            }

            item {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    RepoFilter.entries.forEach { item ->
                        val count = when (item) {
                            RepoFilter.All -> entries.size
                            RepoFilter.Chat -> entries.count { !it.isEmbedding }
                            RepoFilter.Embedding -> entries.count { it.isEmbedding }
                            RepoFilter.Runnable -> entries.count {
                                phoneRamMb <= 0L || it.minRamMb <= 0L || it.minRamMb <= phoneRamMb
                            }
                            RepoFilter.PcReady -> entries.count { it.downloadedOnPc }
                            RepoFilter.Installed -> entries.count { it.installedOnPhone }
                        }
                        FilterChip(
                            selected = filter == item,
                            onClick = { filter = item },
                            label = {
                                Text(if (count > 0) "${item.label} $count" else item.label)
                            },
                        )
                    }
                }
            }

            if (!loading && visibleEntries.isEmpty()) {
                item {
                    EmptyState(
                        icon = Icons.Filled.Storefront,
                        title = if (entries.isEmpty()) {
                            if (catalogSnapshot.origin == RepoSourceOrigin.Unpaired) "尚未连接 PC 路由端"
                            else "未能获取路由端仓库列表"
                        } else {
                            "没有符合筛选条件的模型"
                        },
                        detail = if (entries.isEmpty()) {
                            if (catalogSnapshot.origin == RepoSourceOrigin.Unpaired) {
                                "模型仓库由 PC 路由端 API (GET /models) 动态提供。请先配对并连接 PC 路由端。"
                            } else {
                                "无法访问 PC 路由端仓库接口，请确认 PC 端已启动且防火墙放行 HTTP 8443 端口，或点击「配置接口地址」调整端口。"
                            }
                        } else {
                            "尝试切换筛选分类或清空搜索关键词。"
                        },
                        action = {
                            if (entries.isEmpty() && catalogSnapshot.origin == RepoSourceOrigin.Unpaired) {
                                Button(
                                    onClick = onOpenConnect,
                                    shape = RoundedCornerShape(12.dp),
                                ) {
                                    Icon(Icons.Filled.Hub, contentDescription = null, modifier = Modifier.size(18.dp))
                                    Spacer(Modifier.width(6.dp))
                                    Text("前往配对与连接")
                                }
                            } else {
                                OutlinedButton(
                                    onClick = {
                                        if (entries.isEmpty()) {
                                            showSourceDialog = true
                                        } else {
                                            filter = RepoFilter.All
                                            query = ""
                                        }
                                    },
                                ) {
                                    Text(if (entries.isEmpty()) "配置路由 API 地址" else "重置筛选条件")
                                }
                            }
                        },
                    )
                }
            } else {
                items(visibleEntries, key = { it.id }) { item ->
                    RepoModelCard(
                        modifier = Modifier.animateItem(),
                        entry = item,
                        activeOnPhone = status.activeModel == item.id && item.id.isNotEmpty(),
                        task = syncTasks.firstOrNull { it.modelId == item.id },
                        routerOnline = status.online,
                        routerBase = routerBase,
                        phoneRamMb = phoneRamMb,
                        onInspect = { selectedEntry = item },
                        onSync = { requestModelSync(item) },
                        onResume = { WorkerService.resumeSync(context, item.id) },
                        onOpenLocal = onOpenModels,
                        onOpenConnect = onOpenConnect,
                    )
                }
            }
        }
    }

    // Single Model Manifest & JSON Detail Bottom Sheet
    selectedEntry?.let { entry ->
        val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
        ModalBottomSheet(
            onDismissRequest = { selectedEntry = null },
            sheetState = sheetState,
            containerColor = BicycleThemeTokens.colors.cardSurface,
        ) {
            RepoModelDetailSheetContent(
                entry = entry,
                routerOnline = status.online,
                routerBase = routerBase,
                phoneRamMb = phoneRamMb,
                onCopy = { label, text -> copyText(label, text) },
                onSync = {
                    requestModelSync(entry)
                    selectedEntry = null
                },
                onOpenLocal = {
                    selectedEntry = null
                    onOpenModels()
                },
                onOpenConnect = {
                    selectedEntry = null
                    onOpenConnect()
                },
            )
        }
    }

    // Full Raw JSON Inspector Bottom Sheet
    if (showRawJsonSheet) {
        val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
        ModalBottomSheet(
            onDismissRequest = { showRawJsonSheet = false },
            sheetState = sheetState,
            containerColor = BicycleThemeTokens.colors.cardSurface,
        ) {
            RawJsonSheetContent(
                snapshot = catalogSnapshot,
                onCopyAll = {
                    copyText("仓库 JSON", catalogSnapshot.rawJson)
                },
            )
        }
    }

    // Custom Repository JSON URL Configuration Dialog
    if (showSourceDialog) {
        RepoSourceConfigDialog(
            initialUrl = uiPrefs.repoJsonUrl,
            autoRouterUrl = RepoCatalog.deriveRouterModelsUrl(store.endpoint),
            onDismiss = { showSourceDialog = false },
            onSave = { nextUrl ->
                uiPrefs.repoJsonUrl = nextUrl
                showSourceDialog = false
                UiMessages.show(
                    if (nextUrl.isEmpty()) "已恢复自动使用路由端仓库 JSON"
                    else "已更新仓库 JSON 数据源",
                )
                reload()
            },
        )
    }
}

/** Compact single-line search field for the repository list. */
@Composable
private fun RepoSearchField(
    query: String,
    onQueryChange: (String) -> Unit,
    onSearch: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(12.dp)
    val textStyle = MaterialTheme.typography.bodyMedium
    BasicTextField(
        value = query,
        onValueChange = onQueryChange,
        singleLine = true,
        textStyle = textStyle.copy(color = MaterialTheme.colorScheme.onSurface),
        cursorBrush = SolidColor(MaterialTheme.colorScheme.primary),
        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
        keyboardActions = KeyboardActions(onSearch = { onSearch() }),
        modifier = modifier
            .fillMaxWidth()
            .height(44.dp)
            .clip(shape)
            .background(tokens.cardSurface)
            .border(1.dp, tokens.cardBorder, shape)
            .padding(horizontal = 12.dp),
        decorationBox = { innerTextField ->
            Row(verticalAlignment = Alignment.CenterVertically) {
                Icon(
                    Icons.Filled.Search,
                    contentDescription = null,
                    modifier = Modifier.size(18.dp),
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.width(8.dp))
                Box(Modifier.weight(1f)) {
                    if (query.isEmpty()) {
                        Text(
                            "搜索模型、参数规模、系列或量化…",
                            style = textStyle,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    innerTextField()
                }
                if (query.isNotEmpty()) {
                    IconButton(onClick = { onQueryChange("") }, modifier = Modifier.size(28.dp)) {
                        Icon(
                            Icons.Filled.Close,
                            contentDescription = "清空搜索",
                            modifier = Modifier.size(16.dp),
                        )
                    }
                }
            }
        },
    )
}

@Composable
private fun RepoSourceHeaderCard(
    snapshot: RepoCatalogSnapshot,
    entries: List<RepoCatalogEntry>,
    online: Boolean,
    loading: Boolean,
    onOpenSourceConfig: () -> Unit,
    onOpenRawJson: () -> Unit,
    onRefresh: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    val originTone = when (snapshot.origin) {
        RepoSourceOrigin.RouterHttp, RepoSourceOrigin.RouterSession -> Tone.Ok
        RepoSourceOrigin.CustomHttp -> Tone.Brand
        RepoSourceOrigin.RouterCache -> Tone.Warn
        RepoSourceOrigin.Unpaired -> Tone.Neutral
    }
    val pcReadyCount = entries.count { it.downloadedOnPc }
    val installedCount = entries.count { it.installedOnPhone }

    SectionCard(
        title = "仓库目录数据源",
        icon = Icons.Filled.DataObject,
        iconTone = originTone,
        trailing = {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                StatusChip(snapshot.origin.label, originTone, withDot = online)
                IconButton(
                    onClick = onRefresh,
                    enabled = !loading,
                    modifier = Modifier.size(30.dp),
                ) {
                    Icon(
                        Icons.Filled.Refresh,
                        contentDescription = "刷新仓库 JSON",
                        modifier = Modifier.size(17.dp),
                    )
                }
            }
        },
    ) {
        if (snapshot.sourceUrl.isNotEmpty()) {
            Text(
                snapshot.sourceUrl,
                style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
        Text(
            "共 ${entries.size} 个模型 · PC 已缓存 $pcReadyCount 个 · 本机已安装 $installedCount 个",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        if (snapshot.error.isNotEmpty()) {
            Text(
                snapshot.error,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.error,
            )
        }

        HorizontalDivider(color = tokens.cardBorder)

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            TextButton(
                onClick = onOpenSourceConfig,
                contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
            ) {
                Icon(Icons.Filled.Link, contentDescription = null, modifier = Modifier.size(16.dp))
                Spacer(Modifier.width(6.dp))
                Text("配置 JSON 地址")
            }
            TextButton(
                onClick = onOpenRawJson,
                enabled = snapshot.rawJson.isNotBlank(),
                contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
            ) {
                Icon(Icons.Filled.Code, contentDescription = null, modifier = Modifier.size(16.dp))
                Spacer(Modifier.width(6.dp))
                Text("查看原始 JSON")
            }
        }
    }
}

@Composable
private fun RepoSyncBanner(sync: SyncStatus) {
    val isFailed = sync.phase == "failed"
    SectionCard(
        title = when (sync.phase) {
            "downloading" -> "正在同步模型到本机"
            "verifying" -> "正在校验 SHA-256"
            "failed" -> "模型同步失败"
            else -> "同步已完成"
        },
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
            style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        when (sync.phase) {
            "downloading" -> {
                LinearProgressIndicator(
                    progress = { sync.percent / 100f },
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(6.dp)
                        .clip(RoundedCornerShape(50)),
                )
                Text(
                    "${formatBytes(sync.receivedBytes)} / ${formatBytes(sync.totalBytes)}",
                    style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            "verifying" -> {
                LinearProgressIndicator(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(6.dp)
                        .clip(RoundedCornerShape(50)),
                )
            }
            "failed" -> {
                Text(
                    sync.error.ifEmpty { "同步失败，请稍后重试" },
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.error,
                )
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun RepoModelCard(
    entry: RepoCatalogEntry,
    activeOnPhone: Boolean,
    task: SyncTask?,
    routerOnline: Boolean,
    routerBase: String,
    phoneRamMb: Long,
    onInspect: () -> Unit,
    onSync: () -> Unit,
    onResume: () -> Unit,
    onOpenLocal: () -> Unit,
    onOpenConnect: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val tokens = BicycleThemeTokens.colors
    val pcBusy = entry.pcDownloadState in setOf("queued", "downloading", "verifying")
    val syncingHere =
        task?.state == SyncTaskState.Downloading || task?.state == SyncTaskState.Verifying
    val pcPercent = if (entry.sizeBytes > 0) {
        ((entry.pcReceivedBytes * 100) / entry.sizeBytes).toInt().coerceIn(0, 100)
    } else {
        0
    }

    val (badgeLabel, badgeTone) = when {
        activeOnPhone -> "运行中" to Tone.Ok
        task?.state == SyncTaskState.Downloading -> "同步 ${task?.percent ?: 0}%" to Tone.Brand
        task?.state == SyncTaskState.Verifying -> "校验中" to Tone.Warn
        task?.state == SyncTaskState.WaitingPc ->
            (if (pcBusy && pcPercent > 0) "PC 下载 $pcPercent%" else "等待电脑下发") to Tone.Warn
        task?.state == SyncTaskState.Queued -> "排队中" to Tone.Brand
        task?.state == SyncTaskState.Paused -> "已暂停" to Tone.Neutral
        task?.state == SyncTaskState.Failed -> "同步失败" to Tone.Error
        entry.installedOnPhone -> "本机已装" to Tone.Ok
        pcBusy -> "PC 下载中" to Tone.Warn
        entry.pcDownloadState == "failed" -> "PC 下载失败" to Tone.Error
        entry.downloadedOnPc -> "PC 已缓存" to Tone.Brand
        else -> "云端可拉取" to Tone.Neutral
    }

    val ramTight = phoneRamMb > 0L && entry.minRamMb > phoneRamMb
    val shape = RoundedCornerShape(18.dp)

    Surface(
        modifier = modifier
            .fillMaxWidth()
            .clip(shape)
            .clickable(onClick = onInspect),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(
            width = if (activeOnPhone || syncingHere) 1.5.dp else 1.dp,
            color = when {
                activeOnPhone -> tokens.ok.copy(alpha = 0.75f)
                syncingHere -> MaterialTheme.colorScheme.primary
                entry.installedOnPhone -> tokens.okBorder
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
                    modelId = entry.id,
                    logo = entry.logo,
                    family = entry.family,
                    size = 42.dp,
                )
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            entry.displayName,
                            style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.Bold),
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f),
                        )
                        StatusChip(badgeLabel, badgeTone, withDot = activeOnPhone || syncingHere)
                    }
                    Text(
                        entry.id,
                        style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }

            // Rich Manifest JSON Spec Badges
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                if (entry.isEmbedding) {
                    StatusChip("Embedding", Tone.Brand)
                }
                if (entry.formattedParams.isNotEmpty()) {
                    StatusChip(entry.formattedParams, Tone.Neutral, mono = true)
                }
                if (entry.quant.isNotEmpty()) {
                    StatusChip(entry.quant, Tone.Brand, mono = true)
                }
                if (entry.sizeBytes > 0) {
                    StatusChip(formatBytes(entry.sizeBytes), Tone.Neutral, mono = true)
                }
                if (entry.formattedCtxMax.isNotEmpty()) {
                    StatusChip("CTX ${entry.formattedCtxMax}", Tone.Neutral, mono = true)
                }
                if (entry.minRamMb > 0) {
                    val ramText = formatBytes(entry.minRamMb * 1024L * 1024L)
                    StatusChip(
                        text = if (ramTight) "需 $ramText 内存 (偏大)" else "需 $ramText 内存",
                        tone = if (ramTight) Tone.Warn else Tone.Ok,
                    )
                }
                if (entry.downloadedOnPc) {
                    StatusChip("PC 局域网直传", Tone.Ok, withDot = true)
                }
            }

            // Mirror / Distribution sources summary (PC file server first)
            val displaySources = remember(entry.sources, entry.downloadPath, entry.file, routerBase) {
                RepoCatalog.sourcesWithRouter(entry, routerBase)
            }
            if (displaySources.isNotEmpty()) {
                val sourceLabels = displaySources
                    .map { it.providerBadge() }
                    .distinct()
                    .joinToString(" · ")
                Text(
                    "源：$sourceLabels" +
                        if (entry.license.isNotEmpty()) "  |  许可：${entry.license}" else "",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }

            if (syncingHere) {
                LinearProgressIndicator(
                    progress = { (task?.percent ?: 0) / 100f },
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(5.dp)
                        .clip(RoundedCornerShape(50)),
                )
            } else if ((task?.state == SyncTaskState.WaitingPc || pcBusy) && pcPercent > 0) {
                LinearProgressIndicator(
                    progress = { pcPercent / 100f },
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(5.dp)
                        .clip(RoundedCornerShape(50)),
                )
            }

            when {
                task?.state == SyncTaskState.Failed && task.error.isNotEmpty() -> Text(
                    "同步失败：${task.error}",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.error,
                    maxLines = 3,
                    overflow = TextOverflow.Ellipsis,
                )
                entry.pcDownloadError.isNotEmpty() && entry.pcDownloadState == "failed" -> Text(
                    "PC 下载出错：${entry.pcDownloadError}",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.error,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }

            HorizontalDivider(color = tokens.cardBorder)

            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                TextButton(
                    onClick = onInspect,
                    contentPadding = ButtonDefaults.TextButtonWithIconContentPadding,
                ) {
                    Icon(Icons.Filled.Code, contentDescription = null, modifier = Modifier.size(16.dp))
                    Spacer(Modifier.width(5.dp))
                    Text("清单 & JSON")
                }

                Spacer(Modifier.weight(1f))

                when {
                    entry.installedOnPhone -> {
                        OutlinedButton(
                            onClick = onOpenLocal,
                            shape = RoundedCornerShape(10.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            Icon(
                                Icons.Filled.CheckCircle,
                                contentDescription = null,
                                modifier = Modifier.size(15.dp),
                                tint = tokens.ok,
                            )
                            Spacer(Modifier.width(5.dp))
                            Text("本机管理", style = MaterialTheme.typography.labelMedium)
                        }
                    }
                    syncingHere -> {
                        FilledTonalButton(
                            onClick = {},
                            enabled = false,
                            shape = RoundedCornerShape(10.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            CircularProgressIndicator(
                                modifier = Modifier.size(13.dp),
                                strokeWidth = 2.dp,
                            )
                            Spacer(Modifier.width(6.dp))
                            Text("同步中…", style = MaterialTheme.typography.labelMedium)
                        }
                    }
                    task?.state == SyncTaskState.WaitingPc -> {
                        FilledTonalButton(
                            onClick = {},
                            enabled = false,
                            shape = RoundedCornerShape(10.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            CircularProgressIndicator(
                                modifier = Modifier.size(13.dp),
                                strokeWidth = 2.dp,
                            )
                            Spacer(Modifier.width(6.dp))
                            Text(
                                if (pcBusy) "电脑下载中…" else "等待电脑下发…",
                                style = MaterialTheme.typography.labelMedium,
                            )
                        }
                    }
                    task?.state == SyncTaskState.Queued -> {
                        FilledTonalButton(
                            onClick = {},
                            enabled = false,
                            shape = RoundedCornerShape(10.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            CircularProgressIndicator(
                                modifier = Modifier.size(13.dp),
                                strokeWidth = 2.dp,
                            )
                            Spacer(Modifier.width(6.dp))
                            Text("排队中…", style = MaterialTheme.typography.labelMedium)
                        }
                    }
                    task?.state == SyncTaskState.Paused -> {
                        FilledTonalButton(
                            onClick = onResume,
                            shape = RoundedCornerShape(10.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            Icon(
                                Icons.Filled.PlayArrow,
                                contentDescription = null,
                                modifier = Modifier.size(16.dp),
                            )
                            Spacer(Modifier.width(5.dp))
                            Text("继续同步", style = MaterialTheme.typography.labelMedium)
                        }
                    }
                    pcBusy -> {
                        FilledTonalButton(
                            onClick = onSync,
                            shape = RoundedCornerShape(10.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            CircularProgressIndicator(
                                modifier = Modifier.size(13.dp),
                                strokeWidth = 2.dp,
                            )
                            Spacer(Modifier.width(6.dp))
                            Text("PC 拉取中", style = MaterialTheme.typography.labelMedium)
                        }
                    }
                    routerOnline -> {
                        Button(
                            onClick = onSync,
                            shape = RoundedCornerShape(10.dp),
                            contentPadding = PaddingValues(horizontal = 14.dp, vertical = 6.dp),
                        ) {
                            Icon(
                                if (entry.downloadedOnPc) Icons.Filled.Download else Icons.Filled.CloudDownload,
                                contentDescription = null,
                                modifier = Modifier.size(16.dp),
                            )
                            Spacer(Modifier.width(5.dp))
                            Text(
                                if (entry.downloadedOnPc) "同步到本机" else "拉取并同步",
                                style = MaterialTheme.typography.labelMedium,
                            )
                        }
                    }
                    else -> {
                        OutlinedButton(
                            onClick = onOpenConnect,
                            shape = RoundedCornerShape(10.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 6.dp),
                        ) {
                            Icon(Icons.Filled.Hub, contentDescription = null, modifier = Modifier.size(15.dp))
                            Spacer(Modifier.width(5.dp))
                            Text("连接后同步", style = MaterialTheme.typography.labelMedium)
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun RepoModelDetailSheetContent(
    entry: RepoCatalogEntry,
    routerOnline: Boolean,
    routerBase: String,
    phoneRamMb: Long,
    onCopy: (String, String) -> Unit,
    onSync: () -> Unit,
    onOpenLocal: () -> Unit,
    onOpenConnect: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 20.dp, vertical = 8.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            ModelFamilyLogo(
                modelId = entry.id,
                logo = entry.logo,
                family = entry.family,
                size = 48.dp,
            )
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(entry.displayName, style = MaterialTheme.typography.titleLarge)
                Text(
                    entry.id,
                    style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }

        // Primary action button inside detail sheet
        when {
            entry.installedOnPhone -> {
                FilledTonalButton(
                    onClick = onOpenLocal,
                    modifier = Modifier.fillMaxWidth().height(44.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.CheckCircle, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(6.dp))
                    Text("已安装在本机 · 前往管理或设为默认")
                }
            }
            routerOnline -> {
                Button(
                    onClick = onSync,
                    modifier = Modifier.fillMaxWidth().height(44.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.CloudDownload, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(6.dp))
                    Text(
                        if (entry.downloadedOnPc) {
                            "立即从 PC 局域网同步到本机"
                        } else {
                            "通知 PC 下载并自动同步到本机"
                        },
                    )
                }
            }
            else -> {
                OutlinedButton(
                    onClick = onOpenConnect,
                    modifier = Modifier.fillMaxWidth().height(44.dp),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    Icon(Icons.Filled.Hub, contentDescription = null, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(6.dp))
                    Text("连接 PC 路由端以同步此模型")
                }
            }
        }

        HorizontalDivider(color = tokens.cardBorder)

        Text("模型清单规格 (Manifest)", style = MaterialTheme.typography.titleSmall)
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            InfoRow("模型 ID", entry.id, mono = true, onCopy = { onCopy("模型 ID", entry.id) })
            if (entry.file.isNotEmpty()) InfoRow("权重文件", entry.file, mono = true)
            if (entry.sizeBytes > 0) InfoRow("文件体积", formatBytes(entry.sizeBytes), mono = true)
            if (entry.formattedParams.isNotEmpty()) InfoRow("参数规模", entry.formattedParams, mono = true)
            if (entry.quant.isNotEmpty()) InfoRow("量化精度", entry.quant, mono = true)
            if (entry.nCtxMax > 0) {
                val ctxText = if (entry.nCtxDefault > 0) {
                    "默认 ${entry.nCtxDefault} / 最大 ${entry.nCtxMax}"
                } else {
                    "最大 ${entry.nCtxMax}"
                }
                InfoRow("上下文窗口", ctxText, mono = true)
            }
            if (entry.minRamMb > 0) {
                val fits = phoneRamMb <= 0L || entry.minRamMb <= phoneRamMb
                InfoRow(
                    label = "建议物理内存",
                    value = "${formatBytes(entry.minRamMb * 1024L * 1024L)}" +
                        if (!fits) "（超出本机内存）" else "（本机满足）",
                    valueColor = if (!fits) tokens.warn else tokens.ok,
                )
            }
            if (entry.chatTemplate.isNotEmpty()) InfoRow("对话模板", entry.chatTemplate, mono = true)
            if (entry.license.isNotEmpty()) InfoRow("许可证", entry.license, mono = true)
            if (entry.sha256.isNotEmpty()) {
                InfoRow(
                    label = "SHA-256",
                    value = entry.sha256.take(16) + "…",
                    mono = true,
                    onCopy = { onCopy("SHA-256", entry.sha256) },
                )
            }
        }

        val allSources = remember(entry.sources, entry.downloadPath, entry.file, routerBase) {
            RepoCatalog.sourcesWithRouter(entry, routerBase)
        }
        if (allSources.isNotEmpty()) {
            HorizontalDivider(color = tokens.cardBorder)
            Text("下载源与镜像优先级 (${allSources.size})", style = MaterialTheme.typography.titleSmall)
            allSources.forEach { src ->
                val srcShape = RoundedCornerShape(12.dp)
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(srcShape)
                        .background(tokens.cardSurfaceSubtle)
                        .border(1.dp, tokens.cardBorder, srcShape)
                        .padding(horizontal = 12.dp, vertical = 8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                        ) {
                            StatusChip(src.providerBadge(), Tone.Brand)
                            Text(
                                "优先级 #${src.priority}",
                                style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        Text(
                            src.url,
                            style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    IconButton(
                        onClick = { onCopy("下载源链接", src.url) },
                        modifier = Modifier.size(32.dp),
                    ) {
                        Icon(
                            Icons.Filled.ContentCopy,
                            contentDescription = "复制下载链接",
                            modifier = Modifier.size(16.dp),
                        )
                    }
                }
            }
        }

        if (entry.rawJson.isNotBlank()) {
            HorizontalDivider(color = tokens.cardBorder)
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    "条目 JSON 数据",
                    style = MaterialTheme.typography.titleSmall,
                    modifier = Modifier.weight(1f),
                )
                TextButton(onClick = { onCopy("模型 JSON", entry.rawJson) }) {
                    Icon(Icons.Filled.ContentCopy, contentDescription = null, modifier = Modifier.size(15.dp))
                    Spacer(Modifier.width(4.dp))
                    Text("复制 JSON")
                }
            }
            val codeShape = RoundedCornerShape(12.dp)
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(codeShape)
                    .background(tokens.cardSurfaceSubtle)
                    .border(1.dp, tokens.cardBorder, codeShape)
                    .padding(12.dp),
            ) {
                SelectionContainer {
                    Text(
                        entry.rawJson,
                        style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                        color = MaterialTheme.colorScheme.onSurface,
                    )
                }
            }
        }

        Spacer(Modifier.height(20.dp))
    }
}

@Composable
private fun RawJsonSheetContent(
    snapshot: RepoCatalogSnapshot,
    onCopyAll: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 20.dp, vertical = 8.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f)) {
                Text("仓库原始 JSON 数据", style = MaterialTheme.typography.titleLarge)
                Text(
                    "${snapshot.origin.label} · ${snapshot.sourceUrl}",
                    style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            FilledTonalButton(
                onClick = onCopyAll,
                shape = RoundedCornerShape(10.dp),
            ) {
                Icon(Icons.Filled.ContentCopy, contentDescription = null, modifier = Modifier.size(16.dp))
                Spacer(Modifier.width(6.dp))
                Text("复制全部")
            }
        }

        val codeShape = RoundedCornerShape(14.dp)
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(min = 240.dp, max = 460.dp)
                .clip(codeShape)
                .background(tokens.cardSurfaceSubtle)
                .border(1.dp, tokens.cardBorder, codeShape)
                .verticalScroll(rememberScrollState())
                .padding(12.dp),
        ) {
            SelectionContainer {
                Text(
                    snapshot.rawJson,
                    style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                    color = MaterialTheme.colorScheme.onSurface,
                )
            }
        }
        Spacer(Modifier.height(16.dp))
    }
}

@Composable
private fun RepoSourceConfigDialog(
    initialUrl: String,
    autoRouterUrl: String,
    onDismiss: () -> Unit,
    onSave: (String) -> Unit,
) {
    var urlDraft by rememberSaveable { mutableStateOf(initialUrl) }
    val tokens = BicycleThemeTokens.colors

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = tokens.cardSurface,
        title = { Text("配置路由端仓库 API 地址", style = MaterialTheme.typography.titleLarge) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(
                    "默认根据已配对的 PC 路由端地址自动请求 `GET /models` 接口（携带本机 Device Token 鉴权）。若 PC 端修改了 HTTP 端口（默认 8443），可在此手动指定。",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                OutlinedTextField(
                    value = urlDraft,
                    onValueChange = { urlDraft = it },
                    label = { Text("路由端 /models API 地址（留空自动推导）") },
                    placeholder = {
                        Text(autoRouterUrl.ifEmpty { "http://192.168.1.10:8443/models" })
                    },
                    singleLine = true,
                    shape = RoundedCornerShape(12.dp),
                    keyboardOptions = KeyboardOptions(
                        keyboardType = KeyboardType.Uri,
                        imeAction = ImeAction.Done,
                    ),
                    keyboardActions = KeyboardActions(onDone = { onSave(urlDraft.trim()) }),
                    trailingIcon = {
                        if (urlDraft.isNotEmpty()) {
                            IconButton(onClick = { urlDraft = "" }) {
                                Icon(Icons.Filled.Close, contentDescription = "清空为自动")
                            }
                        }
                    },
                    modifier = Modifier.fillMaxWidth(),
                )
                if (autoRouterUrl.isNotEmpty()) {
                    Text(
                        "自动路由端地址：$autoRouterUrl",
                        style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                        color = MaterialTheme.colorScheme.primary,
                    )
                }
            }
        },
        confirmButton = {
            Button(onClick = { onSave(urlDraft.trim()) }) {
                Text("保存并刷新")
            }
        },
        dismissButton = {
            Row {
                if (urlDraft.isNotEmpty()) {
                    TextButton(onClick = { onSave("") }) {
                        Text("恢复自动")
                    }
                }
                TextButton(onClick = onDismiss) {
                    Text("取消")
                }
            }
        },
    )
}
