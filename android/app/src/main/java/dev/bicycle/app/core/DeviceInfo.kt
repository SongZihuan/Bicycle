package dev.bicycle.app.core

import android.app.ActivityManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.BatteryManager
import android.os.Build
import android.os.StatFs
import android.provider.Settings
import org.json.JSONObject
import java.nio.ByteBuffer
import java.security.MessageDigest
import java.util.UUID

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

    /**
     * Stable identity used for router registration.
     *
     * Derived from ANDROID_ID: on Android 8+ it is scoped to the app signing
     * key, user and device, so it survives reinstall and updates and only
     * changes after a factory reset. MAC addresses are deliberately not used:
     * Wi-Fi MAC randomization rotates them per network, and Android hides
     * hardware addresses from apps anyway.
     */
    fun stableId(context: Context): String {
        val androidId = Settings.Secure.getString(
            context.contentResolver,
            Settings.Secure.ANDROID_ID,
        )
        // Hashing keeps the raw platform id from leaving the device.
        if (!androidId.isNullOrBlank()) return uuidFrom("bicycle-worker:$androidId")
        // Very old or broken devices without ANDROID_ID: the caller persists
        // this once, so it is still stable per install.
        return UUID.randomUUID().toString()
    }

    /** Deterministic UUID (custom version, RFC 4122 variant) from a seed. */
    private fun uuidFrom(seed: String): String {
        val digest = MessageDigest.getInstance("SHA-256").digest(seed.toByteArray())
        digest[6] = ((digest[6].toInt() and 0x0f) or 0x80).toByte() // custom version
        digest[8] = ((digest[8].toInt() and 0x3f) or 0x80).toByte() // RFC 4122 variant
        val buffer = ByteBuffer.wrap(digest)
        return UUID(buffer.long, buffer.long).toString()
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

    /** CPU cores available to the app, used to explain tuning hints. */
    fun cpuCores(): Int = Runtime.getRuntime().availableProcessors()

    /** Total physical memory in bytes (0 when the platform hides it). */
    fun totalMemoryBytes(context: Context): Long {
        val manager = context.getSystemService(Context.ACTIVITY_SERVICE) as? ActivityManager
            ?: return 0L
        val info = ActivityManager.MemoryInfo()
        manager.getMemoryInfo(info)
        return info.totalMem
    }

    /** Battery charge in percent, 0 when the platform cannot report it. */
    fun batteryPercent(context: Context): Int {
        val manager = context.getSystemService(Context.BATTERY_SERVICE) as? BatteryManager
            ?: return 0
        return manager.getIntProperty(BatteryManager.BATTERY_PROPERTY_CAPACITY).coerceIn(0, 100)
    }

    /** Whether the phone is plugged in / charging. */
    fun isCharging(context: Context): Boolean {
        val intent = context.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
            ?: return false
        val status = intent.getIntExtra(BatteryManager.EXTRA_STATUS, -1)
        return status == BatteryManager.BATTERY_STATUS_CHARGING ||
            status == BatteryManager.BATTERY_STATUS_FULL
    }

    /** Primary ABI of this device (e.g. "arm64-v8a"). */
    fun primaryAbi(): String = Build.SUPPORTED_ABIS.firstOrNull().orEmpty()

    /** Battery temperature in Celsius, 0 when unknown. */
    fun batteryTemperature(context: Context): Float {
        val intent = context.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
            ?: return 0f
        val tenths = intent.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, Int.MIN_VALUE)
        return if (tenths == Int.MIN_VALUE) 0f else tenths / 10f
    }

    /** Available physical memory in bytes (0 when unavailable). */
    fun availableMemoryBytes(context: Context): Long = availableMemory(context)

    private fun availableMemory(context: Context): Long {
        val manager = context.getSystemService(Context.ACTIVITY_SERVICE) as? ActivityManager
            ?: return 0L
        val info = ActivityManager.MemoryInfo()
        manager.getMemoryInfo(info)
        return info.availMem
    }

    /** Free bytes on the volume that holds synced models. */
    fun freeDiskBytes(context: Context): Long = runCatching {
        // Models live on shared storage (SD card preferred); measure that volume.
        StatFs(AppConfig.modelsDir(context).absolutePath).availableBytes
    }.getOrDefault(0L)

    /** Human-readable version, e.g. "0.1.0 (1)"; empty when unavailable. */
    fun appVersion(context: Context): String = runCatching {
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
