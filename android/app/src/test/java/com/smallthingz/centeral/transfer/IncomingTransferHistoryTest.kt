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
class IncomingTransferHistoryTest {
    @Test fun explicitDecisionSurvivesRestartAndCannotBeReplacedByAnotherTerminalDecision() = fixture { fixture ->
        val offer = binding()
        assertNull(fixture.store.decision(offer))
        assertNull(fixture.store.reserve(offer))
        assertEquals(IncomingTransferDecision.Declined, fixture.store.record(offer, IncomingTransferDecision.Declined))
        val original = fixture.target.readBytes()
        val restarted = IncomingTransferHistory(fixture.context)
        assertEquals(IncomingTransferDecision.Declined, restarted.decision(offer))
        assertEquals(IncomingTransferDecision.Declined, restarted.record(offer, IncomingTransferDecision.Cancelled))
        assertArrayEquals(original, fixture.target.readBytes())
    }

    @Test fun decisionIsBoundToBothAccountsDeviceAppAndImmutableOffer() = fixture { fixture ->
        val original = binding()
        fixture.store.reserve(original)
        fixture.store.record(original, IncomingTransferDecision.Cancelled)
        for (other in listOf(
            original.copy(appId = "com.smallthingz.centeral.files"),
            original.copy(localAccount = "55".repeat(32)),
            original.copy(peerAccount = "66".repeat(32)),
            original.copy(peerDevice = "77".repeat(32)),
            original.copy(offer = original.offer.copy(id = "88".repeat(16))),
        )) assertNull(fixture.store.decision(other))
        val saved = fixture.target.readBytes()
        for (changed in listOf(
            original.copy(offer = original.offer.copy(fileName = "other.txt")),
            original.copy(offer = original.offer.copy(size = 4)),
            original.copy(offer = original.offer.copy(sha256 = "99".repeat(32))),
        )) {
            expectFailure { fixture.store.decision(changed) }
            expectFailure { fixture.store.record(changed, IncomingTransferDecision.Declined) }
        }
        assertArrayEquals(saved, fixture.target.readBytes())
    }

    @Test fun completePendingDecisionRecoversWithoutNetworkOrSafState() = fixture { fixture ->
        val first = binding()
        val second = binding("22".repeat(16))
        fixture.store.reserve(first)
        fixture.store.record(first, IncomingTransferDecision.Declined)
        fixture.pending.writeText(envelope(listOf(row(first, "declined"), row(second, "cancelled"))))
        val restarted = IncomingTransferHistory(fixture.context)
        assertEquals(IncomingTransferDecision.Cancelled, restarted.decision(second))
        assertEquals(IncomingTransferDecision.Declined, restarted.decision(first))
        assertFalse(fixture.pending.exists())
        assertEquals(IncomingTransferDecision.Cancelled, IncomingTransferHistory(fixture.context).decision(second))
    }

    @Test fun pendingSnapshotCannotDropOrRewriteAnEarlierDecision() = fixture { fixture ->
        val first = binding()
        fixture.store.reserve(first)
        fixture.store.record(first, IncomingTransferDecision.Declined)
        val committed = fixture.target.readBytes()
        for (text in listOf(envelope(emptyList()), envelope(listOf(row(first, "cancelled"))))) {
            fixture.pending.writeText(text)
            expectFailure { fixture.store.decision(first) }
            expectFailure { fixture.store.record(binding("22".repeat(16)), IncomingTransferDecision.Cancelled) }
            assertArrayEquals(committed, fixture.target.readBytes())
            assertEquals(text, fixture.pending.readText())
            check(fixture.pending.delete())
        }
    }

    @Test fun interruptedOrUnrecognizedJournalIsPreservedAndNeverRecreatedOverIt() = fixture { fixture ->
        val first = binding()
        fixture.store.reserve(first)
        fixture.store.record(first, IncomingTransferDecision.Declined)
        val committed = fixture.target.readBytes()
        for (text in listOf(
            "{\"version\":1,\"incoming\":[",
            "{\"version\":2,\"incoming\":[]}",
            "{\"version\":1,\"version\":1,\"incoming\":[]}",
            "{\"version\":1,\"incoming\":[]} extra",
            envelope(listOf(row(first, "saved"))),
            envelope(listOf(row(first, "declined"), row(first, "declined"))),
            envelope(listOf(row(first, "declined").put("extra", "unknown"))),
        )) {
            fixture.pending.writeText(text)
            expectFailure { fixture.store.decision(first) }
            expectFailure { fixture.store.record(first, IncomingTransferDecision.Declined) }
            assertArrayEquals(committed, fixture.target.readBytes())
            assertEquals(text, fixture.pending.readText())
            check(fixture.pending.delete())
        }
    }

