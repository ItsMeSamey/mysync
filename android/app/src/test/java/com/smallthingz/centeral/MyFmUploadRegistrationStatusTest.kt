package com.smallthingz.centeral
import org.junit.Assert.*
import org.junit.Test

/** Actual exact single-reader status helper, synthetic facts only. This
 * does not stand in for actual signed Binder or native publication proof. */
class MyFmUploadRegistrationStatusTest {
    private val approval=MyFmUploadApproval("a".repeat(64),"b".repeat(64),"a".repeat(64),
        "c".repeat(64),"centeral.shared-folders","account-only-v1:android-upload:"+"d".repeat(64),
        "e".repeat(64),"owned",1,MyFmUploadProfile(67108864,67108864,8,65503))
    private val original=MyFmUploadGrantFacts(approval,"f".repeat(64))
    @Test fun pendingAndFinalizedUseSameExactOriginalFact(){
        // Both legitimate lifecycle states return same immutable exact proof.
        repeat(2){
            var reads=0
            assertEquals(original,exactOriginalRegistrationStatus(original){reads++;original})
            assertEquals(1,reads)
        }
    }
    @Test fun malformedDeniedUnknownNeverFallsBackOrRetries(){
        for(failure in listOf(IllegalArgumentException("owned malformed"),SecurityException("owned denied"),
            IllegalStateException("owned unknown"))){
            var reads=0
            val actual=assertThrows(Exception::class.java){exactOriginalRegistrationStatus(original){reads++;throw failure}}
            assertSame(failure,actual);assertEquals(1,reads)
        }
    }
    @Test fun differentRootOrApprovalDenied(){
        assertThrows(IllegalStateException::class.java){exactOriginalRegistrationStatus(original){
            MyFmUploadGrantFacts(approval,"1".repeat(64))}}
        assertThrows(IllegalStateException::class.java){exactOriginalRegistrationStatus(original){
            MyFmUploadGrantFacts(approval.copy(revision=2),"f".repeat(64))}}
    }
}
