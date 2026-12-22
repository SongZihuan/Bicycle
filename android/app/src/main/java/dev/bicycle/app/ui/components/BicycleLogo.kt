package dev.bicycle.app.ui.components

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.LocalDarkTheme

/**
 * Vector render of `branding/bicycle-logo.svg`:
 * - Two wheels (blue -> emerald gradient) = PC Router + Phone Worker
 * - Frame = encrypted data link
 * - Emerald bottom bracket = local inference engine
 */
@Composable
fun BicycleLogoMark(
    modifier: Modifier = Modifier,
    size: Dp = 28.dp,
    frameColor: Color = MaterialTheme.colorScheme.onSurface,
) {
    val tokens = BicycleThemeTokens.colors
    val wheelBrush = Brush.linearGradient(
        colors = listOf(tokens.wheelBlue, tokens.wheelGreen),
    )
    val coreGreen = tokens.wheelGreen

    Canvas(modifier = modifier.size(size)) {
        val scale = this.size.minDimension / 512f
        fun pt(x: Float, y: Float) = Offset(x * scale, (y - 26f) * scale)

        val wheelStroke = Stroke(width = 22f * scale)
        val frameStroke = Stroke(
            width = 20f * scale,
            cap = StrokeCap.Round,
            join = StrokeJoin.Round,
        )

        // Wheels
        drawCircle(
            brush = wheelBrush,
            radius = 72f * scale,
            center = pt(160f, 320f),
            style = wheelStroke,
        )
        drawCircle(
            brush = wheelBrush,
            radius = 72f * scale,
            center = pt(352f, 320f),
            style = wheelStroke,
        )

        // Frame
        val framePath = Path().apply {
            val p1 = pt(160f, 320f)
            val p2 = pt(222f, 192f)
            val p3 = pt(252f, 320f)
            val p4 = pt(318f, 198f)
            val p5 = pt(352f, 320f)
            moveTo(p1.x, p1.y)
            lineTo(p2.x, p2.y)
            lineTo(p3.x, p3.y)
            lineTo(p4.x, p4.y)
            lineTo(p5.x, p5.y)

            moveTo(p2.x, p2.y)
            lineTo(p4.x, p4.y)

            moveTo(p1.x, p1.y)
            lineTo(p3.x, p3.y)

            // Saddle & handlebar
            val s1 = pt(206f, 184f)
            val s2 = pt(240f, 184f)
            moveTo(s1.x, s1.y)
            lineTo(s2.x, s2.y)

            val h1 = pt(318f, 198f)
            val h2 = pt(326f, 180f)
            moveTo(h1.x, h1.y)
            lineTo(h2.x, h2.y)

            val hb1 = pt(310f, 174f)
            val hb2 = pt(342f, 182f)
            moveTo(hb1.x, hb1.y)
            lineTo(hb2.x, hb2.y)
        }
        drawPath(path = framePath, color = frameColor, style = frameStroke)

        // Hubs
        drawCircle(color = frameColor, radius = 13f * scale, center = pt(160f, 320f))
        drawCircle(color = frameColor, radius = 13f * scale, center = pt(352f, 320f))

        // Inference core
        drawCircle(color = coreGreen, radius = 16f * scale, center = pt(252f, 320f))
    }
}

/** Rounded app badge containing [BicycleLogoMark], matching the PC console sidebar icon. */
@Composable
fun BicycleAppBadge(
    modifier: Modifier = Modifier,
    boxSize: Dp = 36.dp,
) {
    val dark = LocalDarkTheme.current
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(boxSize * 0.28f)
    val bgBrush = if (dark) {
        Brush.linearGradient(
            colors = listOf(Color(0xFF1C274C), Color(0xFF122C2A)),
        )
    } else {
        Brush.linearGradient(
            colors = listOf(Color(0xFFE6ECFF), Color(0xFFDDF9EC)),
        )
    }
    Box(
        modifier = modifier
            .size(boxSize)
            .clip(shape)
            .background(bgBrush)
            .border(1.dp, tokens.brandBorder.copy(alpha = 0.65f), shape),
        contentAlignment = Alignment.Center,
    ) {
        BicycleLogoMark(
            size = boxSize * 0.72f,
            frameColor = if (dark) Color(0xFFE9EDF5) else Color(0xFF1A233A),
        )
    }
}
