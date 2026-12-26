package dev.bicycle.app.state

import dev.bicycle.app.ui.screens.formatEta
import dev.bicycle.app.ui.screens.formatSpeed
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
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

    private fun task(
        id: String = "m1",
        state: SyncTaskState = SyncTaskState.Queued,
        userPaused: Boolean = false,
        requestedAt: Long = 1_000L,
        lastProgressAt: Long = 1_000L,
        total: Long = 1_000L,
    ) = SyncTask(
        modelId = id,
        displayName = id,
        state = state,
        totalBytes = total,
        userPaused = userPaused,
        requestedAt = requestedAt,
        lastProgressAt = lastProgressAt,
        updatedAt = requestedAt,
    )

    private fun pcInfo(
        id: String = "m1",
        state: String = "downloading",
        error: String = "",
        received: Long = 0L,
        downloaded: Boolean = false,
    ) = RepoModelInfo(
        id = id,
        displayName = id,
        quant = "Q4_K_M",
        sizeBytes = 1_000L,
        nCtxMax = 0,
        nCtxDefault = 0,
        downloaded = downloaded,
        installed = false,
        downloadState = state,
        downloadError = error,
        pcReceivedBytes = received,
    )

    @Test
    fun dispatchedTaskWaitsForPcUntilFirstProgressFrame() {
        val now = 100_000L
        val dispatched = listOf(task()).map {
            it.copy(state = SyncTaskState.WaitingPc, requestedAt = now, lastProgressAt = now)
        }
        // WaitingPc occupies the queue slot so a second ModelWanted is not sent.
        assertNull(SyncTasks.nextQueuedFrom(dispatched, holdUntilMs = 0L, now = now))

        // Still alive well past the old 60s stall window while the PC downloads.
        val aliveAt = now + SyncTasks.STALL_TIMEOUT_MS + 60_000L
        val merged = SyncTasks.mergePcStateList(
            dispatched,
            listOf(pcInfo(state = "downloading", received = 400)),
            repoError = "",
            now = aliveAt,
        )
        assertEquals(SyncTaskState.WaitingPc, merged[0].state)
        assertEquals(400L, merged[0].pcReceivedBytes)
        assertEquals(aliveAt, merged[0].lastProgressAt)

        val frame = SyncStatus("m1", 50, 1_000, "downloading", "", "http://pc:8443/models/m1/m.gguf")
        val downloading = SyncTasks.foldProgress(merged, frame, aliveAt + 1_000L)
        assertEquals(SyncTaskState.Downloading, downloading[0].state)
        assertEquals(50L, downloading[0].receivedBytes)
    }

    @Test
    fun pcDownloadFailureFailsWaitingTaskWithPcReason() {
        val waiting = listOf(task(state = SyncTaskState.WaitingPc, requestedAt = 10_000L, lastProgressAt = 10_000L))
        val merged = SyncTasks.mergePcStateList(
            waiting,
            listOf(pcInfo(state = "failed", error = "all sources unreachable")),
            repoError = "",
            now = 20_000L,
        )
        assertEquals(SyncTaskState.Failed, merged[0].state)
        assertTrue(merged[0].error.contains("all sources unreachable"))
    }

    @Test
    fun routerModelWantedErrorFailsWaitingTaskEvenWithoutRepoMatch() {
        val waiting = listOf(task(state = SyncTaskState.WaitingPc))
        val merged = SyncTasks.mergePcStateList(
            waiting,
            models = null,
            repoError = "电脑端下载失败：连接超时",
            now = 20_000L,
        )
        assertEquals(SyncTaskState.Failed, merged[0].state)
        assertEquals("电脑端下载失败：连接超时", merged[0].error)
    }

    @Test
    fun downloadStallTimeoutIsThreeMinutesNotOneMinute() {
        val downloading = listOf(
            task(state = SyncTaskState.Downloading, requestedAt = 1_000L, lastProgressAt = 1_000L),
        )
        val after61s = 1_000L + 61_000L
        assertEquals(SyncTaskState.Downloading, SyncTasks.tickList(downloading, after61s)[0].state)

        val after181s = 1_000L + SyncTasks.STALL_TIMEOUT_MS + 1_000L
        val expired = SyncTasks.tickList(downloading, after181s)[0]
        assertEquals(SyncTaskState.Failed, expired.state)
        assertTrue(expired.error.isNotEmpty())
    }

    @Test
    fun cancelledSyncRequeuesUnlessUserPaused() {
        val running = listOf(task(state = SyncTaskState.Downloading, userPaused = false))
        val cancelled = SyncStatus("m1", 0, 0, "failed", "cancelled", "")
        val resumed = SyncTasks.foldProgress(running, cancelled, 5_000L)
        assertEquals(SyncTaskState.Queued, resumed[0].state)

        val userPaused = listOf(task(state = SyncTaskState.Paused, userPaused = true))
        val stillPaused = SyncTasks.foldProgress(userPaused, cancelled, 6_000L)
        assertEquals(SyncTaskState.Paused, stillPaused[0].state)
    }

    @Test
    fun lateProgressFrameDoesNotRestartUserPausedTask() {
        val paused = listOf(task(state = SyncTaskState.Paused, userPaused = true))
        val late = SyncStatus("m1", 100, 1_000, "downloading", "", "")
        assertEquals(paused, SyncTasks.foldProgress(paused, late, 9_000L))
    }

    @Test
    fun sessionStopRequeuesWaitingPcTasks() {
        val list = listOf(task(state = SyncTaskState.WaitingPc))
        val reset = list.map { if (it.waiting && it.state != SyncTaskState.Queued) it.copy(state = SyncTaskState.Queued) else it }
        assertNotNull(SyncTasks.nextQueuedFrom(reset, holdUntilMs = 0L, now = 10_000L))
    }

    @Test
    fun staleDoneTaskIsDemotedWhenModelIsMissingFromModelStore() {
        val list = listOf(
            task(id = "missing", state = SyncTaskState.Done),
            task(id = "present", state = SyncTaskState.Done),
            task(id = "missing", state = SyncTaskState.Queued),
        )
        val reconciled = SyncTasks.reconcileInstalledList(list, setOf("present"), now = 5_000L)

        assertEquals(SyncTaskState.Failed, reconciled[0].state)
        assertTrue(reconciled[0].error.isNotEmpty())
        assertEquals(SyncTaskState.Done, reconciled[1].state)
        assertEquals(SyncTaskState.Queued, reconciled[2].state)
    }
}
