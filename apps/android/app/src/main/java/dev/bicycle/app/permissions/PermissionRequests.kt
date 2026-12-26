package dev.bicycle.app.permissions

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import java.util.concurrent.atomic.AtomicLong

/**
 * One deferred user action waiting for a permission request to finish.
 *
 * [onGranted] runs only after the permission is actually granted; [onDenied]
 * runs when the user returns/denies without granting it.
 */
data class PendingPermissionRequest(
    val id: Long,
    val permission: AppPermission,
    val onGranted: () -> Unit,
    val onDenied: (() -> Unit)? = null,
)

/**
 * Process-wide queue of permission-gated actions.
 *
 * Screens and [PermissionActions] enqueue a request; the Compose host
 * ([PermissionRequestHost]) owns the ActivityResult launchers and resolves the
 * request when the user returns from the system dialog/settings page.
 */
object PermissionRequests {
    // Seeded from process uptime so restored saved-state ids cannot collide
    // with requests created after a process restart.
    private val nextId = AtomicLong(System.nanoTime())
    private val _pending = MutableStateFlow<List<PendingPermissionRequest>>(emptyList())
    val pending: StateFlow<List<PendingPermissionRequest>> = _pending.asStateFlow()

    fun request(
        permission: AppPermission,
        onGranted: () -> Unit,
        onDenied: (() -> Unit)? = null,
    ): Long {
        val id = nextId.getAndIncrement()
        _pending.update { it + PendingPermissionRequest(id, permission, onGranted, onDenied) }
        return id
    }

    fun find(id: Long): PendingPermissionRequest? =
        _pending.value.firstOrNull { it.id == id }

    fun remove(id: Long) {
        _pending.update { list -> list.filterNot { it.id == id } }
    }
}
