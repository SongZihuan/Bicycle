package dev.bicycle.app.state

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.atomic.AtomicLong

/**
 * In-memory log ring shown on the 日志 page.
 *
 * Holds the Kotlin layer's events (service lifecycle, connection and sync
 * transitions, pairing, model interactions) plus the Rust worker's tracing
 * events, drained through JNI by the foreground service.
 */
object AppLog {
    enum class Level { INFO, WARN, ERROR }

    data class Entry(
        /** Monotonic id: stable LazyColumn key while old entries fall off. */
        val id: Long,
        val timestamp: Long,
        val level: Level,
        val tag: String,
        val message: String,
    ) {
        // Formatted once: the log page renders every visible entry and used
        // to allocate a SimpleDateFormat per line on every recomposition.
        private val timeText: String by lazy(LazyThreadSafetyMode.NONE) {
            SimpleDateFormat("HH:mm:ss", Locale.getDefault()).format(Date(timestamp))
        }

        fun time(): String = timeText

        /** One plain-text line, used when copying the log. */
        fun line(): String = "$timeText ${level.name} $tag: $message"
    }

    private const val CAPACITY = 500

    private val nextId = AtomicLong(1)

    private val _entries = MutableStateFlow<List<Entry>>(emptyList())
    val entries: StateFlow<List<Entry>> = _entries.asStateFlow()

    fun info(tag: String, message: String) = add(Level.INFO, tag, message)
    fun warn(tag: String, message: String) = add(Level.WARN, tag, message)
    fun error(tag: String, message: String) = add(Level.ERROR, tag, message)

    /** Records an entry forwarded from the Rust worker's tracing. */
    fun record(level: Level, tag: String, message: String) = add(level, tag, message)

    fun clear() {
        _entries.value = emptyList()
    }

    private fun add(level: Level, tag: String, message: String) {
        _entries.update { old ->
            (
                old + Entry(
                    id = nextId.getAndIncrement(),
                    timestamp = System.currentTimeMillis(),
                    level = level,
                    tag = tag,
                    message = message,
                )
                ).takeLast(CAPACITY)
        }
    }
}
