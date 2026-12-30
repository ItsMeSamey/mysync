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
class KeyboardDescriptorOsTest {
    private val runtimeApp: Application get() = RuntimeEnvironment.getApplication()
    private lateinit var app: Context
    private val uid get() = (Process.myUid() / 100_000) * 100_000 + 11069
    private val ime = ComponentName(KEYBOARD_PACKAGE, "dev.mykb.Keyboard")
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
        actualUid: Int = uid, first:Long=100, updated:Long=200) {
        val info = PackageInfo().apply {
            packageName = KEYBOARD_PACKAGE
            firstInstallTime=first;lastUpdateTime=updated;versionCode=36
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

    @Test fun actualInstalledSelectedImeAndExactInstallationEpoch() {
        val installed=requireNotNull(KeyboardDescriptorAdmission.verifiedInstallation(app,KEYBOARD_PACKAGE,uid))
        assertEquals(36L,installed.versionCode)
        val captured=KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,uid,
            {assertEquals(PackageManager.PERMISSION_GRANTED,app.packageManager.checkPermission(KEYBOARD_PERMISSION,KEYBOARD_PACKAGE))},
            {verifiedSelectedKeyboard(app)},{installedLocalPackageSnapshot(app,KEYBOARD_PACKAGE,uid)})
        assertTrue(captured.current(app))
        install(first=101,updated=201)
        assertNotNull(KeyboardDescriptorAdmission.verifiedInstallation(app,KEYBOARD_PACKAGE,uid))
        assertFalse("Same UID and signer cannot inherit prior installation",captured.current(app))
    }
    @Test fun actualWrongSignerUidPermissionOrAlternateEnabledComponentDenied() {
        assertNotNull(KeyboardDescriptorAdmission.verifiedInstallation(app,KEYBOARD_PACKAGE,uid))
        assertNull(KeyboardDescriptorAdmission.verifiedInstallation(app,KEYBOARD_PACKAGE,uid+1))
        install(signer=arrayOf(foreignSignature))
        assertNull(KeyboardDescriptorAdmission.verifiedInstallation(app,KEYBOARD_PACKAGE,uid))
        install(granted=false)
        assertNull(KeyboardDescriptorAdmission.verifiedInstallation(app,KEYBOARD_PACKAGE,uid))
        install()
        val other=ComponentName(KEYBOARD_PACKAGE,"dev.mykb.OtherIme")
        Settings.Secure.putString(app.contentResolver,Settings.Secure.DEFAULT_INPUT_METHOD,other.flattenToString())
        shadowOf(app.getSystemService(InputMethodManager::class.java)!!).setEnabledInputMethodInfoList(
            listOf(InputMethodInfo(other.packageName,other.className,"Alternate owned fixture",null)))
        assertNotNull(verifiedSelectedKeyboard(app)) // old generic selected-package verifier alone
        assertNull(KeyboardDescriptorAdmission.verifiedInstallation(app,KEYBOARD_PACKAGE,uid))
    }
    @Test fun actualLockscreenAndImeSelectionInvalidateOriginalDescriptorAdmission(){
        val first=KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,uid,{},
            {verifiedSelectedKeyboard(app)},{installedLocalPackageSnapshot(app,KEYBOARD_PACKAGE,uid)})
        assertTrue(first.current(app))
        shadowOf(app.getSystemService(KeyguardManager::class.java)!!).setIsDeviceLocked(true)
        assertFalse(first.current(app))
        assertNull(KeyboardDescriptorAdmission.verifiedInstallation(app,KEYBOARD_PACKAGE,uid))
        shadowOf(app.getSystemService(KeyguardManager::class.java)!!).setIsDeviceLocked(false)
        Settings.Secure.putString(app.contentResolver,Settings.Secure.DEFAULT_INPUT_METHOD,"foreign/.Ime")
        assertFalse(first.current(app))
        assertNull(KeyboardDescriptorAdmission.verifiedInstallation(app,KEYBOARD_PACKAGE,uid))
    }
}
