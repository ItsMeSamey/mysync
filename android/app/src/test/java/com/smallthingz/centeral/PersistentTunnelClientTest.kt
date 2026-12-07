package com.smallthingz.centeral

import android.app.Application
import android.content.Context
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.util.UUID

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
class PersistentTunnelClientTest {
    @Test fun commitsBeforeOpenAndReconstructionOnlyQueriesLostAdmission() = fixture { f ->
        f.provider.loseOpenReply = true
        f.provider.beforeOpen = { value ->
            val saved = f.newJournal().read(ACCOUNT)
            assertEquals(value.getJSONObject("operation_id").getString("namespace"), saved.getString("namespace"))
            assertEquals(2L, saved.getLong("next"))
            assertEquals(value.getString("tunnel_id"), saved.getJSONArray("entries").getJSONObject(0).getJSONObject("request").getString("tunnel_id"))
        }
        assertThrows(IllegalStateException::class.java) { f.client.open(remote()) }
        val restored = f.client(f.newJournal())
        restored.refresh()
        assertEquals(1, f.provider.opens)
        assertEquals("127.0.0.1", restored.views().single().host)
        assertEquals(1, f.provider.gets)
        assertEquals(setOf(GENERATION), f.provider.bindings.map { it.providerGeneration }.toSet())
        assertTrue(f.provider.bindings.all { it.accountId == ACCOUNT && it.accountGeneration == 7L })
    }

    @Test fun lostCloseReceiptReplaysAfterReconstructionWithoutAnotherOpenOrClose() = fixture { f ->
        f.client.open(remote())
        f.provider.loseCloseReply = true
        assertThrows(IllegalStateException::class.java) { f.client.close(f.client.views().single().id) }
        val restored = f.client(f.newJournal())
        restored.refresh()
        assertTrue(restored.views().isEmpty())
        assertEquals(1, f.provider.opens)
        assertEquals(1, f.provider.closes)
        assertEquals(listOf(1L), f.provider.retired)
        assertEquals(1L, f.newJournal().read(ACCOUNT).getLong("retired"))
    }

    @Test fun reservedButUnadmittedOperationGetsDurableCancellationFence() = fixture { f ->
        f.provider.failBeforeAdmission = true
        assertThrows(IllegalStateException::class.java) { f.client.open(remote()) }
        val id = f.client.views().single().id
        f.client.close(id)
        assertTrue(f.client.views().isEmpty())
        assertEquals(0, f.provider.admissions)
        assertEquals("cancelled", f.provider.records.values.single().getString("phase"))
        assertTrue(f.provider.records.values.single().isNull("request"))
        assertTrue(f.provider.records.values.single().isNull("close"))
    }

    @Test fun missingReceiptInReplacementProviderCannotCreateFenceOrReopen() = fixture { f ->
        f.provider.failBeforeAdmission = true
        assertThrows(IllegalStateException::class.java) { f.client.open(remote()) }
        f.provider.generation = "2".repeat(64)
        val replacement = f.client(f.newJournal(), f.provider.generation)
        replacement.refresh()
        val id = replacement.views().single().id
        assertThrows(IllegalStateException::class.java) { replacement.close(id) }
        assertThrows(IllegalStateException::class.java) { replacement.open(remote("e")) }
        assertEquals(1, f.provider.opens)
        assertEquals(0, f.provider.closes)
        assertEquals("unknown", replacement.views().single().phase)
    }

    @Test fun historicalClosedReceiptIsCleanupEvidenceButInterruptedIsNot() = fixture { f ->
        f.client.open(remote())
        val stored = f.provider.records.values.single()
        f.provider.complete(stored)
        stored.put("provider_current", false)
        f.provider.generation = "2".repeat(64)
        val replacement = f.client(f.newJournal(), f.provider.generation)
        replacement.refresh()
        assertTrue(replacement.views().isEmpty())
        assertEquals(listOf(1L), f.provider.retired)
        replacement.open(remote("e"))
        val live = f.provider.records.values.last()
        live.put("phase", "interrupted").put("provider_current", false)
        replacement.refresh()
        assertThrows(IllegalStateException::class.java) { replacement.close(replacement.views().single().id) }
        assertThrows(IllegalStateException::class.java) { replacement.open(remote("f")) }
        assertEquals(2, f.provider.opens)
        assertEquals(0, f.provider.closes)
    }

