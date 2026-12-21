package dev.bicycle.app.pairing

import android.content.Context
import dev.bicycle.app.NativeWorker
import dev.bicycle.app.core.DeviceInfo
import dev.bicycle.app.state.AppLog
import org.json.JSONObject
import java.net.URLDecoder

/**
 * Pairing form logic shared by the 配对与连接 page and the QR flow.
 *
 * The protocol crate stays the source of truth for validation when the Rust
 * library is loaded; a simplified copy of the rules keeps Kotlin-only builds
 * usable.
 */
class PairingController(context: Context) {
    private val store = PairingStore(context.applicationContext)

    /** Endpoint suggested by the last applied payload, if any. */
    var payloadEndpoint: String? = null
        private set

    /**
     * Validates and stores the form.
     *
     * @return an error message to show to the user, or null on success.
     */
    fun save(endpointText: String, payloadText: String, clientName: String): String? {
        val payload = payloadText.trim()
        if (payload.isNotEmpty()) {
            applyPayload(payload)?.let { return it }
        }
        val endpoint = normalizeEndpoint(endpointText).ifEmpty { payloadEndpoint.orEmpty() }
        if (endpoint.isEmpty()) return "请填写路由端地址"
        if (store.pairingSecret.isEmpty() && store.deviceToken.isEmpty()) {
            return "请先填写配对信息（二维码内容或 pairing token）"
        }
        store.endpoint = endpoint
        store.clientName = clientName.trim().ifEmpty { DeviceInfo.defaultName() }
        AppLog.info(TAG, "配对信息已保存：$endpoint")
        return null
    }

    /**
     * Applies a scanned QR payload, a `bicycle://pair` link or a bare token.
     *
     * @return an error message, or null on success.
     */
    fun applyPayload(payload: String): String? {
        val text = try {
            payloadText(payload)
        } catch (err: Exception) {
            return "配对链接无效：${err.message}"
        }
        if (text.isEmpty()) return "配对信息为空"
        // A scanned/pasted payload carries a secret: no approval request.
        store.pairRequest = false
        if (!text.startsWith("{")) {
            if (text.length < MIN_PAIRING_TOKEN) {
                return "配对 token 至少 $MIN_PAIRING_TOKEN 个字符"
            }
            store.pairingSecret = text
            return null
        }
        val json = try {
            validate(text)
        } catch (err: Exception) {
            return "配对信息无效：${err.message}"
        }
        val host = json.optString("host")
        val port = json.optInt("port")
        payloadEndpoint = if (host.isNotEmpty() && port in 1..65535) {
            "http://$host:$port"
        } else {
            null
        }
        store.pairingSecret = json.optString("token")
        store.fingerprint = json.optString("fingerprint")
        store.routerName = json.optString("router_name")
        store.routerId = json.optString("router_id")
        store.clearToken()
        AppLog.info(TAG, "已应用配对信息：${store.routerName.ifEmpty { payloadEndpoint ?: "token" }}")
        return null
    }

    /**
     * Endpoint and router id suggested by a payload, without storing anything.
     *
     * Lets the page prefill the address field as soon as a link is pasted.
     */
    fun preview(payload: String): PairingPreview? {
        val text = runCatching { payloadText(payload) }.getOrNull() ?: return null
        if (!text.startsWith("{")) return null
        val json = runCatching { JSONObject(text) }.getOrNull() ?: return null
        val host = json.optString("host")
        val port = json.optInt("port")
        return PairingPreview(
            endpoint = if (host.isNotEmpty() && port in 1..65535) "http://$host:$port" else null,
            routerId = json.optString("router_id"),
        )
    }

    data class PairingPreview(val endpoint: String?, val routerId: String)

    /**
     * JSON text behind a payload: QR JSON, `bicycle://pair?payload=…` link or
     * a bare token (returned unchanged).
     */
    private fun payloadText(payload: String): String {
        val text = payload.trim()
        if (!text.startsWith(PAIR_URL_PREFIX)) return text
        val query = text.removePrefix(PAIR_URL_PREFIX).removePrefix("?")
        val encoded = query.split('&')
            .firstOrNull { it.startsWith("payload=") }
            ?.removePrefix("payload=")
            ?: throw IllegalArgumentException("链接缺少 payload 参数")
        return URLDecoder.decode(encoded, Charsets.UTF_8.name())
    }

    /** Scanned QR shortcut: apply, save and connect in one step. */
    fun connectScanned(qr: String, name: String, preferredEndpoint: String? = null): String? {
        applyPayload(qr)?.let { return it }
        // The discovered address is fresher than the one baked into a link
        // generated on a PC with several network interfaces.
        val endpoint = preferredEndpoint?.takeIf { it.isNotBlank() } ?: payloadEndpoint.orEmpty()
        if (endpoint.isEmpty()) return "二维码缺少路由端地址，请手动填写"
        store.endpoint = endpoint
        store.clientName = name.trim().ifEmpty { DeviceInfo.defaultName() }
        return null
    }

    private fun normalizeEndpoint(text: String): String {
        val trimmed = text.trim().trimEnd('/')
        if (trimmed.isEmpty()) return ""
        return if (trimmed.contains("://")) trimmed else "http://$trimmed"
    }

    /** Validates a payload; returns the normalized JSON or throws. */
    private fun validate(payload: String): JSONObject {
        if (NativeWorker.available()) {
            // The protocol crate is the single source of truth: version,
            // required fields, token strength and fingerprint format.
            return JSONObject(NativeWorker.parsePairing(payload))
        }
        // Dev builds without the Rust library: same rules, simplified.
        val json = try {
            JSONObject(payload)
        } catch (err: Exception) {
            throw IllegalArgumentException("不是有效的 JSON")
        }
        localProblem(json)?.let { throw IllegalArgumentException(it) }
        return json
    }

    /** Field checks used when the Rust library is not loaded. */
    private fun localProblem(json: JSONObject): String? {
        val version = json.optInt("v", -1)
        if (version != 1) return "不支持的协议版本 $version"
        if (json.optString("host").isBlank()) return "缺少 host"
        if (json.optInt("port") !in 1..65535) return "端口无效"
        if (json.optString("token").length < MIN_PAIRING_TOKEN) return "token 太短"
        val fingerprint = json.optString("fingerprint")
        if (fingerprint.isNotEmpty() && !FINGERPRINT.matches(fingerprint)) return "证书指纹格式错误"
        return null
    }

    private companion object {
        const val TAG = "Pairing"

        /** Same minimum as `protocol::pairing::MIN_TOKEN_LEN`. */
        const val MIN_PAIRING_TOKEN = 32

        /** Same prefix as `protocol::pairing::PAIR_URL_PREFIX`. */
        const val PAIR_URL_PREFIX = "bicycle://pair"

        val FINGERPRINT = Regex("^sha256:[0-9a-f]{64}$")
    }
}
