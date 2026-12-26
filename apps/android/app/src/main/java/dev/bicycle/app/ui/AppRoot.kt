package dev.bicycle.app.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Folder
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import dev.bicycle.app.ModelStorage
import dev.bicycle.app.core.OnboardingPrefs
import dev.bicycle.app.core.ThemeMode
import dev.bicycle.app.permissions.PermissionActions
import dev.bicycle.app.permissions.PermissionRequestHost
import dev.bicycle.app.state.AppLog
import dev.bicycle.app.state.ModelCatalog
import dev.bicycle.app.state.SyncTasks
import dev.bicycle.app.ui.components.BicycleAppBadge
import dev.bicycle.app.ui.components.SectionCard
import dev.bicycle.app.ui.components.Tone
import dev.bicycle.app.ui.screens.OnboardingScreen
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily
import dev.bicycle.app.worker.WorkerService
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

private sealed interface StorageState {
    data object Checking : StorageState
    data class Ready(val dir: String) : StorageState
    data class Failed(val message: String, val dir: String) : StorageState
}

/**
 * App root: onboarding gate -> shared-storage preparation -> main shell.
 *
 * The worker is only started after this gate confirms the canonical public
 * model directory is ready and legacy models have been migrated, so the UI and
 * the Rust worker session always read/write the same `state.json`.
 */
@Composable
fun BicycleRoot(
    themeMode: ThemeMode,
    onThemeModeChange: (ThemeMode) -> Unit,
) {
    val context = LocalContext.current
    val onboarding = remember { OnboardingPrefs(context) }
    var completed by remember { mutableStateOf(onboarding.completed) }
    var resumeEpoch by remember { mutableIntStateOf(0) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { resumeEpoch++ }
    val storageGranted = remember(resumeEpoch) { ModelStorage.hasPublicAccess(context) }
    var retryToken by remember { mutableIntStateOf(0) }
    var storageState by remember { mutableStateOf<StorageState>(StorageState.Checking) }

    // Owns the ActivityResult launchers for permission-gated actions (download,
    // service start, restart, model switch) across every screen.
    PermissionRequestHost()

    // A revoked grant must stop inference/sync instead of letting the running
    // session keep using a directory the UI can no longer show.
    LaunchedEffect(storageGranted) {
        if (!storageGranted && WorkerService.running) {
            WorkerService.stop(context)
            AppLog.warn("存储", "共享存储访问权限已失效，推理服务已停止")
        }
    }

    val shouldPrepare = completed && storageGranted
    LaunchedEffect(shouldPrepare, retryToken) {
        if (!shouldPrepare) {
            storageState = StorageState.Checking
            return@LaunchedEffect
        }
        storageState = StorageState.Checking
        val prepared = withContext(Dispatchers.IO) {
            val result = ModelStorage.prepare(context, allowCopy = true)
            if (result.ready) {
                // Repair persisted sync history from older builds where a
                // completed download could point at the old private directory.
                val snapshot = ModelCatalog.load(context)
                SyncTasks.ensureLoaded(context)
                SyncTasks.reconcileInstalled(
                    context,
                    snapshot.models.filter { it.installed }.map { it.id }.toSet(),
                )
            }
            result
        }
        storageState = if (prepared.ready) {
            if (prepared.migratedEntries > 0) {
                AppLog.info("存储", "已迁移 ${prepared.migratedEntries} 个旧模型条目到 ${prepared.dir.absolutePath}")
            }
            StorageState.Ready(prepared.dir.absolutePath)
        } else {
            AppLog.warn("存储", "模型存储未就绪：${prepared.error}")
            StorageState.Failed(prepared.error, prepared.dir.absolutePath)
        }
    }

    if (!completed || !storageGranted) {
        OnboardingScreen(
            alreadyCompleted = completed,
            onComplete = {
                if (!completed) {
                    onboarding.completedAt = System.currentTimeMillis()
                    onboarding.completed = true
                    completed = true
                }
            },
        )
    } else {
        when (val state = storageState) {
            StorageState.Checking -> StoragePreparingScreen()
            is StorageState.Ready -> BicycleApp(
                themeMode = themeMode,
                onThemeModeChange = onThemeModeChange,
            )
            is StorageState.Failed -> StorageErrorScreen(
                message = state.message,
                dir = state.dir,
                onRetry = { retryToken++ },
            )
        }
    }
}

@Composable
private fun StoragePreparingScreen() {
    val tokens = BicycleThemeTokens.colors
    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(
                Brush.verticalGradient(
                    listOf(tokens.heroGradientStart, MaterialTheme.colorScheme.background),
                ),
            )
            .systemBarsPadding(),
        contentAlignment = Alignment.Center,
    ) {
        Column(
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(14.dp),
            modifier = Modifier.padding(horizontal = 32.dp),
        ) {
            BicycleAppBadge(boxSize = 56.dp)
            CircularProgressIndicator(modifier = Modifier.size(28.dp), strokeWidth = 3.dp)
            Text("正在准备模型存储…", style = MaterialTheme.typography.titleMedium)
            Text(
                "正在检查公共存储目录并迁移旧模型记录，模型较大时可能需要一点时间，请勿关闭应用。",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
            )
        }
    }
}

@Composable
private fun StorageErrorScreen(
    message: String,
    dir: String,
    onRetry: () -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(MaterialTheme.colorScheme.background)
            .systemBarsPadding()
            .padding(18.dp),
        contentAlignment = Alignment.Center,
    ) {
        Surface(
            modifier = Modifier.fillMaxWidth(),
            shape = RoundedCornerShape(18.dp),
            color = tokens.cardSurface,
            border = BorderStroke(1.5.dp, MaterialTheme.colorScheme.error.copy(alpha = 0.45f)),
        ) {
            Column(
                modifier = Modifier.padding(18.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                Icon(
                    Icons.Filled.Folder,
                    contentDescription = null,
                    tint = MaterialTheme.colorScheme.error,
                    modifier = Modifier.size(32.dp),
                )
                Text("无法准备模型存储", style = MaterialTheme.typography.titleLarge)
                Text(
                    message.ifEmpty { "共享存储目录暂时不可用，请检查权限与剩余空间后重试。" },
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    textAlign = TextAlign.Center,
                )
                SectionCard(title = "目标目录", icon = Icons.Filled.Folder, iconTone = Tone.Warn) {
                    Text(
                        dir,
                        style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                Spacer(Modifier.height(2.dp))
                Button(
                    onClick = onRetry,
                    shape = RoundedCornerShape(12.dp),
                    modifier = Modifier.fillMaxWidth().height(46.dp),
                ) {
                    Icon(Icons.Filled.Refresh, contentDescription = null, modifier = Modifier.size(18.dp))
                    Text("重试", modifier = Modifier.padding(start = 8.dp))
                }
            }
        }
    }
}