    @Test fun partialCloseNeverRetiresAndRetryUsesSameOperation() = fixture { f ->
        f.client.open(remote())
        val id = f.client.views().single().id
        f.provider.pendingClose = true
        assertThrows(IllegalStateException::class.java) { f.client.close(id) }
        assertTrue(f.provider.retired.isEmpty())
        assertEquals("closing", f.client.views().single().phase)
        assertThrows(IllegalStateException::class.java) { f.client.open(remote("e")) }
        f.provider.pendingClose = false
        f.client.close(id)
        assertEquals(2, f.provider.closes)
        assertEquals(1, f.provider.opens)
        assertEquals(listOf(1L), f.provider.retired)
    }

    @Test fun failedOrCancelledReceiptCannotEraseAnAlreadyObservedListener() = fixture { f ->
        f.client.open(remote())
        val stored = f.provider.records.values.single()
        stored.put("phase", "failed").put("forward", JSONObject.NULL).put("close", JSONObject.NULL)
        assertThrows(Exception::class.java) { f.client.refresh() }
        assertTrue(f.provider.retired.isEmpty())
        assertEquals("open", f.newJournal().read(ACCOUNT).getJSONArray("entries").getJSONObject(0).getJSONObject("receipt").getString("phase"))
    }

    @Test fun sdkHistoricalReceiptKeepsChildCleanupWithoutInventingCurrentForward() = fixture { f ->
        f.client.open(remote())
        val stored = f.provider.records.values.single()
        f.provider.complete(stored)
        stored.put("phase", "interrupted").put("provider_current", false).put("forward", JSONObject.NULL)
        stored.getJSONObject("close").put("remote_confirmed", false).put("pending_connections", JSONArray().put(
            JSONObject().put("forward_id", "different-child-forward").put("session_id", "child-session").put("local_closed", true)))
        f.provider.generation = "2".repeat(64)
        val replacement = f.client(f.newJournal(), f.provider.generation)
        replacement.refresh()
        val view = replacement.views().single()
        assertEquals("interrupted", view.phase)
        assertEquals(1L, view.cleanupConnections)
        assertNull(view.host)
        assertThrows(IllegalStateException::class.java) { replacement.close(view.id) }
        assertEquals(0, f.provider.closes)
        assertTrue(f.provider.retired.isEmpty())
        assertEquals("listener-1", f.newJournal().read(ACCOUNT).getJSONArray("entries").getJSONObject(0).getString("forward_id"))
    }

    @Test fun missingPreviouslyObservedListenerCannotBeReplacedByCancellationFence() = fixture { f ->
        f.client.open(remote())
        val id = f.client.views().single().id
        f.provider.records.clear()
        assertThrows(IllegalStateException::class.java) { f.client.close(id) }
        assertEquals(0, f.provider.closes)
        assertEquals(1, f.newJournal().read(ACCOUNT).getJSONArray("entries").length())
    }

    @Test fun malformedClosureAndChangedOwnershipNeverAuthorizeRetirement() {
        val changes: List<(JSONObject) -> Unit> = listOf(
            { it.put("account_public_key", "f".repeat(64)) },
            { it.getJSONObject("operation_id").put("sequence", 7L) },
            { it.getJSONObject("request").put("tunnel_id", "e".repeat(32)) },
            { it.put("provider_instance", "different-instance") },
            { it.getJSONObject("forward").put("id", "another-listener") },
            { it.getJSONObject("forward").put("active_connections", -1) },
            { it.getJSONObject("close").put("remote_confirmed", false) },
            { it.getJSONObject("close").put("untracked_cleanup_connections", 1) },
        )
        changes.forEach { change -> fixture { f ->
            f.client.open(remote())
            val stored = f.provider.records.values.single()
            f.provider.complete(stored)
            change(stored)
            assertThrows(Exception::class.java) { f.client.refresh() }
            assertTrue(f.provider.retired.isEmpty())
            assertEquals(1, f.newJournal().read(ACCOUNT).getJSONArray("entries").length())
        } }
    }

