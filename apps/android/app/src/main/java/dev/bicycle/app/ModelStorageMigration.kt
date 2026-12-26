package dev.bicycle.app

import org.json.JSONObject
import java.io.File
import java.nio.file.Files
import java.nio.file.StandardCopyOption

/** Outcome of moving the legacy private model directory into public storage. */
data class MigrationResult(
    /** Number of non-state entries moved or merged into the public dir. */
    val movedEntries: Int = 0,
    /** Entries that could not be moved (retry after fixing storage space). */
    val failedEntries: Int = 0,
    /** True when `state.json` was created or merged in the public dir. */
    val stateMerged: Boolean = false,
) {
    val ok: Boolean get() = failedEntries == 0
}

/**
 * Pure file-system migration from the old app-private models dir to the
 * canonical public dir.
 *
 * Two builds of the same app may have written `state.json` and model folders
 * into different roots (before/after the storage grant). Moving only missing
 * entries leaves a stale `state.json` that hides the migrated models, so this
 * merges both stores:
 *
 * - model files are moved (rename, or atomic copy-then-delete when crossing
 *   volumes); existing target files win, duplicates on the source are removed;
 * - `state.json` records from both roots are merged, preferring a verified
 *   `present` record whose GGUF actually exists at the expected size in the
 *   target dir; records whose files are missing are demoted to `failed`;
 * - the merge is idempotent, so retrying after a partial failure is safe.
 */
internal object ModelStorageMigration {
    private const val STATE_FILE = "state.json"
    private const val STATE_TMP = "state.json.tmp"
    private const val STATE_CORRUPT = "state.json.corrupt"
    private const val PRESENT = "present"
    private const val FAILED = "failed"
    private const val SYNCING = "syncing"

    private enum class Outcome { MOVED, MERGED, FAILED }

    fun migrate(legacy: File, target: File, allowCopy: Boolean): MigrationResult {
        if (!legacy.isDirectory || legacy.absolutePath == target.absolutePath) {
            return MigrationResult()
        }
        if (!target.isDirectory && !target.mkdirs()) {
            return MigrationResult(failedEntries = 1)
        }

        var moved = 0
        var failed = 0

        // 1. Move model directories/files first so state validation sees the
        // final on-disk layout of the target directory.
        for (entry in legacy.listFiles().orEmpty().sortedBy { it.name }) {
            if (entry.name.startsWith(STATE_FILE)) continue
            when (moveEntry(entry, File(target, entry.name), allowCopy)) {
                Outcome.MOVED, Outcome.MERGED -> moved++
                Outcome.FAILED -> failed++
            }
        }

        // 2. Merge metadata from both roots.
        val legacyState = File(legacy, STATE_FILE)
        val targetState = File(target, STATE_FILE)
        var stateMerged = false
        if (legacyState.isFile) {
            val targetJson = readJson(targetState)
            val legacyJson = readJson(legacyState)
            val merged = when {
                targetJson != null || legacyJson != null ->
                    mergeState(targetJson, legacyJson, target)
                // Neither parses as JSON. A valid target state (handled above)
                // wins; otherwise preserve the corrupt legacy file so the Rust
                // store can rebuild records from `.verified` markers on open.
                targetState.exists() -> null
                else -> {
                    if (copyFileAtomically(legacyState, targetState)) {
                        stateMerged = true
                    } else {
                        failed++
                    }
                    null
                }
            }
            if (merged != null) {
                stateMerged = true
                if (!writeState(targetState, merged)) failed++
            }
            // Only drop legacy metadata once every model entry is in place.
            if (failed == 0) {
                legacyState.delete()
                File(legacy, STATE_TMP).delete()
                File(legacy, STATE_CORRUPT).delete()
            }
        } else {
            // Stale temp file left by an interrupted legacy write.
            File(legacy, STATE_TMP).delete()
        }

        if (failed == 0 && legacy.list().isNullOrEmpty()) {
            legacy.delete()
        }
        return MigrationResult(
            movedEntries = moved,
            failedEntries = failed,
            stateMerged = stateMerged,
        )
    }

