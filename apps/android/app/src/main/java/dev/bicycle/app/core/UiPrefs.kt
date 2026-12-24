package dev.bicycle.app.core

import android.content.Context

/** Theme choice persisted in [UiPrefs]. */
enum class ThemeMode(val key: String) {
    System("system"),
    Light("light"),
    Dark("dark");

    /** Resolve the choice against the current system setting. */
    fun isDark(systemDark: Boolean): Boolean = when (this) {
        System -> systemDark
        Light -> false
        Dark -> true
    }

    companion object {
        /** Unknown or missing keys fall back to following the system. */
        fun fromKey(key: String?): ThemeMode = entries.firstOrNull { it.key == key } ?: System
    }
}

/**
 * UI-only preferences (theme and optional custom repository JSON URL) kept
 * apart from pairing and engine tuning so clearing a pairing never touches them.
 */
class UiPrefs(context: Context) {
    private val prefs = context.getSharedPreferences("ui", Context.MODE_PRIVATE)

    var themeMode: ThemeMode
        get() = ThemeMode.fromKey(prefs.getString(KEY_THEME, null))
        set(value) = prefs.edit().putString(KEY_THEME, value.key).apply()

    /**
     * Optional override URL for repository JSON (`GET /models` or `catalog.json`).
     * Empty means auto-derive from the paired router's HTTP port.
     */
    var repoJsonUrl: String
        get() = prefs.getString(KEY_REPO_JSON_URL, "") ?: ""
        set(value) = prefs.edit().putString(KEY_REPO_JSON_URL, value.trim()).apply()

    private companion object {
        const val KEY_THEME = "theme_mode"
        const val KEY_REPO_JSON_URL = "repo_json_url"
    }
}
