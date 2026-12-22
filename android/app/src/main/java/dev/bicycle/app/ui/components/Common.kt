package dev.bicycle.app.ui.components

import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.animateContentSize
import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.tween
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ChevronRight
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.ErrorOutline
import androidx.compose.material.icons.filled.Search
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.scale
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LifecycleResumeEffect
import dev.bicycle.app.ui.theme.BicycleThemeTokens
import dev.bicycle.app.ui.theme.MonoFontFamily
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import java.util.Locale

/** 1234567 -> "1.2 MB" (binary units, like the router UI). */
fun formatBytes(bytes: Long): String {
    if (bytes <= 0) return "0 B"
    val units = listOf("B", "KB", "MB", "GB", "TB")
    var value = bytes.toDouble()
    var unit = 0
    while (value >= 1024 && unit < units.lastIndex) {
        value /= 1024
        unit++
    }
    return if (unit == 0) "$bytes B" else String.format(Locale.US, "%.1f %s", value, units[unit])
}

/** Unix seconds -> "3 分钟前". */
fun formatRelativeTime(unixSeconds: Long): String {
    if (unixSeconds <= 0) return "-"
    val delta = System.currentTimeMillis() / 1000 - unixSeconds
    return when {
        delta < 60 -> "刚刚"
        delta < 3600 -> "${delta / 60} 分钟前"
        delta < 86400 -> "${delta / 3600} 小时前"
        else -> "${delta / 86400} 天前"
    }
}

enum class Tone { Neutral, Brand, Ok, Warn, Error }

@Composable
fun tonePalette(tone: Tone): Triple<Color, Color, Color> {
    val tokens = BicycleThemeTokens.colors
    val scheme = MaterialTheme.colorScheme
    return when (tone) {
        Tone.Neutral -> Triple(
            scheme.surfaceVariant,
            scheme.onSurfaceVariant,
            tokens.cardBorder,
        )
        Tone.Brand -> Triple(
            tokens.brandContainer,
            tokens.onBrandContainer,
            tokens.brandBorder,
        )
        Tone.Ok -> Triple(
            tokens.okContainer,
            tokens.onOkContainer,
            tokens.okBorder,
        )
        Tone.Warn -> Triple(
            tokens.warnContainer,
            tokens.onWarnContainer,
            tokens.warnBorder,
        )
        Tone.Error -> Triple(
            scheme.errorContainer,
            scheme.onErrorContainer,
            scheme.error.copy(alpha = 0.35f),
        )
    }
}

/**
 * Small rounded badge for states ("已连接", "同步中", "当前", "Q4_K_M").
 */
@Composable
fun StatusChip(
    text: String,
    tone: Tone,
    modifier: Modifier = Modifier,
    withDot: Boolean = false,
    mono: Boolean = false,
) {
    val (containerTarget, contentTarget, borderTarget) = tonePalette(tone)
    val container by animateColorAsState(containerTarget, label = "chip-container")
    val content by animateColorAsState(contentTarget, label = "chip-content")
    val border by animateColorAsState(borderTarget, label = "chip-border")
    val shape = RoundedCornerShape(50)

    Row(
        modifier = modifier
            .clip(shape)
            .background(container)
            .border(1.dp, border, shape)
            .padding(horizontal = 9.dp, vertical = 3.5.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(5.dp),
    ) {
        if (withDot) {
            Box(
                Modifier
                    .size(6.dp)
                    .clip(CircleShape)
                    .background(content),
            )
        }
        Text(
            text = text,
            color = content,
            style = if (mono) {
                MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily)
            } else {
                MaterialTheme.typography.labelMedium
            },
            maxLines = 1,
        )
    }
}

