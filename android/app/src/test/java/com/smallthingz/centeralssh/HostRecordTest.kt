package com.smallthingz.centeralssh

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class HostRecordTest {
    private fun bytes(value: String) = JSONArray().apply { value.encodeToByteArray().forEach { put(it.toInt() and 0xff) } }

    @Test
    fun selectedExternalHostKeepsBothAccountAndDeviceWhileOwnDevicesStayImplicit() {
        val first = HostRecord("service", "Shell", "account", "device-one", "Laptop", "tunnel")
        val second = first.copy(deviceId = "device-two")
        for (host in listOf(first, second)) {
            val target = CenteralClient.forwardTarget(host, "local")
            assertEquals("account_device", target.getString("type"))
            assertEquals(host.accountId, target.getString("public_key"))
            assertEquals(host.deviceId, target.getString("device_id"))
            val own = CenteralClient.forwardTarget(host, "account")
            assertEquals("device", own.getString("type"))
            assertEquals(host.deviceId, own.getString("device_id"))
            assertFalse(own.has("public_key"))
        }
    }

    @Test
    fun malformedAndInactiveRowsDoNotHideOtherValidHosts() {
        val valid = JSONObject().put("active", true).put("service_id", "service").put("name", "Remote")
            .put("account_id", "account").put("device_id", "other").put("device_name", "Other").put("tunnel_id", "tunnel")
        val records = listOf(bytes("broken"), bytes("{}"), bytes(valid.toString()))
            .mapNotNull { CenteralClient.parseHostRecord(it, "current") }
        assertEquals(listOf("service"), records.map { it.serviceId })
        assertNull(CenteralClient.parseHostRecord(bytes(valid.toString()), "other"))
        valid.put("active", false)
        assertNull(CenteralClient.parseHostRecord(bytes(valid.toString()), "current"))
    }
}
