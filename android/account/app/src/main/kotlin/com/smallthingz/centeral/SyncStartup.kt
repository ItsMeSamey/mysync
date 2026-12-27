package com.smallthingz.centeral

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.os.Build
import java.io.File

internal const val NETWORK_PERMISSION = "android.permission.ACCESS_LOCAL_NETWORK"

internal fun Context.rememberSync(enabled: Boolean) =
    getSharedPreferences("sync", Context.MODE_PRIVATE).edit().putBoolean("enabled", enabled).apply()

// An existing account without a preference follows the same default as a new one.
internal fun Context.syncEnabled() =
    getSharedPreferences("sync", Context.MODE_PRIVATE).getBoolean("enabled", true)

internal fun Context.localNetworkAllowed() =
    Build.VERSION.SDK_INT < 37 || checkSelfPermission(NETWORK_PERMISSION) == PERMISSION_GRANTED

internal fun Context.hasAccount() = File(filesDir, "config/centeral").let {
    File(it, "account.json").isFile || File(it, "account.pairing-pending.json").isFile
}

internal fun Context.syncAllowed() = syncEnabled() && localNetworkAllowed() && hasAccount()

class SyncStartup : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != Intent.ACTION_BOOT_COMPLETED && intent.action != Intent.ACTION_MY_PACKAGE_REPLACED) return
        if (!context.syncAllowed()) return
        try {
            context.startForegroundService(Intent(context, PeerService::class.java))
        } catch (_: IllegalStateException) {
            // Background launch restricted. The next foreground launch checks again.
        } catch (_: SecurityException) {
            // Permission withdrawn during startup.
        }
    }
}
