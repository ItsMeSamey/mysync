package com.smallthingz.centeral

import android.app.Notification
import android.app.NotificationManager
import android.content.Context
import android.content.ComponentName
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.content.pm.PermissionInfo
import android.content.pm.ServiceInfo
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

/** Inspect the real merged variant manifest/resources and generated BuildConfig. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class ProviderVariantContractTest {
    private val context: Context
        get() = RuntimeEnvironment.getApplication()

    private val expectedPackage: String
        get() = when (BuildConfig.BUILD_TYPE) {
            "debug", "release" -> "com.smallthingz.centeral"
            "qa" -> "com.smallthingz.centeral.qa"
            else -> error("Unqualified Provider variant: " + BuildConfig.BUILD_TYPE)
        }

    private val expectedName: String
        get() = if (BuildConfig.BUILD_TYPE == "qa") "MySync QA" else "MySync"

    @Test
    fun installedIdentityAndVisibleLabelsMatchTheCompiledVariant() {
        assertEquals(expectedPackage, BuildConfig.APPLICATION_ID)
        assertEquals(expectedPackage, context.packageName)
        val manager = context.packageManager
        val application = manager.getApplicationInfo(expectedPackage, 0)
        assertEquals(28, application.minSdkVersion)
        assertEquals(expectedName, manager.getApplicationLabel(application).toString())
        assertEquals(expectedName, context.getString(R.string.app_name))
        assertEquals(0, application.flags and ApplicationInfo.FLAG_ALLOW_BACKUP)
        assertNull(manager.getPackageInfo(expectedPackage, 0).sharedUserId)
    }

    @Test
    fun mergedProviderPermissionMatchesRuntimeEnforcement() {
        val expectedPermission = "$expectedPackage.permission.USE_PROVIDER"
        assertEquals(expectedPermission, PROVIDER_CALL_PERMISSION)
        val manager = context.packageManager
        val permission = manager.getPermissionInfo(expectedPermission, 0)
        assertEquals(expectedPackage, permission.packageName)
        assertEquals(PermissionInfo.PROTECTION_DANGEROUS, permission.protectionLevel)
        assertEquals("Control $expectedName account", permission.loadLabel(manager).toString())
        assertEquals(
            "access your $expectedName account and connected devices",
            permission.loadDescription(manager).toString(),
        )
        val provider = manager.resolveContentProvider("$expectedPackage.ipc", 0)
        assertNotNull(provider)
        requireNotNull(provider)
        assertEquals(expectedPackage, provider.packageName)
        assertEquals("com.smallthingz.centeral.CenteralProvider", provider.name)
        assertEquals("$expectedPackage.ipc", provider.authority)
        assertEquals(PROVIDER_CALL_PERMISSION, provider.readPermission)
        assertEquals(PROVIDER_CALL_PERMISSION, provider.writePermission)
        assertTrue(provider.exported)
    }

    @Test
    fun qaDoesNotAdoptDebugAutomationComponents() {
        if (BuildConfig.BUILD_TYPE != "qa") return
        val activities = context.packageManager.getPackageInfo(
            expectedPackage,
            PackageManager.GET_ACTIVITIES,
        ).activities.orEmpty()
        assertFalse(activities.any { it.name == "com.smallthingz.centeral.DebugCommandActivity" })
        assertThrows(ClassNotFoundException::class.java) {
            Class.forName(
                "com.smallthingz.centeral.DebugCommandActivity",
                false,
                javaClass.classLoader,
            )
        }
    }

    @Test
    fun actualForegroundNotificationUsesTheVariantIdentity() {
        val controller = Robolectric.buildService(NotificationService::class.java).create()
        try {
            val service = controller.get()
            service.onStartCommand(null, 0, 1)
            val notification = shadowOf(service).getLastForegroundNotification()
            assertNotNull(notification)
            assertEquals(
                "$expectedName is active",
                notification!!.extras.getCharSequence(Notification.EXTRA_TITLE).toString(),
            )
            val manager = service.getSystemService(NotificationManager::class.java)
            val channel = manager.getNotificationChannel(notification.channelId)
            assertNotNull(channel)
            assertEquals("$expectedName provider", channel!!.name.toString())
            assertEquals(ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING, service.foregroundServiceType)
        } finally {
            controller.destroy()
        }
    }

    @Test
    fun mergedServiceDeclaresBothTypesWithoutExportingTheService() {
        val service = context.packageManager.getServiceInfo(ComponentName(context, CenteralBackgroundService::class.java), 0)
        assertFalse(service.exported)
        assertEquals(ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING or ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
            service.foregroundServiceType)
        val permissions = context.packageManager.getPackageInfo(expectedPackage, PackageManager.GET_PERMISSIONS)
            .requestedPermissions.orEmpty().toSet()
        assertTrue("android.permission.FOREGROUND_SERVICE_REMOTE_MESSAGING" in permissions)
        assertTrue("android.permission.FOREGROUND_SERVICE_DATA_SYNC" in permissions)
    }

    class NotificationService : CenteralBackgroundServiceTest.TestService()
}
