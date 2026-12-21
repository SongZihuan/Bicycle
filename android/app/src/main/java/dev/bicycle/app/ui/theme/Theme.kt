package dev.bicycle.app.ui.theme

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color

/**
 * Whether the applied color scheme is dark.
 *
 * Components that pick their own colors (status chips) must read this instead
 * of [isSystemInDarkTheme], because the user can override the system theme.
 */
val LocalDarkTheme = staticCompositionLocalOf { false }

// Bicycle brand: teal-green, matching the launcher icon. Every surface role is
// set explicitly so Material's default purple tonal palette never leaks into
// cards and sheets (that used to tint them lavender against the mint page).
private val LightColors = lightColorScheme(
    primary = Color(0xFF00696D),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFFC3EFEC),
    onPrimaryContainer = Color(0xFF00353A),
    secondary = Color(0xFF4A6365),
    onSecondary = Color(0xFFFFFFFF),
    secondaryContainer = Color(0xFFD8E9E7),
    onSecondaryContainer = Color(0xFF0E2020),
    tertiary = Color(0xFF4F5F7D),
    onTertiary = Color(0xFFFFFFFF),
    tertiaryContainer = Color(0xFFD7E3FF),
    onTertiaryContainer = Color(0xFF081B36),
    error = Color(0xFFBA1A1A),
    onError = Color(0xFFFFFFFF),
    errorContainer = Color(0xFFFFDAD6),
    onErrorContainer = Color(0xFF410002),
    background = Color(0xFFF3F8F6),
    onBackground = Color(0xFF171D1D),
    surface = Color(0xFFF3F8F6),
    onSurface = Color(0xFF171D1D),
    surfaceVariant = Color(0xFFDAE5E3),
    onSurfaceVariant = Color(0xFF3F4848),
    outline = Color(0xFF6F7979),
    outlineVariant = Color(0xFFC1CCCA),
    surfaceTint = Color(0xFF00696D),
    inverseSurface = Color(0xFF2B3231),
    inverseOnSurface = Color(0xFFECF2F1),
    inversePrimary = Color(0xFF80CFD4),
    surfaceDim = Color(0xFFD5DFDD),
    surfaceBright = Color(0xFFFBFDFC),
    surfaceContainerLowest = Color(0xFFFFFFFF),
    surfaceContainerLow = Color(0xFFFFFFFF),
    surfaceContainer = Color(0xFFEEF4F2),
    surfaceContainerHigh = Color(0xFFE8F0EE),
    surfaceContainerHighest = Color(0xFFE2EBE9),
)

private val DarkColors = darkColorScheme(
    primary = Color(0xFF4FD8DE),
    onPrimary = Color(0xFF00363A),
    primaryContainer = Color(0xFF00504F),
    onPrimaryContainer = Color(0xFFB8F5F6),
    secondary = Color(0xFFB0CCCE),
    onSecondary = Color(0xFF1B3436),
    secondaryContainer = Color(0xFF324B4D),
    onSecondaryContainer = Color(0xFFCCE8EA),
    tertiary = Color(0xFFB7C7E9),
    onTertiary = Color(0xFF21304B),
    tertiaryContainer = Color(0xFF364763),
    onTertiaryContainer = Color(0xFFD7E3FF),
    error = Color(0xFFFFB4AB),
    onError = Color(0xFF690005),
    errorContainer = Color(0xFF93000A),
    onErrorContainer = Color(0xFFFFDAD6),
    background = Color(0xFF0F1414),
    onBackground = Color(0xFFE0E3E3),
    surface = Color(0xFF0F1414),
    onSurface = Color(0xFFE0E3E3),
    surfaceVariant = Color(0xFF3F4848),
    onSurfaceVariant = Color(0xFFBEC8C9),
    outline = Color(0xFF899393),
    outlineVariant = Color(0xFF3F4848),
    surfaceTint = Color(0xFF4FD8DE),
    inverseSurface = Color(0xFFE0E3E3),
    inverseOnSurface = Color(0xFF2B3231),
    inversePrimary = Color(0xFF00696D),
    surfaceDim = Color(0xFF0A0F0F),
    surfaceBright = Color(0xFF343B3A),
    surfaceContainerLowest = Color(0xFF0A0F0F),
    surfaceContainerLow = Color(0xFF171D1D),
    surfaceContainer = Color(0xFF1B2221),
    surfaceContainerHigh = Color(0xFF252C2B),
    surfaceContainerHighest = Color(0xFF303736),
)

@Composable
fun BicycleTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    content: @Composable () -> Unit,
) {
    CompositionLocalProvider(LocalDarkTheme provides darkTheme) {
        MaterialTheme(
            colorScheme = if (darkTheme) DarkColors else LightColors,
            content = content,
        )
    }
}
