package dev.bicycle.app.pairing

import android.content.Context
import dev.bicycle.app.core.DeviceInfo

/**
 * Pairing and connection settings shared by the activity and the service.
 *
 * The pairing payload comes from the router's QR code:
 * `{v, router_id, router_name, host, port, token, fingerprint}`.
 */
class PairingStore(context: Context) {
    private val appContext = context.applicationContext
    private val prefs = appContext.getSharedPreferences("worker", Context.MODE_PRIVATE)

    /** File where the Rust session persists the token issued at pairing. */
    private val tokenFile = java.io.File(context.filesDir, "device_token")

    var endpoint: String
        get() = prefs.getString(KEY_ENDPOINT, "") ?: ""
        set(value) = prefs.edit().putString(KEY_ENDPOINT, value).apply()

    /** Short-lived secret from the QR code, exchanged for a device token. */
    var pairingSecret: String
        get() = prefs.getString(KEY_SECRET, "") ?: ""
        set(value) = prefs.edit().putString(KEY_SECRET, value).apply()

    /** Long-lived token issued by the router after the first Hello. */
    var deviceToken: String
        get() = prefs.getString(KEY_TOKEN, null)
            ?: tokenFile.takeIf { it.isFile }?.readText()?.trim()
            ?: ""
        set(value) = prefs.edit().putString(KEY_TOKEN, value).apply()

    /**
     * True when the current endpoint was adopted from LAN discovery rather
     * than a scanned/pasted pairing payload. The router may ask its console
     * to approve such a first-time pairing.
     */
    var pairingViaDiscovery: Boolean
        get() = prefs.getBoolean(KEY_DISCOVERED, false)
        set(value) = prefs.edit().putBoolean(KEY_DISCOVERED, value).apply()

    /**
     * True when the worker should ask the router to pair it without a secret
     * (the router console confirms the device instead).
     */
    var pairRequest: Boolean
        get() = prefs.getBoolean(KEY_PAIR_REQUEST, false)
        set(value) = prefs.edit().putBoolean(KEY_PAIR_REQUEST, value).apply()

    /** Path handed to the Rust session so it can save the issued token. */
    fun tokenPath(): String = tokenFile.absolutePath

    /** Forget the device token (new pairing). */
    fun clearToken() {
        prefs.edit().remove(KEY_TOKEN).apply()
        tokenFile.delete()
    }

    /** Pinned TLS certificate fingerprint (`sha256:<hex>`), empty = plaintext. */
    var fingerprint: String
        get() = prefs.getString(KEY_FINGERPRINT, "") ?: ""
        set(value) = prefs.edit().putString(KEY_FINGERPRINT, value).apply()

    var routerName: String
        get() = prefs.getString(KEY_ROUTER_NAME, "") ?: ""
        set(value) = prefs.edit().putString(KEY_ROUTER_NAME, value).apply()

    /** Router identity from the pairing payload; matches mDNS TXT `id`. */
    var routerId: String
        get() = prefs.getString(KEY_ROUTER_ID, "") ?: ""
        set(value) = prefs.edit().putString(KEY_ROUTER_ID, value).apply()

    var clientName: String
        get() = prefs.getString(KEY_CLIENT_NAME, null) ?: DeviceInfo.defaultName()
        set(value) = prefs.edit().putString(KEY_CLIENT_NAME, value).apply()

    /** Whether the worker should be running; lets it restart after boot. */
    var wantsRunning: Boolean
        get() = prefs.getBoolean(KEY_WANTS_RUNNING, false)
        set(value) = prefs.edit().putBoolean(KEY_WANTS_RUNNING, value).apply()

    /**
     * Start the inference service (and with it the router connection)
     * whenever the app is opened or the phone boots. On by default: a paired
     * phone should reconnect without the user remembering to tap 启动.
     */
    var autoStart: Boolean
        get() = prefs.getBoolean(KEY_AUTO_START, true)
        set(value) = prefs.edit().putBoolean(KEY_AUTO_START, value).apply()

    /** Endpoint plus a credential: enough for the worker to connect. */
    val paired: Boolean
        get() = endpoint.isNotEmpty() &&
            (pairingSecret.isNotEmpty() || deviceToken.isNotEmpty())

    /** Forget the pairing but keep the device id and display name. */
    fun clearPairing() {
        prefs.edit()
            .remove(KEY_ENDPOINT)
            .remove(KEY_SECRET)
            .remove(KEY_TOKEN)
            .remove(KEY_FINGERPRINT)
            .remove(KEY_ROUTER_NAME)
            .remove(KEY_ROUTER_ID)
            .remove(KEY_WANTS_RUNNING)
            .remove(KEY_DISCOVERED)
            .remove(KEY_PAIR_REQUEST)
            .apply()
        tokenFile.delete()
    }

    /**
     * Stable device id used for router registration.
     *
     * Existing installs keep the id stored in prefs. When it is missing the id
     * is derived from the platform (see [DeviceInfo.stableId]) instead of a
     * random UUID, so clearing app data or reinstalling registers the same
     * device again rather than a new one.
     */
    val deviceId: String
        get() {
            prefs.getString(KEY_DEVICE_ID, null)?.let { return it }
            val id = DeviceInfo.stableId(appContext)
            prefs.edit().putString(KEY_DEVICE_ID, id).apply()
            return id
        }

    private companion object {
        const val KEY_ENDPOINT = "endpoint"
        const val KEY_SECRET = "pairing_secret"
        const val KEY_TOKEN = "device_token"
        const val KEY_FINGERPRINT = "fingerprint"
        const val KEY_ROUTER_NAME = "router_name"
        const val KEY_ROUTER_ID = "router_id"
        const val KEY_CLIENT_NAME = "client_name"
        const val KEY_DEVICE_ID = "device_id"
        const val KEY_WANTS_RUNNING = "wants_running"
        const val KEY_AUTO_START = "auto_start"
        const val KEY_DISCOVERED = "pairing_via_discovery"
        const val KEY_PAIR_REQUEST = "pair_request"
    }
}