    @Test fun lostRetirementAckRepeatsExactDurablePrefixBeforeAnyNewOpen() = fixture { f ->
        f.client.open(remote())
        f.provider.loseRetireReply = true
        assertThrows(IllegalStateException::class.java) { f.client.close(f.client.views().single().id) }
        assertEquals(1L, f.newJournal().read(ACCOUNT).getLong("retire_intent"))
        val restored = f.client(f.newJournal())
        assertThrows(IllegalStateException::class.java) { restored.open(remote("e")) }
        assertEquals(1, f.provider.opens)
        f.provider.loseRetireReply = false
        restored.refresh()
        assertEquals(listOf(1L, 1L, 1L), f.provider.retired)
        assertTrue(restored.views().isEmpty())
    }

    @Test fun laterTerminalListenerCannotRetireAcrossEarlierLiveOperation() = fixture { f ->
        f.client.open(remote())
        f.client.open(remote("e"))
        val ids = f.client.views().map { it.id }
        f.client.close(ids[1])
        assertTrue(f.provider.retired.isEmpty())
        assertEquals(2, f.newJournal().read(ACCOUNT).getJSONArray("entries").length())
        f.client.close(ids[0])
        assertEquals(listOf(2L), f.provider.retired)
        assertTrue(f.client.views().isEmpty())
    }

    @Test fun sharedJournalBlocksSecondOwnerFromAllocatingPastAnUnknownAdmission() = fixture { f ->
        f.provider.failBeforeAdmission = true
        assertThrows(IllegalStateException::class.java) { f.client.open(remote()) }
        val other = f.client(f.newJournal())
        assertThrows(IllegalStateException::class.java) { other.open(remote("e")) }
        assertEquals(1, f.provider.opens)
        assertEquals(2L, f.newJournal().read(ACCOUNT).getLong("next"))
    }

    @Test fun journalFailureBeforeReservationNeverDispatchesOpen() = fixture { f ->
        val failing = object : PersistentTunnelJournal {
            override fun read(account: String) = f.newJournal().read(account)
            override fun update(account: String, change: (JSONObject) -> Unit): JSONObject = error("Owned storage fault")
        }
        assertThrows(IllegalStateException::class.java) { f.client(failing).open(remote()) }
        assertEquals(0, f.provider.opens)
        assertEquals(0, f.newJournal().read(ACCOUNT).getJSONArray("entries").length())
    }

    @Test fun noPersistentFallbackToLegacyOrRawListenerApis() = fixture { f ->
        f.provider.failBeforeAdmission = true
        assertThrows(IllegalStateException::class.java) { f.client.open(remote()) }
        f.client.refresh()
        assertTrue(f.provider.operations.all { it in setOf("open_persistent_tcp_forward_operation", "get_persistent_tcp_forward_operation") })
        assertEquals(1, f.provider.opens)
    }

    @Test fun returnedGenerationMismatchRetainsIntentWithoutPublishingEndpoint() = fixture { f ->
        f.provider.responseGeneration = "2".repeat(64)
        assertThrows(IllegalStateException::class.java) { f.client.open(remote()) }
        assertNull(f.client.views().single().host)
        assertEquals("unknown", f.client.views().single().phase)
        assertEquals(1, f.newJournal().read(ACCOUNT).getJSONArray("entries").length())
    }

    @Test fun firstExplicitUdpReservationPreservesTcpEntryAndUpgradesOnce() = fixture { f ->
        f.client.open(remote())
        val before = f.newJournal().read(ACCOUNT)
        val originalEntry = before.getJSONArray("entries").getJSONObject(0).toString()
        assertEquals(1L, before.getLong("version"))
        f.client.open(remote("e").copy(transport = "udp"))
        val mixed = f.newJournal().read(ACCOUNT)
        assertEquals(2L, mixed.getLong("version"))
        assertEquals(before.getString("namespace"), mixed.getString("namespace"))
        assertEquals(originalEntry, mixed.getJSONArray("entries").getJSONObject(0).toString())
        assertFalse(mixed.getJSONArray("entries").getJSONObject(0).getJSONObject("request").has("transport"))
        assertEquals("udp", mixed.getJSONArray("entries").getJSONObject(1).getJSONObject("request").getString("transport"))
        assertEquals(listOf("tcp", "udp"), f.client.views().map { it.transport })
        f.client.close(f.client.views().first().id)
        assertTrue(f.provider.operations.contains("retire_persistent_forward_operations_through"))
        f.client.close(f.client.views().single().id)
        assertEquals(2L, f.newJournal().read(ACCOUNT).getLong("version"))
    }