    private fun moveEntry(src: File, dst: File, allowCopy: Boolean): Outcome {
        if (!src.exists()) return Outcome.MERGED
        if (!dst.exists()) {
            if (src.renameTo(dst)) return Outcome.MOVED
            if (!allowCopy) return Outcome.FAILED
            if (!copyAtomically(src, dst)) return Outcome.FAILED
            val removed = if (src.isDirectory) src.deleteRecursively() else src.delete()
            return if (removed) Outcome.MOVED else Outcome.FAILED
        }
        if (src.isDirectory && dst.isDirectory) {
            var failedAny = false
            for (child in src.listFiles().orEmpty()) {
                when (moveEntry(child, File(dst, child.name), allowCopy)) {
                    Outcome.MOVED, Outcome.MERGED -> Unit
                    Outcome.FAILED -> failedAny = true
                }
            }
            if (failedAny) return Outcome.FAILED
            if (src.list().isNullOrEmpty()) src.delete()
            return Outcome.MERGED
        }
        if (src.isFile && dst.isFile) {
            // The target copy is authoritative (it may be a newer sync);
            // remove the duplicate from legacy so migration can settle.
            return if (src.delete()) Outcome.MERGED else Outcome.FAILED
        }
        // Directory/file type collision: keep the source for a retry/cleanup
        // and report the failure instead of silently losing data.
        return Outcome.FAILED
    }

    /** Copy [src] next to [dst], then rename it into place atomically. */
    private fun copyAtomically(src: File, dst: File): Boolean {
        val parent = dst.parentFile ?: return false
        if (!parent.isDirectory && !parent.mkdirs()) return false
        val temp = File(parent, ".${dst.name}.migrating")
        temp.deleteRecursively()
        if (!copyRecursively(src, temp)) {
            temp.deleteRecursively()
            return false
        }
        val moved = replace(temp, dst)
        if (!moved) temp.deleteRecursively()
        return moved
    }

    private fun copyFileAtomically(src: File, dst: File): Boolean {
        val parent = dst.parentFile ?: return false
        if (!parent.isDirectory && !parent.mkdirs()) return false
        val temp = File(parent, ".${dst.name}.migrating")
        temp.deleteRecursively()
        val copied = copyFile(src, temp)
        if (!copied) {
            temp.delete()
            return false
        }
        val moved = replace(temp, dst)
        if (!moved) temp.delete()
        return moved
    }

    private fun replace(src: File, dst: File): Boolean =
        runCatching {
            Files.move(
                src.toPath(),
                dst.toPath(),
                StandardCopyOption.REPLACE_EXISTING,
                StandardCopyOption.ATOMIC_MOVE,
            )
        }.recoverCatching {
            Files.move(src.toPath(), dst.toPath(), StandardCopyOption.REPLACE_EXISTING)
        }.isSuccess

    private fun copyRecursively(src: File, dst: File): Boolean {
        if (src.isDirectory) {
            if (!dst.isDirectory && !dst.mkdirs()) return false
            return src.listFiles().orEmpty().all { child ->
                copyRecursively(child, File(dst, child.name))
            }
        }
        return copyFile(src, dst)
    }

    private fun copyFile(src: File, dst: File): Boolean = runCatching {
        val parent = dst.parentFile
        if (parent != null && !parent.isDirectory && !parent.mkdirs()) error("mkdir failed")
        src.inputStream().use { input ->
            dst.outputStream().use { output ->
                val buffer = ByteArray(256 * 1024)
                while (true) {
                    val read = input.read(buffer)
                    if (read < 0) break
                    output.write(buffer, 0, read)
                }
            }
        }
        if (dst.length() != src.length()) error("copied length mismatch")
        true
    }.getOrElse { err ->
        dst.delete()
        false
    }

