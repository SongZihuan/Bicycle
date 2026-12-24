// Engine control surface of the :llm process.
//
// The worker's runner calls this through LlmBridge (JNI -> Kotlin). All
// methods are synchronous except generate, which streams tokens through the
// callback and returns a JSON result when generation ends.
package dev.bicycle.app.worker;

import dev.bicycle.app.worker.ILlmCallback;

interface ILlmService {
    /**
     * Loads a model. [optionsJson] carries the app's persisted tuning
     * (`{auto, n_threads, kv_type, load_mode, n_ctx_cap, n_gpu_layers}`),
     * applied every load.
     */
    void load(String modelId, int nCtx, String optionsJson);
    void unload();
    String activeModel();

    /** Parameters resolved for the resident model as JSON; empty when unloaded. */
    String resolvedConfig();

    /** Measures CPU thread throughput on the resident model; returns JSON. */
    String calibrate();

    /** Runs a tiny prefill so the first real request does not pay setup. */
    void warmup();

    /** Blocks until generation ends; returns `{type: done|error, ...}` JSON. */
    String generate(String requestJson, ILlmCallback callback);

    /** Aborts the generation running in this process, if any. */
    void stop();
}