    @Test fun udpLostAdmissionReloadQueriesSameIdWithoutAnotherOpen() = fixture { f ->
        f.provider.loseOpenReply = true
        assertThrows(IllegalStateException::class.java) { f.client.open(remote().copy(transport = "udp")) }
        val saved = f.newJournal().read(ACCOUNT)
        assertEquals(2L, saved.getLong("version"))
        val restored = f.client(f.newJournal()); restored.refresh()
        assertEquals(1, f.provider.opens)
        assertEquals(1, f.provider.gets)
        assertEquals("udp", restored.views().single().transport)
        assertEquals("127.0.0.1", restored.views().single().host)
        assertEquals(1, f.provider.operations.count { it == "open_persistent_forward_operation" })
        assertEquals(1, f.provider.operations.count { it == "get_persistent_forward_operation" })
    }

    @Test fun udpStopReportsOnlyJoinedLocalResourcesAndRetiresGenericPrefix() = fixture { f ->
        f.client.open(remote().copy(transport = "udp"))
        f.client.close(f.client.views().single().id)
        val receipt = f.provider.records.values.single()
        assertTrue(receipt.isNull("close"))
        assertEquals("not_observed", receipt.getJSONObject("udp_close").getString("remote_socket_join"))
        assertFalse(receipt.getJSONObject("udp_close").has("remote_confirmed"))
        assertTrue(PersistentTunnelClient.terminal(receipt))
        assertTrue(f.client.views().isEmpty())
        assertEquals("retire_persistent_forward_operations_through", f.provider.operations.last())
    }

    @Test fun udpCancelledBeforeAdmissionRetainsTransportWithoutInventingClose() = fixture { f ->
        f.provider.failBeforeAdmission = true
        assertThrows(IllegalStateException::class.java) { f.client.open(remote().copy(transport = "udp")) }
        f.client.close(f.client.views().single().id)
        val receipt = f.provider.records.values.single()
        assertEquals("udp", receipt.getString("transport"))
        assertEquals("cancelled", receipt.getString("phase"))
        assertTrue(receipt.isNull("request") && receipt.isNull("close") && !receipt.has("udp_close"))
        assertEquals(0, f.provider.admissions)
    }

    @Test fun udpPendingLocalCleanupSurvivesReloadAndRetriesSameOperation() = fixture { f ->
        f.client.open(remote().copy(transport = "udp")); f.provider.pendingClose = true
        val id = f.client.views().single().id
        assertThrows(IllegalStateException::class.java) { f.client.close(id) }
        assertEquals(1L, f.client.views().single().cleanupConnections)
        assertEquals(0, f.provider.retired.size)
        val restored = f.client(f.newJournal()); restored.refresh()
        assertFalse(PersistentTunnelClient.terminal(f.provider.records.values.single()))
        assertEquals(id, restored.views().single().id)
        f.provider.pendingClose = false; restored.close(id)
        assertEquals(1, f.provider.opens); assertEquals(2, f.provider.closes)
        assertTrue(restored.views().isEmpty())
    }

    @Test fun udpJournalRejectsDowngradeAndMismatchedTransportReceipt() = fixture { f ->
        f.client.open(remote().copy(transport = "udp"))
        val saved = f.newJournal().read(ACCOUNT)
        val downgraded = JSONObject(saved.toString()).put("version", 1)
        assertThrows(IllegalArgumentException::class.java) { PreferencesPersistentTunnelJournal.validate(downgraded, ACCOUNT) }
        val entry = saved.getJSONArray("entries").getJSONObject(0)
        val wrong = JSONObject(f.provider.records.values.single().toString()).put("transport", "tcp")
        assertThrows(IllegalArgumentException::class.java) { PersistentTunnelClient.validateReceipt(saved, entry, wrong) }
        assertEquals(saved.toString(), f.newJournal().read(ACCOUNT).toString())
    }

