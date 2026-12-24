package dev.bicycle.app.state

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class RepoCatalogTest {
    @Test
    fun derivesRouterHttpModelsUrlFromWorkerEndpoint() {
        assertEquals(
            "http://192.168.1.105:8443/models",
            RepoCatalog.deriveRouterModelsUrl("http://192.168.1.105:8444"),
        )
        assertEquals(
            "http://192.168.1.105:8443/models",
            RepoCatalog.deriveRouterModelsUrl("https://192.168.1.105:8444/"),
        )
        assertEquals(
            listOf("http://10.0.0.2:8999/models", "http://10.0.0.2:9000/models", "http://10.0.0.2:8443/models"),
            RepoCatalog.deriveRouterModelsCandidates("10.0.0.2:9000"),
        )
        assertEquals("", RepoCatalog.deriveRouterModelsUrl(""))
    }

    @Test
    fun parsesWrappedAndArrayRepositoryJson() {
        val wrapped = """
            {
              "schema_version": 1,
              "models": [
                {
                  "id": "phi-4-mini-instruct-q4_k_m",
                  "display_name": "Phi-4 Mini Instruct (Q4_K_M)",
                  "family": "phi4",
                  "logo": "phi",
                  "params_b": 3.8,
                  "quant": "Q4_K_M",
                  "file": "microsoft_Phi-4-mini-instruct-Q4_K_M.gguf",
                  "size_bytes": 2491874688,
                  "n_ctx_max": 131072,
                  "n_ctx_default": 8192,
                  "min_ram_mb": 4096,
                  "license": "mit",
                  "downloaded": true,
                  "sources": [
                    {"kind": "hf", "url": "https://hf-mirror.com/m.gguf", "priority": 1},
                    {"kind": "hf", "url": "https://huggingface.co/m.gguf", "priority": 0},
                    {"kind": "hf", "url": "https://modelscope.cn/m.gguf", "priority": 2}
                  ]
                },
                {
                  "id": "bge-m3-q4_k_m",
                  "display_name": "BGE-M3 (Q4_K_M)",
                  "family": "bge",
                  "params_b": 0.567,
                  "quant": "Q4_K_M",
                  "size_bytes": 437778496,
                  "n_ctx_max": 8192
                }
              ]
            }
        """.trimIndent()

        val parsed = RepoCatalog.parseCatalogJson(wrapped)
        assertEquals(2, parsed.size)

        val phi = parsed[0]
        assertEquals("Phi-4 Mini Instruct", phi.displayName)
        assertEquals("3.8B", phi.formattedParams)
        assertEquals("128K", phi.formattedCtxMax)
        assertTrue(phi.downloadedOnPc)
        assertFalse(phi.isEmbedding)
        // Sorted by priority ascending
        assertEquals(0, phi.sources[0].priority)
        assertEquals("HuggingFace", phi.sources[0].providerBadge())
        assertEquals("HF 镜像", phi.sources[1].providerBadge())
        assertEquals("ModelScope", phi.sources[2].providerBadge())

        val bge = parsed[1]
        assertTrue(bge.isEmbedding)
        assertEquals("567M", bge.formattedParams)
        assertEquals("8K", bge.formattedCtxMax)

        // Plain JSON array format is also supported
        val arrayJson = """[{"id":"qwen2.5-3b-instruct-q4_k_m","params_b":3.0,"n_ctx_max":32768}]"""
        val arrayParsed = RepoCatalog.parseCatalogJson(arrayJson)
        assertEquals(1, arrayParsed.size)
        assertEquals("3B", arrayParsed[0].formattedParams)
        assertEquals("32K", arrayParsed[0].formattedCtxMax)
    }

    @Test
    fun explicitModelTypeOverridesHeuristic() {
        val json = """
            [
              {"id": "my-custom-encoder", "family": "custom", "model_type": "embedding"},
              {"id": "bge-named-chat", "family": "bge", "model_type": "chat"},
              {"id": "legacy-bge-model", "family": "bge"}
            ]
        """.trimIndent()
        val parsed = RepoCatalog.parseCatalogJson(json)
        assertTrue(parsed[0].isEmbedding)
        assertFalse(parsed[1].isEmbedding)
        // No model_type: legacy heuristic still applies.
        assertTrue(parsed[2].isEmbedding)
    }

    @Test
    fun routerLanSourceComesFirst() {
        val entry = RepoCatalogEntry(
            id = "m1",
            displayName = "M1",
            file = "m1.gguf",
            downloadPath = "/models/m1/m1.gguf",
            sources = listOf(ModelSourceInfo("hf", "https://huggingface.co/m1.gguf", 0)),
        )
        val sources = RepoCatalog.sourcesWithRouter(entry, "http://192.168.1.5:8443/")
        assertEquals(2, sources.size)
        assertEquals("lan", sources.first().kind)
        assertEquals(-1, sources.first().priority)
        assertEquals("http://192.168.1.5:8443/models/m1/m1.gguf", sources.first().url)
        assertEquals("局域网", sources.first().providerBadge())

        // Without download_path the file name still builds the PC path.
        val noPath = RepoCatalog.sourcesWithRouter(entry.copy(downloadPath = ""), "http://pc:8443")
        assertEquals("http://pc:8443/models/m1/m1.gguf", noPath.first().url)

        // No known router address: only the manifest mirrors remain.
        assertEquals(1, RepoCatalog.sourcesWithRouter(entry, "").size)
        assertEquals(
            "http://192.168.1.5:8443",
            RepoCatalog.deriveRouterHttpBase("http://192.168.1.5:8444"),
        )
    }
}
