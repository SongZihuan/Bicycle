package dev.bicycle.app.ui

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.shrinkVertically
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Dashboard
import androidx.compose.material.icons.filled.Memory
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material.icons.filled.Storefront
import androidx.compose.material.icons.filled.Sync
import androidx.compose.material.icons.filled.Terminal
import androidx.compose.material.icons.outlined.Dashboard
import androidx.compose.material.icons.outlined.Memory
import androidx.compose.material.icons.outlined.Settings
import androidx.compose.material.icons.outlined.Storefront
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LocalRippleConfiguration
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationBarItemDefaults
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Snackbar
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.navigation.NavGraph.Companion.findStartDestination
import androidx.navigation.NavGraphBuilder
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.currentBackStackEntryAsState
import androidx.navigation.compose.rememberNavController
import dev.bicycle.app.core.ThemeMode
import dev.bicycle.app.state.AppLog
import dev.bicycle.app.state.SyncTaskState
import dev.bicycle.app.state.SyncTasks
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.ui.components.BicycleAppBadge
import dev.bicycle.app.ui.components.StatusDot
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.components.tonePalette
import dev.bicycle.app.ui.screens.AboutScreen
import dev.bicycle.app.ui.screens.AppearanceScreen
import dev.bicycle.app.ui.screens.ConnectScreen
import dev.bicycle.app.ui.screens.DeviceNameScreen
import dev.bicycle.app.ui.screens.HomeScreen
import dev.bicycle.app.ui.screens.LogsScreen
import dev.bicycle.app.ui.screens.ModelsScreen
import dev.bicycle.app.ui.screens.PermissionsScreen
import dev.bicycle.app.ui.screens.RepositoryScreen
import dev.bicycle.app.ui.screens.SettingsScreen
import dev.bicycle.app.ui.screens.StorageScreen
import dev.bicycle.app.ui.screens.SyncTasksRoute
import dev.bicycle.app.ui.screens.TuningScreen
import dev.bicycle.app.ui.theme.BicycleThemeTokens

/** Bottom-navigation destinations; secondary settings and pairing are detail routes. */
enum class Destination(
    val route: String,
    val label: String,
    val topTitle: String,
    val topSubtitle: String,
    val selectedIcon: ImageVector,
    val unselectedIcon: ImageVector,
) {
    Home(
        route = "home",
        label = "概览",
        topTitle = "Bicycle",
        topSubtitle = "推理节点控制台",
        selectedIcon = Icons.Filled.Dashboard,
        unselectedIcon = Icons.Outlined.Dashboard,
    ),
    Models(
        route = "models",
        label = "模型",
        topTitle = "本机模型",
        topSubtitle = "已安装 GGUF 与存储配额",
        selectedIcon = Icons.Filled.Memory,
        unselectedIcon = Icons.Outlined.Memory,
    ),
    Repository(
        route = "repo",
        label = "仓库",
        topTitle = "模型仓库",
        topSubtitle = "路由与云端目录 JSON 数据",
        selectedIcon = Icons.Filled.Storefront,
        unselectedIcon = Icons.Outlined.Storefront,
    ),
    Logs(
        route = "logs",
        label = "日志",
        topTitle = "运行日志",
        topSubtitle = "连接、同步与推理事件流",
        selectedIcon = Icons.Filled.Terminal,
        unselectedIcon = Icons.Outlined.Terminal,
    ),
    Settings(
        route = "settings",
        label = "设置",
        topTitle = "节点设置",
        topSubtitle = "设备、推理引擎与后台保活",
        selectedIcon = Icons.Filled.Settings,
        unselectedIcon = Icons.Outlined.Settings,
    ),
}

private const val ROUTE_CONNECT = "connect"
private const val ROUTE_SYNC_TASKS = "sync-tasks"
private const val ROUTE_TUNING = "tuning"
private const val ROUTE_DEVICE_NAME = "device-name"
private const val ROUTE_APPEARANCE = "appearance"
private const val ROUTE_PERMISSIONS = "permissions"
private const val ROUTE_STORAGE = "storage"
private const val ROUTE_ABOUT = "about"

