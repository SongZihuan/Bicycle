package dev.bicycle.app

import dev.bicycle.app.worker.ILlmCallback

/**
 * JNI access to the llama.cpp engine that lives in the `:llm` process
 * (`crates/worker-android/src/engine_service.rs`).
 */
class NativeEngine {
    companion object {
        init {
            System.loadLibrary("bicycle_worker_android")
        }

        @JvmStatic
        external fun create(modelDir: String): Long

        @JvmStatic
        external fun destroy(handle: Long)

        @JvmStatic
        external fun load(handle: Long, modelId: String, nCtx: Int, optionsJson: String)

        @JvmStatic
        external fun unload(handle: Long)

        @JvmStatic
        external fun activeModel(handle: Long): String

        /** Parameters the engine resolved for the resident model, as JSON. */
        @JvmStatic
        external fun resolvedConfig(handle: Long): String

        /** Benchmarks CPU thread counts on the resident model, as JSON. */
        @JvmStatic
        external fun calibrate(handle: Long): String

        @JvmStatic
        external fun warmup(handle: Long)

        @JvmStatic
        external fun generate(handle: Long, requestJson: String, callback: ILlmCallback): String

        @JvmStatic
        external fun stop(handle: Long)
    }
}
