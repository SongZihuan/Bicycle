package dev.bicycle.app.ui

import android.Manifest
import android.content.pm.PackageManager
import android.os.Build
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Article
import androidx.compose.material.icons.filled.Home
import androidx.compose.material.icons.filled.Memory
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material.icons.outlined.Article
import androidx.compose.material.icons.outlined.Home
import androidx.compose.material.icons.outlined.Memory
import androidx.compose.material.icons.outlined.Settings
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LocalRippleConfiguration
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationBarItemDefaults
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.navigation.NavGraph.Companion.findStartDestination
import androidx.navigation.NavGraphBuilder
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.currentBackStackEntryAsState
import androidx.navigation.compose.rememberNavController
import dev.bicycle.app.core.ThemeMode
import dev.bicycle.app.state.WorkerState
import dev.bicycle.app.ui.components.StatusDot
import dev.bicycle.app.ui.screens.AboutScreen
import dev.bicycle.app.ui.screens.AppearanceScreen
import dev.bicycle.app.ui.screens.ConnectScreen
import dev.bicycle.app.ui.screens.DeviceNameScreen
import dev.bicycle.app.ui.screens.HomeScreen
import dev.bicycle.app.ui.screens.LogsScreen
import dev.bicycle.app.ui.screens.ModelsScreen
import dev.bicycle.app.ui.screens.PermissionsScreen
import dev.bicycle.app.ui.screens.SettingsScreen
import dev.bicycle.app.ui.screens.StorageScreen
import dev.bicycle.app.ui.screens.TuningScreen

/** Bottom-navigation destinations; the connect flow is a detail route. */
enum class Destination(
    val route: String,
    val label: String,
    val selectedIcon: ImageVector,
    val unselectedIcon: ImageVector,
) {
    Home("home", "概览", Icons.Filled.Home, Icons.Outlined.Home),
    Models("models", "模型", Icons.Filled.Memory, Icons.Outlined.Memory),
    Logs("logs", "日志", Icons.Filled.Article, Icons.Outlined.Article),
    Settings("settings", "设置", Icons.Filled.Settings, Icons.Outlined.Settings),
}

private const val ROUTE_CONNECT = "connect"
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
 *
 * Pages are composable routes, not separate activities, so state lives in
 * process-wide flows ([dev.bicycle.app.state.WorkerState]) and navigation
 * keeps its back stack and saved state. Only the camera scanner stays a
 * separate activity (fullscreen Camera2 surface).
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
    val screenTitle = when (currentRoute) {
        ROUTE_CONNECT -> "配对与连接"
        ROUTE_TUNING -> "模型优化"
        ROUTE_DEVICE_NAME -> "设备名称"
        ROUTE_APPEARANCE -> "外观"
        ROUTE_PERMISSIONS -> "保活与权限"
        ROUTE_STORAGE -> "存储"
        ROUTE_ABOUT -> "关于"
        else -> "Bicycle Worker"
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
        topBar = {
            TopAppBar(
                title = {
                    Text(screenTitle, style = MaterialTheme.typography.titleLarge)
                },
                navigationIcon = {
                    if (currentTab == null) {
                        IconButton(onClick = { navController.popBackStack() }) {
                            Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = "返回")
                        }
                    }
                },
                actions = {
                    // A tab page has no visible connection state of its own;
                    // this shortcut shows it and opens 配对与连接.
                    if (currentTab != null) {
                        RouterStatusAction(
                            onClick = { navController.navigate(ROUTE_CONNECT) },
                        )
                    }
                },
            )
        },
        bottomBar = {
            if (currentTab != null) {
                // No ripple pill behind the bottom items: the bar stays flat.
                CompositionLocalProvider(LocalRippleConfiguration provides null) {
                    NavigationBar {
                        Destination.entries.forEach { destination ->
                            val selected = currentRoute == destination.route
                            NavigationBarItem(
                                selected = selected,
                                onClick = { openTab(destination) },
                                icon = {
                                    // The label below is announced already:
                                    // a description here would read it twice.
                                    Icon(
                                        if (selected) destination.selectedIcon else destination.unselectedIcon,
                                        contentDescription = null,
                                    )
                                },
                                label = { Text(destination.label) },
                                colors = NavigationBarItemDefaults.colors(
                                    indicatorColor = MaterialTheme.colorScheme.primaryContainer,
                                    selectedIconColor = MaterialTheme.colorScheme.onPrimaryContainer,
                                    selectedTextColor = MaterialTheme.colorScheme.primary,
                                ),
                            )
                        }
                    }
                }
            }
        },
        snackbarHost = { SnackbarHost(snackbarHostState) },
    ) { padding ->
        NavHost(
            navController = navController,
            startDestination = Destination.Home.route,
            modifier = Modifier.padding(padding),
            // Tabs cross-fade: a directional slide between peer tabs would
            // imply an order they do not have.
            enterTransition = { fadeIn(tween(200)) },
            exitTransition = { fadeOut(tween(150)) },
            popEnterTransition = { fadeIn(tween(200)) },
            popExitTransition = { fadeOut(tween(150)) },
        ) {
            composable(Destination.Home.route) {
                HomeScreen(onOpenConnect = { navController.navigate(ROUTE_CONNECT) })
            }
            composable(Destination.Models.route) { ModelsScreen() }
            composable(Destination.Logs.route) { LogsScreen() }
            composable(Destination.Settings.route) {
                SettingsScreen(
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

/** Compact router link indicator in the top bar, tappable to open pairing. */
@Composable
private fun RouterStatusAction(onClick: () -> Unit) {
    val status by WorkerState.status.collectAsStateWithLifecycle()
    val label = when {
        status.online -> "在线"
        status.serviceRunning -> "连接中"
        else -> "离线"
    }
    val color = when {
        status.online -> MaterialTheme.colorScheme.primary
        status.serviceRunning -> MaterialTheme.colorScheme.tertiary
        else -> MaterialTheme.colorScheme.outline
    }
    TextButton(onClick = onClick) {
        StatusDot(color)
        Spacer(Modifier.width(6.dp))
        Text(label, style = MaterialTheme.typography.labelMedium)
    }
}
