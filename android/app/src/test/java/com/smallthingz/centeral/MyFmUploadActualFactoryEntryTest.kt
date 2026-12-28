package com.smallthingz.centeral
import android.app.Application
import android.os.UserManager
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.util.concurrent.FutureTask

/** Actual runtime factory negative entry only. No fake JNI adapter or
 * positive Binder/session claim. The unregistered native actor must not be
 * entered from UI thread, locked CE storage or missing actual FGS owner. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk=[28,35],manifest=Config.NONE,application=Application::class)
class MyFmUploadActualFactoryEntryTest {
    private val caller=MyFmUploadEndpointIdentity(
        LocalPackagePrincipal(MYFM_UPLOAD_PACKAGE,12345,setOf(MYFM_UPLOAD_SIGNER_SHA256)),
        android.content.ComponentName(MYFM_UPLOAD_PACKAGE,"dev.myfm.centeral.LinkedUploadProvider"),"1".repeat(64))
    private fun <T> worker(call:()->T):T {
        val task=FutureTask(java.util.concurrent.Callable{call()})
        Thread(task,"owned-factory-negative-fixture").start();return task.get()
    }
    @Test fun actualFactoryRejectsUiThreadAndLockedCredentialContext(){
        val app:Application=RuntimeEnvironment.getApplication()
        assertSame(android.os.Looper.getMainLooper(),android.os.Looper.myLooper())
        assertThrows(IllegalStateException::class.java){
            MyFmUploadHostRuntime.ensureCurrentRootReviews(app,caller)
        }
        val manager=app.getSystemService(UserManager::class.java)!!
        shadowOf(manager).setUserUnlocked(false)
        assertFalse(manager.isUserUnlocked)
        worker{
            assertNotSame(android.os.Looper.getMainLooper(),android.os.Looper.myLooper())
            assertThrows(IllegalStateException::class.java){MyFmUploadHostRuntime.ensureCurrentRootReviews(app,caller)}
        }
    }
    @Test fun actualFactoryWithoutOriginalFgsOwnerCannotEnterNative(){
        val app:Application=RuntimeEnvironment.getApplication()
        val manager=app.getSystemService(UserManager::class.java)!!
        shadowOf(manager).setUserUnlocked(true)
        assertTrue(manager.isUserUnlocked)
        assertFalse(app.isDeviceProtectedStorage)
        assertNull(MyFmUploadHostRuntime.currentRootReviews())
        worker{
            assertThrows(IllegalStateException::class.java){MyFmUploadHostRuntime.ensureCurrentRootReviews(app,caller)}
        }
    }
}
