// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import android.app.Application
import android.content.Context
import android.content.pm.ApplicationInfo
import android.content.pm.PackageInfo
import android.content.pm.Signature
import android.content.pm.SigningInfo
import android.net.Uri
import android.os.Process
import android.os.UserManager
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.io.FileNotFoundException
import java.security.cert.CertificateFactory

/** Actual PackageManager admission with fabricated installation metadata,
 * public cert only, no native account, user data, grants or device operations. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk=[28,35], manifest=Config.NONE, application=Application::class)
class MyFmFolderAdmissionTest {
    private val runtime: Application get() = RuntimeEnvironment.getApplication()
    private lateinit var app: Context
    private val uid get() = (Process.myUid() / 100_000) * 100_000 + 12345
    private val same by lazy {
        requireNotNull(javaClass.getResourceAsStream("/centeral-release-public-cert.pem")).use {
            Signature(CertificateFactory.getInstance("X.509").generateCertificate(it).encoded)
        }
    }
    private val foreign = Signature(byteArrayOf(1,2,3,4))
    @Suppress("DEPRECATION")
    private fun info(packageId: String, actualUid: Int, signs: Array<Signature>,
        permissions: Array<String>, updated: Long = 2000L, shared: String? = null) = PackageInfo().apply {
        packageName = packageId
        firstInstallTime = 1000L
        lastUpdateTime = updated
        versionCode = 18
        setLongVersionCode(18)
        sharedUserId = shared
        applicationInfo = ApplicationInfo().apply {
            packageName = packageId; uid = actualUid; enabled = true; targetSdkVersion = 35
        }
        requestedPermissions = permissions
        requestedPermissionsFlags = IntArray(permissions.size) { PackageInfo.REQUESTED_PERMISSION_GRANTED }
        signatures = signs
        signingInfo = SigningInfo().also { shadowOf(it).setSignatures(signs) }
    }
    private fun install(signs: Array<Signature> = arrayOf(same), actualUid: Int = uid,
        permissions: Array<String> = arrayOf(MYFM_UPLOAD_PERMISSION,OWN_DATA_PERMISSION),
        updated: Long = 2000L, shared: String? = null) {
        shadowOf(app.packageManager).installPackage(info(MYFM_UPLOAD_PACKAGE,actualUid,signs,permissions,updated,shared))
        shadowOf(app.packageManager).setPackagesForUid(actualUid, MYFM_UPLOAD_PACKAGE)
    }
    @Before fun setUp() {
        val central = "com.smallthingz.centeral"
        shadowOf(runtime.packageManager).installPackage(info(central,Process.myUid(),arrayOf(same), emptyArray()))
        app = runtime.createPackageContext(central,0)
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(true)
        install()
    }
    @Test fun originalTypedJniReceivesExactAuthorizationEnvelopeNotBarePrincipal() {
        val installed=requireNotNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
        val raw=org.json.JSONObject(typedResourceAuthorizationJson(installed.principal))
        assertEquals(setOf("principal","policy"),raw.keys().asSequence().toSet())
        assertTrue(raw.isNull("policy"))
        val principal=raw.getJSONObject("principal")
        assertEquals(MYFM_UPLOAD_PACKAGE,principal.getString("package_name"))
        assertEquals(uid,principal.getInt("uid"))
        assertEquals(1,principal.getJSONArray("signer_sha256").length())
        assertEquals(MYFM_UPLOAD_SIGNER_SHA256,principal.getJSONArray("signer_sha256").getString(0))
        assertFalse(raw.has("package_name")) // native LocalPackageAuthorization requires its envelope
        val fixture=requireNotNull(javaClass.getResourceAsStream("/android-typed-authorization.json"))
            .bufferedReader().use { it.readText().trim() }
        val fixed=LocalPackagePrincipal(MYFM_UPLOAD_PACKAGE,12345,setOf(MYFM_UPLOAD_SIGNER_SHA256))
        assertEquals(fixture,typedResourceAuthorizationJson(fixed)) // same bytes read by native fixture
    }
    @Test fun exactSignedSingletonSameProfileAndPermissions() {
        val first = requireNotNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
        assertEquals(setOf(MYFM_UPLOAD_SIGNER_SHA256),first.principal.signerSha256)
        assertEquals(uid,first.principal.uid)
        assertNull(verifiedMyFmFolderInstallation(app,"foreign",uid))
        assertNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid+1))
        install(signs=arrayOf(foreign))
        assertNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
        install(signs=arrayOf(same,foreign))
        assertNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
        install()
        shadowOf(app.packageManager).setPackagesForUid(uid,MYFM_UPLOAD_PACKAGE,"foreign.shared")
        assertNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
        install(actualUid=uid+100_000)
        assertNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid+100_000))
        install(permissions=arrayOf(OWN_DATA_PERMISSION))
        assertNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
        install(permissions=arrayOf(MYFM_UPLOAD_PERMISSION))
        assertNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
        install(shared="old.shared")
        assertNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
        install(updated=3000)
        val replaced = requireNotNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
        assertNotEquals(first,replaced)
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(false)
        assertNull(verifiedMyFmFolderInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
    }
    @Test fun exactMailOwnerUsesSamePackageIdentityFenceWithoutOrdinaryFallback() {
        val mailUid=uid+1
        fun mail(signs:Array<Signature> = arrayOf(same),actualUid:Int=mailUid,
            permissions:Array<String> = arrayOf(OWN_DATA_PERMISSION),updated:Long=2000,shared:String?=null) {
            shadowOf(app.packageManager).installPackage(info(MAIL_OWNER_PACKAGE,actualUid,signs,permissions,updated,shared))
            shadowOf(app.packageManager).setPackagesForUid(actualUid,MAIL_OWNER_PACKAGE)
        }
        mail()
        val first=requireNotNull(verifiedMailOwnerInstallation(app,MAIL_OWNER_PACKAGE,mailUid))
        assertEquals(setOf(MAIL_OWNER_SIGNER_SHA256),first.principal.signerSha256)
        assertNull(verifiedMailOwnerInstallation(app,MYFM_UPLOAD_PACKAGE,uid))
        assertNull(verifiedMailOwnerInstallation(app,MAIL_OWNER_PACKAGE,uid))
        mail(signs=arrayOf(foreign))
        assertNull(verifiedMailOwnerInstallation(app,MAIL_OWNER_PACKAGE,mailUid))
        mail(signs=arrayOf(same,foreign))
        assertNull(verifiedMailOwnerInstallation(app,MAIL_OWNER_PACKAGE,mailUid))
        mail()
        shadowOf(app.packageManager).setPackagesForUid(mailUid,MAIL_OWNER_PACKAGE,"foreign.shared")
        assertNull(verifiedMailOwnerInstallation(app,MAIL_OWNER_PACKAGE,mailUid))
        mail(actualUid=mailUid+100_000)
        assertNull(verifiedMailOwnerInstallation(app,MAIL_OWNER_PACKAGE,mailUid+100_000))
        mail(permissions=emptyArray())
        assertNull(verifiedMailOwnerInstallation(app,MAIL_OWNER_PACKAGE,mailUid))
        mail(shared="old.shared")
        assertNull(verifiedMailOwnerInstallation(app,MAIL_OWNER_PACKAGE,mailUid))
        mail(updated=3000)
        assertNotEquals(first,requireNotNull(verifiedMailOwnerInstallation(app,MAIL_OWNER_PACKAGE,mailUid)))
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(false)
        assertNull(verifiedMailOwnerInstallation(app,MAIL_OWNER_PACKAGE,mailUid))
        // Explicit known Mail route is chosen before ordinary authorization;
        // malformed URI fails inside the typed owner before any native call,
        // even when there is no valid app permission or active FGS owner.
        assertThrows(FileNotFoundException::class.java){
            openResourceExchange(app,MAIL_OWNER_PACKAGE,mailUid,
                Uri.parse("content://com.smallthingz.centeral.ipc/resource-exchange/v1?wrong=1"),"rw")
        }
    }

    @Test fun malformedRouteNeverReachesNativeOrSocket() {
        val base="content://com.smallthingz.centeral.ipc/resource-exchange/v1"
        for (uri in listOf(base+"?x=1",base+"/", "content://com.smallthingz.centeral.folders/request",
            "content://com.smallthingz.centeral.ipc/resource-exchange/%76%31")) {
            assertThrows(FileNotFoundException::class.java) {
                MyFmFolderResourceRuntime.open(app,MYFM_UPLOAD_PACKAGE,uid,Uri.parse(uri),"rw")
            }
        }
        assertThrows(FileNotFoundException::class.java) {
            MyFmFolderResourceRuntime.open(app,MYFM_UPLOAD_PACKAGE,uid,Uri.parse(base),"r")
        }
    }
}
