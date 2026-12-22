package dev.bicycle.app.state

import dev.bicycle.app.ui.screens.formatEta
import dev.bicycle.app.ui.screens.formatSpeed
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class SyncTasksTest {
    @Test
    fun percentAndEtaFollowProgressAndSpeed() {
        val task = SyncTask(
            modelId = "m1",
            displayName = "Model 1",
            receivedBytes = 50,
            totalBytes = 200,
            speedBps = 50.0,
        )
        assertEquals(25, task.percent)
        assertEquals(3L, task.etaSeconds)
        // A finished transfer has no remaining time.
        assertNull(task.copy(receivedBytes = 200).etaSeconds)
        // Unknown size or speed means no ETA.
        assertNull(task.copy(speedBps = 0.0).etaSeconds)
        assertNull(task.copy(totalBytes = 0).etaSeconds)
    }

    @Test
    fun percentIsZeroWithoutATotal() {
        assertEquals(0, SyncTask(modelId = "m", displayName = "M", receivedBytes = 10).percent)
    }

    @Test
    fun speedAndEtaAreHumanReadable() {
        assertEquals("-", formatSpeed(0.0))
        assertEquals("100 B/s", formatSpeed(100.0))
        assertEquals("1.0 KB/s", formatSpeed(1024.0))
        assertEquals("2.5 MB/s", formatSpeed(2.5 * 1024 * 1024))
        assertEquals("剩 42 秒", formatEta(42))
        assertEquals("剩 1 分 5 秒", formatEta(65))
        assertEquals("剩 1 小时 4 分", formatEta(3_840))
        assertNull(formatEta(null))
        assertNull(formatEta(0))
    }
}
