package com.smallthingz.centeral

import android.app.KeyguardManager
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.PowerManager
import android.os.UserManager
import androidx.core.content.ContextCompat
import java.security.SecureRandom

/** Exact FGS owner holds one local volatile unlocked session. No native copy,
 * peer transfer, identity-derived key or persistence. */
internal class LocalVolatileResume(private val app: Context) : BroadcastReceiver(), AutoCloseable {
    private val keys = app.getSystemService(KeyguardManager::class.java)
    private val power = app.getSystemService(PowerManager::class.java)
    private val users = app.getSystemService(UserManager::class.java)
    private val random = SecureRandom()
    private var nonce: ByteArray? = null
    private var closed = false

    init {
        ContextCompat.registerReceiver(app, this, IntentFilter().apply {
            addAction(Intent.ACTION_SCREEN_OFF)
            addAction(Intent.ACTION_SCREEN_ON)
            addAction(Intent.ACTION_USER_PRESENT)
            addAction(Intent.ACTION_USER_BACKGROUND)
        }, ContextCompat.RECEIVER_NOT_EXPORTED)
    }

    override fun onReceive(context: Context, intent: Intent) = invalidate()

    @Synchronized fun invalidate() {
        nonce?.fill(0)
        nonce = null
    }

    private fun available() = !closed && runCatching {
        keys?.isDeviceSecure == true && !keys.isDeviceLocked && !keys.isKeyguardLocked &&
            power?.isInteractive == true && users?.isUserUnlocked == true
    }.getOrDefault(false)

    /** Caller holds the original FGS/account/install-owner gate. The only
     * write is a bounded nonblocking terminal receipt on its original FD. */
    @Synchronized fun emit(write: (ByteArray) -> Unit): Boolean {
        if (!available()) { invalidate(); return false }
        val current = nonce ?: ByteArray(32).also { random.nextBytes(it); nonce = it }
        val receipt = ByteArray(33)
        receipt[0] = 1
        current.copyInto(receipt, 1)
        try {
            if (!available()) { invalidate(); return false }
            write(receipt)
            return true
        } finally { receipt.fill(0) }
    }

    @Synchronized override fun close() {
        if (closed) return
        closed = true
        invalidate()
        app.unregisterReceiver(this)
    }
}