    @Test fun fullHistoryRefusesNewDecisionWithoutEvictingOldTombstones() = fixture { fixture ->
        writeCapacityFixture(fixture.target, 4096)
        val committed = fixture.target.readBytes()
        expectFailure { fixture.store.reserve(binding("ff".repeat(16))) }
        expectFailure { fixture.store.record(binding("ff".repeat(16)), IncomingTransferDecision.Cancelled) }
        assertArrayEquals(committed, fixture.target.readBytes())
        assertFalse(fixture.pending.exists())
        assertEquals(IncomingTransferDecision.Declined, fixture.store.decision(binding("0".repeat(32))))
    }

    @Test fun pendingSymlinkCannotReadOrReplaceAnotherPrivateFile() = fixture { fixture ->
        val untouched = File(fixture.root, "other-owned-state").apply { writeText("unchanged") }
        Files.createSymbolicLink(fixture.pending.toPath(), untouched.toPath())
        expectFailure { fixture.store.record(binding(), IncomingTransferDecision.Cancelled) }
        assertEquals("unchanged", untouched.readText())
        assertTrue(Files.isSymbolicLink(fixture.pending.toPath()))
        assertFalse(fixture.target.exists())
    }

    @Test fun finalCapacitySlotIsReservedAcrossRestartAndCanStillBecomeTerminal() = fixture { fixture ->
        writeCapacityFixture(fixture.target, 4095)
        val last = binding("ee".repeat(16))
        assertNull(fixture.store.reserve(last))
        val reserved = fixture.target.readBytes()
        val restarted = IncomingTransferHistory(fixture.context)
        assertNull(restarted.reserve(last))
        assertArrayEquals(reserved, fixture.target.readBytes())
        expectFailure { restarted.reserve(binding("ff".repeat(16))) }
        assertArrayEquals(reserved, fixture.target.readBytes())
        assertEquals(IncomingTransferDecision.Cancelled, restarted.record(last, IncomingTransferDecision.Cancelled))
        assertEquals(IncomingTransferDecision.Cancelled, IncomingTransferHistory(fixture.context).decision(last))
        assertEquals(IncomingTransferDecision.Declined, restarted.decision(binding("0".repeat(32))))
    }

    @Test fun canonicalBytesAndStrictStreamReadingPreservePreviousJournalContract() = fixture { fixture ->
        val offer = binding().let { it.copy(offer = it.offer.copy(fileName = "résumé.txt")) }
        assertNull(fixture.store.reserve(offer))
        assertEquals(envelope(listOf(row(offer, "reserved"))), fixture.target.readText())
        val reservedBytes = fixture.target.length()
        fixture.store.record(offer, IncomingTransferDecision.Cancelled)
        assertEquals(reservedBytes + 1L, fixture.target.length())
        assertEquals(envelope(listOf(row(offer, "cancelled"))), fixture.target.readText())
        val committed = fixture.target.readBytes()
        // Root fields may arrive in either order; canonical output remains unchanged.
        val alternate = "{\"incoming\":[${row(offer, "cancelled")}],\"version\":1}"
        fixture.target.writeText(alternate)
        assertEquals(IncomingTransferDecision.Cancelled, fixture.store.decision(offer))
        assertEquals(alternate, fixture.target.readText())
        fixture.target.writeBytes(committed)
        for (invalid in listOf(
            alternate.replace("\"decision\":", "\"decision\":\"cancelled\",\"decision\":" ).toByteArray(),
            alternate.toByteArray() + byteArrayOf(0xc3.toByte(), 0x28),
            committed + ByteArray(4 * 1024 * 1024 - committed.size + 1) { 0x20 },
        )) {
            fixture.pending.writeBytes(invalid)
            expectFailure { fixture.store.decision(offer) }
            assertArrayEquals(committed, fixture.target.readBytes())
            assertArrayEquals(invalid, fixture.pending.readBytes())
            check(fixture.pending.delete())
        }
    }

