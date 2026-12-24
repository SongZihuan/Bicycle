package dev.bicycle.app.core

import android.content.Context
import android.os.Build
import org.json.JSONObject

/**
 * Persisted engine tuning for the `:llm` process.
 *
 * Kept in SharedPreferences so the choices survive app restarts, and handed
 * to the engine with every model load (see `LlmBridge.load`), so a restarted
 * service always runs with the saved settings.
 *
 * Precedence for every parameter is: user override > calibration result >
 * engine auto. Calibration never overwrites a value the user pinned.
 */
class EnginePrefs(context: Context) {
    private val prefs = context.getSharedPreferences("engine", Context.MODE_PRIVATE)

    /** Automatic tuning; explicit overrides still win while it is on. */
    var autoTune: Boolean
        get() = prefs.getBoolean(KEY_AUTO_TUNE, true)
        set(value) = prefs.edit().putBoolean(KEY_AUTO_TUNE, value).apply()

    /** Worker threads; 0 = engine auto. */
    var threads: Int
        get() = prefs.getInt(KEY_THREADS, 0)
        set(value) = prefs.edit().putInt(KEY_THREADS, value.coerceAtLeast(0)).apply()

    /** The user pinned [threads] instead of letting auto/calibration choose. */
    var threadsManual: Boolean
        get() = prefs.getBoolean(KEY_THREADS_MANUAL, threads > 0)
        set(value) = prefs.edit().putBoolean(KEY_THREADS_MANUAL, value).apply()

    /** KV cache element type: [KV_F16] or [KV_Q8_0] (legacy q4_0 is upgraded to q8_0). */
    var kvType: String
        get() {
            val stored = prefs.getString(KEY_KV, KV_Q8_0) ?: KV_Q8_0
            // Legacy Q4_0 setting produces broken output on Qwen-class models.
            return if (stored == KV_Q4_0) KV_Q8_0 else stored
        }
        set(value) {
            val safe = if (value == KV_Q4_0) KV_Q8_0 else value
            prefs.edit().putString(KEY_KV, safe).apply()
        }

    /** The user pinned [kvType] instead of letting auto choose. */
    var kvManual: Boolean
        get() = prefs.getBoolean(KEY_KV_MANUAL, kvType != KV_Q8_0)
        set(value) = prefs.edit().putBoolean(KEY_KV_MANUAL, value).apply()

    /**
     * Model load mode: [LOAD_AUTO], [LOAD_MMAP], [LOAD_MLOCK] or [LOAD_MMAP_MLOCK].
     *
     * Defaults to mlock (no mmap + lock): models live on shared storage
     * (/sdcard is FUSE), where mapped pages get reclaimed and re-read,
     * which measured ~1.7x slower decoding than a resident model.
     */
    var loadMode: String
        get() = prefs.getString(KEY_LOAD_MODE, LOAD_MLOCK) ?: LOAD_MLOCK
        set(value) = prefs.edit().putString(KEY_LOAD_MODE, value).apply()

    /** The user pinned [loadMode] instead of letting auto choose. */
    var loadManual: Boolean
        get() = prefs.getBoolean(KEY_LOAD_MANUAL, loadMode != LOAD_MLOCK)
        set(value) = prefs.edit().putBoolean(KEY_LOAD_MANUAL, value).apply()

    /** Upper bound for the context the router asks for; 0 = engine decides. */
    var ctxCap: Int
        get() = prefs.getInt(KEY_CTX_CAP, 0)
        set(value) = prefs.edit().putInt(KEY_CTX_CAP, value.coerceAtLeast(0)).apply()

    /** The user pinned [ctxCap] instead of letting auto choose. */
    var ctxManual: Boolean
        get() = prefs.getBoolean(KEY_CTX_MANUAL, ctxCap > 0)
        set(value) = prefs.edit().putBoolean(KEY_CTX_MANUAL, value).apply()

    /** Layers offloaded to the GPU; 0 = CPU only (needs a Vulkan build). */
    var gpuLayers: Int
        get() = prefs.getInt(KEY_GPU_LAYERS, 0)
        set(value) = prefs.edit().putInt(KEY_GPU_LAYERS, value.coerceAtLeast(0)).apply()

    /** The user pinned [gpuLayers] instead of letting auto choose. */
    var gpuManual: Boolean
        get() = prefs.getBoolean(KEY_GPU_MANUAL, gpuLayers != 0)
        set(value) = prefs.edit().putBoolean(KEY_GPU_MANUAL, value).apply()

    /**
     * Model the user wants activated by default after reconnect.
     *
     * The router owns model loading, so this preference is persisted here and
     * preloaded into the `:llm` engine when the worker service starts; empty =
     * router decides.
     */
    var defaultModel: String
        get() = prefs.getString(KEY_DEFAULT_MODEL, "") ?: ""
        set(value) = prefs.edit().putString(KEY_DEFAULT_MODEL, value).apply()

    /** Context size of the last load, reused for the startup preload. */
    var lastNCtx: Int
        get() = prefs.getInt(KEY_LAST_N_CTX, 0)
        set(value) = prefs.edit().putInt(KEY_LAST_N_CTX, value.coerceAtLeast(0)).apply()

    // ------------------------------------------------------------------
    // CPU calibration
    // ------------------------------------------------------------------

