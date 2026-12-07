package com.smallthingz.centeral.transfer

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class DeviceSendNavigationTest {
    private val account = "11".repeat(32)
    private val first = "22".repeat(32)
    private val second = "33".repeat(32)
    private val owner = TransferOwner(account, 7, "provider-7")
    private fun row(id: String) = JSONObject().put("id", id).put("name", "Shared name")
        .put("current", false).put("revoked", false)
    private fun snapshot(vararg rows: JSONObject) = JSONObject().put("local_public_key", account)
        .put("devices", JSONArray().apply { rows.forEach { put(it) } })

    @Test fun exactDeviceSelectionSurvivesSavedStateWithoutFollowingNamesOrListOrder() {
        val original = snapshot(row(first), row(second))
        val before = original.toString()
        val selection = requireNotNull(ownDeviceSendSelection(original, owner, account, 7, first))
        val restored = DeviceSendSelection.fromJson(JSONObject(selection.toJson().toString()))
        assertEquals(selection, restored)
        assertEquals(listOf(TransferRecipient(account, first)), deviceSendRecipients(restored, owner,
            listOf(TransferRecipient(account, second), TransferRecipient(account, first)), true))
        assertEquals(selection, ownDeviceSendSelection(snapshot(row(second), row(first)), owner, account, 7, first))
        assertEquals(before, original.toString())
    }

    @Test fun contextRejectsCurrentRevokedMissingAmbiguousAndReplacedOwners() {
        for (invalid in listOf(snapshot(row(first).put("current", true)),
            snapshot(row(first).put("revoked", true)), snapshot(row(second)),
            snapshot(row(first), row(first)), snapshot(row(first).put("current", "false")),
            snapshot(row(first).apply { remove("revoked") }),
            snapshot(row(first)).put("local_public_key", second),
            snapshot(row(first)).put("devices", JSONArray().put(row(first)).put("malformed")))) {
            assertNull(ownDeviceSendSelection(invalid, owner, account, 7, first))
        }
        assertNull(ownDeviceSendSelection(snapshot(row(first)), null, account, 7, first))
        assertNull(ownDeviceSendSelection(snapshot(row(first)), owner.copy(accountGeneration = 8), account, 7, first))
        assertNull(ownDeviceSendSelection(snapshot(row(first)), owner.copy(accountId = second), account, 7, first))
        assertNull(ownDeviceSendSelection(snapshot(row("invalid")), owner, account, 7, "invalid"))
    }

    @Test fun unavailableSelectionNeverFallsBackUntilExplicitlyCleared() {
        val selection = requireNotNull(ownDeviceSendSelection(snapshot(row(first)), owner, account, 7, first))
        val target = TransferRecipient(account, first)
        val alternative = TransferRecipient(account, second)
        assertTrue(deviceSendRecipients(selection, owner, listOf(alternative), true).isEmpty())
        assertTrue(deviceSendRecipients(selection, owner, listOf(target, target, alternative), true).isEmpty())
        assertTrue(deviceSendRecipients(selection, owner.copy(providerGeneration = "replacement"), listOf(target), true).isEmpty())
        assertTrue(deviceSendRecipients(selection, owner.copy(accountGeneration = 8), listOf(target), true).isEmpty())
        assertTrue(deviceSendRecipients(selection, owner, listOf(target, alternative), false).isEmpty())
        assertEquals("Shared name", selection.deviceName)
        assertEquals(target, selection.recipient)
        assertEquals(listOf(alternative, target), deviceSendRecipients(null, owner, listOf(alternative, target), true))
    }
}
