package com.smallthingz.centeral

import android.app.Application
import android.content.pm.ApplicationInfo
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.content.pm.ProviderInfo
import android.content.pm.Signature
import android.content.pm.SigningInfo
import android.net.Uri
import android.os.Bundle
import android.os.Binder
import android.os.Process
import android.os.UserManager
import org.junit.Assert.*
import org.junit.After
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowBinder
import org.robolectric.shadow.api.Shadow
import org.robolectric.util.ReflectionHelpers.ClassParameter
import java.io.FileNotFoundException
import java.security.cert.CertificateFactory

/** Actual provider entry methods with owned package/Binder facts, no
 * fake native library or account. Do not use production manifest here. */
@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, packageName = "com.smallthingz.centeral",
    sdk = [28, 35], application = Application::class)
class PasswordsProviderEntryTest {
    private val app: Application get() = RuntimeEnvironment.getApplication()
    private val uid get() = (Process.myUid() / 100_000) * 100_000 + 12345
    private val pid get() = Process.myPid() + 1
    private val account = "a".repeat(64)
    private val providerPackage = "com.smallthingz.centeral"
    private lateinit var provider: Passwords
    private val certificate by lazy {
        val stream = checkNotNull(javaClass.getResourceAsStream("/centeral-release-public-cert.pem"))
        Signature(stream.use { CertificateFactory.getInstance("X.509").generateCertificate(it).encoded })
    }

    @Suppress("DEPRECATION")
    private fun packageInfo(name: String, packageUid: Int): PackageInfo = PackageInfo().apply {
        packageName = name
        firstInstallTime = 100
        lastUpdateTime = 200
        versionCode = 4
        applicationInfo = ApplicationInfo().apply {
            packageName = name
            uid = packageUid
            targetSdkVersion = 35
            sourceDir = app.applicationInfo.sourceDir
            publicSourceDir = app.applicationInfo.publicSourceDir
        }
        signatures = arrayOf(certificate)
        signingInfo = SigningInfo().also { shadowOf(it).setSignatures(arrayOf(certificate)) }
        if (name == PASSWORDS_PACKAGE) {
            requestedPermissions = arrayOf(PASSWORDS_PERMISSION)
            requestedPermissionsFlags = intArrayOf(PackageInfo.REQUESTED_PERMISSION_GRANTED)
        }
    }

    @Before fun installOwnedFacts() {
        assertEquals(providerPackage, app.packageName)
        PasswordsBrokerRuntime.start().close()
        shadowOf(app.packageManager).installPackage(packageInfo(providerPackage, Process.myUid()))
        shadowOf(app.packageManager).installPackage(packageInfo(PASSWORDS_PACKAGE, uid))
        shadowOf(app.packageManager).setPackagesForUid(uid, PASSWORDS_PACKAGE)
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(true)
        provider = Passwords()
        provider.attachInfo(app, ProviderInfo().apply {
            packageName = providerPackage
            applicationInfo = app.applicationInfo
            name = Passwords::class.java.name
            authority = "$providerPackage.passwords"
            readPermission = PASSWORDS_PERMISSION
            writePermission = PASSWORDS_PERMISSION
            exported = true
            grantUriPermissions = false
        })
        // Establish the caller only after provider initialization.
        ShadowBinder.setCallingPid(pid)
        ShadowBinder.setCallingUid(uid)
        shadowOf(provider).setCallingPackage(PASSWORDS_PACKAGE)
        setCallingGrant(true)
        assertNotNull(verifiedPasswordsPrincipal(app, PASSWORDS_PACKAGE, uid))
    }

    private fun setCallingGrant(granted: Boolean) {
        // Robolectric 4.15.1 ShadowContextImpl.checkCallingPermission uses
        // Process.myPid/Uid instead of Binder's caller. Populate both exact
        // owned tuples, and independently run the real framework method
        // with the Binder PID/UID (which uses the foreign permission map).
        val shadow = shadowOf(app)
        if (granted) {
            shadow.grantPermissions(pid, uid, PASSWORDS_PERMISSION)
            shadow.grantPermissions(Process.myPid(), Process.myUid(), PASSWORDS_PERMISSION)
        } else {
            shadow.denyPermissions(pid, uid, PASSWORDS_PERMISSION)
            shadow.denyPermissions(Process.myPid(), Process.myUid(), PASSWORDS_PERMISSION)
        }
        val expected = if (granted) PackageManager.PERMISSION_GRANTED else PackageManager.PERMISSION_DENIED
        assertEquals(pid, Binder.getCallingPid())
        assertEquals(uid, Binder.getCallingUid())
        assertEquals(expected, app.checkPermission(PASSWORDS_PERMISSION, pid, uid))
        assertNotEquals(pid, Process.myPid())
        assertNotEquals(uid, Process.myUid())
        assertEquals(expected, app.checkPermission(PASSWORDS_PERMISSION, Process.myPid(), Process.myUid()))
        val framework = Shadow.directlyOn<Int>(app.baseContext, "android.app.ContextImpl",
            "checkCallingPermission", ClassParameter.from(String::class.java, PASSWORDS_PERMISSION))
        assertEquals(expected, framework)
        assertEquals(expected, app.checkCallingPermission(PASSWORDS_PERMISSION))
    }

    @After fun retireOwnedFacts() {
        ShadowBinder.reset()
        PasswordsBrokerRuntime.start().close()
    }

