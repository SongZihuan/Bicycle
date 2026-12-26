package dev.bicycle.app

import org.json.JSONObject
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import java.io.File

class ModelStorageMigrationTest {
    private lateinit var root: File
    private lateinit var legacy: File
    private lateinit var target: File

    @Before
    fun setUp() {
        root = File(System.getProperty("java.io.tmpdir"), "bicycle-migration-${System.nanoTime()}")
        legacy = File(root, "legacy")
        target = File(root, "public")
        legacy.mkdirs()
        target.mkdirs()
    }

    @After
    fun tearDown() {
        root.deleteRecursively()
    }

    private fun writeModel(dir: File, id: String, bytes: Int, content: Byte = 1) {
        val modelDir = File(dir, id)
        modelDir.mkdirs()
        File(modelDir, "model.gguf").writeBytes(ByteArray(bytes) { content })
        if (bytes > 0) File(modelDir, ".verified").writeText("a".repeat(64))
    }

    private fun writeState(dir: File, json: JSONObject) {
        File(dir, "state.json").writeText(json.toString(2))
    }

    private fun record(
        id: String,
        size: Long,
        state: String = "present",
        lastUsed: Long = 0L,
    ): JSONObject = JSONObject()
        .put("id", id)
        .put("size_bytes", size)
        .put("state", state)
        .put("last_used", lastUsed)
        .put("sha256_verified", state == "present")

    private fun state(vararg records: JSONObject, active: String? = null): JSONObject =
        JSONObject().apply {
            put("models", JSONObject().apply {
                for (record in records) put(record.getString("id"), record)
            })
            put("active_model", active ?: JSONObject.NULL)
        }

    private fun readState(dir: File): JSONObject =
        JSONObject(File(dir, "state.json").readText())

    @Test
    fun movesModelsAndMergesStateFromBothDirs() {
        writeModel(legacy, "model-a", 4)
        writeState(
            legacy,
            state(record("model-a", 4, lastUsed = 10), active = "model-a"),
        )
        writeModel(target, "model-b", 6)
        writeState(
            target,
            state(record("model-b", 6, lastUsed = 20), active = "model-b"),
        )

        val result = ModelStorageMigration.migrate(legacy, target, allowCopy = false)

        assertTrue(result.ok)
        assertEquals(1, result.movedEntries)
        assertTrue(result.stateMerged)
        assertFalse("legacy dir should be removed", File(legacy, "model-a").exists())
        assertTrue(File(target, "model-a/model.gguf").isFile)
        assertTrue(File(target, "model-b/model.gguf").isFile)
        val merged = readState(target)
        val models = merged.getJSONObject("models")
        assertEquals(2, models.length())
        assertEquals("present", models.getJSONObject("model-a").getString("state"))
        assertEquals("present", models.getJSONObject("model-b").getString("state"))
        assertEquals("model-b", merged.getString("active_model"))
    }

    @Test
    fun prefersValidPresentRecordRegardlessOfLastUsedAndDemotesMissingFiles() {
        writeModel(legacy, "model-c", 8)
        writeState(
            legacy,
            state(
                record("model-a", 4, lastUsed = 10),
                record("model-c", 8, lastUsed = 1),
                record("ghost", 12, lastUsed = 5),
                active = "ghost",
            ),
        )
        writeModel(target, "model-a", 4)
        writeState(
            target,
            state(
                record("model-a", 4, lastUsed = 99),
                record("model-c", 8, state = "failed", lastUsed = 100),
            ),
        )

        val result = ModelStorageMigration.migrate(legacy, target, allowCopy = false)
        assertTrue(result.ok)
        val merged = readState(target)
        val models = merged.getJSONObject("models")
        // Existing valid present target record wins over legacy's older one.
        assertEquals(99L, models.getJSONObject("model-a").getLong("last_used"))
        // Legacy present record with its file moved here wins over failed target record.
        assertEquals("present", models.getJSONObject("model-c").getString("state"))
        // Record whose file never landed in target must not look installed.
        assertEquals("failed", models.getJSONObject("ghost").getString("state"))
        assertFalse(models.getJSONObject("ghost").getBoolean("sha256_verified"))
        assertTrue(merged.isNull("active_model"))
    }

