package dev.bicycle.app.ui

import dev.bicycle.app.state.LocalModel
import dev.bicycle.app.state.RepoCatalogEntry
import dev.bicycle.app.ui.screens.LocalModelOrder
import dev.bicycle.app.ui.screens.LocalModelScope
import dev.bicycle.app.ui.screens.RepoFilter
import dev.bicycle.app.ui.screens.visibleLocalModels
import dev.bicycle.app.ui.screens.visibleRepoEntries
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ModelPagesFilterTest {
    private val localModels = listOf(
        LocalModel(id = "qwen2.5-1.5b-q4_k_m", sizeBytes = 1_000, state = "present", lastUsed = 10, verified = true),
        LocalModel(id = "llama-3.2-3b-q4_k_m", sizeBytes = 3_000, state = "present", lastUsed = 50, verified = true),
        LocalModel(id = "old-model-failed", sizeBytes = 200, state = "failed", lastUsed = 5, verified = false),
    )

    @Test
    fun localScopeSeparatesInstalledAndUnreadyRecords() {
        val installed = visibleLocalModels(
            localModels, emptyMap(), activeModel = "", defaultModel = "",
            query = "", scope = LocalModelScope.Installed, order = LocalModelOrder.Recent,
        )
        assertEquals(listOf("llama-3.2-3b-q4_k_m", "qwen2.5-1.5b-q4_k_m"), installed.map { it.id })

        val unready = visibleLocalModels(
            localModels, emptyMap(), activeModel = "", defaultModel = "",
            query = "", scope = LocalModelScope.Unready, order = LocalModelOrder.Recent,
        )
        assertEquals(listOf("old-model-failed"), unready.map { it.id })
    }

    @Test
    fun localRecentSortPutsActiveThenDefaultThenLastUsed() {
        val sorted = visibleLocalModels(
            localModels, emptyMap(),
            activeModel = "qwen2.5-1.5b-q4_k_m",
            defaultModel = "old-model-failed",
            query = "",
            scope = LocalModelScope.All,
            order = LocalModelOrder.Recent,
        )
        assertEquals(
            listOf("qwen2.5-1.5b-q4_k_m", "old-model-failed", "llama-3.2-3b-q4_k_m"),
            sorted.map { it.id },
        )
    }

    @Test
    fun localSearchMatchesQuantAndProfileName() {
        val byQuant = visibleLocalModels(
            localModels, emptyMap(), activeModel = "", defaultModel = "",
            query = "Q4_K_M", scope = LocalModelScope.All, order = LocalModelOrder.Size,
        )
        assertEquals(2, byQuant.size)
        assertEquals("llama-3.2-3b-q4_k_m", byQuant.first().id)
    }

    @Test
    fun repositoryFiltersSeparatePurposeFromPhoneInstallation() {
        val repo = listOf(
            RepoCatalogEntry(id = "chat-small", displayName = "Small Chat", minRamMb = 1_024, downloadedOnPc = true),
            RepoCatalogEntry(id = "bge-embed", displayName = "BGE Embedding", minRamMb = 512),
            RepoCatalogEntry(id = "huge-chat", displayName = "Huge Chat", minRamMb = 16_384, installedOnPhone = true),
        )

        val embedding = visibleRepoEntries(repo, "", RepoFilter.Embedding, phoneRamMb = 8_192)
        assertEquals(listOf("bge-embed"), embedding.map { it.id })

        val runnable = visibleRepoEntries(repo, "", RepoFilter.Runnable, phoneRamMb = 8_192)
        assertEquals(listOf("chat-small", "bge-embed"), runnable.map { it.id })

        val pcReady = visibleRepoEntries(repo, "", RepoFilter.PcReady, phoneRamMb = 8_192)
        assertEquals(listOf("chat-small"), pcReady.map { it.id })

        // Installed models still appear in the full catalog (with status badge),
        // but the repo filter set no longer offers an "installed on phone" tab.
        assertTrue(visibleRepoEntries(repo, "", RepoFilter.All, phoneRamMb = 8_192).any { it.installedOnPhone })
        assertFalse(RepoFilter.entries.any { it.name == "Installed" })
        assertEquals("huge-chat", visibleRepoEntries(repo, "Huge", RepoFilter.All, phoneRamMb = 8_192).single().id)
    }
}
