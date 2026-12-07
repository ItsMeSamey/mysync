package com.smallthingz.centeral.transfer

import android.app.Application
import android.content.Context
import android.content.ContextWrapper
import java.io.File
import java.nio.file.Files
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class TransferQueueStoreTest {
    @Test fun completePendingSnapshotIsRecoveredBeforeAnyNewWrite() = fixture { fixture ->
        fixture.store.write(listOf(record("11", "preparing")))
        fixture.pending.writeText(envelope(listOf(record("22", "preparing"))))
        val recovered = TransferQueueStore(fixture.context).read()
        assertEquals(listOf("22".repeat(16)), recovered.map { it.getString("id") })
        assertFalse(fixture.pending.exists())
        assertEquals(recovered.map { it.toString() }, TransferQueueStore(fixture.context).read().map { it.toString() })
        fixture.store.write(recovered + record("33", "preparing"))
        assertEquals(2, fixture.store.read().size)
    }

    @Test fun completeFirstPendingSnapshotIsRecoveredWithoutCommittedFile() = fixture { fixture ->
        fixture.pending.writeText(envelope(listOf(record("44", "preparing"))))
        assertFalse(fixture.target.exists())
        assertEquals("44".repeat(16), fixture.store.read().single().getString("id"))
        assertTrue(fixture.target.isFile)
        assertFalse(fixture.pending.exists())
    }

    @Test fun partialPendingSnapshotBlocksReadAndWriteWithoutDestroyingEitherVersion() = fixture { fixture ->
        fixture.store.write(listOf(record("11", "preparing")))
        val committed = fixture.target.readBytes()
        val partial = "{\"version\":1,\"outgoing\":[".toByteArray()
        fixture.pending.writeBytes(partial)
        expectFailure { fixture.store.read() }
        expectFailure { fixture.store.write(listOf(record("22", "preparing"))) }
        assertArrayEquals(committed, fixture.target.readBytes())
        assertArrayEquals(partial, fixture.pending.readBytes())
    }

    @Test fun invalidCommittedSnapshotIsNotSilentlyReplacedByPendingVersion() = fixture { fixture ->
        val corrupt = "{\"version\":2,\"outgoing\":[]}".toByteArray()
        fixture.target.writeBytes(corrupt)
        val pending = envelope(listOf(record("22", "preparing"))).toByteArray()
        fixture.pending.writeBytes(pending)
        expectFailure { fixture.store.read() }
        assertArrayEquals(corrupt, fixture.target.readBytes())
        assertArrayEquals(pending, fixture.pending.readBytes())
    }

    @Test fun strictEnvelopeAndRecordFailuresRemainUntouched() {
        val base = record("11", "preparing")
        val invalid = listOf(
            "{\"version\":1,\"version\":1,\"outgoing\":[]}",
            "{\"version\":1,\"outgoing\":[]} trailing",
            "{\"version\":\"1\",\"outgoing\":[]}",
            "{\"version\":1.0,\"outgoing\":[]}",
            "{\"version\":1,\"outgoing\":[],\"extra\":true}",
            envelope(listOf(base, JSONObject(base.toString()))),
            envelope(listOf(record("11", "unknown"))),
            envelope(listOf(record("11", "opening"))),
            envelope(listOf(record("11", "preparing").put("flags", "1"))),
            envelope(listOf(record("11", "preparing").put("source_uri", "file:///outside"))),
            envelope(listOf(record("11", "preparing").put("peer_device", "different"))),
            envelope(listOf(record("11", "preparing").put("extra", true))),
            envelope(listOf(record("11", "preparing").put("offer", TransferOffer("22".repeat(16), "a.txt", 0, "00".repeat(32)).toJson()))),
        )
        invalid.forEach { text -> fixture { fixture ->
            fixture.pending.writeText(text)
            expectFailure { fixture.store.read() }
            assertEquals(text, fixture.pending.readText())
            assertFalse(fixture.target.exists())
        } }
    }

    @Test fun unresolvedSessionIdentitySurvivesRestartExactly() = fixture { fixture ->
        val unknown = record("11", "offered")
            .put("offer", TransferOffer("11".repeat(16), "report.txt", 3, "ab".repeat(32)).toJson())
            .put("provider_generation", "original-provider")
            .put("session_id", "original-session")
            .put("session_closed", false)
        fixture.store.write(listOf(unknown, record("22", "cancelled")))
        val restored = TransferQueueStore(fixture.context).read()
        assertEquals(unknown.toString(), restored.first().toString())
        assertEquals("offered", restored.first().getString("state"))
        assertFalse(restored.first().getBoolean("session_closed"))
    }

    @Test fun pendingSymlinkAndMalformedUtf8ArePreservedAndRejected() = fixture { fixture ->
        val outside = File(fixture.root, "unrelated.txt").apply { writeText("preserve me") }
        Files.createSymbolicLink(fixture.pending.toPath(), outside.toPath())
        expectFailure { fixture.store.read() }
        expectFailure { fixture.store.write(emptyList()) }
        assertEquals("preserve me", outside.readText())
        assertTrue(Files.isSymbolicLink(fixture.pending.toPath()))
        Files.delete(fixture.pending.toPath())
        val invalidUtf8 = byteArrayOf(0xc3.toByte(), 0x28)
        fixture.pending.writeBytes(invalidUtf8)
        expectFailure { fixture.store.read() }
        assertArrayEquals(invalidUtf8, fixture.pending.readBytes())
    }

    @Test fun uncertainRetryRecoversPriorSessionExclusionsWithoutRestoringAnOldCurrentSession() = fixture { fixture ->
        val opening = record("11", "opening")
            .put("offer", TransferOffer("11".repeat(16), "report.txt", 3, "ab".repeat(32)).toJson())
            .put("provider_generation", "original-provider")
            .put("previous_session_ids", JSONArray().put("closed-first-session").put("closed-second-session"))
        fixture.pending.writeText(envelope(listOf(opening)))
        val recovered = fixture.store.read().single()
        assertFalse(recovered.has("session_id"))
        assertFalse(recovered.has("session_closed"))
        assertEquals("opening", recovered.getString("state"))
        assertEquals(opening.getJSONArray("previous_session_ids").toString(), recovered.getJSONArray("previous_session_ids").toString())
        val committed = fixture.target.readBytes()
        val invalidHistories = listOf(
            JSONArray().put("duplicate").put("duplicate"),
            JSONArray().put(""), JSONArray().put(1), JSONArray().put("x".repeat(257)),
            JSONArray((0..128).map { "prior-$it" }),
        )
        invalidHistories.forEach { history ->
            expectFailure { fixture.store.write(listOf(JSONObject(opening.toString()).put("previous_session_ids", history))) }
            assertArrayEquals(committed, fixture.target.readBytes())
            assertFalse(fixture.pending.exists())
        }
        expectFailure { fixture.store.write(listOf(JSONObject(opening.toString()).put("session_id", "closed-first-session"))) }
        assertArrayEquals(committed, fixture.target.readBytes())
    }

    private fun record(idByte: String, state: String) = JSONObject()
        .put("id", idByte.repeat(16)).put("local_account", "11".repeat(32))
        .put("peer_account", "22".repeat(32)).put("peer_device", "33".repeat(32))
        .put("source_uri", "content://owned.documents/report").put("flags", 1).put("state", state)
    private fun envelope(records: List<JSONObject>) = JSONObject().put("version", 1)
        .put("outgoing", JSONArray(records)).toString()
    private fun expectFailure(action: () -> Unit) {
        try { action(); fail("Expected invalid or unresolved queue evidence to block the operation") }
        catch (expected: Exception) { /* A filesystem or validation failure must retain the evidence. */ }
    }
    private fun fixture(action: (Fixture) -> Unit) {
        Fixture().use(action)
    }
    private class Fixture : AutoCloseable {
        val root: File = Files.createTempDirectory("centeral-transfer-queue-test-").toFile()
        val context = object : ContextWrapper(RuntimeEnvironment.getApplication()) {
            override fun getNoBackupFilesDir(): File = root
            override fun getApplicationContext(): Context = this
        }
        val store = TransferQueueStore(context)
        val target = File(root, "file-transfer-selections-v1/queue.json")
        val pending = File(root, "file-transfer-selections-v1/queue.next")
        override fun close() { root.deleteRecursively() }
    }
}
