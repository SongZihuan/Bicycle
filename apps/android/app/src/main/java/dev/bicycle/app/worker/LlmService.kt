package dev.bicycle.app.worker

import android.app.Service
import android.content.Intent
import android.os.IBinder
import android.util.Log
import dev.bicycle.app.NativeEngine
import dev.bicycle.app.core.AppConfig

/**
 * Hosts llama.cpp in the `:llm` process.
 *
 * Keeping inference out of the UI/service process means a native crash or OOM
 * during generation only kills this process, and unloading the engine frees
 * all its memory.
 */
class LlmService : Service() {
    companion object {
        private const val TAG = "BicycleLlm"
    }

    private var handle = 0L

    private val binder = object : ILlmService.Stub() {
        override fun load(modelId: String, nCtx: Int, optionsJson: String) {
            ensureEngine()
            NativeEngine.load(handle, modelId, nCtx, optionsJson)
        }

        override fun unload() {
            if (handle != 0L) NativeEngine.unload(handle)
        }

        override fun activeModel(): String =
            if (handle == 0L) "" else NativeEngine.activeModel(handle)

        override fun resolvedConfig(): String =
            if (handle == 0L) "" else NativeEngine.resolvedConfig(handle)

        override fun calibrate(): String {
            check(handle != 0L) { "engine is not loaded" }
            return NativeEngine.calibrate(handle)
        }

        override fun warmup() {
            if (handle != 0L) NativeEngine.warmup(handle)
        }

        override fun generate(requestJson: String, callback: ILlmCallback): String {
            ensureEngine()
            return NativeEngine.generate(handle, requestJson, callback)
        }

        override fun stop() {
            if (handle != 0L) NativeEngine.stop(handle)
        }
    }

    private fun ensureEngine() {
        if (handle != 0L) return
        // Same directory the sync manager writes to in the app process.
        val models = AppConfig.modelsDir(this)
        models.mkdirs()
        handle = NativeEngine.create(models.absolutePath)
        Log.i(TAG, "engine created: handle=$handle dir=${models.absolutePath}")
    }

    override fun onBind(intent: Intent?): IBinder = binder

    override fun onDestroy() {
        if (handle != 0L) {
            NativeEngine.destroy(handle)
            handle = 0L
        }
        super.onDestroy()
    }
}
