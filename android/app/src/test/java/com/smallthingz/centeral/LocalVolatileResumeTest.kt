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
    @Test fun terminalReceiptUsesOneNonblockingSendOnTheExactOriginalFd() {
        val fd = java.io.FileDescriptor()
        val receipt = ByteArray(33) { it.toByte() }
        var calls = 0
        fun checkSend(actual: java.io.FileDescriptor, bytes: ByteArray, offset: Int,
                      length: Int, flags: Int, destination: java.net.InetAddress?, port: Int) {
            calls++
            assertSame(fd, actual)
            assertSame(receipt, bytes)
            assertEquals(0, offset)
            assertEquals(33, length)
            assertEquals(0x4040, flags) // NDK MSG_DONTWAIT | MSG_NOSIGNAL
            assertNull(destination)
            assertEquals(0, port)
        }
        sendLocalResumeReceipt(fd, receipt) { a,b,c,d,e,f,g -> checkSend(a,b,c,d,e,f,g); 33 }
        assertEquals(1, calls)
        assertThrows(java.io.IOException::class.java) {
            sendLocalResumeReceipt(fd, receipt) { a,b,c,d,e,f,g -> checkSend(a,b,c,d,e,f,g); 32 }
        }
        assertEquals(2, calls)
        assertThrows(android.system.ErrnoException::class.java) {
            sendLocalResumeReceipt(fd, receipt) { a,b,c,d,e,f,g ->
                checkSend(a,b,c,d,e,f,g)
                throw android.system.ErrnoException("sendto", android.system.OsConstants.EAGAIN)
            }
        }
        assertEquals(3, calls) // No hidden retries or fallback blocking write.
        assertThrows(IllegalArgumentException::class.java) {
            sendLocalResumeReceipt(fd, ByteArray(32)) { _,_,_,_,_,_,_ -> fail("invalid frame must not send"); 0 }
        }
        assertEquals(3, calls)
    }

    @Test fun exactVolatileNonceScreenAndOwnerRetirement() {
        val app = RuntimeEnvironment.getApplication()
        if (android.os.Build.VERSION.SDK_INT < 33) {
            // Config.NONE synthetic app omits the AndroidX merged-manifest
            // app-owned signature permission. The real app manifest declares
            // and uses it; model that existing OS grant, not a user prompt.
            val permission = "${app.packageName}.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION"
            shadowOf(app).grantPermissions(android.os.Process.myPid(), android.os.Process.myUid(), permission)
            assertEquals(android.content.pm.PackageManager.PERMISSION_GRANTED, app.checkSelfPermission(permission))
        }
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