    private fun readJson(file: File): JSONObject? {
        if (!file.isFile) return null
        return runCatching { JSONObject(file.readText(Charsets.UTF_8)) }.getOrNull()
    }

    private fun writeState(path: File, json: JSONObject): Boolean {
        val parent = path.parentFile ?: return false
        if (!parent.isDirectory && !parent.mkdirs()) return false
        val tmp = File(parent, STATE_TMP)
        return runCatching {
            tmp.writeText(json.toString(2), Charsets.UTF_8)
            replace(tmp, path)
        }.getOrElse {
            tmp.delete()
            false
        }
    }

    /**
     * Merge `state.json` objects from primary (public) and legacy (private)
     * stores, validating against GGUF files already present in [targetDir].
     */
    internal fun mergeState(
        primary: JSONObject?,
        legacy: JSONObject?,
        targetDir: File,
    ): JSONObject {
        val models = JSONObject()
        val ids = LinkedHashSet<String>()
        fun collectIds(source: JSONObject?) {
            val obj = source?.optJSONObject("models") ?: return
            val keys = obj.keys()
            while (keys.hasNext()) ids.add(keys.next())
        }
        collectIds(primary)
        collectIds(legacy)

        for (id in ids) {
            val p = primary?.optJSONObject("models")?.optJSONObject(id)
            val l = legacy?.optJSONObject("models")?.optJSONObject(id)
            val record = chooseRecord(p, l, targetDir) ?: continue
            models.put(id, record)
        }

        val active = chooseActive(primary, models, targetDir)
            ?: chooseActive(legacy, models, targetDir)
        return JSONObject().apply {
            put("models", models)
            if (active != null) put("active_model", active) else put("active_model", JSONObject.NULL)
        }
    }

    private fun chooseRecord(
        primary: JSONObject?,
        legacy: JSONObject?,
        targetDir: File,
    ): JSONObject? {
        val p = primary?.let { JSONObject(it.toString()) }
        val l = legacy?.let { JSONObject(it.toString()) }
        val pValid = p != null && isPresentOnDisk(p, targetDir)
        val lValid = l != null && isPresentOnDisk(l, targetDir)
        val chosen = when {
            pValid && lValid -> if (lastUsed(l!!) > lastUsed(p!!)) l else p
            pValid -> p
            lValid -> l
            p == null -> l
            l == null -> p
            else -> if (lastUsed(l) > lastUsed(p)) l else p
        } ?: return null
        val state = chosen.optString("state")
        if (state == PRESENT && !isPresentOnDisk(chosen, targetDir)) {
            // The record claims a complete model but the target copy is
            // missing or the wrong size: do not let the UI show it installed.
            chosen.put("state", FAILED)
            chosen.put("sha256_verified", false)
        } else if (state == SYNCING) {
            // A crashed process left this record; ModelStore::open makes the
            // same transition, keep the UI consistent before Rust opens it.
            chosen.put("state", FAILED)
            chosen.put("sha256_verified", false)
        }
        return chosen
    }

    private fun chooseActive(
        source: JSONObject?,
        models: JSONObject,
        targetDir: File,
    ): String? {
        val active = source?.optString("active_model").orEmpty()
        if (active.isEmpty()) return null
        val record = models.optJSONObject(active) ?: return null
        return active.takeIf {
            record.optString("state") == PRESENT && isPresentOnDisk(record, targetDir)
        }
    }

    private fun lastUsed(record: JSONObject?): Long = record?.optLong("last_used") ?: 0L

    /** True when a `present` record has a GGUF of its recorded size on disk. */
    internal fun isPresentOnDisk(record: JSONObject, targetDir: File): Boolean {
        if (record.optString("state") != PRESENT) return false
        val id = record.optString("id").ifEmpty { return false }
        val size = record.optLong("size_bytes")
        if (size <= 0L) return false
        val files = File(targetDir, id).listFiles().orEmpty()
        return files.any { file ->
            file.isFile &&
                file.name.endsWith(".gguf", ignoreCase = true) &&
                file.length() == size
        }
    }
}
