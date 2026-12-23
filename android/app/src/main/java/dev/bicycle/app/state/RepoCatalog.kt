package dev.bicycle.app.state

import android.content.Context
import dev.bicycle.app.core.UiPrefs
import dev.bicycle.app.pairing.PairingStore
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL
import java.util.Locale

/**
 * Rich model entry returned by the PC router's repository API (`GET /models`
 * JSON endpoint and/or `RepoModels` over the worker gRPC session), merged with
 * local installation status on this phone.
 *
 * No static model catalog is embedded in the APK: the PC router is the single
 * source of truth.
 */
data class RepoCatalogEntry(
    val id: String,
    val displayName: String,
    val family: String = "",
    val logo: String = "",
    val paramsB: Double = 0.0,
    val quant: String = "",
    val file: String = "",
    val sizeBytes: Long = 0L,
    val sha256: String = "",
    val nCtxMax: Int = 0,
    val nCtxDefault: Int = 0,
    val chatTemplate: String = "",
    val minRamMb: Long = 0L,
    val minFreeDiskMb: Long = 0L,
    val license: String = "",
    val downloadedOnPc: Boolean = false,
    val installedOnPhone: Boolean = false,
    val pcDownloadState: String = "",
    val pcDownloadError: String = "",
    val pcReceivedBytes: Long = 0L,
    val downloadPath: String = "",
    val logoPath: String = "",
    val sources: List<ModelSourceInfo> = emptyList(),
    val rawJson: String = "",
    /** Catalog `model_type` ("chat" / "embedding"); empty for legacy routers. */
    val modelType: String = "",
) {
    /** Whether this entry is a text-embedding model rather than a chat LLM. */
    val isEmbedding: Boolean
        get() = if (modelType.isNotBlank()) {
            modelType.equals("embedding", ignoreCase = true)
        } else {
            // Fallback for older PCs whose manifest has no model_type.
            val text = "$id $family $displayName".lowercase()
            text.contains("embed") ||
                text.contains("bge") ||
                text.contains("minilm")
        }

    /** Human-readable parameter count, e.g. "7.6B", "1.5B", "303M". */
    val formattedParams: String
        get() = when {
            paramsB <= 0.0 -> ""
            paramsB >= 1.0 -> {
                val oneDec = String.format(Locale.US, "%.1f", paramsB)
                if (oneDec.endsWith(".0")) "${oneDec.dropLast(2)}B" else "${oneDec}B"
            }
            else -> "${(paramsB * 1000.0).toInt().coerceAtLeast(1)}M"
        }

    /** Compact context window label, e.g. "128K", "32K", "512". */
    val formattedCtxMax: String
        get() = when {
            nCtxMax <= 0 -> ""
            nCtxMax >= 1024 && nCtxMax % 1024 == 0 -> "${nCtxMax / 1024}K"
            nCtxMax >= 1000 -> "${nCtxMax / 1000}K"
            else -> nCtxMax.toString()
        }
}

enum class RepoSourceOrigin(val label: String) {
    Unpaired("未连接路由"),
    RouterHttp("路由端 API (/models)"),
    CustomHttp("自定义路由 API"),
    RouterSession("路由端会话流"),
    RouterCache("路由端离线缓存"),
}

data class RepoCatalogSnapshot(
    val entries: List<RepoCatalogEntry> = emptyList(),
    val origin: RepoSourceOrigin = RepoSourceOrigin.Unpaired,
    val sourceUrl: String = "",
    val rawJson: String = "",
    val error: String = "",
    val fetchedAtMs: Long = 0L,
)

/** Distinguishes HuggingFace vs HF Mirror vs ModelScope for display badges. */
fun ModelSourceInfo.providerBadge(): String {
    val lower = url.lowercase()
    return when {
        kind == "lan" -> "局域网"
        kind == "local" -> "PC 本地"
        lower.contains("hf-mirror.com") -> "HF 镜像"
        lower.contains("modelscope.cn") -> "ModelScope"
        lower.contains("huggingface.co") -> "HuggingFace"
        else -> label
    }
}

/**
 * Client for the PC router's `GET /models` JSON API (authenticated with the
 * paired `deviceToken`) and merger for live gRPC `RepoSnapshot` updates.
 */
object RepoCatalog {
    private const val CACHE_FILE = "router_repo_cache.json"
    private const val DEFAULT_HTTP_PORT = 8443
    private const val DEFAULT_WORKER_PORT = 8444