    @Test fun udpClosureCannotBorrowTcpConfirmationOrWeakenLocalOutcome() = fixture { f ->
        f.client.open(remote().copy(transport = "udp"))
        val ledger = f.newJournal().read(ACCOUNT); val entry = ledger.getJSONArray("entries").getJSONObject(0)
        val original = f.provider.records.values.single(); f.provider.complete(original)
        original.getJSONObject("udp_close").put("rejected_admissions", 7)
        for (key in listOf("local_listener_joined", "local_workers_joined", "local_session_closes_accepted")) {
            val changed = JSONObject(original.toString()); changed.getJSONObject("udp_close").put(key, false)
            assertFalse(PersistentTunnelClient.terminal(changed))
            assertThrows(IllegalArgumentException::class.java) { PersistentTunnelClient.validateReceipt(ledger, entry, changed) }
        }
        val forged = JSONObject(original.toString()); forged.getJSONObject("udp_close").put("remote_socket_join", "confirmed")
        assertThrows(IllegalArgumentException::class.java) { PersistentTunnelClient.validateReceipt(ledger, entry, forged) }
        val tcpClose = JSONObject(original.toString()).put("close", JSONObject().put("local_closed", true).put("remote_confirmed", true))
        assertThrows(IllegalArgumentException::class.java) { PersistentTunnelClient.validateReceipt(ledger, entry, tcpClose) }
        for (invalid in listOf<Any>(-1, "7", true, JSONObject.NULL)) {
            val changed = JSONObject(original.toString()); changed.getJSONObject("udp_close").put("rejected_admissions", invalid)
            assertThrows(IllegalArgumentException::class.java) { PersistentTunnelClient.validateReceipt(ledger, entry, changed) }
        }
        PersistentTunnelClient.validateReceipt(ledger, entry, original)
    }

