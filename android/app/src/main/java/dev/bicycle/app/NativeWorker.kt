package dev.bicycle.app

import dev.bicycle.app.worker.LlmBridge

/**
 * JNI bridge to `crates/worker-android` (`libbicycle_worker_android.so`).
 *
 * The library is optional so a Kotlin-only APK still builds and runs; the
 * service reports "native library missing" instead of crashing.
 */
class NativeWorker {
    companion object {
        private val loaded: Boolean = runCatching {
            System.loadLibrary("bicycle_worker_android")
        }.isSuccess

        fun available(): Boolean = loaded

        /** Starts a worker session; returns a handle, 0 on failure. */
        @JvmStatic
        external fun start(configJson: String): Long

        /** Starts a worker session whose engine runs in the `:llm` process. */
        @JvmStatic
        external fun startRemote(configJson: String, bridge: LlmBridge): Long

        /**
         * Validates a scanned pairing QR payload (protocol version, required
         * fields, token strength, fingerprint format) and returns it
         * normalized. Throws `IllegalArgumentException` when invalid.
         */
        @JvmStatic
        external fun parsePairing(payloadJson: String): String

        /** Stops the session behind [handle] (no-op when unknown). */
        @JvmStatic
        external fun stop(handle: Long)

        /** JSON status snapshot for [handle]. */
        @JvmStatic
        external fun status(handle: Long): String

        /**
         * Feeds live device facts (battery, temperature, free memory and
         * disk) to the running session. The router only hears about them
         * when they changed enough to matter.
         */
        @JvmStatic
        external fun updateFacts(
            handle: Long,
            batteryPercent: Int,
            tempC: Float,
            ramFreeBytes: Long,
            diskFreeBytes: Long,
        )

        /** Asks the router for its model repository listing. */
        @JvmStatic
        external fun listRepoModels(handle: Long)

        /**
         * Asks the router to download/sync [modelId] onto this phone.
         * Returns 1 when queued to the session channel, 0 when not sent.
         */
        @JvmStatic
        external fun wantModel(handle: Long, modelId: String): Int

        /**
         * Reports the model currently resident in `:llm` (and its resolved
         * inference parameters JSON from `resolvedConfig`) to the Rust
         * session so it immediately sends an updated `DeviceStatus` to the
         * router. Also keeps the runner's cached model state in sync after
         * out-of-band loads/switches. Cheap no-op when offline or unknown handle.
         */
        @JvmStatic
        external fun reportEngineState(handle: Long, modelId: String, engineConfigJson: String)

        /**
         * Pauses the in-flight model sync. Returns the model id that was
         * syncing (empty when none). The partial download is kept on disk,
         * so [wantModel] for the same model resumes it.
         */
        @JvmStatic
        external fun cancelSync(handle: Long): String

        /**
         * Deletes a local model (files + store record) through the running
         * session. Returns JSON `{"ok":true}` or `{"ok":false,"code","message"}`.
         * Blocking disk IO: call off the main thread.
         */
        @JvmStatic
        external fun deleteModel(handle: Long, modelId: String): String

        /**
         * Deletes a local model directly from `models/state.json` when the
         * worker service is stopped. Same JSON result as [deleteModel].
         */
        @JvmStatic
        external fun deleteModelAt(modelDir: String, modelId: String): String

        /** Worker crate and protocol version. */
        @JvmStatic
        external fun version(): String

        /**
         * Drains the Rust `tracing` events captured since the last call,
         * as a JSON array of `{level, target, message}`. Consumed by the
         * foreground service and shown on the 日志 page.
         */
        @JvmStatic
        external fun drainLogs(): String

        /**
         * Wire protocol version this build speaks; discovery compares it
         * with a router's advertised `ver` before connecting.
         */
        @JvmStatic
        external fun protocolVersion(): Int
    }
}
