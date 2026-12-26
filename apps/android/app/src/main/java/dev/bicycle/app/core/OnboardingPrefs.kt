package dev.bicycle.app.core

import android.content.Context

/**
 * First-launch onboarding state.
 *
 * Kept in its own SharedPreferences file so clearing a pairing or changing
 * engine settings never replays the setup guide. The storage grant itself is
 * always checked live: if the user revokes "All files access" later, the gate
 * returns to the onboarding screen until it is granted again.
 */
class OnboardingPrefs(context: Context) {
    private val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    /** True once the user completed the first-run guide. */
    var completed: Boolean
        get() = prefs.getBoolean(KEY_COMPLETED, false)
        set(value) = prefs.edit().putBoolean(KEY_COMPLETED, value).apply()

    /** Wall-clock completion time (0 when not completed). */
    var completedAt: Long
        get() = prefs.getLong(KEY_COMPLETED_AT, 0L)
        set(value) = prefs.edit().putLong(KEY_COMPLETED_AT, value).apply()

    private companion object {
        const val PREFS = "onboarding"
        const val KEY_COMPLETED = "completed"
        const val KEY_COMPLETED_AT = "completed_at"
    }
}
