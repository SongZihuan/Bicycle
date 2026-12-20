package dev.bicycle.app.state

import android.content.Context
import android.os.StatFs
import dev.bicycle.app.core.AppConfig
import org.json.JSONObject
import java.io.File

/** One model recorded by the Rust model store in `models/state.json`. */
data class LocalModel(
    val id: String,
    val sizeBytes: Long,
    val state: String,
    val lastUsed: Long,
    val verified: Boolean,
) {
    /** DiskState::Present: the file is complete and verified. */
    val installed: Boolean get() = state == "present"
}

/** Everything the 模型 page shows. */
data class ModelSnapshot(
    val models: List<LocalModel> = emptyList(),
    val activeModel: String? = null,
    val usedBytes: Long = 0,
    val freeBytes: Long = 0,
    val quotaBytes: Long = AppConfig.MODEL_QUOTA_BYTES,
)

/**
 * Read-only view of the Rust model store.
 *
 * `worker-core::store::ModelStore` persists `state.json` under the models
 * directory; the UI parses the same file instead of duplicating the store
 * logic or adding another JNI entry point.
 */
object ModelCatalog {
    private const val STATE_FILE = "state.json"

    fun load(context: Context): ModelSnapshot {
        val root = AppConfig.modelsDir(context)
        val free = runCatching { StatFs(root.absolutePath).availableBytes }.getOrDefault(0L)
        val json = runCatching {
            val file = File(root, STATE_FILE)
            if (file.isFile) JSONObject(file.readText()) else null
        }.getOrNull() ?: return ModelSnapshot(freeBytes = free)

        val modelsObj = json.optJSONObject("models") ?: JSONObject()
        val models = buildList {
            val keys = modelsObj.keys()
            while (keys.hasNext()) {
                val record = modelsObj.optJSONObject(keys.next()) ?: continue
                add(
                    LocalModel(
                        id = record.optString("id"),
                        sizeBytes = record.optLong("size_bytes"),
                        state = record.optString("state"),
                        lastUsed = record.optLong("last_used"),
                        verified = record.optBoolean("sha256_verified"),
                    ),
                )
            }
        }.sortedByDescending { it.lastUsed }

        return ModelSnapshot(
            models = models,
            activeModel = json.optString("active_model").ifEmpty { null },
            usedBytes = models.filter { it.installed }.sumOf { it.sizeBytes },
            freeBytes = free,
            quotaBytes = AppConfig.MODEL_QUOTA_BYTES,
        )
    }
}