    /**
     * Derives candidate router HTTP `/models` URLs from the stored worker
     * gRPC endpoint (e.g. `http://192.168.1.105:8444` -> `http://192.168.1.105:8443/models`).
     */
    fun deriveRouterModelsUrl(workerEndpoint: String): String =
        deriveRouterModelsCandidates(workerEndpoint).firstOrNull().orEmpty()

    /** Router HTTP base URL (no trailing slash) for the file server. */
    fun deriveRouterHttpBase(workerEndpoint: String): String =
        deriveRouterModelsUrl(workerEndpoint).removeSuffix("/models").trimEnd('/')

    /**
     * Manifest sources with the PC's own LAN file server first.
     *
     * When the GGUF is already in the PC repository, a phone sync downloads it
     * from `http://<pc>:8443/models/<id>/<file>` (the router file service)
     * instead of the internet mirrors; the UI should show that local source
     * next to HuggingFace / ModelScope.
     */
    fun sourcesWithRouter(
        entry: RepoCatalogEntry,
        routerHttpBase: String,
    ): List<ModelSourceInfo> {
        val base = routerHttpBase.trimEnd('/')
        val path = entry.downloadPath.ifEmpty {
            if (entry.file.isNotEmpty()) "/models/${entry.id}/${entry.file}" else ""
        }
        val lan = if (base.isNotEmpty() && path.isNotEmpty()) {
            listOf(ModelSourceInfo(kind = "lan", url = "$base$path", priority = -1))
        } else {
            emptyList()
        }
        return lan + entry.sources
    }

    fun deriveRouterModelsCandidates(workerEndpoint: String): List<String> {
        val trimmed = workerEndpoint.trim().trimEnd('/')
        if (trimmed.isEmpty()) return emptyList()
        val normalized = if (trimmed.contains("://")) trimmed else "http://$trimmed"
        return runCatching {
            val uri = URI(normalized)
            val host = uri.host ?: return emptyList()
            val formattedHost = if (host.contains(':') && !host.startsWith("[")) "[$host]" else host
            val ports = buildList {
                when {
                    uri.port == DEFAULT_WORKER_PORT -> add(DEFAULT_HTTP_PORT)
                    uri.port > 1 -> {
                        // Custom worker_port normally sits 1 above HTTP port;
                        // also try the port itself and default 8443.
                        add(uri.port - 1)
                        add(uri.port)
                        if (DEFAULT_HTTP_PORT !in this) add(DEFAULT_HTTP_PORT)
                    }
                    else -> add(DEFAULT_HTTP_PORT)
                }
            }
            ports.distinct().map { port -> "http://$formattedHost:$port/models" }
        }.getOrDefault(emptyList())
    }

    /** Clears the cached router JSON (called when pairing is cleared). */
    fun clearCache(context: Context) {
        runCatching { File(context.filesDir, CACHE_FILE).delete() }
    }

