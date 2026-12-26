package com.smallthingz.centeral

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Kotlin admission tests; native authenticated route/event enforcement is a separate suite. */
@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [35])
class LocalIntegrationTransportPolicyTest {
    private val principal = LocalPackagePrincipal("org.example.client", 21001, setOf("a".repeat(64)))
    private val owner = LocalProviderOwner("b".repeat(64), "c".repeat(64))
    private val target = LocalConnectionTarget("account", publicKey = "d".repeat(64))
    private val other = LocalConnectionTarget("account", publicKey = "e".repeat(64))
    private val outgoing = LocalConnectionRule(target, setOf("shell/1"), setOf("ssh"), false, true)
    private val incoming = LocalConnectionRule(target, setOf("chat/1"), emptySet(), true, false)
    private val publication = LocalPublicationRule("local-shell", "tcp", "127.0.0.1", 2200, listOf(target))
    private fun grant(scopes: Set<LocalIntegrationScope>, connections: List<LocalConnectionRule> = emptyList(), publications: List<LocalPublicationRule> = emptyList()) =
        LocalIntegrationGrant(principal, owner.accountId, 1, false, scopes, emptyList(), connections, publications)
    private fun request(operation: String) = JSONObject().put("operation", operation)
    private fun decide(grant: LocalIntegrationGrant, request: JSONObject) = LocalIntegrationPolicy.decide(principal, owner, request, grant, false)
    private fun allowed(grant: LocalIntegrationGrant, request: JSONObject) = assertTrue(decide(grant, request) is LocalRequestAdmission.Scoped)
    private fun denied(grant: LocalIntegrationGrant, request: JSONObject) = assertTrue(decide(grant, request) is LocalRequestAdmission.Denied)
    private fun session(peer: LocalConnectionTarget = target, protocol: String = "shell/1") = request("open_session").put("target", peer.json()).put("protocol", protocol)

    @Test fun transportScopesWithoutRulesPermitDeclarationsButNoConnectionsOrEvents() {
        val policy = grant(setOf(LocalIntegrationScope.UseConnections, LocalIntegrationScope.PublishServices))
        allowed(policy, request("register_app").put("protocols", JSONArray(listOf("shell/1"))))
        allowed(policy, request("get_stream_control_version"))
        denied(policy, session())
        denied(policy, request("accept_session").put("session_id", "existing"))
        denied(policy, request("poll_events"))
        denied(policy, request("register_resource"))
    }

    @Test fun outboundProtocolAndTunnelMustMatchTheExactReviewedTarget() {
        val policy = grant(setOf(LocalIntegrationScope.UseConnections), listOf(outgoing))
        allowed(policy, session())
        denied(policy, session(other)); denied(policy, session(protocol = "chat/1"))
        allowed(policy, request("prepare_controlled_local_forward").put("target", target.json()).put("tunnel_id", "ssh"))
        denied(policy, request("open_persistent_tcp_forward_operation").put("target", other.json()).put("tunnel_id", "ssh"))
        denied(policy, request("open_local_tcp_forward").put("target", target.json()).put("tunnel_id", "other"))
        denied(policy, session().put("protocol", 4))
    }

    @Test fun genericUdpOpenRequiresAnExactApprovedDeviceAndTunnel() {
        val devices = listOf(LocalConnectionTarget("device", deviceId = "f".repeat(64)),
            LocalConnectionTarget("account_device", publicKey = target.publicKey, deviceId = "f".repeat(64)))
        for (device in devices) {
            val rule = LocalConnectionRule(device, emptySet(), setOf("datagrams"), false, true)
            val policy = grant(setOf(LocalIntegrationScope.UseConnections), listOf(rule))
            val open = request("open_persistent_forward_operation").put("transport", "udp")
                .put("target", device.json()).put("tunnel_id", "datagrams")
            allowed(policy, open)
            denied(policy, JSONObject(open.toString()).put("tunnel_id", "other"))
            denied(policy, JSONObject(open.toString()).put("target", device.copy(deviceId = "9".repeat(64)).json()))
            denied(grant(emptySet(), listOf(rule)), open)
            denied(grant(emptySet()).copy(revoked = true), open)
            assertTrue(LocalIntegrationPolicy.decide(principal, owner, open, policy, true) is LocalRequestAdmission.Denied)
        }
    }

