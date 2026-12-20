// Streaming events from the :llm process back to the worker.
package dev.bicycle.app;

oneway interface ILlmCallback {
    void onToken(String text, int tokenId);
}