    /**
     * Parses the JSON payload returned by the PC router's `GET /models` API
     * (`{"models": [...]}` or `[...]`).
     */
    fun parseCatalogJson(jsonText: String): List<RepoCatalogEntry> {
        val trimmed = jsonText.trim()
        if (trimmed.isEmpty()) return emptyList()
        val array = when {
            trimmed.startsWith("[") -> JSONArray(trimmed)
            trimmed.startsWith("{") -> {
                val root = JSONObject(trimmed)
                root.optJSONArray("models") ?: JSONArray()
            }
            else -> throw IllegalArgumentException("无效的仓库 JSON 格式")
        }

        return buildList {
            for (i in 0 until array.length()) {
                val obj = array.optJSONObject(i) ?: continue
                val id = obj.optString("id").trim()
                if (id.isEmpty()) continue
                val profile = profileOf(id)

                val sourcesJson = obj.optJSONArray("sources")
                    ?: obj.optJSONArray("remote_sources")
                    ?: JSONArray()
                val sources = buildList {
                    for (sIdx in 0 until sourcesJson.length()) {
                        val sObj = sourcesJson.optJSONObject(sIdx) ?: continue
                        val url = sObj.optString("url").trim()
                        if (url.isEmpty()) continue
                        add(
                            ModelSourceInfo(
                                kind = sObj.optString("kind").ifEmpty { "hf" },
                                url = url,
                                priority = sObj.optInt("priority", sIdx),
                            ),
                        )
                    }
                }.sortedBy { it.priority }

                val rawDisplayName = obj.optString("display_name").trim()
                val quant = obj.optString("quant").trim().ifEmpty { profile.quant }
                val cleanTitle = rawDisplayName
                    .removeSuffix("($quant)")
                    .trim()
                    .ifEmpty { profile.displayName }

                add(
                    RepoCatalogEntry(
                        id = id,
                        displayName = cleanTitle,
                        family = obj.optString("family").trim(),
                        logo = obj.optString("logo").trim(),
                        paramsB = obj.optDouble("params_b", 0.0).let { if (it.isNaN()) 0.0 else it },
                        quant = quant,
                        file = obj.optString("file").trim(),
                        sizeBytes = obj.optLong("size_bytes", 0L),
                        sha256 = obj.optString("sha256").trim(),
                        nCtxMax = obj.optInt("n_ctx_max", 0),
                        nCtxDefault = obj.optInt("n_ctx_default", 0),
                        chatTemplate = obj.optString("chat_template").trim(),
                        minRamMb = obj.optLong("min_ram_mb", 0L),
                        minFreeDiskMb = obj.optLong("min_free_disk_mb", 0L),
                        license = obj.optString("license").trim(),
                        downloadedOnPc = obj.optBoolean("downloaded", false),
                        installedOnPhone = obj.optBoolean("installed", false),
                        pcDownloadState = obj.optString("download_state").trim(),
                        pcDownloadError = obj.optString("download_error").trim(),
                        pcReceivedBytes = obj.optLong("pc_received_bytes", 0L),
                        downloadPath = obj.optString("download_path").trim(),
                        logoPath = obj.optString("logo_path").trim(),
                        sources = sources,
                        rawJson = runCatching { obj.toString(2) }.getOrElse { obj.toString() },
                        modelType = obj.optString("model_type").trim(),
                    ),
                )
            }
        }
    }

    /** Metadata previously fetched from the paired router, used to enrich local model cards. */
    fun loadCachedMetadataMap(context: Context): Map<String, RepoCatalogEntry> {
        val cacheFile = File(context.filesDir, CACHE_FILE)
        val cachedText = runCatching {
            if (cacheFile.isFile) cacheFile.readText() else ""
        }.getOrDefault("")
        if (cachedText.isBlank()) return emptyMap()
        return runCatching { parseCatalogJson(cachedText) }
            .getOrDefault(emptyList())
            .associateBy { it.id }
    }

