package com.smallthingz.centeral

import android.app.KeyguardManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.PowerManager
import android.os.UserManager
import java.security.SecureRandom

/** Owned by one running provider. No session material is persisted or sent to peers. */
internal class UnlockedSession(private val context: Context, private val running: () -> Boolean) :
    BroadcastReceiver(), AutoCloseable {
    private val keys = context.getSystemService(KeyguardManager::class.java)
    private val power = context.getSystemService(PowerManager::class.java)
    private val users = context.getSystemService(UserManager::class.java)
    private val random = SecureRandom()
    private var closed = false
    private var nonce: ByteArray? = null

    init {
        context.registerReceiver(this, IntentFilter().apply {
            addAction(Intent.ACTION_SCREEN_OFF)
            addAction(Intent.ACTION_SCREEN_ON)
            addAction(Intent.ACTION_USER_PRESENT)
            addAction(Intent.ACTION_USER_BACKGROUND)
        }, Context.RECEIVER_NOT_EXPORTED)
    }

    override fun onReceive(context: Context, intent: Intent) = invalidate()

    @Synchronized fun invalidate() {
        nonce?.fill(0)
        nonce = null
    }

    @Synchronized fun copyNonce(): ByteArray? {
        val available = !closed && runCatching {
            running() && context.syncEnabled() && power.isInteractive && users.isUserUnlocked &&
                keys.isDeviceSecure && !keys.isDeviceLocked && !keys.isKeyguardLocked
        }.getOrDefault(false)
        if (!available) {
            invalidate()
            return null
        }
        val current = nonce ?: ByteArray(32).also { random.nextBytes(it); nonce = it }
        return current.copyOf()
    }

    @Synchronized override fun close() {
        if (closed) return
        closed = true
        invalidate()
        context.unregisterReceiver(this)
    }
}
