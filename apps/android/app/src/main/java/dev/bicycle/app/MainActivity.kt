package dev.bicycle.app

import android.graphics.Color
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import dev.bicycle.app.core.UiPrefs
import dev.bicycle.app.pairing.PairingStore
import dev.bicycle.app.ui.BicycleApp
import dev.bicycle.app.ui.theme.BicycleTheme
import dev.bicycle.app.worker.WorkerService

/**
 * Single UI activity: every screen is a Compose route inside [BicycleApp].
 *
 * The worker itself lives in `worker.WorkerService` (foreground service), so
 * this activity can be destroyed without stopping inference.
 */
class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        // Opening the app reconnects a paired phone: an update, a reboot or a
        // low-memory kill can take the foreground service down, and the user
        // should not have to tap 启动 before the worker talks to the router.
        val store = PairingStore(this)
        if (store.paired && store.autoStart && !WorkerService.running) {
            WorkerService.start(this)
        }
        setContent {
            // Theme is a UI preference: hoisted here so the settings page can
            // change it live, and persisted so it survives restarts.
            val prefs = remember { UiPrefs(applicationContext) }
            var themeMode by remember { mutableStateOf(prefs.themeMode) }
            val darkTheme = themeMode.isDark(isSystemInDarkTheme())

            // Sync system status & navigation bar icon contrast when the user
            // overrides light/dark mode instead of following the OS theme.
            DisposableEffect(darkTheme) {
                enableEdgeToEdge(
                    statusBarStyle = if (darkTheme) {
                        SystemBarStyle.dark(Color.TRANSPARENT)
                    } else {
                        SystemBarStyle.light(Color.TRANSPARENT, Color.TRANSPARENT)
                    },
                    navigationBarStyle = if (darkTheme) {
                        SystemBarStyle.dark(Color.TRANSPARENT)
                    } else {
                        SystemBarStyle.light(Color.TRANSPARENT, Color.TRANSPARENT)
                    },
                )
                onDispose {}
            }

            BicycleTheme(darkTheme = darkTheme) {
                BicycleApp(
                    themeMode = themeMode,
                    onThemeModeChange = {
                        themeMode = it
                        prefs.themeMode = it
                    },
                )
            }
        }
    }
}
