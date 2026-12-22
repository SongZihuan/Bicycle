package dev.bicycle.app.ui.theme

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

/**
 * Whether the applied color scheme is dark.
 *
 * Components that pick their own colors must read this instead of
 * [isSystemInDarkTheme], because the user can override the system theme.
 */
val LocalDarkTheme = staticCompositionLocalOf { false }

/**
 * Extended semantic palette matching the Bicycle brand identity and PC console
 * ("precision instrument panel": indigo control plane + emerald inference core,
 * graphite/slate layered surfaces and crisp hairline borders).
 */
@Immutable
data class BicycleExtendedColors(
    val ok: Color,
    val okContainer: Color,
    val onOkContainer: Color,
    val okBorder: Color,
    val warn: Color,
    val warnContainer: Color,
    val onWarnContainer: Color,
    val warnBorder: Color,
    val brand: Color,
    val brandContainer: Color,
    val onBrandContainer: Color,
    val brandBorder: Color,
    val cardSurface: Color,
    val cardSurfaceSubtle: Color,
    val cardBorder: Color,
    val cardBorderStrong: Color,
    val heroGradientStart: Color,
    val heroGradientEnd: Color,
    val wheelBlue: Color,
    val wheelGreen: Color,
)

private val LightExtendedColors = BicycleExtendedColors(
    ok = Color(0xFF0CA678),
    okContainer = Color(0xFFDCFCE7),
    onOkContainer = Color(0xFF065F46),
    okBorder = Color(0xFFA7F3D0),
    warn = Color(0xFFD97706),
    warnContainer = Color(0xFFFEF3C7),
    onWarnContainer = Color(0xFF92400E),
    warnBorder = Color(0xFFFDE68A),
    brand = Color(0xFF4263EB),
    brandContainer = Color(0xFFE7ECFF),
    onBrandContainer = Color(0xFF1E3A8A),
    brandBorder = Color(0xFFC7D2FE),
    cardSurface = Color(0xFFFFFFFF),
    cardSurfaceSubtle = Color(0xFFF8FAFE),
    cardBorder = Color(0xFFE2E8F2),
    cardBorderStrong = Color(0xFFCBD5E6),
    heroGradientStart = Color(0xFFEEF2FF),
    heroGradientEnd = Color(0xFFECFDF5),
    wheelBlue = Color(0xFF4263EB),
    wheelGreen = Color(0xFF10B981),
)

private val DarkExtendedColors = BicycleExtendedColors(
    ok = Color(0xFF3ECF8E),
    okContainer = Color(0xFF113326),
    onOkContainer = Color(0xFF9AF2CD),
    okBorder = Color(0xFF1E5740),
    warn = Color(0xFFF0B45C),
    warnContainer = Color(0xFF36270F),
    onWarnContainer = Color(0xFFFAD59B),
    warnBorder = Color(0xFF5C4116),
    brand = Color(0xFF7C8CFF),
    brandContainer = Color(0xFF1A2344),
    onBrandContainer = Color(0xFFD4DCFF),
    brandBorder = Color(0xFF31427E),
    cardSurface = Color(0xFF121722),
    cardSurfaceSubtle = Color(0xFF0E121B),
    cardBorder = Color(0xFF22293A),
    cardBorderStrong = Color(0xFF313C54),
    heroGradientStart = Color(0xFF151E38),
    heroGradientEnd = Color(0xFF102724),
    wheelBlue = Color(0xFF5B8CFF),
    wheelGreen = Color(0xFF3ECF8E),
)

val LocalBicycleColors = staticCompositionLocalOf { LightExtendedColors }

/** Convenience accessor for Bicycle's extended semantic design tokens. */
object BicycleThemeTokens {
    val colors: BicycleExtendedColors
        @Composable get() = LocalBicycleColors.current
}

private val LightColors = lightColorScheme(
    primary = Color(0xFF4263EB),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFFE5EBFF),
    onPrimaryContainer = Color(0xFF182D7A),
    secondary = Color(0xFF0CA678),
    onSecondary = Color(0xFFFFFFFF),
    secondaryContainer = Color(0xFFD3F9E8),
    onSecondaryContainer = Color(0xFF064E3B),
    tertiary = Color(0xFFD97706),
    onTertiary = Color(0xFFFFFFFF),
    tertiaryContainer = Color(0xFFFEF3C7),
    onTertiaryContainer = Color(0xFF78350F),
    error = Color(0xFFE11D48),
    onError = Color(0xFFFFFFFF),
    errorContainer = Color(0xFFFFE4E8),
    onErrorContainer = Color(0xFF881337),
    background = Color(0xFFF4F6FB),
    onBackground = Color(0xFF111827),
    surface = Color(0xFFF4F6FB),
    onSurface = Color(0xFF111827),
    surfaceVariant = Color(0xFFE8EDF6),
    onSurfaceVariant = Color(0xFF556178),
    outline = Color(0xFF8592A8),
    outlineVariant = Color(0xFFDEE4F0),
    surfaceTint = Color(0xFF4263EB),
    inverseSurface = Color(0xFF1A202E),
    inverseOnSurface = Color(0xFFF1F5F9),
    inversePrimary = Color(0xFF9BA8FF),
    surfaceDim = Color(0xFFDCE2EE),
    surfaceBright = Color(0xFFFFFFFF),
    surfaceContainerLowest = Color(0xFFFFFFFF),
    surfaceContainerLow = Color(0xFFFFFFFF),
    surfaceContainer = Color(0xFFEEF2F9),
    surfaceContainerHigh = Color(0xFFE6ECF6),
    surfaceContainerHighest = Color(0xFFDCE4F2),
)