    /**
     * Fetches the repository JSON from the PC router's `GET /models` API
     * (using the paired device token), merging live gRPC `RepoSnapshot` and
     * local phone disk status.
     */
    fun load(
        context: Context,
        liveRepo: RepoSnapshot? = null,
        localModels: ModelSnapshot = ModelCatalog.load(context),
    ): RepoCatalogSnapshot {
        val uiPrefs = UiPrefs(context)
        val store = PairingStore(context)
        val customUrl = uiPrefs.repoJsonUrl
        val candidateUrls = if (customUrl.isNotEmpty()) {
            listOf(customUrl)
        } else {
            deriveRouterModelsCandidates(store.endpoint)
        }

        // Not paired and no custom router API URL configured: do not fabricate data.
        if (candidateUrls.isEmpty() && (liveRepo == null || liveRepo.models.isEmpty())) {
            return RepoCatalogSnapshot(
                entries = emptyList(),
                origin = RepoSourceOrigin.Unpaired,
            )
        }

        val token = store.deviceToken.ifEmpty { store.pairingSecret }
        var lastHttpError = ""
        val attemptedUrl = candidateUrls.firstOrNull().orEmpty()

        for (url in candidateUrls) {
            val fetched = fetchJson(url = url, bearerToken = token)
            if (fetched.isSuccess) {
                val body = fetched.getOrThrow()
                val parsed = runCatching { parseCatalogJson(body) }
                if (parsed.isSuccess) {
                    val list = parsed.getOrThrow()
                    saveCache(context, body)
                    return RepoCatalogSnapshot(
                        entries = mergeLiveState(list, liveRepo, localModels),
                        origin = if (customUrl.isNotEmpty()) {
                            RepoSourceOrigin.CustomHttp
                        } else {
                            RepoSourceOrigin.RouterHttp
                        },
                        sourceUrl = url,
                        rawJson = prettyJson(body),
                        fetchedAtMs = System.currentTimeMillis(),
                    )
                } else {
                    lastHttpError = "路由端 JSON 解析失败：${parsed.exceptionOrNull()?.message}"
                }
            } else {
                lastHttpError = fetched.exceptionOrNull()?.message ?: "无法请求路由端 /models 接口"
            }
        }

        val cachedSpecs = loadCachedMetadataMap(context)

        // Fallback 1: PC router pushed `RepoModels` over the active gRPC worker session
        if (liveRepo != null && liveRepo.models.isNotEmpty()) {
            val fromSession = liveRepo.models.map { info ->
                val spec = cachedSpecs[info.id]
                val cleanTitle = info.displayName
                    .removeSuffix("(${info.quant})")
                    .trim()
                    .ifEmpty { spec?.displayName ?: profileOf(info.id).displayName }
                RepoCatalogEntry(
                    id = info.id,
                    displayName = cleanTitle,
                    family = spec?.family.orEmpty(),
                    logo = spec?.logo.orEmpty(),
                    paramsB = spec?.paramsB ?: 0.0,
                    quant = info.quant.ifEmpty { spec?.quant.orEmpty() },
                    file = info.file.ifEmpty { spec?.file.orEmpty() },
                    sizeBytes = if (info.sizeBytes > 0) info.sizeBytes else (spec?.sizeBytes ?: 0L),
                    sha256 = info.sha256.ifEmpty { spec?.sha256.orEmpty() },
                    nCtxMax = if (info.nCtxMax > 0) info.nCtxMax else (spec?.nCtxMax ?: 0),
                    nCtxDefault = if (info.nCtxDefault > 0) info.nCtxDefault else (spec?.nCtxDefault ?: 0),
                    chatTemplate = spec?.chatTemplate.orEmpty(),
                    minRamMb = spec?.minRamMb ?: 0L,
                    minFreeDiskMb = spec?.minFreeDiskMb ?: 0L,
                    license = spec?.license.orEmpty(),
                    downloadedOnPc = info.downloaded,
                    installedOnPhone = info.installed,
                    pcDownloadState = info.downloadState,
                    pcDownloadError = info.downloadError,
                    pcReceivedBytes = info.pcReceivedBytes,
                    downloadPath = spec?.downloadPath.orEmpty(),
                    logoPath = spec?.logoPath.orEmpty(),
                    sources = info.sources.ifEmpty { spec?.sources.orEmpty() },
                    rawJson = spec?.rawJson ?: buildJsonFromRepoInfo(info),
                    modelType = spec?.modelType.orEmpty(),
                )
            }
            return RepoCatalogSnapshot(
                entries = mergeLiveState(fromSession, liveRepo, localModels),
                origin = RepoSourceOrigin.RouterSession,
                sourceUrl = store.endpoint,
                rawJson = buildArrayJson(fromSession),
                error = liveRepo.error,
                fetchedAtMs = System.currentTimeMillis(),
            )
        }

        // Fallback 2: Last JSON response cached from this paired router while it was online
        val cacheFile = File(context.filesDir, CACHE_FILE)
        if (cacheFile.isFile) {
            val cachedJson = runCatching { cacheFile.readText() }.getOrDefault("")
            val parsed = runCatching { parseCatalogJson(cachedJson) }.getOrDefault(emptyList())
            if (parsed.isNotEmpty()) {
                return RepoCatalogSnapshot(
                    entries = mergeLiveState(parsed, liveRepo, localModels),
                    origin = RepoSourceOrigin.RouterCache,
                    sourceUrl = attemptedUrl,
                    rawJson = prettyJson(cachedJson),
                    error = "路由端当前离线，显示上次从路由端获取的仓库缓存（$lastHttpError）",
                    fetchedAtMs = cacheFile.lastModified(),
                )
            }
        }

        return RepoCatalogSnapshot(
            entries = emptyList(),
            origin = if (store.paired || customUrl.isNotEmpty()) {
                RepoSourceOrigin.RouterHttp
            } else {
                RepoSourceOrigin.Unpaired
            },
            sourceUrl = attemptedUrl,
            error = lastHttpError,
        )
    }

