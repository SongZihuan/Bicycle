package dev.bicycle.app

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import android.util.Log
import dev.bicycle.app.core.AppConfig
import java.io.File

/**
 * Storage helpers for the legacy view UI.
 *
 * The model directory itself is owned by [AppConfig] (shared public storage,
 * removable SD card preferred); this object adds the permission flow and the
 * one-time migration out of the old app-specific dir.
 */
object ModelStorage {
    private const val TAG = "BicycleWorker"

    /** Request code for the API 26-29 storage permission dialog. */
    const val REQUEST_STORAGE = 2

    /** Directory shared by the sync manager and the `:llm` engine. */
    fun modelsDir(context: Context): File = AppConfig.modelsDir(context)

    /** App-specific dir, contents deleted on uninstall. */
    fun legacyDir(context: Context): File = AppConfig.legacyDir(context)

    /** Public model dir on shared storage. */
    fun publicDir(context: Context): File = AppConfig.publicDir(context)

    /** True when the app may read and write public storage. */
    fun hasPublicAccess(context: Context): Boolean =
        AppConfig.hasPublicAccess(context)

    /**
     * Asks for public storage access: the "All files access" settings page on
     * API 30+, a runtime dialog on API 26-29. No-op when already granted.
     */
    fun requestAccess(activity: Activity) {
        if (hasPublicAccess(activity)) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val appPage = Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION)
                .setData(Uri.parse("package:${activity.packageName}"))
            val opened = runCatching { activity.startActivity(appPage) }.isSuccess
            if (!opened) {
                runCatching {
                    activity.startActivity(Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION))
                }
            }
        } else {
            activity.requestPermissions(
                arrayOf(
                    Manifest.permission.READ_EXTERNAL_STORAGE,
                    Manifest.permission.WRITE_EXTERNAL_STORAGE,
                ),
                REQUEST_STORAGE,
            )
        }
    }

    /**
     * Moves models from the app-specific dir into the public one.
     *
     * Renaming is instant when both dirs share a volume; with [allowCopy] a
     * failed rename is copied and then deleted (call that off the main
     * thread). Existing target entries are never overwritten, so a sync that
     * raced the migration wins.
     *
     * @return number of moved entries.
     */
    fun migrateLegacy(context: Context, allowCopy: Boolean = false): Int {
        if (!hasPublicAccess(context)) return 0
        val legacy = legacyDir(context)
        val target = publicDir(context)
        if (!legacy.isDirectory || legacy.absolutePath == target.absolutePath) return 0
        if (!target.isDirectory && !target.mkdirs()) return 0
        var moved = 0
        for (entry in legacy.listFiles().orEmpty()) {
            val dest = File(target, entry.name)
            if (dest.exists()) continue
            val done = entry.renameTo(dest) ||
                (allowCopy && copyRecursively(entry, dest) && entry.deleteRecursively())
            if (done) moved++ else Log.w(TAG, "could not move ${entry.absolutePath}")
        }
        if (moved > 0) Log.i(TAG, "moved $moved model entries to ${target.absolutePath}")
        return moved
    }

    /** Best-effort recursive copy; a partial target is removed on failure. */
    private fun copyRecursively(src: File, dst: File): Boolean {
        if (src.isDirectory) {
            if (!dst.isDirectory && !dst.mkdirs()) return false
            return src.listFiles().orEmpty().all { copyRecursively(it, File(dst, it.name)) }
        }
        return runCatching {
            dst.parentFile?.mkdirs()
            src.inputStream().use { input ->
                dst.outputStream().use { output -> input.copyTo(output) }
            }
            true
        }.getOrElse { err ->
            Log.w(TAG, "failed to copy $src", err)
            dst.delete()
            false
        }
    }
}
