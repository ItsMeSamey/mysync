package com.smallthingz.centeral.livefolder

import android.os.CancellationSignal
import java.util.ArrayDeque
import java.util.concurrent.TimeUnit
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Scripted complete facade replies test mapping/ownership only, never native or transport success. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class NativeSafCopySourceTest {
    @Test fun mapsExactRequestsAndAggregatesNumericChunksWithoutImplicitAcknowledgment() {
        val binding = binding()
        val bytes = ByteArray(9003) { (it % 251).toByte() }
        val port = Port(context(binding))
        port.reply(opened(bytes.size))
        port.reply(chunk(0, bytes.copyOfRange(0, 8192), false), chunk(8192, bytes.copyOfRange(8192, bytes.size), true))
        port.reply(completion(bytes))
        port.reply(closed())
        val source = NativeSafCopySource(binding, port)
        val open = source.open(CancellationSignal(), deadline())
        assertEquals("source-token", open.value.token)
        assertTrue(port.acks.isEmpty())
        assertEquals(setOf("kind", "item"), port.requests.single().keys().asSequence().toSet())
        assertEquals("original-item", port.requests.single().getString("item"))
        source.acknowledge(open.requestId)
        val range = source.read(open.value.token, 0, bytes.size, CancellationSignal(), deadline())
        assertArrayEquals(bytes, range.value.bytes)
        assertEquals(0L, range.value.offset)
        assertEquals(listOf(1L), port.acks)
        assertEquals(0L, port.requests[1].getLong("offset"))
        assertEquals(bytes.size, port.requests[1].getInt("length"))
        source.acknowledge(range.requestId)
        val finish = source.finish(open.value.token, CancellationSignal(), deadline())
        assertTrue(finish.value.matches(open.value))
        assertEquals(hash(bytes), finish.value.sha256)
        assertEquals(listOf(1L, 2L), port.acks)
        source.acknowledge(finish.requestId)
        assertTrue(source.closeCopy(open.value.token, deadline()))
        assertEquals(listOf("open_copy", "read_copy", "finish_copy", "close_copy"), port.requests.map { it.getString("kind") })
        assertEquals(listOf(1L, 2L, 3L, 4L), port.acks)
        val proof = requireNotNull(source.cleanupEvidence)
        assertTrue(proof.tokenReplyObserved && proof.closeReplyConsumed && proof.copyAndLocalOwnerSettled)
        assertFalse(requireNotNull(proof.closure).remoteWorkersJoined)
        assertTrue(source.closeCopy(open.value.token, deadline()))
        assertEquals(4, port.requests.size)
        assertEquals(1, port.closeCalls)
    }

    @Test fun malformedOrUnboundChunksPoisonWithoutAcknowledgmentOrReadReplay() {
        val invalid = listOf<(JSONObject) -> Unit>(
            { it.put("offset", 1) },
            { it.put("offset", "0") },
            { it.put("bytes", JSONArray().put(-1)) },
            { it.put("bytes", JSONArray().put(256)) },
            { it.put("bytes", JSONArray().put(1.5)) },
            { it.put("bytes", JSONArray().put("1")) },
            { it.put("bytes", JSONArray().put(1)) },
            { it.put("bytes", JSONArray(List(8193) { 0 })) },
            { it.put("eof", "true") },
            { it.put("unexpected", true) },
        )
        for (change in invalid) {
            val b = binding(); val port = Port(context(b)); port.reply(opened(2))
            val result = chunk(0, byteArrayOf(1, 2), true); change(result); port.reply(result)
            val source = NativeSafCopySource(b, port); val open = source.open(CancellationSignal(), deadline()); source.acknowledge(open.requestId)
            assertThrows(IllegalStateException::class.java) { source.read(open.value.token, 0, 2, CancellationSignal(), deadline()) }
            assertEquals(listOf(1L), port.acks)
            assertEquals(1, port.stops)
            assertThrows(IllegalStateException::class.java) { source.read(open.value.token, 0, 2, CancellationSignal(), deadline()) }
            assertEquals(2, port.requests.size)
            assertEquals(1, port.stops)
            assertFalse(source.closeCopy(open.value.token, deadline()))
            assertEquals(1, port.closeCalls)
            assertFalse(requireNotNull(source.cleanupEvidence).tokenReplyObserved)
        }
        val b = binding(); val port = Port(context(b)); port.reply(opened(4))
        port.reply(chunk(0, byteArrayOf(1, 2), true))
        val source = NativeSafCopySource(b, port); val open = source.open(CancellationSignal(), deadline()); source.acknowledge(open.requestId)
        assertThrows(IllegalStateException::class.java) { source.read(open.value.token, 0, 2, CancellationSignal(), deadline()) }
        assertEquals(listOf(1L), port.acks)
    }

    @Test fun exactOwnerPeerResourceAndEpochAreCheckedBeforeAndAfterFacadeDispatch() {
        val b = binding(); val good = context(b)
        val changed = listOf(
            contextVariant(good, owner = good.owner.copy(accountGeneration = good.owner.accountGeneration + 1)),
            contextVariant(good, owner = good.owner.copy(providerGeneration = "9".repeat(64))),
            contextVariant(good, owner = good.owner.copy(nonce = "9".repeat(32))),
            contextVariant(good, peerAccount = "9".repeat(64)), contextVariant(good, peerDevice = "9".repeat(64)),
            contextVariant(good, resource = good.resource.copy(publicKey = "9".repeat(64))),
            contextVariant(good, session = "other-session"), contextVariant(good, exportId = "other-export"),
            contextVariant(good, exportRevision = good.exportRevision + 1),
        )
        for (other in changed) {
            val port = Port(other)
            assertThrows(IllegalStateException::class.java) { NativeSafCopySource(b, port) }
            assertTrue(port.requests.isEmpty() && port.acks.isEmpty())
        }
        val port = Port(good); port.reply(opened(0)); val source = NativeSafCopySource(b, port)
        port.afterRequest = { port.snapshot = contextVariant(good, session = "replaced-session") }
        assertThrows(IllegalStateException::class.java) { source.open(CancellationSignal(), deadline()) }
        assertEquals(1, port.requests.size)
        assertTrue(port.acks.isEmpty())
        assertEquals(1, port.stops)
    }

    @Test fun pendingOutputWrongAcknowledgmentAndLostAcknowledgmentCannotAdvanceOrReplay() {
        for (kind in listOf("pending", "wrong", "lost")) {
            val b = binding(); val port = Port(context(b)); port.reply(opened(1))
            val source = NativeSafCopySource(b, port); val open = source.open(CancellationSignal(), deadline())
            when (kind) {
                "pending" -> assertThrows(IllegalStateException::class.java) {
                    source.read(open.value.token, 0, 1, CancellationSignal(), deadline())
                }
                "wrong" -> assertThrows(IllegalStateException::class.java) { source.acknowledge(open.requestId + 1) }
                else -> {
                    port.failAck = true
                    assertThrows(IllegalStateException::class.java) { source.acknowledge(open.requestId) }
                    assertThrows(IllegalStateException::class.java) { source.acknowledge(open.requestId) }
                }
            }
            assertEquals(1, port.requests.size)
            assertEquals(if (kind == "lost") listOf(1L) else emptyList<Long>(), port.acks)
            assertFalse(source.closeCopy(open.value.token, deadline()))
            assertEquals(1, port.closeCalls)
            assertEquals(1, port.requests.size)
            assertEquals(1, port.stops)
        }
    }

    @Test fun completionRequiresOriginalTokenVersionSizeStrictDigestAndTrueEof() {
        val changes = listOf<(JSONObject) -> Unit>(
            { it.put("token", "other-token") }, { it.put("version", "other-version") },
            { it.put("size", 1) }, { it.put("size", "0") }, { it.put("sha256", "A".repeat(64)) },
            { it.put("eof", false) }, { it.put("eof", "true") }, { it.put("extra", 0) },
        )
        for (change in changes) {
            val b = binding(); val port = Port(context(b)); port.reply(opened(0))
            val result = completion(ByteArray(0)); change(result.getJSONObject("completion")); port.reply(result)
            val source = NativeSafCopySource(b, port); val open = source.open(CancellationSignal(), deadline()); source.acknowledge(open.requestId)
            assertThrows(IllegalStateException::class.java) { source.finish(open.value.token, CancellationSignal(), deadline()) }
            assertEquals(listOf(1L), port.acks)
            assertFalse(source.closeCopy(open.value.token, deadline()))
            assertEquals(2, port.requests.size)
        }
        val b = binding(); val port = Port(context(b)); port.reply(JSONObject().put("kind", "failed").put("code", "permission_lost"))
        val source = NativeSafCopySource(b, port)
        val failure = assertThrows(IllegalStateException::class.java) { source.open(CancellationSignal(), deadline()) }
        assertEquals("Live-folder source failure: permission_lost", failure.message)
        assertTrue(port.acks.isEmpty())
    }

    @Test fun cancellationAndPartialCleanupPreserveEachObservedFactWithoutClaimingRemoteJoin() {
        for (kind in listOf("cancelled", "native_pending", "journal_pending", "close_ack_lost", "token_changed")) {
            val b = binding(); val port = Port(context(b)); port.reply(opened(0)); port.reply(completion(ByteArray(0)))
            port.reply(if (kind == "token_changed") closed("other-token") else closed())
            val source = NativeSafCopySource(b, port); val open = source.open(CancellationSignal(), deadline()); source.acknowledge(open.requestId)
            val finish = source.finish(open.value.token, CancellationSignal(), deadline())
            if (kind == "cancelled") source.cancel() else source.acknowledge(finish.requestId)
            if (kind == "native_pending") port.closure = FolderRequesterClosure(false, false, false, false)
            if (kind == "journal_pending") port.closure = FolderRequesterClosure(true, true, true, false, journalSettled = false)
            if (kind == "close_ack_lost") port.failAck = true
            assertFalse(source.closeCopy(open.value.token, deadline()))
            val proof = requireNotNull(source.cleanupEvidence)
            assertEquals(kind in listOf("native_pending", "journal_pending", "close_ack_lost"), proof.tokenReplyObserved)
            assertEquals(kind in listOf("native_pending", "journal_pending"), proof.closeReplyConsumed)
            assertEquals(kind != "native_pending", requireNotNull(proof.closure).nativeTaskJoined)
            assertFalse(proof.closure!!.remoteWorkersJoined)
            val counts = Triple(port.requests.size, port.acks.size, port.closeCalls)
            assertFalse(source.closeCopy(open.value.token, deadline()))
            assertEquals(counts, Triple(port.requests.size, port.acks.size, port.closeCalls))
            assertEquals(1, port.closeCalls)
            if (kind == "cancelled") assertEquals(listOf(1L), port.acks)
        }
    }

    private class Port(var snapshot: FolderRequesterContext) : NativeSafCopyPort {
        override val owner get() = snapshot.owner
        override fun context() = snapshot
        val replies = ArrayDeque<List<JSONObject>>()
        val requests = mutableListOf<JSONObject>()
        val acks = mutableListOf<Long>()
        var stops = 0
        var closeCalls = 0
        var failAck = false
        var afterRequest: () -> Unit = {}
        var closure = FolderRequesterClosure(true, true, true, false, journalSettled = true)
        fun reply(vararg values: JSONObject) { replies.add(values.toList()) }
        override fun request(operation: JSONObject, signal: CancellationSignal, deadlineNanos: Long): FolderRequesterReply {
            assertFalse(signal.isCanceled)
            assertTrue(System.nanoTime() < deadlineNanos)
            requests += JSONObject(operation.toString())
            val result = FolderRequesterReply(requests.size.toLong(), replies.removeFirst())
            afterRequest()
            return result
        }
        override fun acknowledge(requestId: Long) {
            acks += requestId
            if (failAck) error("Injected lost acknowledgment reply")
        }
        override fun stopAdmission() { stops++ }
        override fun closeAndSettle(deadlineNanos: Long): FolderRequesterClosure { closeCalls++; return closure }
    }

    private fun binding(): SafCopyBinding {
        val owner = SafExportOwner("a".repeat(64), 7, "b".repeat(64), SHARED_FOLDERS_APP, "c".repeat(64), "d".repeat(32))
        return SafCopyBinding(owner, "e".repeat(64), "f".repeat(64), SafExportResource(SHARED_FOLDERS_APP, "resource", "1".repeat(64)),
            "original-session", "original-export", 3, "original-item", "2".repeat(32))
    }
    private fun context(b: SafCopyBinding) = FolderRequesterContext(b.owner, b.peerAccount, b.peerDevice, b.resource,
        b.session, b.exportId, b.exportRevision)
    private fun contextVariant(original: FolderRequesterContext, owner: SafExportOwner = original.owner,
        peerAccount: String = original.peerAccount, peerDevice: String = original.peerDevice,
        resource: SafExportResource = original.resource, session: String = original.session,
        exportId: String = original.exportId, exportRevision: Long = original.exportRevision) =
        FolderRequesterContext(owner, peerAccount, peerDevice, resource, session, exportId, exportRevision)
    private fun opened(size: Int) = JSONObject().put("kind", "copy_opened").put("descriptor", JSONObject()
        .put("token", "source-token").put("item", "original-item").put("version", "source-version").put("size", size))
    private fun chunk(offset: Int, bytes: ByteArray, eof: Boolean) = JSONObject().put("kind", "chunk").put("offset", offset)
        .put("bytes", JSONArray(bytes.map { it.toInt() and 255 })).put("eof", eof)
    private fun completion(bytes: ByteArray) = JSONObject().put("kind", "copy_complete").put("completion", JSONObject()
        .put("token", "source-token").put("version", "source-version").put("size", bytes.size).put("sha256", hash(bytes)).put("eof", true))
    private fun closed(token: String = "source-token") = JSONObject().put("kind", "copy_closed").put("token", token)
    private fun hash(bytes: ByteArray) = java.security.MessageDigest.getInstance("SHA-256").digest(bytes)
        .joinToString("") { "%02x".format(it.toInt() and 255) }
    private fun deadline() = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
}
