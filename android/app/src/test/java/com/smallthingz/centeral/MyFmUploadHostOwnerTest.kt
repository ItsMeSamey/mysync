package com.smallthingz.centeral

import android.app.Application
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import android.os.UserManager
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.util.concurrent.FutureTask

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], manifest = Config.NONE, application = Application::class,
    shadows = [MyFmUploadJournalShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class MyFmUploadHostOwnerTest {
    private val account = "a".repeat(64)
    private val nativeOwner = LocalProviderOwner(account, "b".repeat(64))
    private val endpoint = MyFmUploadEndpointIdentity(
        LocalPackagePrincipal(MYFM_UPLOAD_PACKAGE, 12345, setOf(MYFM_UPLOAD_SIGNER_SHA256)),
        android.content.ComponentName(MYFM_UPLOAD_PACKAGE, "dev.myfm.centeral.LinkedUploadProvider"), "5".repeat(64))
    private fun binding() = MyFmUploadBinding(
        MyFmUploadApproval(account, "c".repeat(64), "d".repeat(64), "e".repeat(64),
            "centeral.shared-folders", "owned-resource", "f".repeat(64), "export", 1,
            MyFmUploadProfile(67108864,67108864,8,65503)),
        "4".repeat(64), "1".repeat(32), "registration", "session", MYFM_UPLOAD_PROTOCOL)
    private fun bindingBytes() = JSONObject().put("account", account).put("device", "c".repeat(64))
        .put("peer_account", "d".repeat(64)).put("peer_device", "e".repeat(64))
        .put("app", "centeral.shared-folders").put("resource", "owned-resource")
        .put("public_key", "f".repeat(64)).put("export", "export").put("revision", 1L)
        .put("root_identity", "4".repeat(64)).put("provider", "1".repeat(32))
        .put("registration_revision", "registration").put("session", "session")
        .put("protocol", MYFM_UPLOAD_PROTOCOL)
        .put("profile", JSONObject().put("kind", "stream_v2").put("limits", JSONObject()
            .put("max_file_bytes", 67108864L).put("max_receiving_bytes", 67108864L)
            .put("max_operations", 8).put("max_chunk_bytes", 65503)))
        .toString().encodeToByteArray()

    private fun <T> worker(block: () -> T): T {
        val task = FutureTask(java.util.concurrent.Callable { block() })
        Thread(task, "owned-folder-owner-fixture").start()
        return task.get()
    }

    @Test fun exactFgsAccountEpochNeverReusesAnOldCapture() {
        val fence = MyFmUploadAccountFence()
        fence.accountChanged(account, 1)
        val old = requireNotNull(fence.capture())
        fence.accountChanged("c".repeat(64), 2)
        fence.accountChanged(account, 3)
        val fresh = requireNotNull(fence.capture())
        assertNotSame(old, fresh)
        assertFalse(fence.matches(old))
        assertTrue(fence.matches(fresh))
        fence.retire()
        assertNull(fence.capture())
        assertFalse(fence.matches(fresh))
        fence.accountChanged(account, 4)
        assertNull(fence.capture())
    }

    @Test fun externalAckFenceBelongsToOriginalAndDoesNotReplay() {
        val session=MyFmUploadHostSession({nativeOwner},{},{})
        session.accountChanged(account,1)
        val capture=worker{requireNotNull(session.capture())}
        val attempt=worker{session.retainAttempt(capture,endpoint,binding(),"2".repeat(64))}
        assertThrows(IllegalStateException::class.java){attempt.reserveOriginalAck()}
        attempt.retireAdmission()
        assertFalse(attempt.ackWasEntered())
        assertTrue(attempt.reserveOriginalAck())
        assertTrue(attempt.ackWasEntered())
        // Simulate a lost external reply: reserve on the retained original
        // again must refuse even though no observed ACK exists.
        assertFalse(attempt.reserveOriginalAck())
        attempt.retainObservedAck("9".repeat(64))
        assertThrows(IllegalStateException::class.java){attempt.retainObservedAck("9".repeat(64))}
        assertFalse(attempt.reserveOriginalAck())
        session.close()
    }

    @Test fun originalAnchorAndUncertainOpenAreRetainedAcrossRetirement() {
        var retired: MyFmUploadHostSession? = null
        val session = MyFmUploadHostSession({ nativeOwner },{retired=it},{})
        session.accountChanged(account, 1)
        val capture = worker { requireNotNull(session.capture()) }
        val attempt = worker { session.retainAttempt(capture, endpoint, binding(), "2".repeat(64)) }
        val originalAnchor = attempt.anchor
        val app = RuntimeEnvironment.getApplication()
        shadowOf(app.getSystemService(UserManager::class.java)!!).setUserUnlocked(true)
        val journal = worker { MyFmUploadHostJournal.create(app,
            attempt.journalHeader("8".repeat(64), bindingBytes())) }
        val initial = worker { journal.initialReceipt() }
        worker { attempt.beginOpen(journal, initial) }
        assertTrue(attempt.openWasAttempted())
        assertEquals("8".repeat(64), attempt.originalAttemptForCleanup())
        assertNull(attempt.originalLeaseForCleanup())
        worker { assertThrows(IllegalStateException::class.java) { attempt.beginOpen(journal, initial) } }
        session.close()
        assertSame(session, retired)
        assertFalse(attempt.admission.get())
        assertSame(attempt, session.retainedAttemptsForCleanup().single())
        assertSame(originalAnchor, attempt.anchor)
        // Original late receipt is cleanup-only; a successor isn't issued.
        attempt.retainOpenReply("3".repeat(64))
        assertEquals("3".repeat(64), attempt.originalLeaseForCleanup())
        worker { journal.close() }
        worker { assertThrows(IllegalStateException::class.java) {
            session.retainAttempt(capture, endpoint, binding(), "2".repeat(64))
        } }
    }

    @Test fun forgedEpochOrNativeGenerationAndCrossOwnerCaptureCannotAuthorize() {
        val session = MyFmUploadHostSession({ nativeOwner },{},{})
        val other = MyFmUploadHostSession({ nativeOwner },{},{})
        session.accountChanged(account, 7)
        other.accountChanged(account, 7)
        val exact = worker { requireNotNull(session.capture()) }
        val foreign = worker { requireNotNull(other.capture()) }
        val forgedEpoch = MyFmUploadHostSession.Capture(session,
            MyFmUploadAccountFence.Epoch(account, 7), exact.packageEpoch, nativeOwner)
        val forgedNative = MyFmUploadHostSession.Capture(session, exact.epoch, exact.packageEpoch,
            LocalProviderOwner(account, "9".repeat(64)))
        worker {
            assertThrows(IllegalStateException::class.java) { session.requireOwner(foreign) }
            assertThrows(IllegalStateException::class.java) { session.requireOwner(forgedEpoch) }
            assertThrows(IllegalStateException::class.java) { session.requireOwner(forgedNative) }
            session.requireOwner(exact)
        }
        other.close()
        session.close()
    }

    @Test fun packageEventRetiresOriginalCaptureEvenWithUnchangedVisibleAccountAndSigner() {
        val session = MyFmUploadHostSession({ nativeOwner },{},{})
        session.accountChanged(account, 7)
        val capture = worker { requireNotNull(session.capture()) }
        val attempt = worker { session.retainAttempt(capture, endpoint, binding(), "2".repeat(64)) }
        session.packageChanged()
        assertFalse(attempt.admission.get())
        assertSame(attempt, session.retainedAttemptsForCleanup().single())
        val fresh = worker { requireNotNull(session.capture()) }
        assertSame(capture.epoch, fresh.epoch)
        assertEquals(capture.nativeOwner, fresh.nativeOwner)
        assertNotSame(capture.packageEpoch, fresh.packageEpoch)
        worker {
            assertThrows(IllegalStateException::class.java) { session.requireOwner(capture) }
            assertThrows(IllegalStateException::class.java) {
                session.retainAttempt(fresh, endpoint, binding(), "2".repeat(64))
            }
        }
        session.close()
    }

    @Test fun providerGenerationReplacementRetiresOriginalAttemptEvenWithoutAccountChange() {
        var native = nativeOwner
        val session = MyFmUploadHostSession({ native },{},{})
        session.accountChanged(account, 7)
        val capture = worker { requireNotNull(session.capture()) }
        val attempt = worker { session.retainAttempt(capture, endpoint, binding(), "2".repeat(64)) }
        native = LocalProviderOwner(account, "9".repeat(64))
        worker { assertThrows(IllegalStateException::class.java) { session.requireOwner(capture) } }
        assertFalse(attempt.admission.get())
        assertSame(attempt, session.retainedAttemptsForCleanup().single())
        val replacement = worker { requireNotNull(session.capture()) }
        assertEquals(native, replacement.nativeOwner)
        // Same original session key still cannot obtain another anchor.
        worker { assertThrows(IllegalStateException::class.java) {
            session.retainAttempt(replacement, endpoint, binding(), "2".repeat(64))
        } }
        session.close()
    }
}
