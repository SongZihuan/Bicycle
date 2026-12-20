// Streaming events from the :llm process back to the worker.
package dev.bicycle.app.worker;

oneway interface ILlmCallback {
    void onToken(String text, int tokenId);
}