/** Registers a detail page: slide it in from the edge, fade back on pop. */
private fun NavGraphBuilder.detailPage(route: String, content: @Composable () -> Unit) {
    composable(
        route,
        enterTransition = { slideInHorizontally(tween(260)) { it / 4 } + fadeIn(tween(260)) },
        exitTransition = { fadeOut(tween(150)) },
        popEnterTransition = { fadeIn(tween(200)) },
        popExitTransition = {
            slideOutHorizontally(tween(220)) { it / 4 } + fadeOut(tween(220))
        },
    ) { content() }
}

/**
 * Single-activity shell: Material 3 [NavigationBar] + Navigation Compose.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun BicycleApp(
    themeMode: ThemeMode,
    onThemeModeChange: (ThemeMode) -> Unit,
) {
    val context = LocalContext.current
    val navController = rememberNavController()
    val snackbarHostState = remember { SnackbarHostState() }
    val tokens = BicycleThemeTokens.colors

    val status by WorkerState.status.collectAsStateWithLifecycle()
    val logEntries by AppLog.entries.collectAsStateWithLifecycle()
    var lastSeenLogId by rememberSaveable { mutableLongStateOf(0L) }

    LaunchedEffect(Unit) {
        UiMessages.messages.collect { snackbarHostState.showSnackbar(it) }
    }

    // Android 13+: the foreground-service notification needs this grant.
    val notificationLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) {}
    LaunchedEffect(Unit) {
        if (Build.VERSION.SDK_INT >= 33 &&
            context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            notificationLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    val backStackEntry by navController.currentBackStackEntryAsState()
    val currentRoute = backStackEntry?.destination?.route ?: Destination.Home.route
    val currentTab = Destination.entries.firstOrNull { it.route == currentRoute }

    // Clear unread error log badge whenever the user visits the Logs tab.
    LaunchedEffect(currentRoute, logEntries.lastOrNull()?.id) {
        if (currentRoute == Destination.Logs.route) {
            lastSeenLogId = logEntries.lastOrNull()?.id ?: lastSeenLogId
        }
    }
    val unreadErrorCount = remember(logEntries, lastSeenLogId, currentRoute) {
        if (currentRoute == Destination.Logs.route) {
            0
        } else {
            logEntries.count { it.id > lastSeenLogId && it.level == AppLog.Level.ERROR }
        }
    }
    val syncingNow = status.sync?.phase == "downloading" || status.sync?.phase == "verifying"

    val detailTitle = when (currentRoute) {
        ROUTE_CONNECT -> "配对与连接"
        ROUTE_SYNC_TASKS -> "模型同步"
        ROUTE_TUNING -> "模型优化"
        ROUTE_DEVICE_NAME -> "设备名称"
        ROUTE_APPEARANCE -> "外观主题"
        ROUTE_PERMISSIONS -> "保活与权限"
        ROUTE_STORAGE -> "存储空间"
        ROUTE_ABOUT -> "关于 Bicycle"
        else -> ""
    }

    /** Switches to a bottom-bar tab, keeping each tab's own back stack. */
    fun openTab(destination: Destination) {
        navController.navigate(destination.route) {
            popUpTo(navController.graph.findStartDestination().id) { saveState = true }
            launchSingleTop = true
            restoreState = true
        }
    }

    Scaffold(
        containerColor = MaterialTheme.colorScheme.background,
        topBar = {
            Column {
                TopAppBar(
                    colors = TopAppBarDefaults.topAppBarColors(
                        containerColor = MaterialTheme.colorScheme.background,
                        scrolledContainerColor = tokens.cardSurface,
                    ),
                    title = {
                        if (currentTab != null) {
                            Row(
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                BicycleAppBadge(boxSize = 34.dp)
                                Column {
                                    Text(
                                        currentTab.topTitle,
                                        style = MaterialTheme.typography.titleLarge,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    Text(
                                        currentTab.topSubtitle,
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                            }
                        } else {
                            Text(detailTitle, style = MaterialTheme.typography.titleLarge)
                        }
                    },
                    navigationIcon = {
                        if (currentTab == null) {
                            IconButton(onClick = { navController.popBackStack() }) {
                                Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = "返回")
                            }
                        }
                    },
                    actions = {
                        if (currentTab != null) {
                            val showTasks = currentTab == Destination.Repository
                            RouterStatusCapsule(
                                onClick = { navController.navigate(ROUTE_CONNECT) },
                                modifier = Modifier.padding(end = if (showTasks) 2.dp else 12.dp),
                            )
                            if (showTasks) {
                                SyncTasksAction(
                                    onClick = { navController.navigate(ROUTE_SYNC_TASKS) },
                                    modifier = Modifier.padding(end = 8.dp),
                                )
                            }
                        }
                    },
                )
                HorizontalDivider(color = tokens.cardBorder.copy(alpha = 0.7f))
            }
        },
        bottomBar = {
            AnimatedVisibility(
                visible = currentTab != null,
                enter = expandVertically(tween(200)) + fadeIn(tween(200)),
                exit = shrinkVertically(tween(180)) + fadeOut(tween(150)),
            ) {
                Column {
                    HorizontalDivider(color = tokens.cardBorder)
                    CompositionLocalProvider(LocalRippleConfiguration provides null) {
                        NavigationBar(
                            containerColor = tokens.cardSurface,
                            tonalElevation = 0.dp,
                        ) {
                            Destination.entries.forEach { destination ->
                                val selected = currentRoute == destination.route
                                NavigationBarItem(
                                    selected = selected,
                                    onClick = { openTab(destination) },
                                    icon = {
                                        BadgedBox(
                                            badge = {
                                                when {
                                                    destination == Destination.Logs && unreadErrorCount > 0 -> {
                                                        Badge(
                                                            containerColor = MaterialTheme.colorScheme.error,
                                                            contentColor = MaterialTheme.colorScheme.onError,
                                                        ) {
                                                            Text(
                                                                if (unreadErrorCount > 9) "9+" else unreadErrorCount.toString(),
                                                            )
                                                        }
                                                    }
                                                    destination == Destination.Models && syncingNow -> {
                                                        Badge(
                                                            containerColor = MaterialTheme.colorScheme.primary,
                                                        )
                                                    }
                                                }
                                            },
                                        ) {
                                            Icon(
                                                if (selected) destination.selectedIcon else destination.unselectedIcon,
                                                contentDescription = null,
                                            )
                                        }
                                    },
                                    label = {
                                        Text(
                                            destination.label,
                                            style = MaterialTheme.typography.labelMedium.copy(
                                                fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                                            ),
                                        )
                                    },
                                    colors = NavigationBarItemDefaults.colors(
                                        indicatorColor = tokens.brandContainer,
                                        selectedIconColor = MaterialTheme.colorScheme.primary,
                                        selectedTextColor = MaterialTheme.colorScheme.primary,
                                        unselectedIconColor = MaterialTheme.colorScheme.onSurfaceVariant,
                                        unselectedTextColor = MaterialTheme.colorScheme.onSurfaceVariant,
                                    ),
                                )
                            }
                        }
                    }
                }
            }
        },
        snackbarHost = {
            SnackbarHost(snackbarHostState) { data ->
                Snackbar(
                    snackbarData = data,
                    shape = RoundedCornerShape(14.dp),
                    containerColor = MaterialTheme.colorScheme.inverseSurface,
                    contentColor = MaterialTheme.colorScheme.inverseOnSurface,
                )
            }
        },
    ) { padding ->
        NavHost(
            navController = navController,
            startDestination = Destination.Home.route,
            modifier = Modifier
                .fillMaxWidth()
                .padding(padding),
            enterTransition = { fadeIn(tween(180)) },
            exitTransition = { fadeOut(tween(140)) },
            popEnterTransition = { fadeIn(tween(180)) },
            popExitTransition = { fadeOut(tween(140)) },
        ) {
            composable(Destination.Home.route) {
                HomeScreen(
                    onOpenConnect = { navController.navigate(ROUTE_CONNECT) },
                    onOpenModels = { openTab(Destination.Models) },
                    onOpenRepo = { openTab(Destination.Repository) },
                    onOpenTuning = { navController.navigate(ROUTE_TUNING) },
                    onOpenPermissions = { navController.navigate(ROUTE_PERMISSIONS) },
                )
            }
            composable(Destination.Models.route) {
                ModelsScreen(
                    onOpenRepo = { openTab(Destination.Repository) },
                    onOpenTuning = { navController.navigate(ROUTE_TUNING) },
                    onOpenStorage = { navController.navigate(ROUTE_STORAGE) },
                )
            }
            composable(Destination.Repository.route) {
                RepositoryScreen(
                    onOpenModels = { openTab(Destination.Models) },
                    onOpenConnect = { navController.navigate(ROUTE_CONNECT) },
                    onOpenSyncTasks = { navController.navigate(ROUTE_SYNC_TASKS) },
                )
            }
            composable(Destination.Logs.route) { LogsScreen() }
            composable(Destination.Settings.route) {
                SettingsScreen(
                    themeMode = themeMode,
                    onThemeModeChange = onThemeModeChange,
                    onOpenDeviceName = { navController.navigate(ROUTE_DEVICE_NAME) },
                    onOpenAppearance = { navController.navigate(ROUTE_APPEARANCE) },
                    onOpenConnect = { navController.navigate(ROUTE_CONNECT) },
                    onOpenTuning = { navController.navigate(ROUTE_TUNING) },
                    onOpenPermissions = { navController.navigate(ROUTE_PERMISSIONS) },
                    onOpenStorage = { navController.navigate(ROUTE_STORAGE) },
                    onOpenAbout = { navController.navigate(ROUTE_ABOUT) },
                )
            }
            detailPage(ROUTE_CONNECT) {
                ConnectScreen(onDone = { navController.popBackStack() })
            }
            detailPage(ROUTE_SYNC_TASKS) { SyncTasksRoute() }
            detailPage(ROUTE_TUNING) {
                TuningScreen(onOpenModels = { openTab(Destination.Models) })
            }
            detailPage(ROUTE_DEVICE_NAME) { DeviceNameScreen() }
            detailPage(ROUTE_APPEARANCE) {
                AppearanceScreen(
                    themeMode = themeMode,
                    onThemeModeChange = onThemeModeChange,
                )
            }
            detailPage(ROUTE_PERMISSIONS) { PermissionsScreen() }
            detailPage(ROUTE_STORAGE) { StorageScreen() }
            detailPage(ROUTE_ABOUT) { AboutScreen() }
        }
    }
}

/** Top-bar shortcut to the sync task list, badged with the active queue size. */
@Composable
private fun SyncTasksAction(onClick: () -> Unit, modifier: Modifier = Modifier) {
    val tasks by SyncTasks.tasks.collectAsStateWithLifecycle()
    val activeCount = tasks.count { it.active || it.state == SyncTaskState.Queued }
    IconButton(onClick = onClick, modifier = modifier) {
        BadgedBox(
            badge = {
                if (activeCount > 0) {
                    Badge { Text(if (activeCount > 99) "99+" else activeCount.toString()) }
                }
            },
        ) {
            Icon(Icons.Filled.Sync, contentDescription = "任务列表")
        }
    }
}

/** Interactive status capsule in the top bar, showing live link/inference state. */
@Composable
private fun RouterStatusCapsule(onClick: () -> Unit, modifier: Modifier = Modifier) {
    val status by WorkerState.status.collectAsStateWithLifecycle()
    val (label, tone, pulsing) = when {
        status.generating -> Triple(
            if (status.generatingTokens > 0) "推理中 · ${status.generatingTokens}" else "推理中…",
            Tone.Ok,
            true,
        )
        status.sync?.phase == "downloading" -> Triple(
            "同步 ${status.sync?.percent ?: 0}%",
            Tone.Brand,
            true,
        )
        status.online && status.llmConnected -> Triple("在线 · 就绪", Tone.Ok, false)
        status.online -> Triple("已连接", Tone.Ok, false)
        status.serviceRunning -> Triple("连接中", Tone.Warn, true)
        status.paired -> Triple("已停止", Tone.Neutral, false)
        else -> Triple("未配对", Tone.Brand, false)
    }

    val (bgTarget, fgTarget, borderTarget) = tonePalette(tone)
    val bg by animateColorAsState(bgTarget, label = "capsule-bg")
    val fg by animateColorAsState(fgTarget, label = "capsule-fg")
    val border by animateColorAsState(borderTarget, label = "capsule-border")
    val shape = RoundedCornerShape(50)

    Row(
        modifier = modifier
            .clip(shape)
            .background(bg)
            .border(1.dp, border, shape)
            .clickable(onClick = onClick)
            .padding(horizontal = 11.dp, vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        StatusDot(color = fg, pulsing = pulsing, size = 7.dp)
        Spacer(Modifier.width(6.dp))
        Text(
            text = label,
            color = fg,
            style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
            maxLines = 1,
        )
    }
}
