package com.smallthingz.centeral

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class DeviceRenameTest {
    private val account = "ab".repeat(32)
    private val deviceId = "11".repeat(32)
    private val otherDevice = "22".repeat(32)
    private val oldName = "Centeral on android"
    private val target = DeviceRenameTarget(account, deviceId, oldName)

    @Test
    fun validatesRustWhitespaceAndUtf8ByteLimit() {
        val fourByteCharacter = "\uD83D\uDE00"
        assertEquals("", normalizedDeviceName("\t\u0085\u3000\u00a0"))
        assertEquals("\u001fX\u001f", normalizedDeviceName("\u001fX\u001f"))
        assertEquals("New phone", normalizedDeviceName("\u0085New phone\u3000"))
        assertEquals("Enter a device name.", deviceNameError(""))
        assertNull(deviceNameError(fourByteCharacter.repeat(64)))
        assertTrue(deviceNameError(fourByteCharacter.repeat(64) + "x").orEmpty().contains("256 bytes"))
    }

    @Test
    fun selectedActiveDeviceUsesItsExactIdAndCapturedAccountEvenWhenNamesMatch() {
        val inventory = inventory(row(deviceId, current = true), row(otherDevice))
        val selected = inventory.activeDeviceRenameTarget(account, otherDevice)!!
        assertEquals(target, inventory.activeDeviceRenameTarget(account, deviceId))
        var sends = 0
        val result = renameLinkedDevice(selected, "  Work phone  ", { inventory }) { request, expectedAccount ->
            sends++
            assertEquals(account, expectedAccount)
            val body = JSONObject(request)
            assertEquals("rename_device", body.getString("operation"))
            assertEquals(otherDevice, body.getString("device_id"))
            assertEquals("Work phone", body.getString("name"))
            """{"result":"applied"}"""
        }
        assertEquals(DeviceRenameOutcome.Applied, result)
        assertEquals(1, sends)
    }

    @Test
    fun accountChangeRevocationAmbiguityAndStaleNamesStopBeforeSending() {
        val inventories = listOf(
            inventory(row(deviceId), localAccount = "cd".repeat(32)),
            inventory(row(deviceId, revoked = true)),
            inventory(row(deviceId), row(deviceId, revoked = true)),
            inventory(row(otherDevice)),
            inventory(row(deviceId, name = "Changed elsewhere")),
        )
        inventories.forEach { snapshot ->
            val outcome = renameLinkedDevice(target, "Work phone", { snapshot }) { _, _ ->
                error("Invalid target must not send")
            }
            assertTrue(outcome is DeviceRenameOutcome.Rejected)
        }
        val alreadyNamed = inventory(row(deviceId, name = "Work phone"))
        assertEquals(DeviceRenameOutcome.Applied, renameLinkedDevice(target, "Work phone", { alreadyNamed }) { _, _ ->
            error("Current name already matches")
        })
    }

    @Test
    fun providerRejectionAndUnknownReceiptAreDistinctAndSendOnceEach() {
        val inventory = inventory(row(deviceId))
        assertEquals(
            DeviceRenameOutcome.Rejected("Rejected by provider"),
            renameLinkedDevice(target, "Work phone", { inventory }) { _, _ ->
                """{"result":"error","data":{"message":"Rejected by provider"}}"""
            },
        )
        var sends = 0
        assertEquals(DeviceRenameOutcome.Unknown, renameLinkedDevice(target, "Work phone", { inventory }) { _, _ ->
            sends++
            error("Reply lost")
        })
        assertEquals(1, sends)
        assertEquals(DeviceRenameOutcome.Unknown, renameLinkedDevice(target, "Work phone", { inventory }) { _, _ ->
            """{"result":"unexpected"}"""
        })
    }

    private fun inventory(vararg rows: JSONObject, localAccount: String = account) = JSONObject()
        .put("local_public_key", localAccount).put("devices", JSONArray(rows.toList()))

    private fun row(id: String, name: String = oldName, current: Boolean = false, revoked: Boolean = false) =
        JSONObject().put("id", id).put("name", name).put("current", current).put("revoked", revoked)
}
