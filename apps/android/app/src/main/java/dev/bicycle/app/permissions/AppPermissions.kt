package dev.bicycle.app.permissions

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.os.PowerManager
import dev.bicycle.app.ModelStorage

/** Runtime permissions the app asks for around startup, downloads and service start. */
enum class AppPermission {
    /** Shared public storage (required for model files and the Rust model store). */
    Storage,
    /** Android 13+ notification permission for the foreground worker notification. */
    Notification,
}

/** Pure permission checks shared by startup, onboarding and action guards. */
object AppPermissions {
    fun has(context: Context, permission: AppPermission): Boolean = when (permission) {
        AppPermission.Storage -> hasStorage(context)
        AppPermission.Notification -> hasNotifications(context)
    }

    fun hasStorage(context: Context): Boolean = ModelStorage.hasPublicAccess(context)

    fun hasNotifications(context: Context): Boolean =
        Build.VERSION.SDK_INT < 33 ||
            context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) ==
            PackageManager.PERMISSION_GRANTED

    fun isBatteryUnrestricted(context: Context): Boolean =
        context.getSystemService(PowerManager::class.java)
            ?.isIgnoringBatteryOptimizations(context.packageName) == true
}
