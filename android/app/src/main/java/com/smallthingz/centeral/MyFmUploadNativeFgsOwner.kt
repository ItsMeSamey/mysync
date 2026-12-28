package com.smallthingz.centeral

import java.util.concurrent.atomic.AtomicBoolean

/** Exact retained worker-issued scalar stop handle. This source is held until
 * the matching private native generation-CAS JNI symbol is compiled and
 * qualified. No public generic native invocation or fallback exists. */
internal class MyFmUploadNativeStopHandle private constructor(
    private val slot:Int,private val generation:Long,
) {
    private val requested=AtomicBoolean(false)
    /** UI-safe only once the actual matching native symbol is qualified:
     * bounded slot check + exact generation CAS; no native owner-map lock,
     * Binder, runtime wait, filesystem or callback. Mismatch is already
     * stopped for old owner, never retry against replacement.
     */
    fun requestStop(){
        if(requested.compareAndSet(false,true)) nativeRequestStop(slot,generation)
    }
    private external fun nativeRequestStop(slot:Int,generation:Long):Boolean
    companion object {
        // Actual worker native owner receipt is sole production constructor.
        // Scalar information confers stop only, no grant or root authority.
        internal fun fromNative(slot:Int,generation:Long):MyFmUploadNativeStopHandle {
            require(slot in 0..63 && generation in 1L..(Long.MAX_VALUE ushr 1))
            return MyFmUploadNativeStopHandle(slot,generation)
        }
    }
}

/** Actual single private native actor adapter owns review, ingress and exact
 * FGS stop handle together. No default implementations or test adapter in
 * production. Original worker close joins gate separately from final native
 * session/offer and MyFM external cleanup receipt reconciliation.
 */
internal interface MyFmUploadNativeFgsOwner:MyFmUploadRootReviewNative,MyFmUploadHostIngress {
    val stopHandle:MyFmUploadNativeStopHandle
    val nativeOwner:LocalProviderOwner
    val accountGeneration:Long
    val fgsOwnerNonce:String
    val endpoint:MyFmUploadEndpointIdentity
    fun closeOriginalGate()
    /** Join only the actual retained native original. Return is not a final
     * settlement receipt or permission to discard durable local/broker debt.
     */
    fun joinOriginalOwner():MyFmUploadNativeJoinReceipt
    fun originalJoinStatus():MyFmUploadNativeJoinReceipt
    fun releaseJoinedOriginal(receipt:MyFmUploadNativeJoinReceipt)
}
