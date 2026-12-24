package dev.bicycle.app

import android.app.ActivityManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.BatteryManager
import android.os.Build
import android.os.StatFs
import org.json.JSONObject

/**
 * Basic device facts reported to the router during registration (`Hello`).
 *
 * Everything here is collected automatically: the user never types it. Values
 * are best effort and fall back to 0/"" when the platform refuses to report
 * them (some vendors hide memory or disk numbers).
 */
object DeviceInfo {
    /** Fields merged into the worker start config. */
    fun collect(context: Context): JSONObject = JSONObject().apply {
        put("platform", "android")
        put("os_version", "Android ${Build.VERSION.RELEASE} (SDK ${Build.VERSION.SDK_INT})")
        put("device_model", Build.MODEL.orEmpty())
        put("manufacturer", Build.MANUFACTURER.orEmpty())
        put("app_version", appVersion(context))
        put("cpu_abi", Build.SUPPORTED_ABIS.firstOrNull().orEmpty())
        put("ram_free_bytes", availableMemory(context))
        put("disk_free_bytes", freeDiskBytes(context))
        // llama.cpp on Android currently runs on the CPU backend.
        put("backend", "cpu")
    }

    /** Default display name: manufacturer + model, without repeating a brand. */
    fun defaultName(): String {
        val manufacturer = Build.MANUFACTURER.orEmpty().trim()
            .replaceFirstChar { it.titlecase() }
        val model = Build.MODEL.orEmpty().trim()
        return when {
            model.isEmpty() -> manufacturer.ifEmpty { "Android" }
            manufacturer.isEmpty() || model.startsWith(manufacturer, ignoreCase = true) -> model
            else -> "$manufacturer $model"
        }
    }

    /** Battery charge in percent, 0 when the platform cannot report it. */
    fun batteryPercent(context: Context): Int {
        val manager = context.getSystemService(Context.BATTERY_SERVICE) as? BatteryManager
            ?: return 0
        return manager.getIntProperty(BatteryManager.BATTERY_PROPERTY_CAPACITY).coerceIn(0, 100)
    }

    /** Battery temperature in Celsius, 0 when unknown. */
    fun batteryTemperature(context: Context): Float {
        val intent = context.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
            ?: return 0f
        val tenths = intent.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, Int.MIN_VALUE)
        return if (tenths == Int.MIN_VALUE) 0f else tenths / 10f
    }

    private fun availableMemory(context: Context): Long {
        val manager = context.getSystemService(Context.ACTIVITY_SERVICE) as? ActivityManager
            ?: return 0L
        val info = ActivityManager.MemoryInfo()
        manager.getMemoryInfo(info)
        return info.availMem
    }

    private fun freeDiskBytes(context: Context): Long = runCatching {
        // Models live on shared storage; measure the volume that holds them.
        StatFs(ModelStorage.modelsDir(context).absolutePath).availableBytes
    }.getOrDefault(0L)

    private fun appVersion(context: Context): String = runCatching {
        val info = context.packageManager.getPackageInfo(context.packageName, 0)
        val code = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            info.longVersionCode
        } else {
            @Suppress("DEPRECATION")
            info.versionCode.toLong()
        }
        "${info.versionName ?: "?"} ($code)"
    }.getOrDefault("")
}