    @Test fun genericUdpDoesNotExpandAccountOrGroupRulesAndRequiresTypedTransport() {
        for (broad in listOf(target, LocalConnectionTarget("group", groupId = "team"))) {
            val policy = grant(setOf(LocalIntegrationScope.UseConnections),
                listOf(LocalConnectionRule(broad, emptySet(), setOf("datagrams"), false, true)))
            val open = request("open_persistent_forward_operation").put("transport", "udp")
                .put("target", broad.json()).put("tunnel_id", "datagrams")
            denied(policy, open)
            // The generic TCP alias retains the legacy reviewed-target semantics.
            allowed(policy, JSONObject(open.toString()).put("transport", "tcp"))
        }
        val device = LocalConnectionTarget("device", deviceId = "f".repeat(64))
        val policy = grant(setOf(LocalIntegrationScope.UseConnections),
            listOf(LocalConnectionRule(device, emptySet(), setOf("datagrams"), false, true)))
        val open = request("open_persistent_forward_operation").put("target", device.json()).put("tunnel_id", "datagrams")
        denied(policy, open)
        for (invalid in listOf<Any>(JSONObject.NULL, 1, true, "UDP", "sctp")) {
            denied(policy, JSONObject(open.toString()).put("transport", invalid))
        }
        // Existing serialized TCP calls have no new mandatory transport field.
        allowed(grant(setOf(LocalIntegrationScope.UseConnections), listOf(outgoing)),
            request("open_persistent_tcp_forward_operation").put("target", target.json()).put("tunnel_id", "ssh"))
    }

    @Test fun genericUdpHintsPreserveOnlyExactDeviceTunnelAndRejectMalformedRequests() {
        val device = LocalConnectionTarget("account_device", publicKey = target.publicKey, deviceId = "f".repeat(64))
        val rule = LocalConnectionRule(device, emptySet(), setOf("datagrams"), false, true)
        val open = request("open_persistent_forward_operation").put("transport", "udp")
            .put("target", device.json()).put("tunnel_id", "datagrams")
            .put("operation_id", JSONObject().put("namespace", "PRIVATE-NAMESPACE"))
            .put("data", "PRIVATE-DATAGRAM")
        val hint = localAccessRequest(principal, owner.accountId, open)
        assertEquals(listOf(rule), hint.requestedConnections)
        val encoded = LocalPermissionCodec.encode(LocalPermissionState(requests = listOf(hint)))
        assertFalse(encoded.contains("PRIVATE-NAMESPACE")); assertFalse(encoded.contains("PRIVATE-DATAGRAM"))
        assertEquals(hint, LocalPermissionCodec.decode(encoded).requests.single())
        val invalid = listOf(
            JSONObject(open.toString()).put("transport", "UDP"),
            JSONObject(open.toString()).apply { remove("transport") },
            JSONObject(open.toString()).put("target", target.json()),
            JSONObject(open.toString()).put("target", device.json().put("unknown", "value")),
            JSONObject(open.toString()).put("tunnel_id", 7))
        for (request in invalid) assertTrue(localAccessRequest(principal, owner.accountId, request).requestedConnections.isEmpty())
    }

    @Test fun genericForwardCleanupRemainsNativeOwnedAfterPermissionRevocation() {
        val policy = grant(emptySet()).copy(revoked = true)
        for (operation in listOf("get_persistent_forward_operation", "close_persistent_forward_operation",
            "retire_persistent_forward_operations_through")) {
            val cleanup = request(operation)
            assertTrue(LocalIntegrationPolicy.isOwnedCleanup(cleanup))
            assertTrue(LocalIntegrationPolicy.decide(principal, owner, cleanup, policy, true) is LocalRequestAdmission.OwnedCleanup)
            assertTrue(localAccessRequest(principal, owner.accountId, cleanup).requestedConnections.isEmpty())
            assertTrue(LocalIntegrationPolicy.decide(principal, null, cleanup, policy, false) is LocalRequestAdmission.Denied)
        }
        // Kotlin only routes cleanup; native still validates IDs, transport and original owner.
        denied(policy, request("open_persistent_forward_operation"))
        denied(policy, request("session_send_datagram"))
    }

