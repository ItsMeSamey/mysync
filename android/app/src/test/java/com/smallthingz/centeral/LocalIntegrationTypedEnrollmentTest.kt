package com.smallthingz.centeral

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

/** These protocol fixtures require actual Android JSON semantics, never the mockable android.jar. */
@org.junit.runner.RunWith(org.robolectric.RobolectricTestRunner::class)
@org.robolectric.annotation.Config(sdk = [28, 35], application = android.app.Application::class)
class LocalIntegrationTypedEnrollmentTest {
    private val account = "a".repeat(64)
    private val local = "b".repeat(64)
    private val peer = "c".repeat(64)
    private val principal = LocalPackagePrincipal("app.synthetic.mail", 1234, setOf("d".repeat(64)))
    private val owner = LocalProviderOwner(account, "e".repeat(64))
    private val control = "centeral.enrollment-control.v1"
    private val records = "centeral.owned-record.v1"
    private fun obj(vararg pairs: Pair<String, Any>): JSONObject = JSONObject().apply { pairs.forEach { (k,v) -> put(k,v) } }
    private fun op(seq: Int, namespace: String = "01") = obj("namespace" to namespace.repeat(16), "sequence" to seq)
    private fun a(role: String, revision: Long = 7) = obj("account" to account, "local_device" to local,
        "owner_epoch" to "02".repeat(16), "provider_instance" to "03".repeat(16), "app_id" to principal.packageName,
        "registration_revision" to "revision", "peer_device" to peer, "peer_transport_generation" to 2,
        "local_policy_revision" to revision, "role" to role)
    private fun p(role: String, flow: String) = obj("id" to "04".repeat(16), "app_id" to principal.packageName,
        "initiator_device" to if (role == "initiator") local else peer,
        "responder_device" to if (role == "initiator") peer else local, "operation" to op(1), "direction" to flow)
    private fun receipt(role: String, flow: String) = obj("admission" to a(role), "proposal" to p(role, flow),
        "local_review_revision" to "05".repeat(16), "peer_review_revision" to if (role == "initiator") "06".repeat(16) else JSONObject.NULL,
        "phase" to if (role == "initiator") "peer_accepted" else "local_accepted")
    private fun request(command: JSONObject) = obj("operation" to "enrollment_control_v1", "control" to command)
    private fun record(r: JSONObject, action: JSONObject) = obj("operation" to "owned_record_v1", "receipt" to r, "action" to action)
    private fun grant(incoming: Boolean, protocols: Set<String>, device: String = peer, revision: Long = 7) =
        LocalIntegrationGrant(principal, account, revision, false, setOf(if (incoming) LocalIntegrationScope.PublishServices else LocalIntegrationScope.UseConnections),
            emptyList(), listOf(LocalConnectionRule(LocalConnectionTarget("device", deviceId = device), protocols, emptySet(), incoming, !incoming)))
    private fun allows(request: JSONObject, grant: LocalIntegrationGrant?, pending: Boolean = false, owner: LocalProviderOwner? = this.owner) =
        LocalIntegrationPolicy.decide(principal, owner, request, grant, pending) is LocalRequestAdmission.Scoped

