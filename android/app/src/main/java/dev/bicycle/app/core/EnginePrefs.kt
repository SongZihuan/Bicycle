package dev.bicycle.app.core

import android.content.Context
import org.json.JSONObject

/**
 * Persisted engine tuning for the `:llm` process.
 *
 * Kept in SharedPreferences so the choices survive app restarts, and handed
 * to the engine with every model load (see `LlmBridge.load`), so a restarted
 * service always runs with the saved settings.
 */
class EnginePrefs(context: Context) {
    private val prefs = context.getSharedPreferences("engine", Context.MODE_PRIVATE)

    /** Worker threads; 0 = auto (cores - 1). */
    var threads: Int
        get() = prefs.getInt(KEY_THREADS, 0)
        set(value) = prefs.edit().putInt(KEY_THREADS, value.coerceAtLeast(0)).apply()

    /** KV cache element type: [KV_F16], [KV_Q8_0] or [KV_Q4_0]. */
    var kvType: String
        get() = prefs.getString(KEY_KV, KV_Q8_0) ?: KV_Q8_0
        set(value) = prefs.edit().putString(KEY_KV, value).apply()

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

    /** Upper bound for the context the router asks for; 0 = no cap. */
    var ctxCap: Int
        get() = prefs.getInt(KEY_CTX_CAP, 0)
        set(value) = prefs.edit().putInt(KEY_CTX_CAP, value.coerceAtLeast(0)).apply()

    /** Layers offloaded to the GPU; 0 = CPU only (needs a Vulkan build). */
    var gpuLayers: Int
        get() = prefs.getInt(KEY_GPU_LAYERS, 0)
        set(value) = prefs.edit().putInt(KEY_GPU_LAYERS, value.coerceAtLeast(0)).apply()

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

    /** Options payload for one `ILlmService.load` call. */
    fun optionsJson(): String = JSONObject()
        .put("n_threads", threads)
        .put("kv_type", kvType)
        .put("load_mode", loadMode)
        .put("n_ctx_cap", ctxCap)
        .put("n_gpu_layers", gpuLayers)
        .toString()

    companion object {
        const val KV_F16 = "f16"
        const val KV_Q8_0 = "q8_0"
        const val KV_Q4_0 = "q4_0"

        const val LOAD_AUTO = "auto"
        const val LOAD_MMAP = "mmap"
        const val LOAD_MLOCK = "mlock"
        const val LOAD_MMAP_MLOCK = "mmap_mlock"

        private const val KEY_THREADS = "threads"
        private const val KEY_KV = "kv_type"
        private const val KEY_LOAD_MODE = "load_mode"
        private const val KEY_CTX_CAP = "ctx_cap"
        private const val KEY_GPU_LAYERS = "gpu_layers"
        private const val KEY_DEFAULT_MODEL = "default_model"
        private const val KEY_LAST_N_CTX = "last_n_ctx"
    }
}
