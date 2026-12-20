package dev.bicycle.app

import android.app.Service
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.IBinder
import android.os.SystemClock
import org.json.JSONObject
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong

/**
 * App-process client of the `:llm` AIDL service, called from Rust through JNI
 * by `RemoteEngine`.
 *
 * `startGenerate` runs the blocking AIDL call on its own thread and forwards
 * streamed tokens into a queue; `pollEvent` drains that queue from the Rust
 * runner without ever blocking on Binder from the runner thread.
 */
class LlmBridge(context: Context) {
    companion object {
        /** Whether the `:llm` service is currently bound (shown in the UI). */
        @Volatile
        var connected: Boolean = false
            private set

        private const val CONNECT_TIMEOUT_MS = 5_000L
        private const val EVENT_QUEUE_CAPACITY = 4096
    }

    private val app = context.applicationContext
    private val lock = Object()
    private var service: ILlmService? = null
    private val queues = ConcurrentHashMap<Long, LinkedBlockingQueue<String>>()
    private val nextHandle = AtomicLong(1)

    @Volatile
    private var bound = false

    // Declared before init: bind() runs during construction and needs it.
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, binder: IBinder?) {
            synchronized(lock) {
                service = binder?.let { ILlmService.Stub.asInterface(it) }
                connected = service != null
                lock.notifyAll()
            }
        }

        override fun onServiceDisconnected(name: ComponentName?) {
            synchronized(lock) {
                service = null
                connected = false
                lock.notifyAll()
            }
        }

        override fun onNullBinding(name: ComponentName?) {
            // The service started but returned no binder: stop waiting.
            runCatching { app.unbindService(this) }
            bound = false
            synchronized(lock) {
                service = null
                connected = false
                lock.notifyAll()
            }
        }

        override fun onBindingDied(name: ComponentName?) {
            // The process behind the binding died: unbind so a later
            // LlmBridge can bind to a fresh instance.
            runCatching { app.unbindService(this) }
            bound = false
            synchronized(lock) {
                service = null
                connected = false
                lock.notifyAll()
            }
        }
    }

    init {
        bind()
    }

    private fun bind() {
        if (bound) return
        val intent = Intent(app, LlmService::class.java)
        bound = app.bindService(intent, connection, Context.BIND_AUTO_CREATE)
    }

    fun close() {
        if (bound) {
            bound = false
            runCatching { app.unbindService(connection) }
        }
        connected = false
        synchronized(lock) {
            service = null
            lock.notifyAll()
        }
        // Wake producers blocked on backpressure and drop buffered events.
        queues.values.forEach { it.clear() }
        queues.clear()
    }

    private fun awaitService(): ILlmService {
        synchronized(lock) {
            val deadline = SystemClock.uptimeMillis() + CONNECT_TIMEOUT_MS
            while (service == null) {
                // Fail fast when the binding is gone instead of waiting out
                // the full timeout on every call.
                if (!bound) error(":llm service is not bound")
                val left = deadline - SystemClock.uptimeMillis()
                if (left <= 0) error(":llm service is not connected")
                lock.wait(left)
            }
            return service!!
        }
    }

    fun load(modelId: String, nCtx: Int) {
        awaitService().load(modelId, nCtx)
    }

    fun warmup() {
        awaitService().warmup()
    }

    fun unload() {
        runCatching { awaitService().unload() }
    }

    fun activeModel(): String = runCatching { awaitService().activeModel() }.getOrDefault("")

    /** Starts a generation; returns a handle for [pollEvent] / [stop]. */
    fun startGenerate(requestJson: String): Long {
        val svc = awaitService()
        val handle = nextHandle.getAndIncrement()
        // Bounded: a slow consumer applies backpressure to the :llm process.
        val queue = LinkedBlockingQueue<String>(EVENT_QUEUE_CAPACITY)
        queues[handle] = queue
        Thread({
            // Deliver with backpressure, but stop as soon as release() drops
            // the queue so the thread cannot block forever.
            fun emit(text: String) {
                while (queues[handle] === queue) {
                    if (queue.offer(text, 250, TimeUnit.MILLISECONDS)) return
                }
            }
            try {
                val result = svc.generate(
                    requestJson,
                    object : ILlmCallback.Stub() {
                        override fun onToken(text: String, tokenId: Int) {
                            emit(
                                JSONObject()
                                    .put("type", "token")
                                    .put("text", text)
                                    .put("token_id", tokenId)
                                    .toString(),
                            )
                        }
                    },
                )
                emit(result)
            } catch (err: Exception) {
                emit(
                    JSONObject()
                        .put("type", "error")
                        .put("code", "internal")
                        .put("message", err.message ?: "llm call failed")
                        .toString(),
                )
            }
        }, "llm-generate-$handle").start()
        return handle
    }

    /** Next event for [handle], or null when the timeout expires. */
    fun pollEvent(handle: Long, timeoutMs: Int): String? =
        queues[handle]?.poll(timeoutMs.toLong(), TimeUnit.MILLISECONDS)

    fun stop(handle: Long) {
        runCatching { awaitService().stop() }
    }

    fun release(handle: Long) {
        // Drop buffered events so a producer blocked on backpressure wakes up.
        queues.remove(handle)?.clear()
    }
}
