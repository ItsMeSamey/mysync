package com.smallthingz.centeralsync

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import java.util.concurrent.TimeUnit

internal class CenteralAccessGate(private val activity: ComponentActivity, private val changed: () -> Unit) : AutoCloseable {
    var access = ProviderAccess.read(activity)
        private set
    private var error: String? = null
    private val permission = activity.activityResultRegistry.register("centeralsync.permission", activity,
        ActivityResultContracts.RequestPermission()) { refresh() }

    fun refresh() {
        access = ProviderAccess.read(activity)
        changed()
    }

    private fun attempt(fallback: String, block: () -> Unit) {
        try { block() } catch (failure: Exception) {
            error = failure.message ?: fallback
            changed()
        }
    }

    fun bind(rows: SyncRows, pickerError: String?, cancelEnabled: Boolean, cancelPicker: (() -> Unit)?,
             info: SyncRows.() -> Unit) = rows.update {
        label("app", BuildConfig.APP_DISPLAY_NAME, title = true)
        label("access", access.explanation)
        info()
        listOfNotNull(error, pickerError).distinct().forEachIndexed { i, message ->
            label("error$i", message, error = true)
        }
        if (access.installed) {
            action("grant", "Grant access", recipe = theme.appearance.buttons.filled) {
                refresh()
                if (access.installed && !access.granted) attempt("Cannot request Centeral access") {
                    permission.launch(ProviderAccess.PERMISSION)
                }
            }
            action("settings", "App settings") { attempt("Cannot open this app on the device") {
                activity.startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:${activity.packageName}")))
            } }
        }
        activity.packageManager.getLaunchIntentForPackage(ProviderAccess.PACKAGE)?.let { intent ->
            action("open", "Open ${BuildConfig.CENTERAL_PROVIDER_NAME}") {
                attempt("Cannot open this app on the device") { activity.startActivity(intent) }
            }
        }
        action("retry", "Retry", recipe = theme.appearance.buttons.filled, click = ::refresh)
        cancelPicker?.let { action("cancel", "Cancel folder selection", cancelEnabled, click = it) }
    }

    override fun close() = permission.unregister()
}

internal fun schedulePeriodicSync(context: Context) {
    WorkManager.getInstance(context).enqueueUniquePeriodicWork("centeralsync", ExistingPeriodicWorkPolicy.UPDATE,
        PeriodicWorkRequestBuilder<SyncWorker>(15, TimeUnit.MINUTES).build())
}
