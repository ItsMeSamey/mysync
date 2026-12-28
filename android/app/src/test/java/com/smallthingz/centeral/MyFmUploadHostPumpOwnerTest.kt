package com.smallthingz.centeral

import android.app.Application
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.util.concurrent.FutureTask

/** Test-only no-effect native queue adapter. A consumed stale event must
 * remain exact cleanup debt and cannot enter any actual Store/Binder/native
 * admission operation. This does not establish a positive transport proof. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], manifest = Config.NONE, application = Application::class)
class MyFmUploadHostPumpOwnerTest {
    private val account="a".repeat(64)
    private val nativeOwner=LocalProviderOwner(account,"b".repeat(64))
    private val open=MyFmUploadHostEvent.Open("1".repeat(64),"2".repeat(64),
        JSONObject().put("account",account).put("device","c".repeat(64))
            .put("peer_account",account).put("peer_device","d".repeat(64))
            .put("app","centeral.shared-folders").put("resource","owned-root")
            .put("public_key","e".repeat(64)).put("export","owned-export").put("revision",1L)
            .put("root_identity","3".repeat(64)).put("provider","f".repeat(32))
            .put("registration_revision","owned-reg").put("session","owned-session")
            .put("protocol",MYFM_UPLOAD_PROTOCOL).put("profile",JSONObject().put("kind","stream_v2")
                .put("limits",JSONObject().put("max_file_bytes",67108864L)
                    .put("max_receiving_bytes",67108864L).put("max_operations",8).put("max_chunk_bytes",65503)))
            .toString().encodeToByteArray())

    private class NoEffects(private val original: MyFmUploadHostEvent.Open,
        private val afterConsume: () -> Unit) : MyFmUploadHostIngress {
        var consumed=0
        var cleanup: MyFmUploadHostEvent.Open?=null
        var forbidden=0
        override fun next(deadlineMillis: Long): MyFmUploadHostEvent? {
            consumed++; check(consumed==1); afterConsume(); return original
        }
        override fun retireSetup(attempt:String):Boolean {
            check(original.attempt==attempt && cleanup==null)
            cleanup=original
            return false // actual native settlement not provided by no-effect fixture
        }
        override fun sessionSettlementStatus(attempt:String):MyFmUploadSessionSettlement?=null
        override fun acknowledgeSessionSettlement(receipt:MyFmUploadSessionSettlement):Unit=forbidden()
        override fun acknowledgeObservation(original:MyFmUploadObservationWork,outcome:MyFmUploadObservationOutcome):Unit=forbidden()
        override fun submitObservation(original:MyFmUploadObservationWork,observed:List<MyFmUploadObservedRoot>):MyFmUploadObservationOutcome=forbidden()
        override fun rejectObservation(original:MyFmUploadObservationWork):MyFmUploadObservationOutcome=forbidden()
        override fun observationStatus(original:MyFmUploadObservationWork):MyFmUploadObservationOutcome=forbidden()
        private fun forbidden(): Nothing { forbidden++; error("No effect adapter") }
        override fun admitOpen(original: MyFmUploadOpenAttempt, proof: MyFmUploadDurableReceipt, observed:MyFmUploadObservedRoot): Unit=forbidden()
        override fun observeJoinedOpen(original: MyFmUploadOpenAttempt, lease: String,
            ownerAfter: MyFmUploadObservedRoot?): String=forbidden()
        override fun publishJoinedOpen(original: MyFmUploadOpenAttempt, proof: MyFmUploadDurableReceipt): Boolean=forbidden()
        override fun admitWork(original: MyFmUploadOpenAttempt, work: RetainedMyFmWork, proof: MyFmUploadDurableReceipt, observed:MyFmUploadObservedRoot): Unit=forbidden()
        override fun observeJoinedWork(original: MyFmUploadOpenAttempt, work: RetainedMyFmWork,
            rawReply:ByteArray, ownerAfter: MyFmUploadObservedRoot?): String=forbidden()
        override fun publishJoinedWork(original: MyFmUploadOpenAttempt, work: RetainedMyFmWork,
            proof: MyFmUploadDurableReceipt): String?=forbidden()
        override fun retire(original: MyFmUploadOpenAttempt): Unit=forbidden()
        override fun observeRetirement(original: MyFmUploadOpenAttempt, rawReceipt: ByteArray): Unit=forbidden()
        override fun mayAcknowledgeRetirement(original: MyFmUploadOpenAttempt, proof: MyFmUploadDurableReceipt): Boolean=forbidden()
        override fun confirmRetirementAck(original:MyFmUploadOpenAttempt,exactReceiptDigest:String):Unit=forbidden()
        override fun observeOpenNotAdmitted(original:MyFmUploadOpenAttempt,exactPayload:ByteArray):Unit=forbidden()
        override fun mayAcknowledgeOpenNotAdmitted(original:MyFmUploadOpenAttempt,proof:MyFmUploadDurableReceipt):Boolean=forbidden()
        override fun confirmOpenNotAdmittedAck(original:MyFmUploadOpenAttempt,exactReceiptDigest:String):Unit=forbidden()
    }

    private fun <T> worker(block: () -> T): T {
        val task = FutureTask(java.util.concurrent.Callable { block() })
        Thread(task,"owned-upload-pump-fixture").start()
        return task.get()
    }

    @Test fun lateConsumedOpenRetainsOriginalDebtAfterAccountChange() {
        val session=MyFmUploadHostSession({nativeOwner},{},{})
        session.accountChanged(account,1)
        val capture=worker { requireNotNull(session.capture()) }
        val adapter=NoEffects(open) { session.accountChanged(null,2) }
        // Direct real pump with no-effect adapter. Actual FGS attachment now
        // needs the native stop handle, and is not asserted by this fixture.
        val pump=MyFmUploadHostPump(RuntimeEnvironment.getApplication(),capture,adapter)
        worker { assertThrows(IllegalStateException::class.java) { pump.step(100) } }
        assertEquals(1,adapter.consumed)
        worker {
            assertThrows(IllegalStateException::class.java) { pump.step(100) }
            pump.stopAdmission()
            assertThrows(IllegalStateException::class.java){pump.retireOriginals()}
        }
        assertSame(open,adapter.cleanup)
        assertEquals(0,adapter.forbidden)
        // No positive/open effect or successor was attempted.
        assertTrue(session.retainedAttemptsForCleanup().isEmpty())
        session.close()
    }

    @Test fun closeBeforeWaitNeverPollsOrCallsNativeEffect() {
        val session=MyFmUploadHostSession({nativeOwner},{},{})
        session.accountChanged(account,1)
        val capture=worker { requireNotNull(session.capture()) }
        val adapter=NoEffects(open) { error("Should not poll") }
        // Direct real pump with no-effect adapter. Actual FGS attachment now
        // needs the native stop handle, and is not asserted by this fixture.
        val pump=MyFmUploadHostPump(RuntimeEnvironment.getApplication(),capture,adapter)
        session.close()
        worker {
            assertThrows(IllegalStateException::class.java) { pump.step(100) }
            pump.stopAdmission()
            pump.retireOriginals()
        }
        assertEquals(0,adapter.consumed)
        assertEquals(0,adapter.forbidden)
        assertNull(adapter.cleanup)
    }
}