private val DarkColors = darkColorScheme(
    primary = Color(0xFF7C8CFF),
    onPrimary = Color(0xFF080E26),
    primaryContainer = Color(0xFF1E2952),
    onPrimaryContainer = Color(0xFFDCE3FF),
    secondary = Color(0xFF3ECF8E),
    onSecondary = Color(0xFF003822),
    secondaryContainer = Color(0xFF12382B),
    onSecondaryContainer = Color(0xFFB6F7DB),
    tertiary = Color(0xFFF0B45C),
    onTertiary = Color(0xFF3E2600),
    tertiaryContainer = Color(0xFF563906),
    onTertiaryContainer = Color(0xFFFFDEA8),
    error = Color(0xFFFF7086),
    onError = Color(0xFF4C0514),
    errorContainer = Color(0xFF3D1520),
    onErrorContainer = Color(0xFFFFD8DF),
    background = Color(0xFF0A0D14),
    onBackground = Color(0xFFE9EDF5),
    surface = Color(0xFF0A0D14),
    onSurface = Color(0xFFE9EDF5),
    surfaceVariant = Color(0xFF1C2333),
    onSurfaceVariant = Color(0xFF94A0B8),
    outline = Color(0xFF5E6A82),
    outlineVariant = Color(0xFF22293A),
    surfaceTint = Color(0xFF7C8CFF),
    inverseSurface = Color(0xFFE9EDF5),
    inverseOnSurface = Color(0xFF141924),
    inversePrimary = Color(0xFF4263EB),
    surfaceDim = Color(0xFF07090E),
    surfaceBright = Color(0xFF263044),
    surfaceContainerLowest = Color(0xFF07090E),
    surfaceContainerLow = Color(0xFF121722),
    surfaceContainer = Color(0xFF161C29),
    surfaceContainerHigh = Color(0xFF1C2333),
    surfaceContainerHighest = Color(0xFF232C3F),
)

private val BicycleShapes = Shapes(
    extraSmall = RoundedCornerShape(8.dp),
    small = RoundedCornerShape(10.dp),
    medium = RoundedCornerShape(16.dp),
    large = RoundedCornerShape(20.dp),
    extraLarge = RoundedCornerShape(26.dp),
)

private val BicycleTypography = Typography(
    headlineMedium = TextStyle(
        fontWeight = FontWeight.Bold,
        fontSize = 24.sp,
        lineHeight = 30.sp,
        letterSpacing = (-0.3).sp,
    ),
    headlineSmall = TextStyle(
        fontWeight = FontWeight.Bold,
        fontSize = 21.sp,
        lineHeight = 27.sp,
        letterSpacing = (-0.2).sp,
    ),
    titleLarge = TextStyle(
        fontWeight = FontWeight.SemiBold,
        fontSize = 18.sp,
        lineHeight = 24.sp,
        letterSpacing = (-0.1).sp,
    ),
    titleMedium = TextStyle(
        fontWeight = FontWeight.SemiBold,
        fontSize = 15.sp,
        lineHeight = 21.sp,
    ),
    titleSmall = TextStyle(
        fontWeight = FontWeight.SemiBold,
        fontSize = 13.5.sp,
        lineHeight = 19.sp,
    ),
    bodyLarge = TextStyle(
        fontWeight = FontWeight.Normal,
        fontSize = 15.sp,
        lineHeight = 21.sp,
    ),
    bodyMedium = TextStyle(
        fontWeight = FontWeight.Normal,
        fontSize = 13.5.sp,
        lineHeight = 19.5.sp,
    ),
    bodySmall = TextStyle(
        fontWeight = FontWeight.Normal,
        fontSize = 12.sp,
        lineHeight = 17.sp,
    ),
    labelLarge = TextStyle(
        fontWeight = FontWeight.SemiBold,
        fontSize = 13.5.sp,
        lineHeight = 18.sp,
    ),
    labelMedium = TextStyle(
        fontWeight = FontWeight.Medium,
        fontSize = 11.5.sp,
        lineHeight = 16.sp,
    ),
    labelSmall = TextStyle(
        fontWeight = FontWeight.Medium,
        fontSize = 10.5.sp,
        lineHeight = 14.sp,
        letterSpacing = 0.2.sp,
    ),
)

/** Monospace text style helper for model IDs, endpoints, hashes and metrics. */
val MonoFontFamily: FontFamily = FontFamily.Monospace

@Composable
fun BicycleTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    content: @Composable () -> Unit,
) {
    val extended = if (darkTheme) DarkExtendedColors else LightExtendedColors
    CompositionLocalProvider(
        LocalDarkTheme provides darkTheme,
        LocalBicycleColors provides extended,
    ) {
        MaterialTheme(
            colorScheme = if (darkTheme) DarkColors else LightColors,
            shapes = BicycleShapes,
            typography = BicycleTypography,
            content = content,
        )
    }
}