/** Colored dot used for online/offline hints, optionally pulsing when active. */
@Composable
fun StatusDot(
    color: Color,
    modifier: Modifier = Modifier,
    pulsing: Boolean = false,
    size: Dp = 8.dp,
) {
    if (!pulsing) {
        Box(modifier.size(size).clip(CircleShape).background(color))
    } else {
        val transition = rememberInfiniteTransition(label = "dot-pulse")
        val ringScale by transition.animateFloat(
            initialValue = 1f,
            targetValue = 1.9f,
            animationSpec = infiniteRepeatable(
                animation = tween(1100),
                repeatMode = RepeatMode.Restart,
            ),
            label = "dot-ring-scale",
        )
        val ringAlpha by transition.animateFloat(
            initialValue = 0.45f,
            targetValue = 0f,
            animationSpec = infiniteRepeatable(
                animation = tween(1100),
                repeatMode = RepeatMode.Restart,
            ),
            label = "dot-ring-alpha",
        )
        Box(modifier.size(size * 2f), contentAlignment = Alignment.Center) {
            Box(
                Modifier
                    .size(size)
                    .scale(ringScale)
                    .clip(CircleShape)
                    .background(color.copy(alpha = ringAlpha)),
            )
            Box(
                Modifier
                    .size(size)
                    .clip(CircleShape)
                    .background(color),
            )
        }
    }
}

/**
 * Crisp bordered card used across all pages ("instrument panel" aesthetic).
 */