    @Test
    fun existingTargetFilesWinAndDuplicatesAreRemoved() {
        writeModel(legacy, "model-a", 4, content = 2)
        File(legacy, "model-a/old.txt").writeText("old")
        writeModel(target, "model-a", 4, content = 7)
        writeState(legacy, state(record("model-a", 4)))
        writeState(target, state(record("model-a", 4)))

        val result = ModelStorageMigration.migrate(legacy, target, allowCopy = false)

        assertTrue(result.ok)
        assertEquals(7.toByte(), File(target, "model-a/model.gguf").readBytes().first())
        assertTrue(File(target, "model-a/old.txt").isFile)
        assertFalse(File(legacy, "model-a/model.gguf").exists())
        assertFalse("legacy dir cleaned", legacy.exists())
    }

    @Test
    fun mergesLegacyStateForModelsAnEarlierMigrationAlreadyMoved() {
        // Older migrateLegacy() moved the model folder but skipped the legacy
        // state.json because the target state.json existed. The new migration
        // must merge that leftover metadata even with no folder left to move.
        writeModel(target, "model-a", 4)
        writeModel(target, "model-b", 6)
        writeState(target, state(record("model-a", 4, lastUsed = 10)))
        writeState(
            legacy,
            state(
                record("model-b", 6, lastUsed = 20),
                active = "model-b",
            ),
        )

        val result = ModelStorageMigration.migrate(legacy, target, allowCopy = false)

        assertTrue(result.ok)
        assertEquals(0, result.movedEntries)
        assertTrue(result.stateMerged)
        val merged = readState(target)
        val models = merged.getJSONObject("models")
        assertEquals(2, models.length())
        assertEquals("present", models.getJSONObject("model-b").getString("state"))
        assertEquals("model-b", merged.getString("active_model"))
        assertFalse(File(legacy, "state.json").exists())
    }

    @Test
    fun migrationIsIdempotent() {
        writeModel(legacy, "model-a", 4)
        writeState(legacy, state(record("model-a", 4)))
        val first = ModelStorageMigration.migrate(legacy, target, allowCopy = false)
        assertTrue(first.ok)
        assertEquals(1, first.movedEntries)

        val second = ModelStorageMigration.migrate(legacy, target, allowCopy = false)
        assertTrue(second.ok)
        assertEquals(0, second.movedEntries)
        assertFalse(second.stateMerged)
    }

    @Test
    fun corruptLegacyStateIsPreservedForRustRecoveryWhenTargetHasNone() {
        writeModel(legacy, "model-a", 4)
        File(legacy, "state.json").writeText("{not valid json")

        val result = ModelStorageMigration.migrate(legacy, target, allowCopy = false)

        assertTrue(result.ok)
        assertTrue(result.stateMerged)
        assertNotNull(File(target, "state.json").readText().takeIf { it.startsWith("{not") })
        assertFalse(File(legacy, "state.json").exists())
        assertTrue(File(target, "model-a/model.gguf").isFile)
    }

    @Test
    fun nonPresentRecordsAreNotAdvertisedAsInstalled() {
        writeState(
            legacy,
            state(
                record("half", 10, state = "syncing", lastUsed = 30),
                record("old", 10, state = "failed", lastUsed = 5),
            ),
        )

        val result = ModelStorageMigration.migrate(legacy, target, allowCopy = false)

        assertTrue(result.ok)
        val models = readState(target).getJSONObject("models")
        assertEquals("failed", models.getJSONObject("half").getString("state"))
        assertEquals("failed", models.getJSONObject("old").getString("state"))
    }
}