    @Test fun exactInputByteLimitAcceptsWhitespaceButOneExtraBytePreservesEvidence() = fixture { fixture ->
        val offer = binding()
        val canonical = envelope(listOf(row(offer, "declined"))).toByteArray(Charsets.UTF_8)
        val exact = canonical + ByteArray(4 * 1024 * 1024 - canonical.size) { 0x20 }
        fixture.target.writeBytes(exact)
        assertEquals(IncomingTransferDecision.Declined, fixture.store.decision(offer))
        assertArrayEquals(exact, fixture.target.readBytes())
        fixture.pending.writeBytes(exact + byteArrayOf(0x20))
        expectFailure { fixture.store.decision(offer) }
        assertArrayEquals(exact, fixture.target.readBytes())
        assertEquals(4L * 1024 * 1024 + 1, fixture.pending.length())
        assertArrayEquals(exact + byteArrayOf(0x20), fixture.pending.readBytes())
    }

    @Test fun malformedConstructedBindingCannotCreatePendingOrChangeCommittedBytes() = fixture { fixture ->
        val original = binding()
        fixture.store.reserve(original)
        fixture.store.record(original, IncomingTransferDecision.Declined)
        val committed = fixture.target.readBytes()
        val invalidName = String(charArrayOf(0xd800.toChar()))
        assertFalse(validTransferFileName(invalidName))
        expectFailure { binding("22".repeat(16)).offer.copy(fileName = invalidName) }
        // Deliberately break an otherwise immutable value to exercise the
        // independent persistence validation; normal constructors reject it.
        val forged = binding("33".repeat(16))
        org.robolectric.util.ReflectionHelpers.setField(forged.offer, "fileName", invalidName)
        assertEquals(invalidName, forged.offer.fileName)
        expectFailure { fixture.store.reserve(forged) }
        assertArrayEquals(committed, fixture.target.readBytes())
        assertFalse(fixture.pending.exists())
        assertEquals(IncomingTransferDecision.Declined, fixture.store.decision(original))
    }

    private fun writeCapacityFixture(file: File, count: Int) {
        // Construct the same canonical fixture bytes independently of production,
        // without retaining a second full JSON tree for the entire test lifetime.
        file.bufferedWriter(Charsets.UTF_8).use { out ->
            out.write("{\"version\":1,\"incoming\":[")
            repeat(count) { index ->
                if (index > 0) out.write(",")
                out.write(row(binding(index.toString(16).padStart(32, '0')), "declined").toString())
            }
            out.write("]}")
        }
    }

    private fun binding(id: String = "44".repeat(16)) = TransferBinding(
        "com.smallthingz.centeral.files.qa", "11".repeat(32), "22".repeat(32), "33".repeat(32),
        TransferOffer(id, "report.txt", 3, "ab".repeat(32)),
    )
    private fun row(binding: TransferBinding, decision: String) = JSONObject().put("binding", binding.toJson()).put("decision", decision)
    private fun envelope(rows: List<JSONObject>) = JSONObject().put("version", 1).put("incoming", JSONArray(rows)).toString()
    private fun expectFailure(action: () -> Unit) {
        try { action(); fail("Expected unresolved or incompatible decision history to block the operation") }
        catch (expected: Exception) { /* Retaining unknown evidence is part of the contract. */ }
    }
    private fun fixture(action: (Fixture) -> Unit) { Fixture().use(action) }
    private class Fixture : AutoCloseable {
        val root: File = Files.createTempDirectory("centeral-incoming-history-test-").toFile()
        val context = object : ContextWrapper(RuntimeEnvironment.getApplication()) {
            override fun getNoBackupFilesDir(): File = root
            override fun getApplicationContext(): Context = this
        }
        val store = IncomingTransferHistory(context)
        val target = File(root, "file-transfer-incoming-decisions-v1/decisions.json")
        val pending = File(root, "file-transfer-incoming-decisions-v1/decisions.next")
        override fun close() { root.deleteRecursively() }
    }
}
