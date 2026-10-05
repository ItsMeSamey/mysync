package com.smallthingz.centeral

import android.annotation.SuppressLint
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import androidx.core.app.NotificationCompat

@SuppressLint("StaticFieldLeak") // Only the process-wide application context is retained.
object RustBridge {
    init { System.loadLibrary("centeral_android_bridge") }

    private lateinit var context: Context

    fun initialize(context: Context) {
        this.context = context.applicationContext
        context.getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel("centeral_apps", "Centeral apps", NotificationManager.IMPORTANCE_DEFAULT)
        )
    }

    @JvmStatic
    fun showNotification(appId: String, title: String, body: String, critical: Boolean): Boolean {
        if (!::context.isInitialized) return false
        val notification = NotificationCompat.Builder(context, "centeral_apps")
            .setSmallIcon(android.R.drawable.stat_notify_sync)
            .setContentTitle(title)
            .setContentText(body)
            .setSubText(appId)
            .setPriority(if (critical) NotificationCompat.PRIORITY_HIGH else NotificationCompat.PRIORITY_DEFAULT)
            .setAutoCancel(true)
            .build()
        context.getSystemService(NotificationManager::class.java)
            .notify((appId + title).hashCode(), notification)
        return true
    }

    external fun nativeBootstrap(filesDir: String): String
    external fun nativeCreateAccount(): String
    external fun nativeRestoreAccount(seedHex: String): String
    external fun nativeJoinDeviceInvite(payload: String, deviceName: String, platform: String): String
    external fun nativeSnapshot(): String
    external fun nativeRequest(appId: String, requestJson: String): String
    external fun nativeExportSecret(): String
    external fun nativeLogout(): String
}
