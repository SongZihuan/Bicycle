package dev.bicycle.app.worker

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import dev.bicycle.app.ModelStorage
import dev.bicycle.app.pairing.PairingStore

/**
 * Brings the worker back after a reboot or an app update when the user left
 * it running.
 *
 * Starting a foreground service from BOOT_COMPLETED is allowed, but Android 15+
 * forbids the dataSync type there; [WorkerService] drops it for boot starts.
 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        when (intent.action) {
            Intent.ACTION_BOOT_COMPLETED, Intent.ACTION_MY_PACKAGE_REPLACED -> {
                val store = PairingStore(context)
                if (store.paired && (store.wantsRunning || store.autoStart) &&
                    ModelStorage.isReady(context)
                ) {
                    WorkerService.start(context, fromBoot = true)
                }
            }
        }
    }
}
