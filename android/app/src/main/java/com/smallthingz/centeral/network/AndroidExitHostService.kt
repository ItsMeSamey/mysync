package com.smallthingz.centeral.network

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.net.Uri
import com.smallthingz.centeral.MainActivity
import com.smallthingz.centeral.RustBridge

/** User-started socket host. This service owns no Android VPN preparation or TUN. */
class AndroidExitHostService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == STOP) {
            val token = intent.data?.takeIf { it.scheme == STOP_SCHEME && it.authority == STOP_AUTHORITY }?.lastPathSegment
            if (token != null) VpnRun.stopOwnedExitHost(this, token)
            if (!VpnRun.hasAttachedExitHost(this)) stopSelf(startId)
            return START_NOT_STICKY
        }
        val slot = if (intent?.action == START) VpnRun.attachExitHost(intent.getStringExtra("slot"), this) else null
        if (slot == null) {
            if (!VpnRun.hasAttachedExitHost(this)) stopSelf(startId)
            return START_NOT_STICKY
        }
        try {
            RustBridge.initialize(applicationContext)
            getSystemService(NotificationManager::class.java).createNotificationChannel(
                NotificationChannel(CHANNEL, "Internet sharing", NotificationManager.IMPORTANCE_LOW),
            )
            val message = notification(slot.token)
            if (Build.VERSION.SDK_INT >= 34) startForeground(NOTIFICATION, message, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
            else startForeground(NOTIFICATION, message)
            check(VpnRun.launchExitHost(slot))
        } catch (_: Exception) {
            VpnRun.exitHostUnstarted(slot, "Android did not allow Internet sharing to start.")
            finishOwned()
        }
        return START_NOT_STICKY
    }

    private fun notification(token: String): Notification {
        val open = PendingIntent.getActivity(this, NOTIFICATION,
            Intent(this, MainActivity::class.java).setAction(CenteralVpnService.OPEN)
                .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        val stop = PendingIntent.getService(this, NOTIFICATION,
            Intent(this, AndroidExitHostService::class.java).setAction(STOP)
                .setData(Uri.Builder().scheme(STOP_SCHEME).authority(STOP_AUTHORITY).appendPath(token).build()),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_notify_sync_noanim)
            .setContentTitle("Centeral Internet sharing")
            .setContentText("Manage requests and approved access in Centeral")
            .setContentIntent(open)
            .setOngoing(true)
            .addAction(Notification.Action.Builder(null, "Stop", stop).build())
            .build()
    }

    internal fun finishOwned() { stopForeground(STOP_FOREGROUND_REMOVE); stopSelf() }

    override fun onDestroy() {
        VpnRun.stopOwnedExitHost(this)
        super.onDestroy()
    }

    companion object {
        internal const val START = "com.smallthingz.centeral.network.EXIT_HOST_START"
        private const val STOP_SCHEME = "centeral-exit-host"
        private const val STOP_AUTHORITY = "stop"
        private const val STOP = "com.smallthingz.centeral.network.EXIT_HOST_STOP"
        private const val CHANNEL = "centeral_internet_sharing"
        private const val NOTIFICATION = 43018
    }
}
