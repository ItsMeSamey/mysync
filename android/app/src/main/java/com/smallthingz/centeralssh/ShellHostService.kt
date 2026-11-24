package com.smallthingz.centeralssh

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import java.util.concurrent.TimeUnit
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/** Foreground lifetime for explicitly enabled incoming system-shell hosting. */
class ShellHostService : Service() {
    private var unsubscribe: (() -> Unit)? = null
    private var foreground = false

    override fun onCreate() {
        super.onCreate()
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(NotificationChannel(CHANNEL, "System shell hosting", NotificationManager.IMPORTANCE_LOW))
        if (!promote()) return
        unsubscribe = ShellPublication.get(this).observe { state ->
            if (foreground) manager.notify(NOTIFICATION_ID, notification(state))
        }
    }

    private fun promote(): Boolean {
        return try {
            val initial = notification(ShellPublication.get(this).snapshot())
            if (Build.VERSION.SDK_INT >= 34) {
                startForeground(NOTIFICATION_ID, initial, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
            } else startForeground(NOTIFICATION_ID, initial)
            foreground = true
            monitor.withLock { running = this; startupFailure = null; changed.signalAll() }
            true
        } catch (failure: RuntimeException) {
            monitor.withLock { startupFailure = "Android could not start background shell hosting"; changed.signalAll() }
            stopSelf()
            false
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (!foreground && !promote()) return START_NOT_STICKY
        // A new request can arrive while an earlier idle stop is being delivered.
        monitor.withLock { running = this; changed.signalAll() }
        val publication = ShellPublication.get(this)
        if (intent?.action == ACTION_STOP) {
            publication.stopExposing()
            return START_NOT_STICKY
        }
        if (!CenteralAccess.isReady(this)) {
            publication.accessUnavailable()
            return START_NOT_STICKY
        }
        publication.restore(true, fromHost = true)
        if (!ShellPublication.hasEnabledIntent(this)) {
            if (!publication.snapshot().busy) finishWhenIdle()
            return START_NOT_STICKY
        }
        return START_STICKY
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun finishWhenIdle() {
        val state = ShellPublication.get(this).snapshot()
        if (state.busy || state.ready || LocalShellServer.hasLiveProcess()) return
        monitor.withLock { if (running === this) { running = null; changed.signalAll() } }
        foreground = false
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    override fun onDestroy() {
        unsubscribe?.invoke()
        unsubscribe = null
        val owned = monitor.withLock {
            if (running !== this) false else { running = null; changed.signalAll(); true }
        }
        foreground = false
        if (owned) ShellPublication.get(this).hostDestroyed()
        super.onDestroy()
    }

    private fun notification(state: PublicationState): Notification {
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        val stop = PendingIntent.getService(this, 1, Intent(this, ShellHostService::class.java).setAction(ACTION_STOP), PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        val text = when {
            state.ready -> "Your system shell is available through ${BuildConfig.CENTERAL_PROVIDER_NAME}"
            state.busy -> "Starting system shell hosting…"
            else -> "Shell availability is unconfirmed. Open ${BuildConfig.APP_DISPLAY_NAME} for details."
        }
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_notify_sync_noanim)
            .setContentTitle("${BuildConfig.APP_DISPLAY_NAME} hosting")
            .setContentText(text)
            .setContentIntent(open)
            .addAction(Notification.Action.Builder(null, "Stop exposing", stop).build())
            .setOngoing(true).setOnlyAlertOnce(true).build()
    }

    companion object {
        private const val CHANNEL = "centeralssh_shell_host"
        private const val NOTIFICATION_ID = 41002
        private const val ACTION_STOP = "com.smallthingz.centeralssh.STOP_HOSTING"
        private val monitor = ReentrantLock()
        private val changed = monitor.newCondition()
        private val main = Handler(Looper.getMainLooper())
        private var running: ShellHostService? = null
        private var startupFailure: String? = null

        /** Called only by the serialized publication worker; never blocks the UI thread. */
        internal fun acquire(context: Context) {
            check(Looper.myLooper() != Looper.getMainLooper())
            monitor.withLock {
                if (running != null) return
                startupFailure = null
            }
            context.startForegroundService(Intent(context, ShellHostService::class.java))
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(8)
            monitor.withLock {
                while (running == null) {
                    startupFailure?.let { error(it) }
                    val remaining = deadline - System.nanoTime()
                    check(remaining > 0) { "Android did not start background shell hosting. Retry Expose." }
                    changed.awaitNanos(remaining)
                }
            }
        }

        internal fun release(context: Context) {
            val application = context.applicationContext
            main.post {
                val service = monitor.withLock { running }
                if (service != null && service.applicationContext === application) service.finishWhenIdle()
            }
        }

        internal fun restoreAfterUpdate(context: Context) {
            if (!CenteralAccess.isReady(context) || !ShellPublication.hasEnabledIntent(context)) return
            try {
                context.startForegroundService(Intent(context, ShellHostService::class.java))
            } catch (_: RuntimeException) {
                // The saved enabled intent remains. The next visible app open retries normally.
                // Do not retry in a background loop or claim that hosting became ready.
            }
        }
    }
}
