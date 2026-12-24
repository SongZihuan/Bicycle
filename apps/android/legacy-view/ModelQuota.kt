package dev.bicycle.app

import android.os.StatFs
import java.io.File

/**
 * Disk budget for synced models (docs/architecture.md D4):
 * `min(configured, available - reserve)`.
 *
 * The reserve keeps Android and other apps from running out of space, while
 * the configured cap stops Bicycle from filling a large phone just because
 * space is free. A bigger quota means the LRU no longer evicts models between
 * switches, which is what forces full re-downloads.
 */
object ModelQuota {
    /** Upper bound for synced models on this device. */
    const val CONFIGURED_BYTES: Long = 20L * 1024 * 1024 * 1024

    /** Space left to the rest of the system. */
    const val RESERVE_BYTES: Long = 10L * 1024 * 1024 * 1024

    /** Effective quota for [availableBytes] of free space. */
    fun effective(
        availableBytes: Long,
        configured: Long = CONFIGURED_BYTES,
        reserve: Long = RESERVE_BYTES,
    ): Long = minOf(configured, (availableBytes - reserve).coerceAtLeast(0L))

    /**
     * Quota for the volume holding [dir]. Falls back to the configured cap
     * when the platform cannot report free space.
     */
    fun forDirectory(dir: File?): Long {
        if (dir == null) return CONFIGURED_BYTES
        val available = runCatching { StatFs(dir.absolutePath).availableBytes }.getOrNull()
            ?: return CONFIGURED_BYTES
        return effective(available)
    }
}
