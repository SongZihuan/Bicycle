package dev.bicycle.app.permissions

import android.content.Context
import dev.bicycle.app.ui.UiMessages
import dev.bicycle.app.worker.WorkerService

/**
 * Permission-gated UI actions.
 *
 * Every model download and every worker service start/restart/switch goes
 * through here: missing shared-storage access is requested first and the
 * action runs only after the user grants it. Missing notification permission
 * is requested too (recommended, not blocking service start).
 */
object PermissionActions {
    /** Runs [onGranted] now or asks for shared storage first. */
    fun ensureStorage(
        context: Context,
        onDenied: (() -> Unit)? = null,
        onGranted: () -> Unit,
    ) {
        if (AppPermissions.hasStorage(context)) {
            onGranted()
        } else {
            PermissionRequests.request(
                permission = AppPermission.Storage,
                onGranted = onGranted,
                onDenied = onDenied,
            )
        }
    }

    /**
     * Requests missing shared-storage (required) and notification (optional)
     * permissions in order. Storage denial invokes [onBlocked] and never runs
     * the action; notification denial still proceeds.
     */
    fun ensureStartPermissions(
        context: Context,
        onBlocked: () -> Unit,
        onReady: () -> Unit,
    ) {
        val missing = buildList {
            if (!AppPermissions.hasStorage(context)) add(AppPermission.Storage)
            if (!AppPermissions.hasNotifications(context)) add(AppPermission.Notification)
        }
        if (missing.isEmpty()) {
            onReady()
            return
        }
        fun enqueue(index: Int) {
            if (index >= missing.size) {
                onReady()
                return
            }
            val permission = missing[index]
            PermissionRequests.request(
                permission = permission,
                onGranted = { enqueue(index + 1) },
                onDenied = {
                    if (permission == AppPermission.Storage) onBlocked()
                    else enqueue(index + 1)
                },
            )
        }
        enqueue(0)
    }

    /** App startup/auto-reconnect: request missing permissions, then run [action]. */
    fun onAppStarted(context: Context, action: () -> Unit) {
        ensureStartPermissions(
            context = context,
            onBlocked = { UiMessages.show("需要共享存储授权后才能连接推理服务") },
            onReady = action,
        )
    }

    fun startService(context: Context) {
        ensureStartPermissions(
            context = context,
            onBlocked = { UiMessages.show("需要共享存储授权后才能启动推理服务") },
            onReady = { WorkerService.start(context) },
        )
    }

    fun restartService(context: Context) {
        ensureStartPermissions(
            context = context,
            onBlocked = { UiMessages.show("需要共享存储授权后才能重启推理服务") },
            onReady = { WorkerService.restart(context) },
        )
    }

    fun startOrRestartService(context: Context) {
        ensureStartPermissions(
            context = context,
            onBlocked = { UiMessages.show("需要共享存储授权后才能启动推理服务") },
            onReady = {
                if (WorkerService.running) WorkerService.restart(context) else WorkerService.start(context)
            },
        )
    }

    fun switchModel(context: Context, modelId: String) {
        ensureStartPermissions(
            context = context,
            onBlocked = { UiMessages.show("需要共享存储授权后才能切换模型") },
            onReady = { WorkerService.switchModel(context, modelId) },
        )
    }

    /** Model download: storage authorization must succeed before syncing starts. */
    fun requestModelSync(
        context: Context,
        modelId: String,
        displayName: String,
        sizeBytes: Long,
        onScheduled: () -> Unit = {},
    ) {
        ensureStartPermissions(
            context = context,
            onBlocked = { UiMessages.show("需要共享存储授权，授权成功后再开始下载模型") },
            onReady = {
                val ok = WorkerService.requestModelSync(context, modelId, displayName, sizeBytes)
                if (ok) {
                    onScheduled()
                } else {
                    UiMessages.show("共享存储未就绪，无法开始下载模型")
                }
            },
        )
    }

    fun resumeSync(context: Context, modelId: String) {
        ensureStartPermissions(
            context = context,
            onBlocked = { UiMessages.show("需要共享存储授权后才能继续模型同步") },
            onReady = { WorkerService.resumeSync(context, modelId) },
        )
    }
}
