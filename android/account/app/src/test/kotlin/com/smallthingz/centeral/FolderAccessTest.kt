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

    @Test fun partitionHandlesStayOnTheSelectedPeer() {
        val peer = ACCOUNT + "_" + "b".repeat(64)
        val request = org.json.JSONObject().put("op", "mount").put("id", "$peer.part")
        assertEquals(peer, partitionRequest(request, ACCOUNT))
        request.put("op", "unmount")
        assertEquals(peer, partitionRequest(request, ACCOUNT))
        assertThrows(IllegalArgumentException::class.java) { partitionRequest(request, "c".repeat(64)) }
        request.put("path","/dev/example")
        assertThrows(IllegalArgumentException::class.java) { partitionRequest(request, ACCOUNT) }
        val reply = org.json.JSONObject().put("ok", true).put("id", "$peer.next")
        checkPartitionReply(peer, reply)
        assertThrows(IllegalArgumentException::class.java) { checkPartitionReply(peer.replace('b','c'),reply) }
        checkPartitionReply(peer, org.json.JSONObject().put("ok",false).put("error","Busy"))
    }

    @Test fun defaultsHonorScopeAndRevocation() {
        val client = installFolderClient()
        grants.allow(client, ACCOUNT, false)
        assertTrue(grants.active(ACCOUNT))
        assertFalse(grants.active("b".repeat(64)))
        val shares = Shares(app, ACCOUNT)
        val key = "volume:primary"
        shares.defaultVolume(key, "Storage") { "binding" }
        shares.defaultVolume(key, "Storage") { error("duplicate approval") }
        val grant = shares.local().getJSONObject(0)
        assertTrue(grant.getBoolean("writable"))
        assertTrue(grant.getBoolean("whole"))
        shares.remove(grant.getString("id"))
        Shares(app, ACCOUNT).defaultVolume(key, "Storage") { error("revoked volume") }
        assertTrue(shares.automatic().isEmpty())
        val other = Shares(app, "b".repeat(64))
        other.defaultVolume(key, "Storage") { "other" }
        assertEquals(1, other.automatic().size)
        grants.revoke(grants.all().single())
        assertFalse(grants.active(ACCOUNT))
    }

    @Test fun explicitRulesWinAndFailedBindingsCanRetry() {
        val prefs = app.getSharedPreferences("shared-trees", android.content.Context.MODE_PRIVATE)
        val shares = Shares(app, ACCOUNT)
        prefs.edit().putString("$ACCOUNT:manual", org.json.JSONObject().put("tree", "volume:primary")
            .put("binding", "manual").put("name", "Phone").put("writable", false).toString())
            .putString("$ACCOUNT:tree", org.json.JSONObject().put("tree",
                "content://com.android.externalstorage.documents/tree/ABCD%3ADocs")
                .put("name", "Docs").put("writable", false).toString()).commit()
        shares.defaultVolume("volume:primary", "Phone") { error("explicit volume") }
        shares.defaultVolume("volume:abcd", "Card") { error("read-only subtree") }
        assertTrue(shares.automatic().isEmpty())
        assertThrows(IllegalStateException::class.java) {
            shares.defaultVolume("volume:usb", "USB") { error("unavailable") }
        }
        shares.defaultVolume("volume:usb", "USB") { "ok" }
        assertEquals(listOf("USB"),shares.automatic().values.toList())
    }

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
