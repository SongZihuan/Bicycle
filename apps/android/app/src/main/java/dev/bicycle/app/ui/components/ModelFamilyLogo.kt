package dev.bicycle.app.ui.components

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.size
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

/**
 * Native Compose vector renderer for Bicycle's 10 builtin model-family marks
 * (`crates/router/assets/logos`, as SVG on the PC side), giving identical
 * visuals to the PC console without network requests or an external SVG engine.
 */
@Composable
fun ModelFamilyLogo(
    modelId: String,
    modifier: Modifier = Modifier,
    logo: String = "",
    family: String = "",
    size: Dp = 40.dp,
) {
    val key = resolveLogoKey(logo = logo, family = family, modelId = modelId)
    val bgColor = when (key) {
        "qwen" -> Color(0xFF6D3BD4)
        "llama" -> Color(0xFF1F6FB2)
        "deepseek" -> Color(0xFF3B4CCA)
        "phi" -> Color(0xFF0E7C86)
        "gemma" -> Color(0xFF2E8B57)
        "minicpm" -> Color(0xFFC2571A)
        "bge" -> Color(0xFFB0367C)
        "nomic" -> Color(0xFFB07A1E)
        "minilm" -> Color(0xFFB23A48)
        else -> Color(0xFF5B6573)
    }

    Canvas(modifier = modifier.size(size)) {
        val s = this.size.minDimension / 64f
        fun px(v: Float) = v * s
        fun pt(x: Float, y: Float) = Offset(x * s, y * s)

        // Rounded 64x64 rx=16 squircle background
        drawRoundRect(
            color = bgColor,
            size = Size(px(64f), px(64f)),
            cornerRadius = CornerRadius(px(16f), px(16f)),
        )

        when (key) {
            "qwen" -> {
                drawCircle(
                    color = Color.White,
                    radius = px(13f),
                    center = pt(31f, 30f),
                    style = Stroke(width = px(6f)),
                )
                drawLine(
                    color = Color.White,
                    start = pt(38f, 38f),
                    end = pt(47f, 47f),
                    strokeWidth = px(6f),
                    cap = StrokeCap.Round,
                )
            }
            "llama" -> {
                drawLine(
                    color = Color.White,
                    start = pt(22f, 17f),
                    end = pt(27f, 30f),
                    strokeWidth = px(5f),
                    cap = StrokeCap.Round,
                )
                drawLine(
                    color = Color.White,
                    start = pt(42f, 17f),
                    end = pt(37f, 30f),
                    strokeWidth = px(5f),
                    cap = StrokeCap.Round,
                )
                drawRoundRect(
                    color = Color.White,
                    topLeft = pt(21f, 28f),
                    size = Size(px(22f), px(21f)),
                    cornerRadius = CornerRadius(px(9f), px(9f)),
                )
                drawCircle(color = bgColor, radius = px(2.4f), center = pt(27.5f, 37f))
                drawCircle(color = bgColor, radius = px(2.4f), center = pt(36.5f, 37f))
            }
            "deepseek" -> {
                for ((yBase, alpha) in listOf(25f to 1f, 37f to 0.7f)) {
                    val wave = Path().apply {
                        moveTo(px(14f), px(yBase))
                        cubicTo(px(20f), px(yBase - 6f), px(26f), px(yBase - 6f), px(32f), px(yBase))
                        cubicTo(px(38f), px(yBase + 6f), px(44f), px(yBase + 6f), px(50f), px(yBase))
                    }
                    drawPath(
                        path = wave,
                        color = Color.White.copy(alpha = alpha),
                        style = Stroke(width = px(5f), cap = StrokeCap.Round),
                    )
                }
            }
            "phi" -> {
                drawCircle(
                    color = Color.White,
                    radius = px(15f),
                    center = pt(32f, 32f),
                    style = Stroke(width = px(5f)),
                )
                drawLine(
                    color = Color.White,
                    start = pt(32f, 17f),
                    end = pt(32f, 47f),
                    strokeWidth = px(5f),
                    cap = StrokeCap.Round,
                )
            }
            "gemma" -> {
                val diamond = Path().apply {
                    moveTo(px(32f), px(12f))
                    lineTo(px(48f), px(32f))
                    lineTo(px(32f), px(52f))
                    lineTo(px(16f), px(32f))
                    close()
                }
                drawPath(path = diamond, color = Color.White)
                drawLine(bgColor, pt(32f, 12f), pt(32f, 52f), strokeWidth = px(2.5f))
                drawLine(bgColor, pt(16f, 32f), pt(48f, 32f), strokeWidth = px(2.5f))
            }
            "minicpm" -> {
                for ((y, alpha) in listOf(18f to 1f, 28f to 0.75f, 38f to 0.5f)) {
                    drawRoundRect(
                        color = Color.White.copy(alpha = alpha),
                        topLeft = pt(16f, y),
                        size = Size(px(32f), px(8f)),
                        cornerRadius = CornerRadius(px(4f), px(4f)),
                    )
                }
            }
            "bge" -> {
                val bars = listOf(Triple(16f, 30f, 18f), Triple(28f, 16f, 32f), Triple(40f, 24f, 24f))
                for ((x, y, h) in bars) {
                    drawRoundRect(
                        color = Color.White,
                        topLeft = pt(x, y),
                        size = Size(px(8f), px(h)),
                        cornerRadius = CornerRadius(px(4f), px(4f)),
                    )
                }
            }
            "nomic" -> {
                val hex = Path().apply {
                    moveTo(px(32f), px(13f))
                    lineTo(px(48f), px(22.5f))
                    lineTo(px(48f), px(41.5f))
                    lineTo(px(32f), px(51f))
                    lineTo(px(16f), px(41.5f))
                    lineTo(px(16f), px(22.5f))
                    close()
                }
                drawPath(
                    path = hex,
                    color = Color.White,
                    style = Stroke(width = px(5f), join = StrokeJoin.Round),
                )
                drawCircle(color = Color.White, radius = px(6f), center = pt(32f, 32f))
            }
            "minilm" -> {
                val cells = listOf(
                    Triple(17f, 17f, 1f),
                    Triple(35f, 17f, 0.7f),
                    Triple(17f, 35f, 0.7f),
                    Triple(35f, 35f, 0.45f),
                )
                for ((x, y, alpha) in cells) {
                    drawRoundRect(
                        color = Color.White.copy(alpha = alpha),
                        topLeft = pt(x, y),
                        size = Size(px(12f), px(12f)),
                        cornerRadius = CornerRadius(px(4f), px(4f)),
                    )
                }
            }
            else -> {
                drawCircle(color = Color.White, radius = px(5f), center = pt(22f, 26f))
                drawCircle(color = Color.White.copy(alpha = 0.7f), radius = px(5f), center = pt(42f, 26f))
                drawCircle(color = Color.White.copy(alpha = 0.5f), radius = px(5f), center = pt(32f, 42f))
            }
        }
    }
}

private fun resolveLogoKey(logo: String, family: String, modelId: String): String {
    val probe = listOf(logo, family, modelId)
        .firstOrNull { it.isNotBlank() }
        ?.lowercase()
        .orEmpty()
    val all = "${logo.lowercase()} ${family.lowercase()} ${modelId.lowercase()}"
    return when {
        probe == "qwen" || all.contains("qwen") -> "qwen"
        probe == "llama" || all.contains("llama") -> "llama"
        probe == "deepseek" || all.contains("deepseek") -> "deepseek"
        probe == "phi" || all.contains("phi") -> "phi"
        probe == "gemma" || all.contains("gemma") -> "gemma"
        probe == "minicpm" || all.contains("minicpm") -> "minicpm"
        probe == "bge" || all.contains("bge") -> "bge"
        probe == "nomic" || all.contains("nomic") -> "nomic"
        probe == "minilm" || all.contains("minilm") -> "minilm"
        else -> "generic"
    }
}