    @Test fun typedControlUsesExactOwnerRolePeerAndOriginalRevision() {
        val out = grant(false, setOf(control))
        val inc = grant(true, setOf(control))
        val capture = request(obj("command" to "capture", "peer_device" to peer, "role" to "initiator"))
        assertTrue(allows(capture, out)); assertFalse(allows(capture, inc))
        assertFalse(allows(capture, grant(false, setOf(control), local)))
        assertFalse(allows(capture, out, pending = true)); assertFalse(allows(capture, out, owner = null))
        assertFalse(allows(capture, null)); assertFalse(allows(capture, out.copy(principal = principal.copy(uid = 999))))
        assertFalse(allows(capture, out.copy(accountId = "f".repeat(64)))); assertFalse(allows(capture, out.copy(revoked = true, scopes = emptySet(), connectionRules = emptyList())))
        val offer = request(obj("command" to "offer", "expected" to a("initiator"), "operation" to op(1), "direction" to "initiator_receives"))
        assertTrue(allows(offer, out)); assertFalse(allows(offer, grant(false, setOf(control), revision = 8)))
        assertFalse(allows(request(obj("command" to "offer", "expected" to a("responder"), "operation" to op(1), "direction" to "initiator_sends")), inc))
        val accept = request(obj("command" to "accept", "expected" to a("responder"), "proposal" to p("responder", "initiator_sends")))
        assertTrue(allows(accept, inc)); assertFalse(allows(accept, out))
        assertFalse(allows(request(obj("command" to "accept", "expected" to a("responder"), "proposal" to p("initiator", "initiator_sends"))), inc))
        assertFalse(allows(request(obj("command" to "capture", "peer_device" to peer, "role" to "initiator", "extra" to 1)), out))
        val original = a("initiator").put("provider_instance", "08".repeat(16))
        assertTrue(allows(request(obj("command" to "recover_operation", "original" to original, "operation" to op(1))), out))
        assertFalse(allows(request(obj("command" to "recover_operation", "original" to original.put("app_id", "wrong.app"), "operation" to op(1))), out))
    }
    @Test fun ownedRecordsNeedBothProtocolsAndExactDirection() {
        for (flow in listOf("initiator_sends", "initiator_receives")) for (role in listOf("initiator", "responder")) {
            val r = receipt(role, flow)
            val inc = role == "responder"
            val g = grant(inc, setOf(control, records))
            assertTrue(allows(record(r, obj("action" to "inspect")), g))
            assertFalse(allows(record(r, obj("action" to "inspect")), grant(inc, setOf(control))))
            assertFalse(allows(record(r, obj("action" to "inspect")), grant(inc, setOf(records))))
            val c = obj("proposal" to p(role, flow), "initiator_review" to if (inc) "06".repeat(16) else "05".repeat(16),
                "responder_review" to if (inc) "05".repeat(16) else "06".repeat(16), "operation" to op(2, "07"))
            val write = record(r, obj("action" to "write", "channel" to c, "sequence" to 1, "sealed" to JSONArray(listOf(1, 2))))
            val ack = record(r, obj("action" to "acknowledge", "channel" to c, "sequence" to 1))
            val sender = (role == "initiator") == (flow == "initiator_sends")
            assertEquals(sender, allows(write, g)); assertEquals(!sender, allows(ack, g))
            assertEquals(!inc, allows(record(r, obj("action" to "open", "operation" to op(2, "07"))), g))
            assertFalse(allows(record(r, obj("action" to "open", "operation" to op(2))), g))
            assertEquals(inc, allows(record(r, obj("action" to "accept", "channel" to c)), g))
        }
    }
    @Test fun reviewHintsRetainExactTupleNotPayloadOrAuthority() {
        val req = record(receipt("responder", "initiator_receives"), obj("action" to "inspect"))
        val hint = localAccessRequest(principal, account, req)
        assertEquals("owned_record_v1", hint.operation)
        assertEquals(grant(true, setOf(control, records)).connectionRules, hint.requestedConnections)
        assertTrue(hint.requestedPublications.isEmpty())
        LocalPermissionState(requests = listOf(hint)).validate()
        val malformed = request(obj("command" to "capture", "peer_device" to peer, "role" to "bad"))
        assertTrue(localAccessRequest(principal, account, malformed).requestedConnections.isEmpty())
        assertFalse(allows(req, null)); assertFalse(LocalIntegrationPolicy.isOwnedCleanup(req))
        val old = hint.copy(operation = "other_v1")
        assertTrue(runCatching { LocalPermissionState(requests = listOf(old)).validate() }.isFailure)
    }
}