    @Test fun sessionWriteContextNeedsAnActiveTransportGrantAndNeverBootstrapOrCleanup() {
        val active = grant(setOf(LocalIntegrationScope.UseConnections), listOf(outgoing))
        val incomingGrant = grant(setOf(LocalIntegrationScope.PublishServices), listOf(incoming))
        val unrelated = grant(setOf(LocalIntegrationScope.ResourceRegistration))
        val revoked = grant(emptySet()).copy(revoked = true)
        for (operation in listOf("get_session", "get_session_write_context", "session_write_if_current")) {
            val value = request(operation).put("session_id", "synthetic-reviewed-session")
            // Native owns exact durable session/rule/context admission; Kotlin must
            // neither grant Bootstrap/Cleanup nor invent broader permissions.
            assertFalse(LocalIntegrationPolicy.isOwnedCleanup(value))
            allowed(active, value)
            allowed(incomingGrant, value)
            denied(unrelated, value)
            denied(revoked, value)
            assertTrue(LocalIntegrationPolicy.decide(principal, owner, value, null, false) is LocalRequestAdmission.Denied)
            assertTrue(LocalIntegrationPolicy.decide(principal, owner, value, active, true) is LocalRequestAdmission.Denied)
            assertTrue(LocalIntegrationPolicy.decide(principal, null, value, active, false) is LocalRequestAdmission.Denied)
            assertTrue(LocalIntegrationPolicy.decide(principal, owner, value, active.copy(accountId = "e".repeat(64)), false) is LocalRequestAdmission.Denied)
        }
    }

    @Test fun exactPairingOperationsRequireAnActiveDeviceAdminGrant() {
        val active = grant(setOf(LocalIntegrationScope.DeviceAdmin))
        val unrelated = grant(setOf(LocalIntegrationScope.AccountAdmin, LocalIntegrationScope.UseConnections), listOf(outgoing))
        val revoked = active.copy(revoked = true, scopes = emptySet())
        for (operation in listOf("list_device_pairing_reviews", "create_device_invite_exact", "respond_to_device_pairing_exact")) {
            val value = request(operation)
            // Native owns the exact account/device/review-generation and queue proof.
            assertFalse(LocalIntegrationPolicy.isOwnedCleanup(value))
            allowed(active, value)
            denied(unrelated, value)
            denied(revoked, value)
            assertTrue(LocalIntegrationPolicy.decide(principal, owner, value, null, false) is LocalRequestAdmission.Denied)
            assertTrue(LocalIntegrationPolicy.decide(principal, owner, value, active, true) is LocalRequestAdmission.Denied)
            assertTrue(LocalIntegrationPolicy.decide(principal, null, value, active, false) is LocalRequestAdmission.Denied)
            assertTrue(LocalIntegrationPolicy.decide(principal, owner, value, active.copy(accountId = "e".repeat(64)), false) is LocalRequestAdmission.Denied)
        }
    }

    @Test fun incomingAndOutgoingDoNotGainEachOthersScopeOrProtocol() {
        val outgoingOnly = grant(setOf(LocalIntegrationScope.UseConnections), listOf(outgoing, incoming))
        denied(outgoingOnly, request("accept_session"))
        denied(outgoingOnly, session(protocol = "chat/1"))
        val incomingOnly = grant(setOf(LocalIntegrationScope.PublishServices), listOf(outgoing, incoming))
        allowed(incomingOnly, request("accept_session"))
        denied(incomingOnly, session())
        allowed(incomingOnly, request("wait_events"))
        // The native gate must still prove each accepted session/event's direction and principal.
    }

