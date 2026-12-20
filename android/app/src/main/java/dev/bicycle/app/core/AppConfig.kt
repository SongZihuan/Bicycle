package dev.bicycle.app.core

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.os.Environment
import java.io.File

/**
 * Paths and limits shared by the UI and the worker services.
 *
 * Models are multi-gigabyte files, so they belong on shared storage
 * (`/sdcard`, or a removable SD card when one is mounted) instead of the
 * app-private dir that an uninstall wipes. Writing there needs "All files
 * access" on API 30+ (MANAGE_EXTERNAL_STORAGE) or WRITE_EXTERNAL_STORAGE on
 * API 26-29; without it the app falls back to app-specific storage.
 */
object AppConfig {
    /** Soft quota for downloaded models (docs/architecture.md, decision D4). */
    const val MODEL_QUOTA_BYTES = 50L * 1024 * 1024 * 1024

    /** Folder under the shared storage root. */
    private const val MODEL_DIR = "Bicycle/models"

    /**
     * Directory the Rust sync manager writes models (and state.json) into.
     *
     * Falls back to app storage when the public folder cannot be created even
     * though the permission was granted (e.g. a broken SD card mount).
     */
    fun modelsDir(context: Context): File {
        if (hasPublicAccess(context)) {
            val dir = publicDir(context)
            if (dir.isDirectory || dir.mkdirs()) return dir
        }
        val legacy = legacyDir(context)
        legacy.mkdirs()
        return legacy
    }

    /** App-specific dir: `/sdcard/Android/data/<pkg>/files/models` (deleted on uninstall). */
    fun legacyDir(context: Context): File =
        context.getExternalFilesDir(null)?.resolve("models") ?: File(context.filesDir, "models")

    /**
     * Public model dir on shared storage: `<volume>/Bicycle/models`.
     *
     * A mounted removable SD card is preferred over the primary (emulated)
     * volume so models do not fill internal storage.
     */
    fun publicDir(context: Context): File = File(sharedStorageRoot(context), MODEL_DIR)

    /**
     * Root of the preferred shared volume.
     *
     * `getExternalFilesDirs()[0]` is primary shared storage; later entries are
     * removable volumes like `/storage/1A2B-3C4D/Android/data/<pkg>/files`, so
     * the volume root is the parent of their `Android` directory.
     */
    private fun sharedStorageRoot(context: Context): File {
        for (files in context.getExternalFilesDirs(null).drop(1)) {
            if (files == null) continue
            var dir: File? = files
            while (dir != null && dir.name != "Android") dir = dir.parentFile
            dir?.parentFile?.let { return it }
        }
        @Suppress("DEPRECATION")
        return Environment.getExternalStorageDirectory()
    }

    /** True when the app may read and write public storage. */
    fun hasPublicAccess(context: Context): Boolean = when {
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.R -> Environment.isExternalStorageManager()
        else -> context.checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE) ==
            PackageManager.PERMISSION_GRANTED
    }
}
