package com.smallthingz.centeralssh

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class HostRecordTest {
    private fun bytes(value: String) = JSONArray().apply { value.encodeToByteArray().forEach { put(it.toInt() and 0xff) } }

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
