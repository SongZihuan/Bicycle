package dev.bicycle.app

import dev.bicycle.app.ui.components.formatBytes
import dev.bicycle.app.ui.components.formatRelativeTime
import org.junit.Assert.assertEquals
import org.junit.Test

class FormatTest {
    @Test
    fun bytesUseBinaryUnits() {
        assertEquals("0 B", formatBytes(0))
        assertEquals("0 B", formatBytes(-1))
        assertEquals("512 B", formatBytes(512))
        assertEquals("1.0 KB", formatBytes(1024))
        assertEquals("1.5 MB", formatBytes(1024L * 1024 * 3 / 2))
        assertEquals("2.0 GB", formatBytes(2L * 1024 * 1024 * 1024))
    }

    @Test
    fun relativeTimeBuckets() {
        val now = System.currentTimeMillis() / 1000
        assertEquals("-", formatRelativeTime(0))
        assertEquals("刚刚", formatRelativeTime(now - 10))
        assertEquals("2 分钟前", formatRelativeTime(now - 130))
        assertEquals("3 小时前", formatRelativeTime(now - 3 * 3600 - 60))
        assertEquals("2 天前", formatRelativeTime(now - 2 * 86400 - 60))
    }
}