    @Test fun publicationRequiresItsOwnScopeExactEndpointAndAdditionalPeer() {
        val policy = grant(setOf(LocalIntegrationScope.PublishServices), publications = listOf(publication))
        val publish = request("register_tunnel").put("id", "local-shell").put("transport", "tcp").put("host", "127.0.0.1").put("port", 2200)
        allowed(policy, publish)
        denied(policy, JSONObject(publish.toString()).put("port", 2201))
        denied(policy, JSONObject(publish.toString()).put("host", "0.0.0.0"))
        denied(grant(setOf(LocalIntegrationScope.UseConnections), publications = listOf(publication)), publish)
        allowed(policy, request("set_tunnel_access").put("tunnel_id", "local-shell").put("target", target.json()))
        denied(policy, request("set_tunnel_access").put("tunnel_id", "local-shell").put("target", other.json()))
        assertThrows(IllegalArgumentException::class.java) { publication.copy(host = "127.0.0.1\n") }
        assertThrows(IllegalArgumentException::class.java) { publication.copy(allowedTargets = listOf(LocalConnectionTarget("device", deviceId = "f".repeat(64)))) }
    }

    @Test fun schemaOneMigrationCannotIntroduceTransportRights() {
        val old = LocalIntegrationGrant(principal, owner.accountId, 1, false, setOf(LocalIntegrationScope.ResourceRegistration), emptyList(), schemaVersion = 1)
        val policyJson = LocalPermissionCodec.policy(old)
        assertFalse(policyJson.has("connection_rules")); assertFalse(policyJson.has("publication_rules"))
        val state = LocalPermissionState(2, listOf(LocalGrantEntry(old, false, owner.providerGeneration)))
        // Version 1 entries predate before_connection_reduction. Construct that actual
        // wire shape independently of the current encoder, which writes version 4.
        val root = JSONObject().put("version", 1).put("next_revision", 2)
            .put("entries", JSONArray().put(JSONObject().put("policy", policyJson).put("pending", false)
                .put("applied_provider_generation", owner.providerGeneration)))
            .put("requests", JSONArray())
        val decoded = LocalPermissionCodec.decode(root.toString())
        assertEquals(state, decoded)
        val restored = decoded.entries.single().policy
        assertEquals(old, restored); denied(restored, session())
        val mislabeledCurrent = JSONObject(LocalPermissionCodec.encode(state)).put("version", 1)
        assertThrows(IllegalStateException::class.java) { LocalPermissionCodec.decode(mislabeledCurrent.toString()) }
        assertThrows(IllegalArgumentException::class.java) { old.copy(scopes = old.scopes + LocalIntegrationScope.UseConnections) }
    }

    @Test fun rejectedRequestHintsRetainOnlyTheExactSafeTuple() {
        val raw = session().put("metadata", JSONObject().put("secret", "PRIVATE-PAYLOAD")).put("data", "PRIVATE-PAYLOAD")
        val hint = localAccessRequest(principal, owner.accountId, raw)
        assertEquals(listOf(outgoing.copy(tunnelIds = emptySet())), hint.requestedConnections)
        val encoded = LocalPermissionCodec.encode(LocalPermissionState(requests = listOf(hint)))
        assertFalse(encoded.contains("PRIVATE-PAYLOAD")); assertFalse(encoded.contains("metadata"))
        assertEquals(hint, LocalPermissionCodec.decode(encoded).requests.single())
    }

    @Test fun revokeRetainsOnlyNativeOwnedCleanupRoutingAndNoPayloadOrDiscovery() {
        val policy = grant(setOf(LocalIntegrationScope.UseConnections), listOf(outgoing)).copy(
            revoked = true, scopes = emptySet(), connectionRules = emptyList())
        for (operation in listOf("close_session", "get_session_operation", "close_persistent_tcp_forward_operation", "retire_tunnel_publication")) {
            assertTrue(decide(policy, request(operation)) is LocalRequestAdmission.OwnedCleanup)
        }
        for (operation in listOf("session_write", "session_send_datagram", "poll_events", "list_people", "open_session")) denied(policy, request(operation))
        assertTrue(decide(policy, request("list_devices")) is LocalRequestAdmission.Bootstrap)
        // Native owns the exact-ID proof, sanitized receipt and current-device-only projection.
    }
}
