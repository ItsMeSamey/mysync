package com.smallthingz.centeral

import android.app.Application
import android.app.KeyguardManager
import android.content.Intent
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
@Config(sdk = [28,35], manifest = Config.NONE, application = Application::class)
class LocalVolatileResumeTest {
    @Test fun exactVolatileNonceScreenAndOwnerRetirement() {
        val app = RuntimeEnvironment.getApplication<Application>()
        val keys = shadowOf(app.getSystemService(KeyguardManager::class.java)!!)
        val power = shadowOf(app.getSystemService(PowerManager::class.java)!!)
        val users = shadowOf(app.getSystemService(UserManager::class.java)!!)
        keys.setIsDeviceSecure(true)
        keys.setIsDeviceLocked(false)
        keys.setKeyguardLocked(false)
        power.setIsInteractive(true)
        users.setUserUnlocked(true)
        val resume = LocalVolatileResume(app)
        fun copy(): ByteArray? {
            var result: ByteArray? = null
            var original: ByteArray? = null
            val sent = resume.emit { frame ->
                assertEquals(33, frame.size)
                assertEquals(1.toByte(), frame[0])
                result = frame.copyOfRange(1,33)
                original = frame
            }
            assertEquals(result != null,sent)
            original?.let { assertTrue(it.all { byte -> byte == 0.toByte() }) }
            return result
        }
        try {
            val first = requireNotNull(copy())
            assertArrayEquals(first,copy())
            keys.setIsDeviceLocked(true)
            assertNull(copy())
            keys.setIsDeviceLocked(false)
            val next = requireNotNull(copy())
            assertFalse(first.contentEquals(next))
            resume.onReceive(app,Intent(Intent.ACTION_SCREEN_OFF))
            assertFalse(next.contentEquals(requireNotNull(copy())))
            power.setIsInteractive(false)
            assertNull(copy())
            power.setIsInteractive(true)
            keys.setIsDeviceSecure(false)
            assertNull(copy())
            keys.setIsDeviceSecure(true)
            users.setUserUnlocked(false)
            assertNull(copy())
            users.setUserUnlocked(true)
            assertNotNull(copy())
            resume.invalidate()
            assertNotNull(copy())
        } finally { resume.close() }
        assertNull(copy())
    }
}
