package dev.bicycle.app.permissions

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PermissionRequestsTest {
    @Test
    fun requestsAreQueuedInOrderAndCanBeRemoved() {
        var granted = 0
        val first = PermissionRequests.request(
            permission = AppPermission.Storage,
            onGranted = { granted++ },
        )
        val second = PermissionRequests.request(
            permission = AppPermission.Notification,
            onGranted = { granted += 10 },
            onDenied = { granted += 100 },
        )
        try {
            val pending = PermissionRequests.pending.value.filter { it.id == first || it.id == second }
            assertEquals(listOf(first, second), pending.map { it.id })

            val foundFirst = PermissionRequests.find(first)
            assertEquals(AppPermission.Storage, foundFirst?.permission)
            foundFirst?.onGranted?.invoke()
            PermissionRequests.remove(first)
            assertNull(PermissionRequests.find(first))

            val foundSecond = PermissionRequests.find(second)
            assertEquals(AppPermission.Notification, foundSecond?.permission)
            foundSecond?.onDenied?.invoke()
            PermissionRequests.remove(second)
            assertNull(PermissionRequests.find(second))
            assertEquals(101, granted)
            assertTrue(PermissionRequests.pending.value.none { it.id == first || it.id == second })
        } finally {
            PermissionRequests.remove(first)
            PermissionRequests.remove(second)
        }
    }
}
