package dev.bicycle.app.permissions

import android.Manifest
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle

/**
 * ActivityResult host for [PermissionRequests].
 *
 * Mounted once in `BicycleRoot` so any screen can request a permission and
 * get its deferred action executed after the grant: storage uses the system
 * "All files access" settings page on API 30+ (or the runtime READ/WRITE
 * dialog on API 26-29), notifications use the Android 13+ runtime dialog.
 */
@Composable
fun PermissionRequestHost() {
    val context = LocalContext.current
    val pending by PermissionRequests.pending.collectAsStateWithLifecycle()
    val current = pending.firstOrNull()

    var activeId by rememberSaveable { mutableStateOf<Long?>(null) }
    var awaitingStorageSettingsId by rememberSaveable { mutableStateOf<Long?>(null) }
    var runtimeStorageId by rememberSaveable { mutableStateOf<Long?>(null) }
    var notificationId by rememberSaveable { mutableStateOf<Long?>(null) }
    var resumeEpoch by remember { mutableIntStateOf(0) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { resumeEpoch++ }

    fun finish(request: PendingPermissionRequest, granted: Boolean) {
        PermissionRequests.remove(request.id)
        if (activeId == request.id) activeId = null
        if (awaitingStorageSettingsId == request.id) awaitingStorageSettingsId = null
        if (runtimeStorageId == request.id) runtimeStorageId = null
        if (notificationId == request.id) notificationId = null
        if (granted) request.onGranted() else request.onDenied?.invoke()
    }

    fun resolveStorage(request: PendingPermissionRequest) {
        if (PermissionRequests.find(request.id) == null) return
        finish(request, AppPermissions.hasStorage(context))
    }

    val storageSettingsLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) {
        val id = awaitingStorageSettingsId ?: return@rememberLauncherForActivityResult
        val request = PermissionRequests.find(id) ?: run {
            awaitingStorageSettingsId = null
            return@rememberLauncherForActivityResult
        }
        // Some vendors deliver onActivityResult before the grant is visible;
        // only finish a granted result here, otherwise ON_RESUME resolves it.
        if (AppPermissions.hasStorage(context)) resolveStorage(request)
    }
    val storagePermissionsLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) {
        val id = runtimeStorageId ?: return@rememberLauncherForActivityResult
        val request = PermissionRequests.find(id) ?: run {
            runtimeStorageId = null
            return@rememberLauncherForActivityResult
        }
        resolveStorage(request)
    }
    val notificationLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        val id = notificationId ?: return@rememberLauncherForActivityResult
        val request = PermissionRequests.find(id) ?: run {
            notificationId = null
            return@rememberLauncherForActivityResult
        }
        finish(request, granted || AppPermissions.hasNotifications(context))
    }

    LaunchedEffect(current?.id) {
        val request = current ?: return@LaunchedEffect
        if (activeId == request.id) return@LaunchedEffect
        if (PermissionRequests.find(request.id) == null) return@LaunchedEffect
        activeId = request.id

        if (AppPermissions.has(context, request.permission)) {
            finish(request, granted = true)
            return@LaunchedEffect
        }

        when (request.permission) {
            AppPermission.Storage -> {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    awaitingStorageSettingsId = request.id
                    val appIntent = Intent(
                        Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                        Uri.parse("package:${context.packageName}"),
                    )
                    val launched =
                        runCatching { storageSettingsLauncher.launch(appIntent) }.isSuccess ||
                            runCatching {
                                storageSettingsLauncher.launch(
                                    Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION),
                                )
                            }.isSuccess
                    if (!launched) finish(request, granted = false)
                } else {
                    runtimeStorageId = request.id
                    val launched = runCatching {
                        storagePermissionsLauncher.launch(
                            arrayOf(
                                Manifest.permission.READ_EXTERNAL_STORAGE,
                                Manifest.permission.WRITE_EXTERNAL_STORAGE,
                            ),
                        )
                    }.isSuccess
                    if (!launched) finish(request, granted = false)
                }
            }

            AppPermission.Notification -> {
                if (Build.VERSION.SDK_INT >= 33) {
                    notificationId = request.id
                    val launched = runCatching {
                        notificationLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
                    }.isSuccess
                    if (!launched) finish(request, granted = false)
                } else {
                    finish(request, granted = true)
                }
            }
        }
    }

    // Returning from the "All files access" settings page: some vendors do not
    // deliver ActivityResult for that settings activity, so resolve via resume.
    // Ignore the initial snapshot (resumeEpoch 0) so a config change while the
    // settings page is on top cannot deny the request before the user returns.
    LaunchedEffect(resumeEpoch) {
        if (resumeEpoch == 0) return@LaunchedEffect
        val id = awaitingStorageSettingsId ?: return@LaunchedEffect
        val request = PermissionRequests.find(id)
        if (request == null) {
            awaitingStorageSettingsId = null
            return@LaunchedEffect
        }
        resolveStorage(request)
    }
}