    private class Provider : BuiltInTunnelRequest {
        var generation = GENERATION
        var responseGeneration: String? = null
        var loseOpenReply = false
        var failBeforeAdmission = false
        var loseCloseReply = false
        var loseRetireReply = false
        var pendingClose = false
        var beforeOpen: ((JSONObject) -> Unit)? = null
        var opens = 0
        var admissions = 0
        var gets = 0
        var closes = 0
        val retired = mutableListOf<Long>()
        val operations = mutableListOf<String>()
        val bindings = mutableListOf<BuiltInTunnelBinding>()
        val records = linkedMapOf<Long, JSONObject>()
        private fun reply(result: String, data: Any = JSONObject.NULL) = JSONObject().put("result", result)
            .put("data", data).put("provider_generation", responseGeneration ?: generation).toString()
        override fun send(binding: BuiltInTunnelBinding, requestJson: String): String {
            assertEquals(ACCOUNT, binding.accountId)
            assertEquals(generation, binding.providerGeneration)
            bindings += binding
            val value = JSONObject(requestJson)
            assertEquals(ACCOUNT, value.getString("expected_account"))
            val operation = value.getString("operation")
            operations += operation
            if (operation in setOf("retire_persistent_tcp_forward_operations_through", "retire_persistent_forward_operations_through")) {
                retired += value.getLong("through")
                if (loseRetireReply) error("Lost retirement acknowledgement")
                return reply("applied")
            }
            val id = value.getJSONObject("operation_id")
            val sequence = id.getLong("sequence")
            val generic = operation in setOf("open_persistent_forward_operation", "get_persistent_forward_operation", "close_persistent_forward_operation")
            val transport = if (generic) value.getString("transport") else "tcp"
            require(transport in setOf("tcp", "udp"))
            records[sequence]?.let { require(it.optString("transport", "tcp") == transport) }
            val result = if (generic) "forward_operation" else "persistent_forward_operation"
            return when (operation) {
                "open_persistent_tcp_forward_operation", "open_persistent_forward_operation" -> {
                    opens++
                    beforeOpen?.invoke(value)
                    if (failBeforeAdmission) error("Lost request before admission")
                    val request = JSONObject().put("target", value.getJSONObject("target")).put("tunnel_id", value.getString("tunnel_id")).put("local_port", value.getInt("local_port"))
                    val forward = JSONObject().put("id", "listener-$sequence").put("target", request.getJSONObject("target"))
                        .put("tunnel_id", request.getString("tunnel_id")).put("host", "127.0.0.1").put("port", 30000 + sequence)
                        .put("state", "listening").put("active_connections", 0).put("accepted_connections", 0)
                        .put("pending_cleanup_connections", 0).put("untracked_cleanup_connections", 0).put("last_error", JSONObject.NULL)
                    val record = record(id, transport).put("request", request).put("phase", "open").put("forward", forward)
                    records[sequence] = record
                    admissions++
                    if (loseOpenReply) error("Lost open acknowledgement")
                    reply(result, record)
                }
                "get_persistent_tcp_forward_operation", "get_persistent_forward_operation" -> { gets++; reply(result, records[sequence] ?: JSONObject.NULL) }
                "close_persistent_tcp_forward_operation", "close_persistent_forward_operation" -> {
                    closes++
                    val record = records[sequence] ?: record(id, transport).put("phase", "cancelled").also { records[sequence] = it }
                    if (!record.isNull("forward")) complete(record)
                    if (pendingClose && !record.isNull("forward")) {
                        record.put("phase", "closing")
                        if (transport == "udp") record.getJSONObject("udp_close").put("local_workers_joined", false).put("local_session_closes_accepted", false)
                            .put("pending_associations", JSONArray().put(JSONObject().put("association_id", "owned-association")
                                .put("operation_id", JSONObject().put("namespace", "f".repeat(32)).put("sequence", 1))
                                .put("session_id", "udp-session-1")))
                        else record.getJSONObject("close").put("remote_confirmed", false).put("pending_connections", JSONArray().put(JSONObject()
                            .put("forward_id", record.getJSONObject("forward").getString("id")).put("session_id", "child-1").put("local_closed", true)))
                    }
                    if (loseCloseReply) error("Lost close acknowledgement")
                    reply(result, record)
                }
                else -> error("Unexpected persistent operation: $operation")
            }
        }
        private fun record(id: JSONObject, transport: String = "tcp") = JSONObject().put("operation_id", JSONObject(id.toString())).put("account_public_key", ACCOUNT)
            .put("provider_instance", "instance-$generation").put("provider_current", true).put("request", JSONObject.NULL)
            .put("forward", JSONObject.NULL).put("close", JSONObject.NULL).put("error", JSONObject.NULL)
            .also { if (transport == "udp") it.put("transport", "udp") }
        fun complete(record: JSONObject) {
            val forward = record.getJSONObject("forward")
            forward.put("state", "closed")
            if (record.optString("transport", "tcp") == "udp") {
                record.put("phase", "closed").put("close", JSONObject.NULL).put("udp_close", JSONObject()
                    .put("forward_id", forward.getString("id")).put("local_listener_joined", true).put("local_workers_joined", true)
                    .put("local_session_closes_accepted", true).put("rejected_admissions", 0).put("remote_socket_join", "not_observed")
                    .put("pending_associations", JSONArray()).put("untracked_cleanup_associations", 0).put("last_error", JSONObject.NULL))
                return
            }
            record.put("phase", "closed").put("close", JSONObject().put("forward_id", forward.getString("id"))
                .put("local_closed", true).put("remote_confirmed", true).put("pending_connections", JSONArray())
                .put("untracked_cleanup_connections", 0).put("last_error", JSONObject.NULL))
        }
    }
    private class Fixture : AutoCloseable {
        val context: Context = RuntimeEnvironment.getApplication()
        val preferenceName = "persistent-tunnels-${UUID.randomUUID()}"
        val provider = Provider()
        fun newJournal() = PreferencesPersistentTunnelJournal(context, APP, preferenceName)
        fun client(journal: PersistentTunnelJournal = newJournal(), generation: String = GENERATION) =
            PersistentTunnelClient(BuiltInTunnelBinding(ACCOUNT, 7, generation), provider, journal) { true }
        val client = client()
        override fun close() { check(context.getSharedPreferences(preferenceName, Context.MODE_PRIVATE).edit().clear().commit()) }
    }
    private fun fixture(action: (Fixture) -> Unit) { Fixture().use(action) }
    companion object {
        private const val APP = "com.smallthingz.centeral.tunnels.qa"
        private val ACCOUNT = "a".repeat(64)
        private val GENERATION = "1".repeat(64)
        private fun remote(letter: String = "d") = TunnelDescriptor("b".repeat(64), "desktop_opaque", "c".repeat(32),
            letter.repeat(32), "Development service", "tcp", true)
    }
}
