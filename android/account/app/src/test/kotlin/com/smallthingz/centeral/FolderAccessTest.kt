package com.smallthingz.centeral

import android.content.Intent
import android.content.pm.*
import android.net.Uri
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

internal const val APP = "org.example.files"
internal val ACCOUNT = "a".repeat(64)
private const val UID = 23019

internal fun installFolderClient(cert: String = "abcd", installed: Long = 123L) : FolderClient {
    val app = RuntimeEnvironment.getApplication()
    val pm = shadowOf(app.packageManager)
    pm.installPackage(PackageInfo().apply {
        packageName = APP
        firstInstallTime = installed
        applicationInfo = ApplicationInfo().apply { packageName = APP; uid = UID }
        signingInfo = SigningInfo().also { shadowOf(it).setSignatures(arrayOf(Signature(cert))) }
    })
    pm.setPackagesForUid(UID, APP)
    return app.folderClient(APP, UID)
}

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class FolderAccessTest {
    private val app = RuntimeEnvironment.getApplication()
    private val grants = FolderGrants(app)

    @Test fun permissionsArePersistentScopedAndRevocable() {
        val client = installFolderClient()
        assertThrows(SecurityException::class.java) { grants.authorizedAccount(client, false) }
        grants.allow(client, ACCOUNT, false)
        val restored = FolderGrants(app)
        restored.checkAccess(client, ACCOUNT)
        assertThrows(SecurityException::class.java) { restored.checkAccess(client, "b".repeat(64)) }
        assertThrows(SecurityException::class.java) { restored.checkAccess(client, ACCOUNT, true) }
        assertThrows(SecurityException::class.java) { restored.authorizedAccount(client,true) }
        grants.allow(client, ACCOUNT, true)
        restored.checkAccess(client, ACCOUNT, true)
        assertTrue(restored.revoke(restored.all().single()))
        assertThrows(SecurityException::class.java) { grants.checkAccess(client, ACCOUNT) }
    }

    @Test fun identityChangesInvalidateExistingAndPendingRequests() {
        val client = installFolderClient()
        grants.allow(client, ACCOUNT, true)
        assertThrows(SecurityException::class.java) { app.folderClient(APP, UID + 1) }
        assertThrows(SecurityException::class.java) { app.folderClient(null, UID) }
        shadowOf(app.packageManager).setPackagesForUid(UID, APP, "another.app")
        assertThrows(SecurityException::class.java) { grants.checkAccess(client, ACCOUNT) }
        val replacement = installFolderClient(cert = "beef")
        assertNotEquals(client, replacement)
        assertThrows(SecurityException::class.java) { grants.checkAccess(client, ACCOUNT) }
        assertThrows(SecurityException::class.java) { grants.checkAccess(replacement, ACCOUNT) }
        assertThrows(IllegalStateException::class.java) { grants.allow(client, ACCOUNT, true) }
        val reinstalled = installFolderClient(installed = 456L)
        assertThrows(SecurityException::class.java) { grants.checkAccess(reinstalled, ACCOUNT) }
    }

    @Test fun noAnonymousCallerOrImplicitManagement() {
        val provider = Folders().apply {
            attachInfo(app,ProviderInfo().apply { authority = app.packageName + ".folders"; exported = true })
        }
        assertThrows(SecurityException::class.java) { provider.call("identity",null,null) }
        assertThrows(SecurityException::class.java) { provider.call("local",null,null) }
        assertThrows(SecurityException::class.java) { provider.openFile(Uri.parse("content://${app.packageName}.folders/request"),"rw") }
        val client = installFolderClient()
        grants.allow(client, ACCOUNT, false)
        val chooser = Robolectric.buildActivity(ChooseFolder::class.java, Intent().putExtra("account", ACCOUNT))
        shadowOf(chooser.get()).setCallingPackage(APP)
        chooser.create()
        assertTrue(chooser.get().isFinishing)
        chooser.destroy()
        val consent = Robolectric.buildActivity(FolderAccess::class.java)
        consent.create()
        assertTrue(consent.get().isFinishing)
        consent.destroy()
    }
}
