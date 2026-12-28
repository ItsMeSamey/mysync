package com.smallthingz.centeral

import android.app.Application
import android.app.KeyguardManager
import android.content.ComponentName
import android.content.Context
import android.content.pm.ApplicationInfo
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.content.pm.Signature
import android.content.pm.SigningInfo
import android.os.Process
import android.os.Build
import android.os.UserManager
import android.provider.Settings
import android.view.inputmethod.InputMethodInfo
import android.view.inputmethod.InputMethodManager
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.security.cert.CertificateFactory

/** Exercises actual production OS verifier using framework shadow facts.
 * Permission grant is an input from PackageManager, not simulated knownSigner
 * package-install enforcement; merged manifest / actual device grant is a
 * distinct platform qualification. No JNI, user account or native mock. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], manifest = Config.NONE, application = Application::class)
class KeyboardOsPolicyTest {
    private val runtimeApp: Application get() = RuntimeEnvironment.getApplication()
    private lateinit var app: Context
    private val uid get() = (Process.myUid() / 100_000) * 100_000 + 11069
    private val ime = ComponentName(KEYBOARD_PACKAGE, "$KEYBOARD_PACKAGE.Ime")
    private fun signature(name: String): Signature {
        val stream = requireNotNull(javaClass.getResourceAsStream(name))
        val cert = stream.use { CertificateFactory.getInstance("X.509").generateCertificate(it) }
        return Signature(cert.encoded)
    }
    private val publicSignature by lazy { signature("/keyboard-release-public-cert.pem") }
    private val centralSignature by lazy { signature("/centeral-release-public-cert.pem") }
    private val foreignSignature = Signature(byteArrayOf(1, 2, 3, 4))

    @Suppress("DEPRECATION")
    @Before fun setup() {
        // Standalone Robolectric has no product APK, so its actual test
        // Application package is org.robolectric.default. Install a real
        // framework package fixture and obtain an Android package context
        // rather than overriding Context/packageName or changing production.
        val provider = PackageInfo().apply {
            packageName = KEYBOARD_PROVIDER_PACKAGE
            applicationInfo = ApplicationInfo().apply {
                packageName = KEYBOARD_PROVIDER_PACKAGE
                uid = Process.myUid()
                targetSdkVersion = 35
                sourceDir = runtimeApp.applicationInfo.sourceDir
                publicSourceDir = runtimeApp.applicationInfo.publicSourceDir
            }
            signatures = arrayOf(centralSignature)
            signingInfo = SigningInfo().also { shadowOf(it).setSignatures(arrayOf(centralSignature)) }
        }
        shadowOf(runtimeApp.packageManager).installPackage(provider)
        app = runtimeApp.createPackageContext(KEYBOARD_PROVIDER_PACKAGE, 0)
        assertEquals(KEYBOARD_PROVIDER_PACKAGE, app.packageName)
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(true)
        shadowOf(app.getSystemService(KeyguardManager::class.java)!!).setIsDeviceLocked(false)
        Settings.Secure.putString(app.contentResolver, Settings.Secure.DEFAULT_INPUT_METHOD, ime.flattenToString())
        shadowOf(app.getSystemService(InputMethodManager::class.java)!!).setEnabledInputMethodInfoList(
            listOf(InputMethodInfo(ime.packageName, ime.className, "MyKB fixture", null)))
        install()
        // API28 has no knownSigner support. Use an explicitly same-signer
        // provider fixture for positive verifier cases; real production
        // Centeral has a distinct signer and must fail closed on API28.
        providerSigner(if (Build.VERSION.SDK_INT < 31) publicSignature else centralSignature)
    }

    @Suppress("DEPRECATION")
    private fun providerSigner(signer: Signature) {
        val info = app.packageManager.getPackageInfo(app.packageName,
            PackageManager.GET_SIGNATURES or PackageManager.GET_SIGNING_CERTIFICATES)
        info.signatures = arrayOf(signer)
        info.signingInfo = SigningInfo().also { shadowOf(it).setSignatures(arrayOf(signer)) }
        shadowOf(app.packageManager).installPackage(info)
    }

    @Suppress("DEPRECATION")
    private fun install(granted: Boolean = true, signer: Array<Signature> = arrayOf(publicSignature),
        actualUid: Int = uid) {
        val info = PackageInfo().apply {
            packageName = KEYBOARD_PACKAGE
            applicationInfo = ApplicationInfo().apply {
                packageName = KEYBOARD_PACKAGE; this.uid = actualUid; targetSdkVersion = 35
            }
            requestedPermissions = arrayOf(KEYBOARD_PERMISSION)
            requestedPermissionsFlags = intArrayOf(if (granted) PackageInfo.REQUESTED_PERMISSION_GRANTED else 0)
            signatures = signer
            signingInfo = SigningInfo().also { shadowOf(it).setSignatures(signer) }
        }
        shadowOf(app.packageManager).installPackage(info)
        shadowOf(app.packageManager).setPackagesForUid(actualUid, KEYBOARD_PACKAGE)
    }

    @Test fun selectedUniqueSameUserPinnedSignerAndOsPermissionAreAllRequired() {
        assertEquals(PackageManager.PERMISSION_GRANTED, app.packageManager.checkPermission(KEYBOARD_PERMISSION, KEYBOARD_PACKAGE))
        val accepted = requireNotNull(verifiedSelectedKeyboard(app))
        assertEquals(ime, accepted.component)
        assertEquals(uid, accepted.principal.uid)
        assertEquals(setOf(KEYBOARD_SIGNER_SHA256), accepted.principal.signerSha256)
        install(granted = false)
        assertEquals(PackageManager.PERMISSION_DENIED, app.packageManager.checkPermission(KEYBOARD_PERMISSION, KEYBOARD_PACKAGE))
        assertNull(verifiedSelectedKeyboard(app))
        install(granted = true, signer = arrayOf(foreignSignature))
        assertNull(verifiedSelectedKeyboard(app))
        install(granted = true, signer = arrayOf(publicSignature, foreignSignature))
        assertNull(verifiedSelectedKeyboard(app))
        install()
        shadowOf(app.packageManager).setPackagesForUid(uid, KEYBOARD_PACKAGE, "foreign.shared")
        assertNull(verifiedSelectedKeyboard(app))
        install(actualUid = uid + 100_000)
        assertNull(verifiedSelectedKeyboard(app))
    }

    @Test fun distinctActualProviderSignerIsRejectedBeforeKnownSignerSupport() {
        providerSigner(centralSignature)
        assertEquals(PackageManager.PERMISSION_GRANTED, app.packageManager.checkPermission(KEYBOARD_PERMISSION, KEYBOARD_PACKAGE))
        assertNotEquals(PackageManager.SIGNATURE_MATCH, app.packageManager.checkSignatures(app.packageName, KEYBOARD_PACKAGE))
        if (Build.VERSION.SDK_INT < 31) assertNull(verifiedSelectedKeyboard(app))
        else assertNotNull(verifiedSelectedKeyboard(app))
        providerSigner(publicSignature)
        assertEquals(PackageManager.SIGNATURE_MATCH, app.packageManager.checkSignatures(app.packageName, KEYBOARD_PACKAGE))
        assertNotNull(verifiedSelectedKeyboard(app))
    }

    @Test fun selectedEnabledComponentAndUnlockedCurrentUserAreRechecked() {
        assertNotNull(verifiedSelectedKeyboard(app))
        shadowOf(app.getSystemService(InputMethodManager::class.java)!!).setEnabledInputMethodInfoList(emptyList())
        assertNull(verifiedSelectedKeyboard(app))
        shadowOf(app.getSystemService(InputMethodManager::class.java)!!).setEnabledInputMethodInfoList(
            listOf(InputMethodInfo(ime.packageName, ime.className, "MyKB fixture", null)))
        Settings.Secure.putString(app.contentResolver, Settings.Secure.DEFAULT_INPUT_METHOD,
            ComponentName(KEYBOARD_PACKAGE, "$KEYBOARD_PACKAGE.OtherIme").flattenToString())
        assertNull(verifiedSelectedKeyboard(app))
        Settings.Secure.putString(app.contentResolver, Settings.Secure.DEFAULT_INPUT_METHOD, ime.flattenToString())
        shadowOf(app.getSystemService(KeyguardManager::class.java)!!).setIsDeviceLocked(true)
        assertNull(verifiedSelectedKeyboard(app))
        shadowOf(app.getSystemService(KeyguardManager::class.java)!!).setIsDeviceLocked(false)
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(false)
        assertNull(verifiedSelectedKeyboard(app))
    }
}
