package dev.bicycle.app.ui.components

import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.animateContentSize
import androidx.compose.foundation.background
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
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ElevatedCard
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LifecycleResumeEffect
import dev.bicycle.app.ui.theme.LocalDarkTheme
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

/**
 * Small rounded label for states ("已连接", "同步中", "当前").
 * Ok/Warn use semantic colors because the Material scheme only has error.
 */
@Composable
fun StatusChip(text: String, tone: Tone, modifier: Modifier = Modifier) {
    val dark = LocalDarkTheme.current
    val (containerTarget, contentTarget) = when (tone) {
        Tone.Neutral -> MaterialTheme.colorScheme.surfaceVariant to MaterialTheme.colorScheme.onSurfaceVariant
        Tone.Brand -> MaterialTheme.colorScheme.primaryContainer to MaterialTheme.colorScheme.onPrimaryContainer
        Tone.Ok ->
            if (dark) Color(0xFF173A1F) to Color(0xFF9BE7A8)
            else Color(0xFFD7F5DC) to Color(0xFF0F5320)
        Tone.Warn ->
            if (dark) Color(0xFF3E2E00) to Color(0xFFFFD66B)
            else Color(0xFFFFF0C2) to Color(0xFF6B4E00)
        Tone.Error -> MaterialTheme.colorScheme.errorContainer to MaterialTheme.colorScheme.onErrorContainer
    }
    // Tone changes (连接中 -> 已连接) fade instead of snapping.
    val container by animateColorAsState(containerTarget, label = "chip-container")
    val content by animateColorAsState(contentTarget, label = "chip-content")
    Text(
        text = text,
        color = content,
        style = MaterialTheme.typography.labelMedium,
        modifier = modifier
            .clip(RoundedCornerShape(50))
            .background(container)
            .padding(horizontal = 10.dp, vertical = 4.dp),
    )
}

/** Colored dot used for online/offline hints. */
@Composable
fun StatusDot(color: Color, modifier: Modifier = Modifier) {
    Box(modifier.size(10.dp).clip(CircleShape).background(color))
}

/** Titled card; every page section uses this so spacing stays uniform. */
@Composable
fun SectionCard(
    title: String? = null,
    modifier: Modifier = Modifier,
    icon: ImageVector? = null,
    trailing: (@Composable () -> Unit)? = null,
    content: @Composable ColumnScope.() -> Unit,
) {
    ElevatedCard(modifier = modifier.fillMaxWidth()) {
        Column(
            // Progress, diagnostics and sync details appear in place: animate
            // the height change so the page does not jump.
            modifier = Modifier.padding(16.dp).animateContentSize(),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            if (title != null) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    if (icon != null) LeadingIcon(icon, boxSize = 34.dp)
                    Text(
                        title,
                        style = MaterialTheme.typography.titleMedium,
                        modifier = Modifier.weight(1f).semantics { heading() },
                    )
                    trailing?.invoke()
                }
            }
            content()
        }
    }
}

/** Large page heading shown under the app bar. */
@Composable
fun PageTitle(text: String, subtitle: String? = null) {
    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
        Text(text, style = MaterialTheme.typography.headlineMedium)
        if (subtitle != null) {
            Text(
                subtitle,
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

/** Circular tinted icon used at the start of cards and rows. */
@Composable
fun LeadingIcon(
    icon: ImageVector,
    modifier: Modifier = Modifier,
    boxSize: Dp = 40.dp,
    tint: Color = MaterialTheme.colorScheme.primary,
    container: Color = MaterialTheme.colorScheme.primaryContainer,
) {
    Box(
        modifier = modifier.size(boxSize).clip(CircleShape).background(container),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            icon,
            contentDescription = null,
            tint = tint,
            modifier = Modifier.size(boxSize * 0.55f),
        )
    }
}

/** One value with an icon and a caption, used in rows of two or three. */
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
    onClick: (() -> Unit)? = null,
    // Rows whose trailing slot is a control (switch, button) should not also
    // show the "navigates somewhere" chevron.
    showChevron: Boolean = onClick != null,
    trailing: (@Composable RowScope.() -> Unit)? = null,
) {
    Row(
        modifier = modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .then(if (onClick != null) Modifier.clickable(onClick = onClick) else Modifier)
            .padding(vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        LeadingIcon(icon, boxSize = 38.dp)
        Column(Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.bodyLarge)
            if (subtitle != null) {
                Text(
                    subtitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        trailing?.invoke(this)
        if (showChevron) {
            Icon(
                Icons.Filled.ChevronRight,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.onSurfaceVariant,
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
    // Optional action after the value (copy button, link…).
    trailing: (@Composable RowScope.() -> Unit)? = null,
) {
    Row(
        modifier = modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Spacer(Modifier.width(12.dp))
        // The value takes the remaining width and wraps instead of pushing
        // the label off-screen (endpoints and model ids can be long).
        Text(
            text = value,
            style = MaterialTheme.typography.bodyMedium,
            color = valueColor,
            textAlign = TextAlign.End,
            modifier = Modifier.weight(1f),
        )
        trailing?.invoke(this)
    }
}

/** Centered placeholder for empty lists. */
@Composable
fun EmptyState(title: String, detail: String, modifier: Modifier = Modifier) {
    Column(
        modifier = modifier.fillMaxWidth().padding(vertical = 32.dp, horizontal = 16.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Text(title, style = MaterialTheme.typography.titleSmall)
        Text(
            detail,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            textAlign = TextAlign.Center,
        )
    }
}

/** Thin spacer used between sections inside a card. */
@Composable
fun Gap(height: Int = 8) {
    Spacer(Modifier.height(height.dp))
}

/**
 * Why the worker link keeps failing plus what to check next.
 *
 * Shown while the service is running but the router is unreachable, so the
 * page never sits on an endless "正在连接…" without an explanation.
 */
@Composable
fun LinkDiagnostics(
    attempts: Int,
    lastError: String,
    retryInMs: Long = 0,
    modifier: Modifier = Modifier,
) {
    if (attempts <= 0 && lastError.isEmpty()) return
    Column(modifier = modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        if (attempts > 0) {
            val seconds = ((retryInMs + 999) / 1000).toInt()
            Text(
                if (seconds > 0) {
                    "已连续重试 $attempts 次 · 约 $seconds 秒后自动重试"
                } else {
                    "已连续重试 $attempts 次 · 正在自动重连"
                },
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        linkHint(lastError)?.let { hint ->
            Text(
                hint,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.error,
            )
        }
        if (lastError.isNotEmpty()) {
            Text(
                "错误详情：$lastError",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 3,
                overflow = TextOverflow.Ellipsis,
            )
        }
        Text(
            "请确认：手机与 PC 在同一 Wi-Fi；PC 控制台已启动；Windows 防火墙放行 8444 (TCP) 与 37020 (UDP)。",
            style = MaterialTheme.typography.bodySmall,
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
 *
 * Screens used to poll in a bare `LaunchedEffect`, which kept reading battery,
 * temperature and JNI state while the app was hidden. The latest lambda is
 * always used, so callers do not need to remember it.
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
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(title) },
        text = { Text(text) },
        confirmButton = {
            TextButton(
                onClick = {
                    // Destructive confirms get a short haptic so the tap is
                    // felt even when the dialog closes instantly.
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