    @Test fun unsupportedCredentialResumeAndProbeMethodsFailClosedAtActualEntry() {
        assertNull(provider.call("unlockedSession", null, null))
        for (name in listOf("probeArm", "probeClear", "register_resource", "nativeRequest")) {
            assertThrows(SecurityException::class.java) { provider.call(name, null, null) }
        }
        assertThrows(SecurityException::class.java) { provider.call("identity", "argument", null) }
        assertThrows(SecurityException::class.java) { provider.call("identity", null, Bundle()) }
    }

    @Test fun stoppedFgsAndMalformedUrisNeverReachNativeOrSocket() {
        assertFalse(PasswordsBrokerRuntime.hasActiveAccount())
        assertTrue(checkNotNull(provider.call("identity", null, null)).isEmpty)
        val base = "content://$providerPackage.passwords"
        assertThrows(FileNotFoundException::class.java) { provider.openFile(Uri.parse("$base/sync/$account"), "rw") }
        assertThrows(FileNotFoundException::class.java) { provider.openFile(Uri.parse("$base/sync/$account"), "r") }
        assertThrows(FileNotFoundException::class.java) { provider.openFile(Uri.parse("$base/sync/$account?extra=1"), "rw") }
    }

    @Test fun neutralEntryRequiresExactPathSignatureAndActiveOwner() {
        val base = "content://$providerPackage.ipc/resource-exchange/v1"
        fun open(raw: String, mode: String = "rw") =
            openResourceExchange(app, PASSWORDS_PACKAGE, Binder.getCallingUid(), Uri.parse(raw), mode)
        assertTrue(resourceExchangeUri(Uri.parse(base), "rw"))
        for (bad in listOf("$base?account=$account", "$base#x", "$base/", "$base/resource", base.replace("exchange", "%65xchange"))) {
            assertFalse(resourceExchangeUri(Uri.parse(bad), "rw"))
            assertThrows(FileNotFoundException::class.java) { open(bad) }
        }
        assertThrows(FileNotFoundException::class.java) { open(base, "r") }
        assertThrows(FileNotFoundException::class.java) { open(base) } // stopped FGS
        setCallingGrant(false)
        assertThrows(SecurityException::class.java) { open(base) }
        setCallingGrant(true)
        shadowOf(app.packageManager).setPackagesForUid(uid, PASSWORDS_PACKAGE, "foreign.shared")
        assertThrows(SecurityException::class.java) { open(base) }
    }

    @Test fun ordinaryEntryHasNoDangerousOrSignaturePermissionGate() {
        val name = "dev.owned.unknown"
        val ordinaryUid = uid + 10
        val info = packageInfo(name, ordinaryUid).apply {
            requestedPermissions = arrayOf(OWN_DATA_PERMISSION)
            requestedPermissionsFlags = intArrayOf(PackageInfo.REQUESTED_PERMISSION_GRANTED)
        }
        shadowOf(app.packageManager).installPackage(info)
        shadowOf(app.packageManager).setPackagesForUid(ordinaryUid, name)
        ShadowBinder.setCallingUid(ordinaryUid)
        val shadow = shadowOf(app)
        shadow.grantPermissions(pid, ordinaryUid, OWN_DATA_PERMISSION)
        shadow.grantPermissions(Process.myPid(), Process.myUid(), OWN_DATA_PERMISSION)
        shadow.denyPermissions(pid, ordinaryUid, PASSWORDS_PERMISSION)
        shadow.denyPermissions(Process.myPid(), Process.myUid(), PASSWORDS_PERMISSION)
        val framework = Shadow.directlyOn<Int>(app.baseContext, "android.app.ContextImpl",
            "checkCallingPermission", ClassParameter.from(String::class.java, OWN_DATA_PERMISSION))
        assertEquals(PackageManager.PERMISSION_GRANTED, framework)
        assertEquals(PackageManager.PERMISSION_DENIED, app.checkPermission(PASSWORDS_PERMISSION, pid, ordinaryUid))
        val uri = Uri.parse("content://$providerPackage.ipc/resource-exchange/v1")
        assertFalse(PasswordsBrokerRuntime.hasActiveAccount())
        // Real ordinary admission passes only the normal permission then
        // stops at the unavailable FGS, before JNI/native or data.
        assertThrows(FileNotFoundException::class.java) {
            openResourceExchange(app, name, Binder.getCallingUid(), uri, "rw")
        }
        shadow.denyPermissions(pid, ordinaryUid, OWN_DATA_PERMISSION)
        shadow.denyPermissions(Process.myPid(), Process.myUid(), OWN_DATA_PERMISSION)
        assertThrows(SecurityException::class.java) {
            openResourceExchange(app, name, Binder.getCallingUid(), uri, "rw")
        }
        assertThrows(SecurityException::class.java) {
            openResourceExchange(app, PASSWORDS_PACKAGE, Binder.getCallingUid(), uri, "rw")
        }
    }

    @Test fun missingOsPermissionAndWrongPackageCannotInvokeEvenResume() {
        setCallingGrant(false)
        assertThrows(SecurityException::class.java) { provider.call("unlockedSession", null, null) }
        setCallingGrant(true)
        shadowOf(provider).setCallingPackage("org.smallthingz.mypass")
        assertThrows(SecurityException::class.java) { provider.call("unlockedSession", null, null) }
        shadowOf(provider).setCallingPackage(PASSWORDS_PACKAGE)
        shadowOf(app.packageManager).setPackagesForUid(uid, PASSWORDS_PACKAGE, "foreign.shared")
        assertThrows(SecurityException::class.java) { provider.call("unlockedSession", null, null) }
    }
}
