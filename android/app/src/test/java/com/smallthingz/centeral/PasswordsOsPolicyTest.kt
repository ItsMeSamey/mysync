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
        actualUid: Int = uid, updated: Long = 200, shared: String? = null) {
        val info = PackageInfo().apply {
            packageName = PASSWORDS_PACKAGE
            firstInstallTime = 100
            lastUpdateTime = updated
            versionCode = 4
            sharedUserId = shared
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

    @Test fun exactInstallationEpochFencesSameUidAndSignerReplacement() {
        val original = requireNotNull(verifiedPasswordsInstallation(app, PASSWORDS_PACKAGE, uid))
        assertEquals(100L, original.firstInstallTime)
        assertEquals(200L, original.lastUpdateTime)
        install(updated = 300)
        val successor = requireNotNull(verifiedPasswordsInstallation(app, PASSWORDS_PACKAGE, uid))
        assertEquals(original.principal, successor.principal)
        assertNotEquals(original, successor)
        assertEquals(300L, successor.lastUpdateTime)
        install(updated = 0)
        assertNull(verifiedPasswordsInstallation(app, PASSWORDS_PACKAGE, uid))
        install(shared = "foreign.shared")
        assertNull(verifiedPasswordsInstallation(app, PASSWORDS_PACKAGE, uid))
    }

    @Suppress("DEPRECATION")
    @Test fun ordinaryUnknownAppNeedsOnlyNormalPermissionAndExactInstall() {
        val name = "dev.owned.unknown"
        val ordinaryUid = uid + 10
        fun installOrdinary(updated: Long, granted: Boolean = true, shared: String? = null) {
            val info = PackageInfo().apply {
                packageName = name
                firstInstallTime = 100
                lastUpdateTime = updated
                versionCode = 1
                sharedUserId = shared
                applicationInfo = ApplicationInfo().apply {
                    packageName = name; this.uid = ordinaryUid; targetSdkVersion = 35
                }
                requestedPermissions = arrayOf(OWN_DATA_PERMISSION)
                requestedPermissionsFlags = intArrayOf(if (granted) PackageInfo.REQUESTED_PERMISSION_GRANTED else 0)
                signatures = arrayOf(foreignSignature)
                signingInfo = SigningInfo().also { shadowOf(it).setSignatures(arrayOf(foreignSignature)) }
            }
            shadowOf(app.packageManager).installPackage(info)
            shadowOf(app.packageManager).setPackagesForUid(ordinaryUid, name)
        }
        installOrdinary(200)
        assertEquals(PackageManager.PERMISSION_GRANTED, app.packageManager.checkPermission(OWN_DATA_PERMISSION, name))
        assertEquals(PackageManager.PERMISSION_DENIED, app.packageManager.checkPermission(PASSWORDS_PERMISSION, name))
        assertEquals(PackageManager.PERMISSION_DENIED, app.packageManager.checkPermission("com.smallthingz.centeral.permission.USE_PROVIDER", name))
        val original = requireNotNull(verifiedOrdinaryInstallation(app, name, ordinaryUid))
        assertEquals(name, original.principal.packageName)
        assertEquals(ordinaryUid, original.principal.uid)
        assertNull(verifiedOrdinaryInstallation(app, name, ordinaryUid + 1))
        assertNull(verifiedOrdinaryInstallation(app, PASSWORDS_PACKAGE, uid))
        installOrdinary(300)
        val successor = requireNotNull(verifiedOrdinaryInstallation(app, name, ordinaryUid))
        assertEquals(original.principal, successor.principal)
        assertNotEquals(original, successor)
        installOrdinary(300, shared = "foreign.shared")
        assertNull(verifiedOrdinaryInstallation(app, name, ordinaryUid))
        installOrdinary(300)
        shadowOf(app.packageManager).setPackagesForUid(ordinaryUid, name, "foreign.shared")
        assertNull(verifiedOrdinaryInstallation(app, name, ordinaryUid))
        installOrdinary(300, granted = false)
        assertNull(verifiedOrdinaryInstallation(app, name, ordinaryUid))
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
