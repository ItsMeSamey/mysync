package com.smallthingz.centeral

import android.app.KeyguardManager
import android.content.Intent
import android.content.pm.*
import android.os.Looper
import android.os.PowerManager
import android.os.UserManager
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class UnlockedSessionTest {
    private val app = RuntimeEnvironment.getApplication()

    @Test fun sessionBoundaries() {
        val keys = shadowOf(app.getSystemService(KeyguardManager::class.java))
        val power = shadowOf(app.getSystemService(PowerManager::class.java))
        val users = shadowOf(app.getSystemService(UserManager::class.java))
        users.setUserUnlocked(true)
        keys.setIsDeviceSecure(true)
        keys.setIsDeviceLocked(false)
        keys.setKeyguardLocked(false)
        power.setIsInteractive(true)
        var active = true
        val session = UnlockedSession(app) { active }
        fun nonce() = requireNotNull(session.copyNonce())
        var previous = nonce()
        try {
            assertEquals(32, previous.size)
            nonce().fill(0)
            assertArrayEquals(previous, nonce())
            fun changed() {
                val next = nonce()
                assertFalse(previous.contentEquals(next))
                previous = next
            }
            app.sendBroadcast(Intent(Intent.ACTION_SCREEN_OFF))
            shadowOf(Looper.getMainLooper()).idle()
            changed()
            keys.setIsDeviceLocked(true)
            assertNull(session.copyNonce())
            keys.setIsDeviceLocked(false)
            changed()
            keys.setKeyguardLocked(true)
            assertNull(session.copyNonce())
            keys.setKeyguardLocked(false)
            changed()
            keys.setIsDeviceSecure(false)
            assertNull(session.copyNonce())
            keys.setIsDeviceSecure(true)
            changed()
            users.setUserUnlocked(false)
            assertNull(session.copyNonce())
            users.setUserUnlocked(true)
            changed()
            power.setIsInteractive(false)
            assertNull(session.copyNonce())
            power.setIsInteractive(true)
            changed()
            app.rememberSync(false)
            assertNull(session.copyNonce())
            app.rememberSync(true)
            changed()
            active = false
            assertNull(session.copyNonce())
        } finally { session.close() }
        active = true
        assertNull(session.copyNonce())
        assertNull(PeerService.unlockedNonce())
        UnlockedSession(app) { true }.use { assertFalse(previous.contentEquals(it.copyNonce())) }
    }

    @Suppress("DEPRECATION")
    @Test fun onlySameSignedExclusiveUid() {
        val pm = shadowOf(app.packageManager)
        fun install(name: String, user: Int, certificate: String) {
            pm.installPackage(PackageInfo().apply {
                packageName = name
                applicationInfo = ApplicationInfo().apply { packageName = name; uid = user }
                signatures = arrayOf(Signature(certificate))
            })
            pm.setPackagesForUid(user, name)
        }
        val client = BuildConfig.MYPASS_CLIENT
        install(app.packageName, app.applicationInfo.uid, "1234")
        install(client, 23232, "abcd")
        assertFalse(app.verifiedMyPass(client, 23232))
        install(client, 23232, "1234")
        assertFalse(app.verifiedMyPass(client, 23233))
        assertFalse(app.verifiedMyPass(null, 23232))
        assertFalse(app.verifiedMyPass("other", 23232))
        assertTrue(app.verifiedMyPass(client, 23232))
        pm.setPackagesForUid(23232, client, "other")
        assertFalse(app.verifiedMyPass(client, 23232))
    }
}
