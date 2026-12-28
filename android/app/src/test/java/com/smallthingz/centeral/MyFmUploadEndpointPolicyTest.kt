package com.smallthingz.centeral

import android.app.Application
import android.content.Context
import android.content.pm.ApplicationInfo
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.content.pm.ProviderInfo
import android.content.pm.Signature
import android.content.pm.SigningInfo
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
import java.security.cert.CertificateFactory
import java.io.File

/** Actual pinned Android PackageManager verifier with owned fixture metadata.
 * No installed user package, signing key, account, or remote Binder access. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], manifest = Config.NONE, application = Application::class)
class MyFmUploadEndpointPolicyTest {
    private val runtimeApp: Application get() = RuntimeEnvironment.getApplication()
    private lateinit var app: Context
    private val uid get() = (Process.myUid() / 100_000) * 100_000 + 12345
    private val central = "com.smallthingz.centeral"
    private val sameSignature by lazy {
        val stream = requireNotNull(javaClass.getResourceAsStream("/centeral-release-public-cert.pem"))
        Signature(stream.use { CertificateFactory.getInstance("X.509").generateCertificate(it).encoded })
    }
    private val foreignSignature = Signature(byteArrayOf(1, 2, 3, 4))

    // PackageManager metadata fixture, not an actual APK install. Give its
    // sourceDir a real owned absolute file, not Robolectric's nullable
    // manifest-less ApplicationInfo sourceDir.
    private fun sourceMetadata(packageId: String): String =
        File(runtimeApp.cacheDir, "owned-install-metadata-$packageId.apk").also { file ->
            if (!file.exists()) file.writeText("owned fixture package metadata")
        }.absolutePath

    @Suppress("DEPRECATION")
    private fun packageInfo(packageId: String, packageUid: Int, signer: Array<Signature>, permission: Boolean = true,
        updated: Long = 2000L): PackageInfo =
        PackageInfo().apply {
            packageName = packageId
            firstInstallTime = 1000L
            lastUpdateTime = updated
            versionCode = 11
            setLongVersionCode(11L)
            applicationInfo = ApplicationInfo().apply {
                packageName = packageId; this.uid = packageUid; targetSdkVersion = 35
                enabled = true
                sourceDir = if (packageId == central) runtimeApp.applicationInfo.sourceDir else sourceMetadata(packageId)
                publicSourceDir = sourceDir
            }
            requestedPermissions = arrayOf(MYFM_UPLOAD_PERMISSION)
            requestedPermissionsFlags = intArrayOf(if (permission) PackageInfo.REQUESTED_PERMISSION_GRANTED else 0)
            signatures = signer
            signingInfo = SigningInfo().also { shadowOf(it).setSignatures(signer) }
        }

    @Before fun installCenteral() {
        shadowOf(runtimeApp.packageManager).installPackage(packageInfo(central, Process.myUid(), arrayOf(sameSignature)))
        app = runtimeApp.createPackageContext(central, 0)
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(true)
        installMyFm()
    }

    private fun installMyFm(signer: Array<Signature> = arrayOf(sameSignature), actualUid: Int = uid,
        updated: Long = 2000L, updateProvider: ProviderInfo.() -> Unit = {}) {
        val info = packageInfo(MYFM_UPLOAD_PACKAGE, actualUid, signer, updated = updated)
        val provider = ProviderInfo().apply {
            packageName = MYFM_UPLOAD_PACKAGE
            applicationInfo = info.applicationInfo
            name = "dev.myfm.centeral.LinkedUploadProvider"
            authority = MYFM_UPLOAD_AUTHORITY
            exported = true
            enabled = true
            grantUriPermissions = false
            readPermission = MYFM_UPLOAD_PERMISSION
            writePermission = MYFM_UPLOAD_PERMISSION
            updateProvider()
        }
        info.providers = arrayOf(provider)
        shadowOf(app.packageManager).installPackage(info)
        shadowOf(app.packageManager).setPackagesForUid(actualUid, MYFM_UPLOAD_PACKAGE)
        shadowOf(app.packageManager).addOrUpdateProvider(provider)
        val observed = app.packageManager.getPackageInfo(MYFM_UPLOAD_PACKAGE, 0)
        assertEquals(1000L, observed.firstInstallTime)
        assertEquals(updated, observed.lastUpdateTime)
        assertEquals(11L, observed.longVersionCode)
        assertTrue(observed.applicationInfo?.sourceDir?.startsWith("/") == true)
    }

    @Test fun exactProviderPackageUidPermissionAndPinnedSignerRequired() {
        val verified = requireNotNull(verifiedMyFmUploadEndpoint(app))
        assertEquals(uid, verified.principal.uid)
        assertEquals(setOf(MYFM_UPLOAD_SIGNER_SHA256), verified.principal.signerSha256)
        assertEquals("dev.myfm.centeral.LinkedUploadProvider", verified.component.className)

        installMyFm(signer = arrayOf(foreignSignature))
        assertNull(verifiedMyFmUploadEndpoint(app))
        installMyFm(signer = arrayOf(sameSignature, foreignSignature))
        assertNull(verifiedMyFmUploadEndpoint(app))
        installMyFm()
        shadowOf(app.packageManager).setPackagesForUid(uid, MYFM_UPLOAD_PACKAGE, "foreign.shared")
        assertNull(verifiedMyFmUploadEndpoint(app))
        installMyFm(actualUid = uid + 100_000)
        assertNull(verifiedMyFmUploadEndpoint(app))
        installMyFm()
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(false)
        assertNull(verifiedMyFmUploadEndpoint(app))
    }

    @Test fun genericPermissionAliasesAndUriGrantsNeverQualify() {
        installMyFm { readPermission = "com.smallthingz.centeral.permission.USE_PROVIDER" }
        assertNull(verifiedMyFmUploadEndpoint(app))
        installMyFm { writePermission = null }
        assertNull(verifiedMyFmUploadEndpoint(app))
        installMyFm { grantUriPermissions = true }
        assertNull(verifiedMyFmUploadEndpoint(app))
        installMyFm { exported = false }
        assertNull(verifiedMyFmUploadEndpoint(app))
        installMyFm { enabled = false }
        assertNull(verifiedMyFmUploadEndpoint(app))
    }

    @Test fun sameSignerUidAndVersionUpdateChangesOpaqueInstallationEpoch() {
        val original = requireNotNull(verifiedMyFmUploadEndpoint(app))
        installMyFm(updated = 3000L)
        val updated = requireNotNull(verifiedMyFmUploadEndpoint(app))
        assertEquals(original.principal, updated.principal)
        assertEquals(original.component, updated.component)
        assertNotEquals(original.installEpoch, updated.installEpoch)
        installMyFm(updated = 0L)
        assertNull(verifiedMyFmUploadEndpoint(app))
    }

    @Test fun matchingOsForeignSignersStillDoNotReplacePinnedMyFmCertificate() {
        shadowOf(app.packageManager).installPackage(packageInfo(central, Process.myUid(), arrayOf(foreignSignature)))
        installMyFm(signer = arrayOf(foreignSignature))
        assertEquals(PackageManager.SIGNATURE_MATCH, app.packageManager.checkSignatures(central, MYFM_UPLOAD_PACKAGE))
        assertNull(verifiedMyFmUploadEndpoint(app))
    }
}
