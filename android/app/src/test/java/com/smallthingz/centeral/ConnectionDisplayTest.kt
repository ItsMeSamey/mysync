package com.smallthingz.centeral

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class ConnectionDisplayTest {
    private val publicKey = "0123456789abcdef".repeat(4)


    @Test
    fun outgoingCancellationResolvesOnlyTheUniqueCurrentPendingPair() {
        fun request(id: Any = "pending-1", key: Any = publicKey, incoming: Any = false) =
            JSONObject().put("id", id).put("public_key", key).put("incoming", incoming)
        fun snapshot(requests: List<JSONObject>, people: List<JSONObject> = emptyList()) =
            JSONObject().put("connection_requests", org.json.JSONArray(requests))
                .put("people", org.json.JSONArray(people))
        val current = snapshot(listOf(request()))
        val target = current.connectionRemoveTarget(publicKey, "pending-1")!!
        assertEquals(publicKey, target.publicKey)
        assertEquals("pending-1", target.outgoingRequestId)
        assertEquals(publicKey, target.displayName.replace("\u200B", ""))
        assertNull("Pending requests must not become connected-person removal targets",
            current.connectionRemoveTarget(publicKey))
        assertNull(current.connectionRemoveTarget(publicKey, "replacement"))
        assertNull(current.connectionRemoveTarget("e".repeat(64), "pending-1"))
        for (requests in listOf(
            emptyList(), listOf(request("replacement")), listOf(request(incoming = true)),
            listOf(request(incoming = "false")), listOf(request(), request()),
            listOf(request(), request("another-pending-id")),
        )) assertNull(snapshot(requests).connectionRemoveTarget(publicKey, "pending-1"))
        assertNull(snapshot(listOf(request(id = 123))).connectionRemoveTarget(publicKey, "123"))
        assertNull(snapshot(listOf(request(key = 123))).connectionRemoveTarget("123", "pending-1"))
        val person = JSONObject().put("public_key", publicKey).put("display_name", "Now connected")
        val connected = snapshot(listOf(request()), listOf(person))
        assertNull("An old pending consent must never remove a newly connected peer",
            connected.connectionRemoveTarget(publicKey, "pending-1"))
        assertEquals(ConnectionRemoveTarget(publicKey, "Now connected"), connected.connectionRemoveTarget(publicKey))
    }

    @Test
    fun incomingRowsKeepConnectionDirectionAndDeviceKind() {
        val snapshot = JSONObject("""
            {
              "connection_requests": [
                {"id":"incoming-id","incoming":true},
                {"id":"outgoing-id","incoming":false}
              ],
              "device_pairing_requests": [{"id":"device-id"}]
            }
        """.trimIndent())
        val rows = snapshot.incomingRequestRows()
        assertEquals(IncomingRequestRows(setOf("incoming-id"), setOf("device-id")), rows)
        assertEquals(false, rows.contains(IncomingRequestKind.Connection, "outgoing-id"))
        assertEquals(false, rows.contains(IncomingRequestKind.Connection, "device-id"))
        assertEquals(false, rows.contains(IncomingRequestKind.DevicePairing, "incoming-id"))
    }

    @Test
    fun jsonNullNameRetainsFullPublicKey() {
        val person = JSONObject("""{"public_key":"$publicKey","display_name":null}""")

        assertEquals(publicKey, person.connectionDisplayName().replace("\u200B", ""))
    }

    @Test
    fun missingBlankAndNonStringNamesRetainFullPublicKey() {
        val missing = JSONObject().put("public_key", publicKey)
        assertEquals(publicKey, missing.connectionDisplayName().replace("\u200B", ""))

        for (name in listOf("\"\"", "\"   \"", "42", "true", "[]", "{}")) {
            val person = JSONObject("""{"public_key":"$publicKey","display_name":$name}""")
            assertEquals(name, publicKey, person.connectionDisplayName().replace("\u200B", ""))
        }
    }

    @Test
    fun explicitNamesArePreserved() {
        for (name in listOf("Alice", "Renée 李", "null", "  Preferred name  ")) {
            val person = JSONObject().put("public_key", publicKey).put("display_name", name)
            assertEquals(name, person.connectionDisplayName())
        }
    }

    @Test
    fun missingAndJsonNullRequestMessagesAreAbsent() {
        for (request in listOf(
            JSONObject("{}"),
            JSONObject("""{"message":null}"""),
            JSONObject().put("message", JSONObject.NULL),
        )) {
            assertNull(request.connectionRequestMessage())
        }
    }

    @Test
    fun explicitRequestMessagesArePreserved() {
        for (message in listOf("Please connect", "Renée 李", "null", "", "   ", "  My message  ")) {
            val request = JSONObject().put("message", message)
            assertEquals(message, request.connectionRequestMessage())
        }
    }
}