@Composable
fun SectionCard(
    title: String? = null,
    modifier: Modifier = Modifier,
    subtitle: String? = null,
    icon: ImageVector? = null,
    iconTone: Tone = Tone.Brand,
    highlighted: Boolean = false,
    onClick: (() -> Unit)? = null,
    trailing: (@Composable () -> Unit)? = null,
    content: @Composable ColumnScope.() -> Unit,
) {
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(18.dp)
    val borderColor = if (highlighted) {
        MaterialTheme.colorScheme.primary.copy(alpha = 0.65f)
    } else {
        tokens.cardBorder
    }
    Surface(
        modifier = modifier
            .fillMaxWidth()
            .then(
                if (onClick != null) {
                    Modifier.clip(shape).clickable(onClick = onClick)
                } else {
                    Modifier
                },
            ),
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(if (highlighted) 1.5.dp else 1.dp, borderColor),
    ) {
        Column(
            modifier = Modifier
                .padding(16.dp)
                .animateContentSize(),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            if (title != null) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    if (icon != null) {
                        LeadingIcon(icon, boxSize = 34.dp, tone = iconTone)
                    }
                    Column(Modifier.weight(1f)) {
                        Text(
                            title,
                            style = MaterialTheme.typography.titleMedium,
                            modifier = Modifier.semantics { heading() },
                        )
                        if (subtitle != null) {
                            Text(
                                subtitle,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                    trailing?.invoke()
                }
            }
            content()
        }
    }
}

/** Compact section label used above grouped cards. */
@Composable
fun SectionHeader(
    title: String,
    modifier: Modifier = Modifier,
    trailing: (@Composable RowScope.() -> Unit)? = null,
) {
    Row(
        modifier = modifier
            .fillMaxWidth()
            .padding(horizontal = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            title,
            style = MaterialTheme.typography.labelLarge,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.weight(1f).semantics { heading() },
        )
        trailing?.invoke(this)
    }
}

/** Large page heading when needed inside standalone sections. */
@Composable
fun PageTitle(text: String, subtitle: String? = null) {
    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
        Text(text, style = MaterialTheme.typography.headlineSmall)
        if (subtitle != null) {
            Text(
                subtitle,
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

/** Rounded-squircle tinted icon matching the PC console's instrument cards. */
@Composable
fun LeadingIcon(
    icon: ImageVector,
    modifier: Modifier = Modifier,
    boxSize: Dp = 38.dp,
    tone: Tone = Tone.Brand,
    tint: Color = Color.Unspecified,
    container: Color = Color.Unspecified,
) {
    val (defaultContainer, defaultTint, border) = tonePalette(tone)
    val resolvedContainer = if (container != Color.Unspecified) container else defaultContainer
    val resolvedTint = if (tint != Color.Unspecified) tint else defaultTint
    val shape = RoundedCornerShape(boxSize * 0.30f)
    Box(
        modifier = modifier
            .size(boxSize)
            .clip(shape)
            .background(resolvedContainer)
            .border(1.dp, border.copy(alpha = 0.7f), shape),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            icon,
            contentDescription = null,
            tint = resolvedTint,
            modifier = Modifier.size(boxSize * 0.52f),
        )
    }
}

/** Compact metric tile for 2-column Bento grids on dashboard screens. */
@Composable
fun BentoMetricTile(
    icon: ImageVector,
    label: String,
    value: String,
    detail: String,
    modifier: Modifier = Modifier,
    tone: Tone = Tone.Brand,
    monoValue: Boolean = false,
    progress: Float? = null,
) {
    val tokens = BicycleThemeTokens.colors
    val (_, accentColor, _) = tonePalette(tone)
    val shape = RoundedCornerShape(16.dp)
    Surface(
        modifier = modifier,
        shape = shape,
        color = tokens.cardSurface,
        border = BorderStroke(1.dp, tokens.cardBorder),
    ) {
        Column(
            modifier = Modifier.padding(14.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                LeadingIcon(icon, boxSize = 30.dp, tone = tone)
                Text(
                    label,
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Text(
                value,
                style = if (monoValue) {
                    MaterialTheme.typography.titleLarge.copy(
                        fontFamily = MonoFontFamily,
                        fontWeight = FontWeight.Bold,
                    )
                } else {
                    MaterialTheme.typography.titleLarge.copy(fontWeight = FontWeight.Bold)
                },
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            if (progress != null) {
                Box(
                    Modifier
                        .fillMaxWidth()
                        .height(4.dp)
                        .clip(RoundedCornerShape(50))
                        .background(MaterialTheme.colorScheme.surfaceVariant),
                ) {
                    Box(
                        Modifier
                            .fillMaxWidth(progress.coerceIn(0f, 1f))
                            .height(4.dp)
                            .clip(RoundedCornerShape(50))
                            .background(accentColor),
                    )
                }
            }
            Text(
                detail,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

/** One value with an icon and a caption, used in inline summary rows. */
@Composable
fun Metric(icon: ImageVector, value: String, label: String, modifier: Modifier = Modifier) {
    Column(
        modifier,
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            Icon(
                icon,
                contentDescription = null,
                modifier = Modifier.size(15.dp),
                tint = MaterialTheme.colorScheme.primary,
            )
            Text(value, style = MaterialTheme.typography.titleSmall)
        }
        Text(
            label,
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/** Icon-led settings row: title, optional subtitle, trailing content or a chevron. */
@Composable
fun SettingsRow(
    icon: ImageVector,
    title: String,
    modifier: Modifier = Modifier,
    subtitle: String? = null,
    iconTone: Tone = Tone.Brand,
    titleColor: Color = Color.Unspecified,
    onClick: (() -> Unit)? = null,
    showChevron: Boolean = onClick != null,
    trailing: (@Composable RowScope.() -> Unit)? = null,
) {
    Row(
        modifier = modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .then(if (onClick != null) Modifier.clickable(onClick = onClick) else Modifier)
            .padding(vertical = 8.dp, horizontal = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        LeadingIcon(icon, boxSize = 36.dp, tone = iconTone)
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
            Text(
                title,
                style = MaterialTheme.typography.bodyLarge.copy(fontWeight = FontWeight.Medium),
                color = titleColor,
            )
            if (subtitle != null) {
                Text(
                    subtitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        trailing?.invoke(this)
        if (showChevron) {
            Icon(
                Icons.Filled.ChevronRight,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.outline,
                modifier = Modifier.size(20.dp),
            )
        }
    }
}

/** Label on the left, value on the right, wrapping the value when long. */
@Composable
fun InfoRow(
    label: String,
    value: String,
    modifier: Modifier = Modifier,
    valueColor: Color = Color.Unspecified,
    mono: Boolean = false,
    onCopy: (() -> Unit)? = null,
    trailing: (@Composable RowScope.() -> Unit)? = null,
) {
    Row(
        modifier = modifier
            .fillMaxWidth()
            .padding(vertical = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Spacer(Modifier.width(12.dp))
        Text(
            text = value,
            style = if (mono) {
                MaterialTheme.typography.bodySmall.copy(fontFamily = MonoFontFamily)
            } else {
                MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium)
            },
            color = valueColor,
            textAlign = TextAlign.End,
            modifier = Modifier.weight(1f),
        )
        if (onCopy != null) {
            Spacer(Modifier.width(4.dp))
            IconButton(
                onClick = onCopy,
                modifier = Modifier.size(28.dp),
            ) {
                Icon(
                    Icons.Filled.ContentCopy,
                    contentDescription = "复制 $label",
                    modifier = Modifier.size(15.dp),
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        trailing?.invoke(this)
    }
}

/** Centered placeholder card for empty lists or filtered zero-results. */
@Composable
fun EmptyState(
    title: String,
    detail: String,
    modifier: Modifier = Modifier,
    icon: ImageVector? = null,
    action: (@Composable () -> Unit)? = null,
) {
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(18.dp)
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = shape,
        color = tokens.cardSurfaceSubtle,
        border = BorderStroke(1.dp, tokens.cardBorder),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(vertical = 32.dp, horizontal = 20.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            if (icon != null) {
                LeadingIcon(icon, boxSize = 44.dp, tone = Tone.Neutral)
                Spacer(Modifier.height(2.dp))
            }
            Text(title, style = MaterialTheme.typography.titleMedium)
            Text(
                detail,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
            )
            if (action != null) {
                Spacer(Modifier.height(4.dp))
                action()
            }
        }
    }
}

/** Compact 46dp search input shared by list-heavy pages. */
@Composable
fun CompactSearchBar(
    query: String,
    onQueryChange: (String) -> Unit,
    placeholder: String,
    modifier: Modifier = Modifier,
) {
    val tokens = BicycleThemeTokens.colors
    val focusManager = LocalFocusManager.current
    val shape = RoundedCornerShape(14.dp)
    BasicTextField(
        value = query,
        onValueChange = onQueryChange,
        singleLine = true,
        textStyle = MaterialTheme.typography.bodyMedium.copy(color = MaterialTheme.colorScheme.onSurface),
        cursorBrush = SolidColor(MaterialTheme.colorScheme.primary),
        keyboardOptions = KeyboardOptions(
            imeAction = ImeAction.Search,
        ),
        keyboardActions = KeyboardActions(
            onSearch = { focusManager.clearFocus() },
        ),
        modifier = modifier
            .fillMaxWidth()
            .height(46.dp)
            .clip(shape)
            .background(tokens.cardSurface)
            .border(1.dp, tokens.cardBorder, shape)
            .padding(horizontal = 12.dp),
        decorationBox = { innerTextField ->
            Row(verticalAlignment = Alignment.CenterVertically) {
                Icon(
                    Icons.Filled.Search,
                    contentDescription = null,
                    modifier = Modifier.size(18.dp),
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.width(8.dp))
                Box(Modifier.weight(1f)) {
                    if (query.isEmpty()) {
                        Text(
                            placeholder,
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    innerTextField()
                }
                if (query.isNotEmpty()) {
                    IconButton(onClick = { onQueryChange("") }, modifier = Modifier.size(28.dp)) {
                        Icon(
                            Icons.Filled.Close,
                            contentDescription = "清空搜索",
                            modifier = Modifier.size(16.dp),
                            tint = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }
        },
    )
}

/** Thin spacer used between sections inside a card. */
@Composable
fun Gap(height: Int = 8) {
    Spacer(Modifier.height(height.dp))
}

/**
 * Structured diagnostic callout shown while the service is running but the
 * router link cannot be established.
 */
@Composable
fun LinkDiagnostics(
    attempts: Int,
    lastError: String,
    retryInMs: Long = 0,
    modifier: Modifier = Modifier,
) {
    if (attempts <= 0 && lastError.isEmpty()) return
    val tokens = BicycleThemeTokens.colors
    val shape = RoundedCornerShape(12.dp)
    val hint = linkHint(lastError)

    Column(
        modifier = modifier
            .fillMaxWidth()
            .clip(shape)
            .background(tokens.warnContainer.copy(alpha = 0.65f))
            .border(1.dp, tokens.warnBorder, shape)
            .padding(12.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Icon(
                Icons.Filled.ErrorOutline,
                contentDescription = null,
                tint = tokens.onWarnContainer,
                modifier = Modifier.size(16.dp),
            )
            val seconds = ((retryInMs + 999) / 1000).toInt()
            Text(
                when {
                    attempts > 0 && seconds > 0 -> "连接重试第 $attempts 次 · ${seconds}s 后再次尝试"
                    attempts > 0 -> "连接重试第 $attempts 次 · 正在自动重连"
                    else -> "连接诊断"
                },
                style = MaterialTheme.typography.labelLarge,
                color = tokens.onWarnContainer,
            )
        }
        if (hint != null) {
            Text(
                hint,
                style = MaterialTheme.typography.bodySmall.copy(fontWeight = FontWeight.Medium),
                color = MaterialTheme.colorScheme.onSurface,
            )
        }
        if (lastError.isNotEmpty()) {
            Text(
                lastError,
                style = MaterialTheme.typography.labelSmall.copy(fontFamily = MonoFontFamily),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
        }
        Text(
            "排查建议：确认同一局域网 Wi-Fi · PC 控制台已运行 · 防火墙放行 TCP 8444 / UDP 37020",
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/** Turns the raw transport error into one actionable sentence (null = no idea). */
fun linkHint(error: String): String? {
    val text = error.lowercase()
    return when {
        text.contains("refused") ->
            "PC 端拒绝了连接：确认 PC 控制台已启动，地址和端口正确。"
        text.contains("timed out") || text.contains("timeout") || text.contains("deadline") ->
            "连接超时：确认手机与 PC 在同一 Wi-Fi，Windows 防火墙放行 8444。"
        text.contains("unreachable") || text.contains("no route") ->
            "地址不可达：PC 可能换了 IP，点「重连」或重新搜索路由器。"
        text.contains("certificate") || text.contains("tls") || text.contains("handshake") ->
            "TLS 握手失败：证书指纹不匹配，PC 可能重装过，需要重新扫码配对。"
        text.contains("unauthenticated") || text.contains("invalid credential") ->
            "认证失败：配对已失效，请在「配对与连接」页重新扫码。"
        text.contains("protocol version") || text.contains("failed_precondition") ->
            "协议版本不一致：请升级 App 或 PC 端。"
        text.contains("resource exhausted") ->
            "失败次数过多，PC 端暂时冷却，稍后会自动重试。"
        else -> null
    }
}

/**
 * Runs [onTick] immediately and then every [intervalMs] while the host is
 * RESUMED, and stops while it is paused or in the background.
 */
@Composable
fun PollWhileResumed(intervalMs: Long, onTick: () -> Unit) {
    val tick by rememberUpdatedState(onTick)
    val scope = rememberCoroutineScope()
    LifecycleResumeEffect(intervalMs) {
        val job = scope.launch {
            while (true) {
                tick()
                delay(intervalMs)
            }
        }
        onPauseOrDispose { job.cancel() }
    }
}

/**
 * The app-wide confirmation dialog: same shape and button order everywhere,
 * with an error-colored confirm button for destructive actions.
 */
@Composable
fun ConfirmDialog(
    title: String,
    text: String,
    onConfirm: () -> Unit,
    onDismiss: () -> Unit,
    confirmLabel: String = "确定",
    dismissLabel: String = "取消",
    destructive: Boolean = false,
) {
    val haptics = LocalHapticFeedback.current
    val tokens = BicycleThemeTokens.colors
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = tokens.cardSurface,
        title = { Text(title, style = MaterialTheme.typography.titleLarge) },
        text = {
            Text(
                text,
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        },
        confirmButton = {
            TextButton(
                onClick = {
                    if (destructive) {
                        haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                    }
                    onConfirm()
                },
                colors = if (destructive) {
                    ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.error)
                } else {
                    ButtonDefaults.textButtonColors()
                },
            ) { Text(confirmLabel) }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text(dismissLabel) }
        },
    )
}