    /** Overlays real-time phone installation & PC gRPC download state onto router JSON entries. */
    fun mergeLiveState(
        entries: List<RepoCatalogEntry>,
        liveRepo: RepoSnapshot?,
        localModels: ModelSnapshot,
    ): List<RepoCatalogEntry> {
        val installedIds = localModels.models.filter { it.installed }.map { it.id }.toSet()
        val liveById = liveRepo?.models?.associateBy { it.id }.orEmpty()
        val merged = entries.map { item ->
            val live = liveById[item.id]
            item.copy(
                downloadedOnPc = live?.downloaded ?: item.downloadedOnPc,
                installedOnPhone = item.id in installedIds || (live?.installed == true),
                pcDownloadState = live?.downloadState?.ifEmpty { item.pcDownloadState } ?: item.pcDownloadState,
                pcDownloadError = live?.downloadError?.ifEmpty { item.pcDownloadError } ?: item.pcDownloadError,
                pcReceivedBytes = if ((live?.pcReceivedBytes ?: 0L) > 0) live!!.pcReceivedBytes else item.pcReceivedBytes,
                file = live?.file?.ifEmpty { item.file } ?: item.file,
                sha256 = live?.sha256?.ifEmpty { item.sha256 } ?: item.sha256,
                sources = if (!live?.sources.isNullOrEmpty()) live!!.sources else item.sources,
            )
        }.toMutableList()

        val existingIds = merged.map { it.id }.toSet()
        liveRepo?.models?.filter { it.id !in existingIds }?.forEach { extra ->
            merged.add(
                RepoCatalogEntry(
                    id = extra.id,
                    displayName = extra.displayName
                        .removeSuffix("(${extra.quant})")
                        .trim()
                        .ifEmpty { profileOf(extra.id).displayName },
                    quant = extra.quant,
                    file = extra.file,
                    sizeBytes = extra.sizeBytes,
                    sha256 = extra.sha256,
                    nCtxMax = extra.nCtxMax,
                    nCtxDefault = extra.nCtxDefault,
                    downloadedOnPc = extra.downloaded,
                    installedOnPhone = extra.id in installedIds || extra.installed,
                    pcDownloadState = extra.downloadState,
                    pcDownloadError = extra.downloadError,
                    pcReceivedBytes = extra.pcReceivedBytes,
                    sources = extra.sources,
                    rawJson = buildJsonFromRepoInfo(extra),
                ),
            )
        }
        return merged
    }

    private fun fetchJson(url: String, bearerToken: String): Result<String> = runCatching {
        val connection = (URL(url).openConnection() as HttpURLConnection).apply {
            requestMethod = "GET"
            connectTimeout = 4_000
            readTimeout = 7_000
            setRequestProperty("Accept", "application/json")
            if (bearerToken.isNotEmpty()) {
                setRequestProperty("Authorization", "Bearer $bearerToken")
            }
        }
        try {
            val code = connection.responseCode
            if (code == HttpURLConnection.HTTP_UNAUTHORIZED) {
                error("HTTP 401 未授权（设备 token 失效，请重新配对或重连路由端）")
            }
            if (code !in 200..299) {
                error("HTTP $code (${url.substringBefore('?')})")
            }
            connection.inputStream.bufferedReader(Charsets.UTF_8).use { it.readText() }
        } finally {
            connection.disconnect()
        }
    }

    private fun saveCache(context: Context, json: String) {
        runCatching {
            File(context.filesDir, CACHE_FILE).writeText(json)
        }
    }

    private fun prettyJson(raw: String): String = runCatching {
        val trimmed = raw.trim()
        if (trimmed.startsWith("[")) JSONArray(trimmed).toString(2)
        else JSONObject(trimmed).toString(2)
    }.getOrElse { raw }

    private fun buildJsonFromRepoInfo(info: RepoModelInfo): String = JSONObject().apply {
        put("id", info.id)
        put("display_name", info.displayName)
        put("quant", info.quant)
        put("file", info.file)
        put("size_bytes", info.sizeBytes)
        put("sha256", info.sha256)
        put("n_ctx_max", info.nCtxMax)
        put("n_ctx_default", info.nCtxDefault)
        put("downloaded", info.downloaded)
        put("installed", info.installed)
        put("pc_received_bytes", info.pcReceivedBytes)
        if (info.downloadState.isNotEmpty()) put("download_state", info.downloadState)
        put(
            "sources",
            JSONArray().apply {
                info.sources.forEach { src ->
                    put(
                        JSONObject()
                            .put("kind", src.kind)
                            .put("url", src.url)
                            .put("priority", src.priority),
                    )
                }
            },
        )
    }.toString(2)

    private fun buildArrayJson(entries: List<RepoCatalogEntry>): String = runCatching {
        val arr = JSONArray()
        entries.forEach { entry ->
            if (entry.rawJson.isNotBlank()) arr.put(JSONObject(entry.rawJson))
        }
        JSONObject().put("models", arr).toString(2)
    }.getOrDefault("{\"models\":[]}")
}
