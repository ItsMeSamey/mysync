package com.smallthingz.centeral

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.IBinder
import androidx.core.content.ContextCompat
import androidx.core.app.NotificationCompat

class CenteralBackgroundService : Service() {
    override fun onCreate() {
        super.onCreate()
        RustBridge.initialize(this)
        startForeground(NOTIFICATION_ID, providerNotification())
        Thread({
            runCatching { RustBridge.nativeBootstrap(filesDir.absolutePath) }
                .onFailure { android.util.Log.e("Centeral", "provider bootstrap failed", it) }
        }, "centeral-bootstrap").start()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int = START_STICKY

    override fun onBind(intent: Intent?): IBinder? = null

    private fun providerNotification(): Notification {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "Centeral provider", NotificationManager.IMPORTANCE_LOW),
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.stat_notify_sync_noanim)
            .setContentTitle("Centeral is active")
            .setContentText("Sync and peer connections are available")
            .setOngoing(true)
            .setSilent(true)
            .build()
    }

    companion object {
        private const val CHANNEL_ID = "centeral_provider"
        private const val NOTIFICATION_ID = 41001

        fun start(context: Context) {
            ContextCompat.startForegroundService(
                context,
                Intent(context, CenteralBackgroundService::class.java),
            )
        }
    }
}
