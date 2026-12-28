package com.smallthingz.centeral

import android.app.Application
import android.content.Context
import android.content.pm.ApplicationInfo
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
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

/** Exercise the actual OS verifier with owned framework package metadata.
 * The public cert resource is already verified in the keyboard fixture;
 * no private signing key, user account, real package or vault. PackageManager
 * grants are input facts; actual merged permission install still needs test. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], manifest = Config.NONE, application = Application::class)
class PasswordsOsPolicyTest {
    private val runtimeApp: Application get() = RuntimeEnvironment.getApplication()
    private lateinit var app: Context
    private val uid get() = (Process.myUid() / 100_000) * 100_000 + 12345
    private val provider = "com.smallthingz.centeral"
    private val sameSignature by lazy {
        val stream = requireNotNull(javaClass.getResourceAsStream("/centeral-release-public-cert.pem"))
        Signature(stream.use { CertificateFactory.getInstance("X.509").generateCertificate(it).encoded })
    }
    private val foreignSignature = Signature(byteArrayOf(1,2,3,4))

    @Suppress("DEPRECATION")
    @Before fun setup() {
        val providerInfo = PackageInfo().apply {
            packageName = provider
            applicationInfo = ApplicationInfo().apply {
                packageName = provider
                uid = Process.myUid()
                targetSdkVersion = 35
                sourceDir = runtimeApp.applicationInfo.sourceDir
                publicSourceDir = runtimeApp.applicationInfo.publicSourceDir
            }
            signatures = arrayOf(sameSignature)
            signingInfo = SigningInfo().also { shadowOf(it).setSignatures(arrayOf(sameSignature)) }
        }
        shadowOf(runtimeApp.packageManager).installPackage(providerInfo)
        app = runtimeApp.createPackageContext(provider, 0)
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(true)
        install()
    }

    @Suppress("DEPRECATION")
    private fun install(granted: Boolean = true, signer: Array<Signature> = arrayOf(sameSignature),
        actualUid: Int = uid) {
        val info = PackageInfo().apply {
            packageName = PASSWORDS_PACKAGE
            applicationInfo = ApplicationInfo().apply {
                packageName = PASSWORDS_PACKAGE; this.uid = actualUid; targetSdkVersion = 35
            }
            requestedPermissions = arrayOf(PASSWORDS_PERMISSION)
            requestedPermissionsFlags = intArrayOf(if (granted) PackageInfo.REQUESTED_PERMISSION_GRANTED else 0)
            signatures = signer
            signingInfo = SigningInfo().also { shadowOf(it).setSignatures(signer) }
        }
        shadowOf(app.packageManager).installPackage(info)
        shadowOf(app.packageManager).setPackagesForUid(actualUid, PASSWORDS_PACKAGE)
    }

    @Test fun exactProviderAndMyPassPublicSignerAndUidRequired() {
        assertEquals(PackageManager.PERMISSION_GRANTED, app.packageManager.checkPermission(PASSWORDS_PERMISSION, PASSWORDS_PACKAGE))
        assertEquals(PackageManager.SIGNATURE_MATCH, app.packageManager.checkSignatures(provider, PASSWORDS_PACKAGE))
        val verified = requireNotNull(verifiedPasswordsPrincipal(app, PASSWORDS_PACKAGE, uid))
        assertEquals(setOf(PASSWORDS_SIGNER_SHA256), verified.signerSha256)
        assertEquals(uid, verified.uid)
        assertNull(verifiedPasswordsPrincipal(app, "org.smallthingz.mypass", uid))
        assertNull(verifiedPasswordsPrincipal(app, PASSWORDS_PACKAGE, uid + 1))
        install(granted = false)
        assertNull(verifiedPasswordsPrincipal(app, PASSWORDS_PACKAGE, uid))
        install(signer = arrayOf(foreignSignature))
        assertNull(verifiedPasswordsPrincipal(app, PASSWORDS_PACKAGE, uid))
        install(signer = arrayOf(sameSignature, foreignSignature))
        assertNull(verifiedPasswordsPrincipal(app, PASSWORDS_PACKAGE, uid))
        install()
        shadowOf(app.packageManager).setPackagesForUid(uid,PASSWORDS_PACKAGE,"foreign.shared")
        assertNull(verifiedPasswordsPrincipal(app, PASSWORDS_PACKAGE, uid))
        install(actualUid = uid + 100_000)
        assertNull(verifiedPasswordsPrincipal(app, PASSWORDS_PACKAGE, uid + 100_000))
    }

    @Suppress("DEPRECATION")
    @Test fun distinctProviderSignerAndLockedCredentialUserFailClosed() {
        val info = app.packageManager.getPackageInfo(provider, PackageManager.GET_SIGNATURES or PackageManager.GET_SIGNING_CERTIFICATES)
        info.signatures = arrayOf(foreignSignature)
        info.signingInfo = SigningInfo().also { shadowOf(it).setSignatures(arrayOf(foreignSignature)) }
        shadowOf(app.packageManager).installPackage(info)
        // Even a shadow-granted signature permission cannot substitute distinct signatures.
        assertEquals(PackageManager.PERMISSION_GRANTED, app.packageManager.checkPermission(PASSWORDS_PERMISSION, PASSWORDS_PACKAGE))
        assertNull(verifiedPasswordsPrincipal(app, PASSWORDS_PACKAGE, uid))
        info.signatures = arrayOf(sameSignature)
        info.signingInfo = SigningInfo().also { shadowOf(it).setSignatures(arrayOf(sameSignature)) }
        shadowOf(app.packageManager).installPackage(info)
        assertNotNull(verifiedPasswordsPrincipal(app, PASSWORDS_PACKAGE, uid))
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(false)
        assertNull(verifiedPasswordsPrincipal(app, PASSWORDS_PACKAGE, uid))
    }
}
