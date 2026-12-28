package com.smallthingz.centeral

import android.app.Application
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.util.concurrent.FutureTask

/** Explicit no-effect adapter for local consumed-work/unknown-result control.
 * No positive native, signed Binder, physical platform or actor claim. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk=[28,35],manifest=Config.NONE,application=Application::class)
class MyFmUploadObservationPumpOwnerTest {
    private val account="a".repeat(64)
    private val original=MyFmUploadObservationWork("1".repeat(64),MyFmUploadObservationKind.Discovery,emptyList())
    private class NoEffects(private val work:MyFmUploadObservationWork,
        private val afterConsume:()->Unit,private val loseSubmit:Boolean,private val repeatedDelivery:Boolean=false,
        private val statusValue:MyFmUploadObservationOutcome?=MyFmUploadObservationOutcome.Unresolved):MyFmUploadHostIngress {
        var submitted=0;var rejected=0;var status=0;var forbidden=0;var polled=0
        override fun next(deadlineMillis:Long):MyFmUploadHostEvent?{
            polled++;check(polled==1 || (repeatedDelivery && polled==2));afterConsume();return MyFmUploadHostEvent.Observe(work)
        }
        override fun submitObservation(original:MyFmUploadObservationWork,observed:List<MyFmUploadObservedRoot>):MyFmUploadObservationOutcome{
            check(original===work && observed.isEmpty());submitted++
            if(loseSubmit)error("Owned uncertain delivery")
            error("Should not submit")
        }
        override fun rejectObservation(original:MyFmUploadObservationWork):MyFmUploadObservationOutcome{
            check(original===work);rejected++;return MyFmUploadObservationOutcome.Rejected
        }
        override fun observationStatus(original:MyFmUploadObservationWork):MyFmUploadObservationOutcome?{
            check(original===work);status++;return statusValue
        }
        private fun forbidden():Nothing{forbidden++;error("No effect adapter")}
        override fun retireSetup(attempt:String):Boolean=forbidden()
        override fun sessionSettlementStatus(attempt:String):MyFmUploadSessionSettlement?=forbidden()
        override fun acknowledgeSessionSettlement(receipt:MyFmUploadSessionSettlement):Unit=forbidden()
        var terminalAcks=0
        override fun acknowledgeObservation(original:MyFmUploadObservationWork,outcome:MyFmUploadObservationOutcome){
            check(original===work && outcome==MyFmUploadObservationOutcome.Rejected)
            terminalAcks++
        }
        override fun admitOpen(original:MyFmUploadOpenAttempt,proof:MyFmUploadDurableReceipt,observed:MyFmUploadObservedRoot):Unit=forbidden()
        override fun observeJoinedOpen(original:MyFmUploadOpenAttempt,lease:String,ownerAfter:MyFmUploadObservedRoot?):String=forbidden()
        override fun publishJoinedOpen(original:MyFmUploadOpenAttempt,proof:MyFmUploadDurableReceipt):Boolean=forbidden()
        override fun admitWork(original:MyFmUploadOpenAttempt,work:RetainedMyFmWork,proof:MyFmUploadDurableReceipt,observed:MyFmUploadObservedRoot):Unit=forbidden()
        override fun observeJoinedWork(original:MyFmUploadOpenAttempt,work:RetainedMyFmWork,rawReply:ByteArray,ownerAfter:MyFmUploadObservedRoot?):String=forbidden()
        override fun publishJoinedWork(original:MyFmUploadOpenAttempt,work:RetainedMyFmWork,proof:MyFmUploadDurableReceipt):String?=forbidden()
        override fun retire(original:MyFmUploadOpenAttempt):Unit=forbidden()
        override fun observeRetirement(original:MyFmUploadOpenAttempt,rawReceipt:ByteArray):Unit=forbidden()
        override fun mayAcknowledgeRetirement(original:MyFmUploadOpenAttempt,proof:MyFmUploadDurableReceipt):Boolean=forbidden()
        override fun confirmRetirementAck(original:MyFmUploadOpenAttempt,exactReceiptDigest:String):Unit=forbidden()
        override fun observeOpenNotAdmitted(original:MyFmUploadOpenAttempt,exactPayload:ByteArray):Unit=forbidden()
        override fun mayAcknowledgeOpenNotAdmitted(original:MyFmUploadOpenAttempt,proof:MyFmUploadDurableReceipt):Boolean=forbidden()
        override fun confirmOpenNotAdmittedAck(original:MyFmUploadOpenAttempt,exactReceiptDigest:String):Unit=forbidden()
    }
    private fun <T> worker(block:()->T):T {
        val task=FutureTask(java.util.concurrent.Callable{block()})
        Thread(task,"owned-observation").start();return task.get()
    }
    private fun session()=MyFmUploadHostSession({LocalProviderOwner(account,"b".repeat(64))},{},{})
    @Test fun consumedOriginalBeforeStaleCheckGetsOnlyNeverEnteredReject(){
        val session=session();session.accountChanged(account,1)
        val capture=worker{requireNotNull(session.capture())}
        val adapter=NoEffects(original,{session.accountChanged(null,2)},false)
        val pump=MyFmUploadHostPump(RuntimeEnvironment.getApplication(),capture,adapter)
        worker{
            assertThrows(IllegalStateException::class.java){pump.step(100)}
            pump.stopAdmission();pump.retireOriginals()
        }
        assertEquals(0,adapter.submitted);assertEquals(1,adapter.rejected)
        assertEquals(0,adapter.status);assertEquals(1,adapter.terminalAcks);assertEquals(0,adapter.forbidden)
        session.close()
    }
    @Test fun unknownSubmitOnlyOriginalReadOnlyStatusNeverReplayOrReject(){
        val session=session();session.accountChanged(account,1)
        val capture=worker{requireNotNull(session.capture())}
        val adapter=NoEffects(original,{},true)
        val pump=MyFmUploadHostPump(RuntimeEnvironment.getApplication(),capture,adapter)
        worker{
            assertTrue(pump.step(100)) // actual typed retained Unresolved status
            pump.stopAdmission()
            assertThrows(IllegalStateException::class.java){pump.retireOriginals()}
        }
        assertEquals(1,adapter.submitted);assertEquals(0,adapter.rejected)
        assertEquals(2,adapter.status);assertEquals(0,adapter.forbidden)
        session.close()
    }
    @Test fun onlyActualRepeatedPendingAllowsExactUnenteredRejectOnce(){
        val session=session();session.accountChanged(account,1)
        val capture=worker{requireNotNull(session.capture())}
        val adapter=NoEffects(original,{},true,true,null)
        val pump=MyFmUploadHostPump(RuntimeEnvironment.getApplication(),capture,adapter)
        worker{
            assertThrows(IllegalStateException::class.java){pump.step(100)}
            assertEquals(0,adapter.rejected) // None alone proves nothing.
            assertTrue(pump.step(100)) // actual repeated exact pending notice
            pump.stopAdmission();pump.retireOriginals()
        }
        assertEquals(1,adapter.submitted);assertEquals(1,adapter.rejected)
        assertEquals(2,adapter.status);assertEquals(1,adapter.terminalAcks);assertEquals(0,adapter.forbidden)
        session.close()
    }
    @Test fun unresolvedRepeatedNoticeCannotSpinOrRepeatSubmit(){
        val session=session();session.accountChanged(account,1)
        val capture=worker{requireNotNull(session.capture())}
        val adapter=NoEffects(original,{},true,true,MyFmUploadObservationOutcome.Unresolved)
        val pump=MyFmUploadHostPump(RuntimeEnvironment.getApplication(),capture,adapter)
        worker{
            assertTrue(pump.step(100))
            assertThrows(IllegalStateException::class.java){pump.step(100)}
            pump.stopAdmission();assertThrows(IllegalStateException::class.java){pump.retireOriginals()}
        }
        assertEquals(1,adapter.submitted);assertEquals(0,adapter.rejected)
        assertEquals(3,adapter.status);assertEquals(0,adapter.forbidden);session.close()
    }
}
