package com.smallthingz.centeral

import android.content.ComponentName
import android.app.Application
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], manifest = Config.NONE, application = Application::class)
class KeyboardBrokerAdmissionTest {
    private val digest = "d".repeat(64)
    private val principal = LocalPackagePrincipal(KEYBOARD_PACKAGE, 11069, setOf(digest))
    private val selected = SelectedKeyboard(principal, ComponentName(KEYBOARD_PACKAGE, "$KEYBOARD_PACKAGE.Ime"))
    private fun denied(block: () -> Unit) {
        try { block(); fail("expected denial") } catch (_: SecurityException) {}
    }

    @Test fun exactOriginalBinderCallerBeforeActionAndNoCallerArguments() {
        val order = mutableListOf<String>()
        val result = dispatchKeyboardCaller("open", null, false, KEYBOARD_PACKAGE, 11069,
            { order += "permission" }, { order += "selected"; selected }) {
            assertEquals(principal, it.principal)
            order += "action"; 7
        }
        assertEquals(7, result)
        assertEquals(listOf("permission", "selected", "action"), order)
        for ((method, arg, extras) in listOf(Triple("other", null, false), Triple("open", "peer", false), Triple("wake", null, true))) {
            denied { dispatchKeyboardCaller(method, arg, extras, KEYBOARD_PACKAGE, 11069,
                { fail("no side effects for malformed call") }, { selected }) { fail("unexpected action") } }
        }
    }

    @Test fun foreignUidMissingSelectionOrPermissionNeverDispatches() {
        denied { dispatchKeyboardCaller("open", null, false, "foreign", 11069,
            { fail("foreign caller") }, { selected }) { fail("unexpected action") } }
        denied { dispatchKeyboardCaller("open", null, false, KEYBOARD_PACKAGE, 11070,
            {}, { selected }) { fail("unexpected action") } }
        denied { dispatchKeyboardCaller("wake", null, false, KEYBOARD_PACKAGE, 11069,
            {}, { null }) { fail("unexpected action") } }
        denied { dispatchKeyboardCaller("wake", null, false, KEYBOARD_PACKAGE, 11069,
            { throw SecurityException() }, { fail("selected lookup after denied permission"); selected }) { fail("unexpected action") } }
    }

    @Test fun exactSignerAndReviewedOneDeviceScopeNeverBroadGrant() {
        assertTrue(isPinnedKeyboardPrincipal(principal, digest))
        assertFalse(isPinnedKeyboardPrincipal(principal.copy(signerSha256 = setOf(digest, "e".repeat(64))), digest))
        assertFalse(isPinnedKeyboardPrincipal(principal.copy(packageName = "other"), digest))
        val rule = keyboardRule("b".repeat(64))
        assertTrue(isExactKeyboardRule(rule))
        assertFalse(isExactKeyboardRule(rule.copy(allowIncoming = false)))
        assertFalse(isExactKeyboardRule(rule.copy(protocols = setOf("mykb.sync", "other"))))
        val owner = LocalProviderOwner("a".repeat(64), "c".repeat(64))
        val scope = setOf(LocalIntegrationScope.KeyboardSync)
        val grant = LocalIntegrationGrant(principal, owner.accountId, 1, false, scope, emptyList(), listOf(rule))
        val request = org.json.JSONObject().put("operation", "open_local_tcp_forward")
            .put("target", rule.target.json()).put("tunnel_id", "mykb")
        assertTrue(LocalIntegrationPolicy.decide(principal, owner, request, grant, pendingTransition = false) is LocalRequestAdmission.Denied)
        try {
            grant.copy(scopes = scope + LocalIntegrationScope.UseConnections)
            fail("typed scope cannot broaden")
        } catch (_: IllegalArgumentException) {}
    }
}
