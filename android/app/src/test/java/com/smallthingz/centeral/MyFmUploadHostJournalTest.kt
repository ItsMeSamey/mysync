package com.smallthingz.centeral

import android.app.Application
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import android.os.UserManager
import com.smallthingz.centeral.transfer.transferPrivateRoot
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.io.File
import java.io.FileOutputStream
import java.util.concurrent.Callable
import java.util.concurrent.FutureTask

/** Actual app-private owned fixture files, Os identity checks and FileChannel
 * force. No physical user account, external Binder provider or native mock. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], manifest = Config.NONE, application = Application::class,
    shadows = [MyFmUploadJournalShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class MyFmUploadHostJournalTest {
    private val app: Application get() = RuntimeEnvironment.getApplication()
    private val account = "a".repeat(64)
    private val grant = "2".repeat(64)
    private val attempt = "3".repeat(64)
    private val lease = "4".repeat(64)
    private fun wire() = JSONObject().put("account", account).put("device", "b".repeat(64))
        .put("peer_account", "c".repeat(64)).put("peer_device", "d".repeat(64))
        .put("app", "centeral.shared-folders").put("resource", "owned-resource")
        .put("public_key", "e".repeat(64)).put("export", "root-1").put("revision", 1L)
        .put("root_identity", "f".repeat(64))
        .put("profile", JSONObject().put("kind", "stream_v2").put("limits", JSONObject()
            .put("max_file_bytes", 67108864L).put("max_receiving_bytes", 67108864L)
            .put("max_operations", 8).put("max_chunk_bytes", 65503)))
        .put("provider", "1".repeat(32)).put("registration_revision", "owned-revision")
        .put("session", "owned-session").put("protocol", MYFM_UPLOAD_PROTOCOL)

    private fun header(id: String = attempt): MyFmUploadJournalHeader {
        val raw = wire().toString().encodeToByteArray()
        return MyFmUploadJournalHeader(id, grant, MyFmUploadWire.binding(raw), raw,
            LocalProviderOwner(account, "5".repeat(64)), 2, "6".repeat(64),
            MyFmUploadEndpointIdentity(LocalPackagePrincipal(MYFM_UPLOAD_PACKAGE, 12345, setOf(MYFM_UPLOAD_SIGNER_SHA256)),
                android.content.ComponentName(MYFM_UPLOAD_PACKAGE, "dev.myfm.centeral.LinkedUploadProvider"), "7".repeat(64)))
    }
    private fun retirement(id: String = attempt, originalLease: String = lease) = JSONObject()
        .put("attempt", id).put("grant", grant).put("lease", originalLease).put("binding", wire())
        .put("admission_stopped", true).put("worker_joined", false).put("staging_retired", false)
        .put("recovery_required", true).put("recovery_durable", false).toString().encodeToByteArray()

    private fun <T> worker(block: () -> T): T {
        val work = FutureTask(Callable { block() })
        Thread(work, "owned-journal-fixture").start()
        return work.get()
    }
    private fun receiptFile(id: String = attempt) = File(
        File(File(transferPrivateRoot(app), MyFmUploadHostJournal.ROOT), id), MyFmUploadHostJournal.FILE)

    @Before fun unlockOwnedContext() {
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(true)
    }

    @Test fun actualForcedOriginalReceiptsRejectForgedIdentityAndNeverPersistPayload() = worker {
        val journal = MyFmUploadHostJournal.create(app, header())
        val initial = journal.initialReceipt()
        journal.requireLatest(initial, MyFmUploadJournalKind.OpenPending)
        val forged = object : MyFmUploadDurableReceipt {
            override val attempt = initial.attempt
            override val sequence = initial.sequence
            override val kind = initial.kind
            override val sha256 = initial.sha256
        }
        assertThrows(IllegalStateException::class.java) {
            journal.requireLatest(forged, MyFmUploadJournalKind.OpenPending)
        }
        val open = journal.recordJoinedOpen(lease, "8".repeat(64))
        assertThrows(IllegalStateException::class.java) { journal.requireLatest(initial, MyFmUploadJournalKind.OpenPending) }
        journal.requireLatest(open, MyFmUploadJournalKind.OpenJoined)
        val command = "owned-secret-command-never-persist-this".encodeToByteArray()
        val chunk = "owned-secret-chunk-never-persist-this".encodeToByteArray()
        val pending = journal.reserveWork(11, 1, command, chunk)
        journal.requireLatest(pending, MyFmUploadJournalKind.WorkPending)
        assertThrows(IllegalStateException::class.java) { journal.reserveWork(12, 2, command, chunk) }
        assertThrows(IllegalStateException::class.java) { journal.recordJoinedWork(12, 1, "wrong".encodeToByteArray(), "9".repeat(64)) }
        val replyPrefix = "owned-secret-reply-never-persist-this".encodeToByteArray()
        val reply = ByteArray(65536).also { replyPrefix.copyInto(it) }
        assertThrows(IllegalArgumentException::class.java) {
            journal.recordJoinedWork(11, 1, ByteArray(65537), "9".repeat(64))
        }
        val joined = journal.recordJoinedWork(11, 1, reply, "9".repeat(64))
        journal.requireLatest(joined, MyFmUploadJournalKind.WorkJoined)
        journal.retainNativeOutputJoined(11, 1, "0".repeat(64))
        journal.reserveWork(13, 2, command, chunk)
        assertThrows(IllegalStateException::class.java) { journal.recordObservedRetirement(retirement(id = "9".repeat(64))) }
        assertThrows(IllegalStateException::class.java) { journal.recordObservedRetirement(retirement(originalLease = "9".repeat(64))) }
        val observed = journal.recordObservedRetirement(retirement())
        journal.requireLatest(observed, MyFmUploadJournalKind.RetirementObserved)
        assertSame(observed, journal.recordObservedRetirement(retirement()))
        assertThrows(IllegalStateException::class.java) { journal.recordObservedRetirement(retirement(originalLease = "9".repeat(64))) }
        val progressed = JSONObject(retirement().decodeToString()).put("worker_joined", true)
            .put("recovery_durable", true).toString().encodeToByteArray()
        val later = journal.recordObservedRetirement(progressed)
        assertNotEquals(observed.sha256, later.sha256)
        journal.close()
        val cold = MyFmUploadHostJournal.inspect(app, attempt)
        assertEquals(7L, cold.observedRecords)
        assertEquals(MyFmUploadJournalKind.RetirementObserved, cold.lastKind)
        assertEquals(later.sha256, cold.lastSha256)
        assertFalse(cold.uncertain) // Observed prefix, NOT remote settlement.
        val originalFacts = requireNotNull(cold.original)
        assertEquals(attempt, originalFacts.attempt)
        assertEquals(grant, originalFacts.grant)
        assertEquals(MyFmUploadWire.binding(wire().toString().encodeToByteArray()), originalFacts.binding)
        assertArrayEquals(progressed, cold.originalRetirementForCleanup())
        val bytes = receiptFile().readBytes().decodeToString()
        assertFalse(bytes.contains(command.decodeToString()))
        assertFalse(bytes.contains(chunk.decodeToString()))
        assertFalse(bytes.contains(replyPrefix.decodeToString()))
    }

    @Test fun forcedNotAdmittedIsExactPreparedOnlyAndNeverAColdAck()=worker {
        val journal=MyFmUploadHostJournal.create(app,header())
        val exact=MyFmUploadBrokerWire.notAdmittedPayload(grant,attempt,header().originalBindingForTransport())
        val corrupt=exact.copyOf().also{it[95]=(it[95].toInt() xor 1).toByte()}
        assertThrows(IllegalStateException::class.java){journal.recordObservedNotAdmitted(corrupt)}
        val receipt=journal.recordObservedNotAdmitted(exact)
        journal.requireLatest(receipt,MyFmUploadJournalKind.OpenNotAdmitted)
        val forced=receiptFile().readBytes()
        assertSame(receipt,journal.recordObservedNotAdmitted(exact))
        assertArrayEquals(forced,receiptFile().readBytes())
        assertThrows(IllegalStateException::class.java){journal.recordJoinedOpen(lease,"8".repeat(64))}
        journal.close()
        val cold=MyFmUploadHostJournal.inspect(app,attempt)
        assertEquals(2L,cold.observedRecords)
        assertEquals(MyFmUploadJournalKind.OpenNotAdmitted,cold.lastKind)
        assertFalse(cold.uncertain)
        assertNull(cold.originalRetirementForCleanup())
        assertArrayEquals(forced,receiptFile().readBytes())
    }

    @Test fun notAdmittedCannotRetireAnAcquiredLease()=worker {
        val journal=MyFmUploadHostJournal.create(app,header())
        journal.recordJoinedOpen(lease,"8".repeat(64))
        val exact=MyFmUploadBrokerWire.notAdmittedPayload(grant,attempt,header().originalBindingForTransport())
        val before=receiptFile().readBytes()
        assertThrows(IllegalStateException::class.java){journal.recordObservedNotAdmitted(exact)}
        assertArrayEquals(before,receiptFile().readBytes())
        journal.close()
    }

    @Test fun duplicateOriginalOpenAndTornSuffixRetainDebtWithoutTruncation() = worker {
        val journal = MyFmUploadHostJournal.create(app, header())
        journal.recordJoinedOpen(lease, "8".repeat(64))
        journal.close()
        val original = receiptFile().readBytes()
        assertThrows(Exception::class.java) { MyFmUploadHostJournal.create(app, header()) }
        assertArrayEquals(original, receiptFile().readBytes())
        // Actual torn append in the owned fixture, after original owner close.
        FileOutputStream(receiptFile(), true).use { out -> out.write(byteArrayOf(0, 1)); out.fd.sync() }
        val torn = receiptFile().readBytes()
        val observed = MyFmUploadHostJournal.inspect(app, attempt)
        assertEquals(2L, observed.observedRecords)
        assertEquals(MyFmUploadJournalKind.OpenJoined, observed.lastKind)
        assertTrue(observed.uncertain)
        assertEquals(attempt, requireNotNull(observed.original).attempt)
        assertArrayEquals(torn, receiptFile().readBytes())
        assertThrows(Exception::class.java) { MyFmUploadHostJournal.create(app, header()) }
        assertArrayEquals(torn, receiptFile().readBytes())
    }

    @Test fun actualReplacedJournalPathCannotIssueSuccessorDurableProof() = worker {
        val journal = MyFmUploadHostJournal.create(app, header())
        val file = receiptFile()
        val original = file.readBytes()
        val retained = File(file.parentFile, "owned-original-retained")
        assertTrue(file.renameTo(retained))
        file.writeBytes("owned-replacement".encodeToByteArray())
        // The existing host model may reject the replaced path during its
        // sampled fstat; real Android would reject the named inode mismatch.
        assertThrows(Exception::class.java) { journal.recordJoinedOpen(lease, "8".repeat(64)) }
        journal.close()
        assertArrayEquals(original, retained.readBytes())
        assertEquals("owned-replacement", file.readText())
        assertTrue(MyFmUploadHostJournal.inspect(app, attempt).uncertain)
    }

    @Test fun lockedCredentialContextCannotCreateAnOriginalAttempt() {
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(false)
        worker { assertThrows(IllegalStateException::class.java) { MyFmUploadHostJournal.create(app, header()) } }
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(true)
        worker {
            // No durable mutation occurred before the rejected credential gate.
            val actual = MyFmUploadHostJournal.create(app, header())
            assertEquals(1L, actual.initialReceipt().sequence)
            actual.close()
        }
    }
}
