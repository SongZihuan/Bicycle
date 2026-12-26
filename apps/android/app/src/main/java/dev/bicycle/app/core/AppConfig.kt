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
 * Models are multi-gigabyte files, so they always live on shared storage
 * (`/sdcard`, or a removable SD card when one is mounted). Writing there needs
 * "All files access" on API 30+ (MANAGE_EXTERNAL_STORAGE) or WRITE_EXTERNAL_STORAGE
 * on API 26-29. The app no longer falls back to the app-private dir: the
 * onboarding gate requires the grant first so the UI, the worker session and
 * the Rust model store can never disagree about where `state.json` lives.
 */
object AppConfig {
    /** Soft quota for downloaded models (docs/roadmap.md, decision D4). */
    const val MODEL_QUOTA_BYTES = 20L * 1024 * 1024 * 1024

    /** Folder under the shared storage root. */
    private const val MODEL_DIR = "Bicycle/models"

    /**
     * Canonical directory the Rust sync manager writes models (and state.json)
     * into. Only public storage is ever used; [legacyDir] is migration input.
     */
    fun modelsDir(context: Context): File = publicDir(context)

    /**
     * Legacy app-specific dir: `/sdcard/Android/data/<pkg>/files/models`.
     *
     * Older builds fell back here without the storage grant. It is kept only
     * as the migration source moved into [publicDir] after authorization.
     */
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
