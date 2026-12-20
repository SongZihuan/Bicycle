// Engine control surface of the :llm process.
//
// The worker's runner calls this through LlmBridge (JNI -> Kotlin). All
// methods are synchronous except generate, which streams tokens through the
// callback and returns a JSON result when generation ends.
package dev.bicycle.app;

import dev.bicycle.app.ILlmCallback;

interface ILlmService {
    void load(String modelId, int nCtx);
    void unload();
    String activeModel();

    /** Runs a tiny prefill so the first real request does not pay setup. */
    void warmup();

    /** Blocks until generation ends; returns `{type: done|error, ...}` JSON. */
    String generate(String requestJson, ILlmCallback callback);

    /** Aborts the generation running in this process, if any. */
    void stop();
}