    /** Raw JSON from the last CPU calibration (empty when none). */
    val calibrationJson: String
        get() = prefs.getString(KEY_CALIBRATION_JSON, "") ?: ""

    /** Model the calibration ran on. */
    val calibrationModel: String
        get() = prefs.getString(KEY_CALIBRATION_MODEL, "") ?: ""

    /** Device fingerprint (SoC/model/ABI) the calibration ran on. */
    val calibrationDevice: String
        get() = prefs.getString(KEY_CALIBRATION_DEVICE, "") ?: ""

    /** Wall-clock time of the last calibration, 0 when none. */
    val calibrationAt: Long
        get() = prefs.getLong(KEY_CALIBRATION_AT, 0L)

    /** Parsed calibration JSON, or null when absent/malformed. */
    fun calibration(): JSONObject? =
        runCatching { JSONObject(calibrationJson) }.getOrNull()

    /** True when the saved calibration was measured for [modelId] on this device. */
    fun calibrationValid(modelId: String): Boolean =
        modelId.isNotEmpty() &&
            calibrationModel == modelId &&
            calibrationDevice == deviceKey() &&
            calibrationJson.isNotEmpty()

    /** Stores one calibration result, tagged with its model and device. */
    fun saveCalibration(modelId: String, json: String) {
        prefs.edit()
            .putString(KEY_CALIBRATION_JSON, json)
            .putString(KEY_CALIBRATION_MODEL, modelId)
            .putString(KEY_CALIBRATION_DEVICE, deviceKey())
            .putLong(KEY_CALIBRATION_AT, System.currentTimeMillis())
            .apply()
    }

    fun clearCalibration() {
        prefs.edit()
            .remove(KEY_CALIBRATION_JSON)
            .remove(KEY_CALIBRATION_MODEL)
            .remove(KEY_CALIBRATION_DEVICE)
            .remove(KEY_CALIBRATION_AT)
            .apply()
    }

    /** Thread counts measured for [modelId] on this device (0 = none). */
    fun calibratedThreads(modelId: String): Int =
        if (calibrationValid(modelId)) calibration()?.optInt("n_threads", 0) ?: 0 else 0

    fun calibratedThreadsBatch(modelId: String): Int =
        if (calibrationValid(modelId)) calibration()?.optInt("n_threads_batch", 0) ?: 0 else 0

    /**
     * Options payload for one `ILlmService.load` call.
     *
     * Only values that should override the engine's own decision are sent:
     * a user-pinned value first, then a valid calibration result. Everything
     * else is omitted so `worker-llama` can derive it from the device.
     */
    fun optionsJson(modelId: String): String {
        val json = JSONObject().put("auto", autoTune)
        val calibration = if (calibrationValid(modelId)) calibration() else null
        val calibratedThreads = calibration?.optInt("n_threads", 0) ?: 0
        val calibratedBatch = calibration?.optInt("n_threads_batch", 0) ?: 0

        if (!autoTune || threadsManual) {
            if (threads > 0) json.put("n_threads", threads)
        } else if (calibratedThreads > 0) {
            json.put("n_threads", calibratedThreads)
        }
        if (autoTune && !threadsManual && calibratedBatch > 0) {
            json.put("n_threads_batch", calibratedBatch)
        }
        if (!autoTune || kvManual) json.put("kv_type", kvType)
        if (!autoTune || loadManual) json.put("load_mode", loadMode)
        if ((!autoTune || ctxManual) && ctxCap > 0) json.put("n_ctx_cap", ctxCap)
        if (!autoTune || gpuManual) json.put("n_gpu_layers", gpuLayers)
        return json.toString()
    }

    private fun deviceKey(): String {
        val soc = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            Build.SOC_MODEL
        } else {
            Build.HARDWARE
        }
        return "$soc/${Build.MODEL}/${Build.SUPPORTED_ABIS.firstOrNull().orEmpty()}"
    }

    companion object {
        const val KV_F16 = "f16"
        const val KV_Q8_0 = "q8_0"
        const val KV_Q4_0 = "q4_0"

        const val LOAD_AUTO = "auto"
        const val LOAD_MMAP = "mmap"
        const val LOAD_MLOCK = "mlock"
        const val LOAD_MMAP_MLOCK = "mmap_mlock"

        private const val KEY_AUTO_TUNE = "auto_tune"
        private const val KEY_THREADS = "threads"
        private const val KEY_THREADS_MANUAL = "threads_manual"
        private const val KEY_KV = "kv_type"
        private const val KEY_KV_MANUAL = "kv_manual"
        private const val KEY_LOAD_MODE = "load_mode"
        private const val KEY_LOAD_MANUAL = "load_manual"
        private const val KEY_CTX_CAP = "ctx_cap"
        private const val KEY_CTX_MANUAL = "ctx_manual"
        private const val KEY_GPU_LAYERS = "gpu_layers"
        private const val KEY_GPU_MANUAL = "gpu_manual"
        private const val KEY_DEFAULT_MODEL = "default_model"
        private const val KEY_LAST_N_CTX = "last_n_ctx"
        private const val KEY_CALIBRATION_JSON = "calibration_json"
        private const val KEY_CALIBRATION_MODEL = "calibration_model"
        private const val KEY_CALIBRATION_DEVICE = "calibration_device"
        private const val KEY_CALIBRATION_AT = "calibration_at"
    }
}
