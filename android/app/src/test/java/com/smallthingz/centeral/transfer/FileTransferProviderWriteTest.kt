package com.smallthingz.centeral.transfer

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Exercises the production frame-to-byte-array boundary; native dispatch is owned by Rust tests. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class FileTransferProviderWriteTest {
    private val account = "a".repeat(64)
    private val peerDevice = "b".repeat(64)
    private val local = "c".repeat(64)
    private val generation = "d".repeat(64)
    private val previousGeneration = "e".repeat(64)
    private val app = "com.smallthingz.centeral.files.qa"
    private val binding = TransferBinding(app, account, account, peerDevice,
        TransferOffer("1".repeat(32), "fixture", 0, transferSha256(ByteArray(0))))

    private inner class RecoveryWire {
        val calls = mutableListOf<String>()
        var status = "closed"
        var missingCode: String? = null
        var revoked = false
        var changedLocal = false
        var wrongPeer = false
        var wrongOwner = false
        var wrongOffer = false
        var rosterCalls = 0
        private fun answer(kind: String, data: Any) = JSONObject().put("result", kind).put("data", data)
        val wire = AutomaticReceiveWire(TransferOwner(account, 7, generation), app) { q ->
            val operation = q.getString("operation")
            calls += operation
            val raw = when (operation) {
                "list_devices" -> {
                    rosterCalls++
                    answer("devices", org.json.JSONArray()
                        .put(JSONObject().put("id", if (changedLocal && rosterCalls == 2) "f".repeat(64) else local)
                            .put("current", true).put("revoked", false))
                        .put(JSONObject().put("id", peerDevice).put("current", false).put("revoked", revoked)))
                }
                "get_session" -> {
                    assertEquals("original", q.getString("session_id"))
                    missingCode?.let { answer("error", JSONObject().put("code", it)) }
                        ?: answer("session", JSONObject().put("id", "original").put("owner_app", if (wrongOwner) "other" else app)
                            .put("protocol", TRANSFER_PROTOCOL).put("transport", "reliable_stream")
                            .put("status", status).put("metadata", if (wrongOffer)
                                binding.offer.copy(id = "2".repeat(32)).metadata() else binding.offer.metadata()))
                }
                "get_session_peer" -> {
                    assertEquals("original", q.getString("session_id"))
                    answer("session_peer", JSONObject().put("session_id", "original").put("initiated_by_local", false)
                        .put("account_public_key", account).put("device_id", if (wrongPeer) "f".repeat(64) else peerDevice))
                }
                else -> error("Recovery must never issue a side-effecting request: $operation")
            }
            FileTransferProvider.checkedResponse(raw.toString())
        }
        fun recover(provider: String = generation) =
            wire.recoveryDevice(binding, listOf(AutomaticReceiveAttempt("original", provider, 7)))
    }

    @Test fun recoveryWireCurrentGenerationRequiresTerminalOriginalAndExactPeer() {
        val f = RecoveryWire()
        assertEquals(local, f.recover())
        assertEquals(listOf("list_devices", "get_session", "get_session_peer", "list_devices"), f.calls)
        val active = RecoveryWire().apply { status = "open" }
        assertThrows(IllegalStateException::class.java) { active.recover() }
        assertEquals(listOf("list_devices", "get_session"), active.calls)
        for (mismatch in listOf(RecoveryWire().apply { wrongPeer = true },
            RecoveryWire().apply { wrongOwner = true }, RecoveryWire().apply { wrongOffer = true })) {
            assertThrows(IllegalStateException::class.java) { mismatch.recover() }
        }
    }

    @Test fun recoveryWireOnlyExactPriorGenerationNotFoundAllowsLocalRecovery() {
        val current = RecoveryWire().apply { missingCode = "not_found" }
        val error = assertThrows(TransferProviderFailure::class.java) { current.recover() }
        assertEquals("not_found", error.code)
        val previous = RecoveryWire().apply { missingCode = "not_found" }
        assertEquals(local, previous.recover(previousGeneration))
        assertEquals(listOf("list_devices", "get_session", "list_devices"), previous.calls)
        val unrelated = RecoveryWire().apply { missingCode = "provider_changed" }
        assertThrows(TransferProviderFailure::class.java) { unrelated.recover(previousGeneration) }
        val oldActive = RecoveryWire().apply { status = "open" }
        assertThrows(IllegalStateException::class.java) { oldActive.recover(previousGeneration) }
        assertEquals(listOf("list_devices", "get_session"), oldActive.calls)
    }

    @Test fun recoveryWireRefusesRevokedOrChangingRosterAndOtherAccount() {
        val revoked = RecoveryWire().apply { this.revoked = true }
        assertThrows(IllegalStateException::class.java) { revoked.recover() }
        assertEquals(listOf("list_devices"), revoked.calls)
        val changed = RecoveryWire().apply { changedLocal = true; missingCode = "not_found" }
        assertThrows(IllegalStateException::class.java) { changed.recover(previousGeneration) }
        val foreign = RecoveryWire()
        assertThrows(IllegalStateException::class.java) {
            foreign.wire.recoveryDevice(binding.copy(localAccount = "f".repeat(64)),
                listOf(AutomaticReceiveAttempt("original", previousGeneration, 7)))
        }
        assertTrue(foreign.calls.isEmpty())
    }

    @Test fun maximumChunkPreservesAllBytePatternsAndOpaqueSession() {
        val bytes = ByteArray(MAX_TRANSFER_CHUNK) { it.toByte() }
        val frame = TransferFrame.Chunk(71L, bytes)
        var calls = 0
        FileTransferProvider.writeFrame("opaque session/one", frame) { session, payload ->
            calls++
            assertEquals("opaque session/one", session)
            assertEquals(MAX_TRANSFER_FRAME, payload.size)
            assertArrayEquals(frame.encode(), payload)
            val decoded = TransferFrame.decode(payload) as TransferFrame.Chunk
            assertEquals(71L, decoded.offset)
            assertArrayEquals(bytes, decoded.bytes)
            JSONObject().put("result", "applied")
        }
        assertEquals(1, calls)
    }

    @Test fun preferredChunkUsesExactlyOneCurrentReliablePayloadAtProductionWriteBoundary() {
        val bytes = ByteArray(PREFERRED_TRANSFER_CHUNK) { (it % 251).toByte() }
        val frame = TransferFrame.Chunk(MAX_TRANSFER_CHUNK.toLong() + 7, bytes)
        for (observed in listOf(false, true)) {
            var calls = 0
            val records = mutableListOf<String>()
            val aggregate = SenderAggregate(1, { 1 }, records::add)
            val send: (String, ByteArray) -> JSONObject = { session, payload ->
                calls++
                assertEquals("opaque preferred session", session)
                assertEquals(65_536, payload.size)
                val decoded = TransferFrame.decode(payload) as TransferFrame.Chunk
                assertEquals(frame.offset, decoded.offset)
                assertArrayEquals(bytes, decoded.bytes)
                JSONObject().put("result", "applied")
            }
            if (observed) {
                aggregate.measure(SenderStage.StagedRead) { Unit }
                FileTransferProvider.writeObservedChunkFrame("opaque preferred session", frame, aggregate, send)
                aggregate.emitCompleted(TransferTimingSummary(bytes.size.toLong(), 1, 0))
                assertEquals(1, records.size)
            } else FileTransferProvider.writeFrame("opaque preferred session", frame, send)
            assertEquals(1, calls)
        }
    }

    @Test fun checkpointAndTerminalFramesUseTheSameBinaryEncoding() {
        val frames = listOf(TransferFrame.Checkpoint(65536L), TransferFrame.Finish, TransferFrame.Complete, TransferFrame.Cancel)
        val received = mutableListOf<ByteArray>()
        for (frame in frames) {
            FileTransferProvider.writeFrame("session", frame) { _, payload ->
                received += payload
                JSONObject().put("result", "applied")
            }
        }
        assertEquals(frames.size, received.size)
        frames.zip(received).forEach { (frame, bytes) -> assertArrayEquals(frame.encode(), bytes) }
    }

    @Test fun oversizedFrameNeverCallsTheNativeBoundary() {
        var calls = 0
        assertThrows(IllegalArgumentException::class.java) {
            FileTransferProvider.writeFrame("session", TransferFrame.Chunk(0L, ByteArray(MAX_TRANSFER_CHUNK + 1))) { _, _ ->
                calls++
                JSONObject().put("result", "applied")
            }
        }
        assertEquals(0, calls)
    }

    @Test fun uncertainWriteKeepsOriginalFailureAndDoesNotReplayOrFallBack() {
        var calls = 0
        val failure = TransferProviderFailure("network")
        val actual = assertThrows(TransferProviderFailure::class.java) {
            FileTransferProvider.writeFrame("session", TransferFrame.Chunk(0L, byteArrayOf(0, -1, -128))) { _, _ ->
                calls++
                throw failure
            }
        }
        assertSame(failure, actual)
        assertEquals(1, calls)
    }

    @Test fun unexpectedResponseCannotBecomeAppliedOrCauseAnotherWrite() {
        var calls = 0
        assertThrows(IllegalStateException::class.java) {
            FileTransferProvider.writeFrame("session", TransferFrame.Finish) { _, _ ->
                calls++
                JSONObject().put("result", "events")
            }
        }
        assertEquals(1, calls)
    }
    @Test fun observedChunkUsesOriginalBytesOnceAndIncludesResponseValidation() {
        val records = mutableListOf<String>()
        val ticks = listOf(0L, 2L, 3L, 8L, 10L, 30L).iterator()
        val aggregate = SenderAggregate(1, { ticks.next() }, records::add)
        aggregate.measure(SenderStage.StagedRead) { Unit }
        val chunk = TransferFrame.Chunk(0, byteArrayOf(0, -1, -128))
        var calls = 0
        FileTransferProvider.writeObservedChunkFrame("opaque", chunk, aggregate) { session, bytes ->
            calls++
            assertEquals("opaque", session)
            assertArrayEquals(chunk.encode(), bytes)
            JSONObject().put("result", "applied")
        }
        aggregate.emitCompleted(TransferTimingSummary(3, 50, 0))
        assertEquals(1, calls)
        assertTrue(records.single().contains("frame_encode_total_ns=5"))
        assertTrue(records.single().contains("local_write_call_total_ns=20"))
        assertFalse(ticks.hasNext())
    }

    @Test fun observedWriteFailureAndBadResponseNeverReplayOrEmitSuccess() {
        for (badResponse in listOf(false, true)) {
            val records = mutableListOf<String>()
            val aggregate = SenderAggregate(1, { 1 }, records::add)
            aggregate.measure(SenderStage.StagedRead) { Unit }
            val original = IllegalStateException("uncertain write")
            var calls = 0
            val failure = assertThrows(IllegalStateException::class.java) {
                FileTransferProvider.writeObservedChunkFrame("opaque", TransferFrame.Chunk(0, byteArrayOf(1)), aggregate) { _, _ ->
                    calls++
                    if (!badResponse) throw original
                    JSONObject().put("result", "events")
                }
            }
            if (!badResponse) assertSame(original, failure)
            aggregate.emitCompleted(TransferTimingSummary(1, 1, 0))
            assertTrue(records.isEmpty())
            assertEquals(1, calls)
        }
        var calls = 0
        val aggregate = SenderAggregate(1, { error("diagnostic clock") }) { error("No valid record") }
        FileTransferProvider.writeObservedChunkFrame("opaque", TransferFrame.Chunk(0, byteArrayOf(1)), aggregate) { _, _ ->
            calls++
            JSONObject().put("result", "applied")
        }
        assertEquals(1, calls)
    }

}
