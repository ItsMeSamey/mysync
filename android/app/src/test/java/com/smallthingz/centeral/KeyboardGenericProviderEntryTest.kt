package com.smallthingz.centeral

import android.app.Application
import android.os.Bundle
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

/** Exercise the generic entry itself; its denial must precede context, bootstrap
 * and native dispatch. No provider attachment/account/native mock is needed. */
@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, packageName = "com.smallthingz.centeral",
    sdk = [28, 35], application = Application::class)
class KeyboardGenericProviderEntryTest {
    private fun envelope(appId: String) = Bundle().apply {
        putString(CenteralProvider.KEY_APP_ID, appId)
        putString(CenteralProvider.KEY_REQUEST, """{"operation":"get_state"}""")
        putString(CenteralProvider.KEY_EXPECTED_ACCOUNT, "a".repeat(64))
        putString(CenteralProvider.KEY_EXPECTED_PROVIDER_GENERATION, "owned-fixture")
    }

    @Test fun keyboardCannotReachAnyGenericEntryBeforeContextOrNativeDispatch() {
        val provider = CenteralProvider()
        assertNull(provider.context)
        shadowOf(provider).setCallingPackage(KEYBOARD_PACKAGE)
        for (method in listOf(CenteralProvider.METHOD_REQUEST, CenteralProvider.METHOD_REQUEST_FOR_ACCOUNT,
            CenteralProvider.METHOD_REQUEST_FOR_OWNER, CenteralProvider.METHOD_NATIVE_FOLDER_SESSION)) {
            val denied = assertThrows(SecurityException::class.java) {
                provider.call(method, null, envelope(KEYBOARD_PACKAGE))
            }
            assertEquals("Keyboard requires its dedicated broker", denied.message)
            assertNull(provider.context)
        }
    }

    @Test fun keyboardCannotClaimAnotherPackageToReachGenericDispatch() {
        val provider = CenteralProvider()
        assertNull(provider.context)
        shadowOf(provider).setCallingPackage(KEYBOARD_PACKAGE)
        val denied = assertThrows(SecurityException::class.java) {
            provider.call(CenteralProvider.METHOD_REQUEST, null, envelope("owned.other.application"))
        }
        assertEquals("app_id must match the calling Android package", denied.message)
        assertNull(provider.context)
    }
}
