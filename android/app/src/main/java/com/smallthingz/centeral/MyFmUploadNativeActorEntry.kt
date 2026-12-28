package com.smallthingz.centeral

import android.content.Context
import android.os.Looper
import android.os.UserManager

/** Actual held target-scoped FGS native adapter. Retain this exact object
 * before the first allocation, and do not attach or register until matching
 * dedicated JNI/native actor and original worker proof are qualified. */
internal class MyFmUploadNativeActorEntry(
    private val app:Context,
    private val capture:MyFmUploadHostSession.Capture,
    override val endpoint:MyFmUploadEndpointIdentity,
):MyFmUploadNativeFgsOwner {
    override val nativeOwner:LocalProviderOwner get()=capture.nativeOwner
    override val accountGeneration:Long get()=capture.epoch.accountGeneration
    override val fgsOwnerNonce:String get()=originalNonce
    override val stopHandle:MyFmUploadNativeStopHandle get()=checkNotNull(retainedStopHandle)
    private val originalNonce=capture.session.ownerNonce
    private var allocationEntered=false
    private var ensureEntered=false
    private var serial:Long?=null
    private var retainedStopHandle:MyFmUploadNativeStopHandle?=null
    private var nativeServiceInstance:String?=null
    private var joinEntered=false
    private var terminalNeverEntered=false

    private fun worker(){check(Looper.myLooper()!=Looper.getMainLooper())}
    private fun current(){
        worker()
        check(!app.isDeviceProtectedStorage &&
            app.getSystemService(UserManager::class.java)?.isUserUnlocked==true)
        capture.session.requireOwner(capture)
        check(verifiedMyFmUploadEndpoint(app)==endpoint)
    }
    private fun parseSerial(raw:String):Long? {
        if(raw.isEmpty())return null
        val n=raw.toLongOrNull() ?: error("Native actor receipt not valid")
        check(n>0 && raw==n.toString())
        return n
    }
    private fun allocationStatus():Long?=parseSerial(nativeAllocationStatus(
        capture.nativeOwner.accountId,capture.nativeOwner.providerGeneration,
        capture.epoch.accountGeneration,originalNonce,endpoint.principal.uid,endpoint.installEpoch,
    ))
    /** Native allocation is one-use. If the return is uncertain, observe the
     * exact tuple only; absent status does not permit another allocation. */
    private fun allocate():Long {
        serial?.let{return it}
        if(!allocationEntered){
            current()
            allocationEntered=true
            val raw=try{nativeAllocate(capture.nativeOwner.accountId,capture.nativeOwner.providerGeneration,
                capture.epoch.accountGeneration,originalNonce,endpoint.principal.uid,endpoint.installEpoch)}
                catch(_:Exception){null}
            if(raw!=null)serial=parseSerial(raw)
        }
        if(serial==null)serial=allocationStatus()
        return checkNotNull(serial)
    }
    private fun retainStopReceipt(expected:Long,raw:String):MyFmUploadNativeStopHandle{
        val fields=raw.split(':')
        check(fields.size==4 && parseSerial(fields[0])==expected)
        val slot=fields[1].toIntOrNull() ?: error("Native actor receipt not valid")
        val generation=fields[2].toLongOrNull() ?: error("Native actor receipt not valid")
        check(fields[1]==slot.toString() && fields[2]==generation.toString())
        // Retain before the post-native live check. Cleanup must use this
        // exact old native handle even if owner/package changed in flight.
        check(localPermissionHex(fields[3],32) && (nativeServiceInstance==null || nativeServiceInstance==fields[3]))
        nativeServiceInstance=fields[3]
        return MyFmUploadNativeStopHandle.fromNative(slot,generation).also{retainedStopHandle=it}
    }
    fun ensureOnOriginalWorker():MyFmUploadNativeStopHandle{
        current()
        check(!terminalNeverEntered)
        retainedStopHandle?.let{return it}
        val original=allocate()
        current()
        val receipt=if(!ensureEntered){
            ensureEntered=true
            try{nativeEnsure(original,app)}catch(_:Exception){nativeEnsureStatus(original)}
        }else nativeEnsureStatus(original)
        val handle=retainStopReceipt(original,receipt)
        try{current()}catch(e:Exception){handle.requestStop();throw e}
        return handle
    }
    /** Only a real native never-entered transition permits removal without
     * joining an actor. Any ambiguous reply retains the original handle. */
    fun cancelUnenteredOnOriginalWorker():Boolean{
        worker()
        if(!allocationEntered)return true // actual local never-entered
        if(terminalNeverEntered)return true
        val original=serial ?: allocationStatus()?.also{serial=it}
        if(original==null){
            // Only local allocation absence + our actual never-entered
            // ensure flag: no host constructor/effect existed. This is NOT
            // evidence for an external Open or broker ACK.
            if(!ensureEntered){terminalNeverEntered=true;return true}
            return false
        }
        check(retainedStopHandle==null)
        try{
            check(nativeCancelUnentered(original)=="never_entered")
        }catch(failure:Exception){
            // Exact allocation status only after uncertain cancellation.
            // Never infer host settlement if ensure may have entered.
            if(ensureEntered || allocationStatus()!=null)throw failure
        }
        terminalNeverEntered=true
        return true
    }
    fun reconcileCancelledUnentered():Boolean {
        worker()
        if(terminalNeverEntered)return true
        // Read-only exact allocation status. We never call native cancel
        // again after its uncertain response; no external effect is inferred.
        if(!ensureEntered && allocationStatus()==null){
            terminalNeverEntered=true
            return true
        }
        return false
    }
    fun recoverOriginalStopHandleForCleanup():Boolean {
        worker()
        retainedStopHandle?.let{return true}
        val original=serial ?: allocationStatus()?.also{serial=it} ?:return false
        val raw=try{nativeEnsureStatus(original)}catch(_:Exception){return false}
        retainStopReceipt(original,raw).requestStop()
        return true
    }
    /** Original cleanup is valid even after account/package retirement.
     * This is only admission stopped, NOT native or Binder worker joined. */
    fun stopOriginalAdmission(){
        worker()
        retainedStopHandle?.requestStop()
        val original=serial ?: allocationStatus()?.also{serial=it} ?:error("Original native status unavailable")
        check(nativeStopAdmission(original)=="admission_stopped")
    }
    fun originalReviewTargets():String {
        current()
        val original=checkNotNull(serial)
        check(retainedStopHandle!=null)
        return nativeReviewTargets(original).also{current()}
    }
    private fun id():Long {worker();return checkNotNull(serial)}
    private fun exactOwner(owner:MyFmUploadHostSession.Capture,live:Boolean){
        worker()
        check(owner.session===capture.session && owner.epoch===capture.epoch &&
            owner.packageEpoch===capture.packageEpoch && owner.nativeOwner==capture.nativeOwner)
        if(live)current()
    }
    private fun exactAttempt(original:MyFmUploadOpenAttempt,live:Boolean):String{
        exactOwner(MyFmUploadHostSession.Capture(original.owner,original.epoch,original.packageEpoch,original.nativeOwner),live)
        check(original.endpoint==endpoint)
        return checkNotNull(original.originalAttemptForCleanup())
    }
    private fun originalProof(original:MyFmUploadOpenAttempt,proof:MyFmUploadDurableReceipt,kind:MyFmUploadJournalKind){
        check(proof.attempt==exactAttempt(original,false) && proof.kind==kind &&
            proof.sequence>0 && localPermissionHex(proof.sha256,64))
    }
    private fun observedWire(original:MyFmUploadOpenAttempt,value:MyFmUploadObservedRoot):String{
        check(value.endpoint==endpoint && value.expected.grant==original.grantToken &&
            value.expected.approval==original.binding.approval && value.expected.rootIdentity==original.binding.rootIdentity)
        return MyFmUploadWire.observedForNative(value)
    }
    private fun after(original:MyFmUploadOpenAttempt,value:MyFmUploadObservedRoot?):String =
        if(value==null)"" else try{observedWire(original,value)}catch(_:Exception){""}
    private fun digest(raw:String):String=raw.also{check(localPermissionHex(it,64))}
    private fun ok(raw:String){check(raw=="ok")}
    private fun flag(raw:String):Boolean=when(raw){"true"->true;"false"->false;else->error("Invalid native flag")}
    private fun optionalDigest(raw:String):String?=if(raw=="null")null else {
        check(raw.length==66 && raw.first()=='"' && raw.last()=='"');digest(raw.substring(1,65))
    }
    private fun outcome(raw:String):MyFmUploadObservationOutcome?=when(raw){
        "\"committed\""->MyFmUploadObservationOutcome.Committed
        "\"rejected\""->MyFmUploadObservationOutcome.Rejected
        "\"unresolved\""->MyFmUploadObservationOutcome.Unresolved
        "null"->null
        else->error("Invalid native observation result")
    }
    private fun registrationFacts(draft:String,approved:MyFmUploadApproval,grant:String,
        facts:MyFmUploadGrantFacts,identity:MyFmUploadEndpointIdentity):String{
        check(identity==endpoint && facts.approval==approved)
        return MyFmUploadWire.observedForNative(MyFmUploadObservedRoot(
            MyFmUploadRootExpectation(draft,grant,approved,facts.rootIdentity),facts,identity))
    }
    override fun reviewTargets(owner:MyFmUploadHostSession.Capture):List<MyFmUploadReviewTargetFacts>{
        exactOwner(owner,true)
        return MyFmUploadWire.reviewedTargets(originalReviewTargets().encodeToByteArray())
    }
    override fun prepare(owner:MyFmUploadHostSession.Capture,attempt:String,target:MyFmUploadReviewTargetFacts,
        profile:MyFmUploadProfile):MyFmUploadApproval {
        exactOwner(owner,true)
        return MyFmUploadWire.reviewRequest(nativePrepareReview(id(),attempt,target.reviewToken,
            MyFmUploadWire.profileForNative(profile)).encodeToByteArray())
    }
    override fun finalizeOriginal(owner:MyFmUploadHostSession.Capture,attempt:String,original:MyFmUploadApproval,
        grant:String,facts:MyFmUploadGrantFacts,endpoint:MyFmUploadEndpointIdentity):MyFmUploadRegistrationReceipt{
        exactOwner(owner,true)
        return MyFmUploadWire.registrationReceipt(nativeFinalizeReview(id(),
            registrationFacts(attempt,original,grant,facts,endpoint)).encodeToByteArray())
    }
    override fun observeOriginal(owner:MyFmUploadHostSession.Capture,attempt:String,original:MyFmUploadApproval,
        grant:String,facts:MyFmUploadGrantFacts,endpoint:MyFmUploadEndpointIdentity):MyFmUploadRegistrationReceipt?{
        exactOwner(owner,true)
        return MyFmUploadWire.registrationReceipt(nativeRegistrationStatus(id(),
            registrationFacts(attempt,original,grant,facts,endpoint)).encodeToByteArray())
    }
    override fun withdrawOriginal(owner:MyFmUploadHostSession.Capture,draft:String,grant:String,rootIdentity:String,
        approval:MyFmUploadApproval):MyFmUploadWithdrawalReceipt{
        exactOwner(owner,false)
        return MyFmUploadWire.withdrawalReceipt(nativeWithdrawReview(id(),draft,grant,rootIdentity,
            MyFmUploadWire.reviewRequestBytes(approval).decodeToString()).encodeToByteArray())
    }
    override fun withdrawalStatus(owner:MyFmUploadHostSession.Capture,draft:String,grant:String,rootIdentity:String,
        approval:MyFmUploadApproval):MyFmUploadWithdrawalReceipt?{
        exactOwner(owner,false)
        return MyFmUploadWire.withdrawalReceipt(nativeWithdrawalStatus(id(),draft,grant,rootIdentity,
            MyFmUploadWire.reviewRequestBytes(approval).decodeToString()).encodeToByteArray())
    }
    override fun retire(owner:MyFmUploadHostSession.Capture,attempt:String){
        exactOwner(owner,false);ok(nativeRetirePendingReview(id(),attempt))
    }
    override fun next(deadlineMillis:Long):MyFmUploadHostEvent?{
        current()
        // Real bounded native Notify wait; return consumed original to pump
        // even if owner changes while waiting. Pump retains it before recheck.
        return MyFmUploadWire.nativeEvent(nativeNext(id(),deadlineMillis))
    }
    override fun submitObservation(original:MyFmUploadObservationWork,observed:List<MyFmUploadObservedRoot>):MyFmUploadObservationOutcome{
        current()
        check(observed.all{it.endpoint==endpoint && original.roots.any{r->r.same(it.expected)}})
        return checkNotNull(outcome(nativeSubmitObservation(id(),original.ticket,MyFmUploadWire.observedListForNative(observed))))
    }
    override fun rejectObservation(original:MyFmUploadObservationWork):MyFmUploadObservationOutcome=
        checkNotNull(outcome(nativeRejectObservation(id(),original.ticket)))
    override fun observationStatus(original:MyFmUploadObservationWork):MyFmUploadObservationOutcome?=
        outcome(nativeObservationStatus(id(),original.ticket))
    override fun acknowledgeObservation(original:MyFmUploadObservationWork,outcome:MyFmUploadObservationOutcome){
        check(outcome!=MyFmUploadObservationOutcome.Unresolved)
        ok(nativeAcknowledgeObservation(id(),original.ticket,outcome.name.lowercase(java.util.Locale.ROOT)))
    }
    override fun retireSetup(attempt:String):Boolean=flag(nativeRetireSetup(id(),attempt))
    override fun sessionSettlementStatus(attempt:String):MyFmUploadSessionSettlement?=
        MyFmUploadWire.sessionSettlement(nativeSessionSettlementStatus(id(),attempt))
    override fun acknowledgeSessionSettlement(receipt:MyFmUploadSessionSettlement){
        ok(nativeAcknowledgeSessionSettlement(id(),receipt.originalWire))
    }
    override fun admitOpen(original:MyFmUploadOpenAttempt,proof:MyFmUploadDurableReceipt,observed:MyFmUploadObservedRoot){
        val attempt=exactAttempt(original,true);originalProof(original,proof,MyFmUploadJournalKind.OpenPending)
        ok(nativeAdmitOpen(id(),attempt,observedWire(original,observed),proof.sequence,proof.sha256))
    }
    override fun observeJoinedOpen(original:MyFmUploadOpenAttempt,lease:String,ownerAfter:MyFmUploadObservedRoot?):String{
        check(original.originalLeaseForCleanup()==lease)
        return digest(nativeObserveJoinedOpen(id(),exactAttempt(original,false),lease,after(original,ownerAfter)))
    }
    override fun publishJoinedOpen(original:MyFmUploadOpenAttempt,proof:MyFmUploadDurableReceipt):Boolean{
        originalProof(original,proof,MyFmUploadJournalKind.OpenJoined)
        return flag(nativePublishJoinedOpen(id(),exactAttempt(original,false),proof.sequence,proof.sha256))
    }
    override fun admitWork(original:MyFmUploadOpenAttempt,work:RetainedMyFmWork,proof:MyFmUploadDurableReceipt,observed:MyFmUploadObservedRoot){
        val attempt=exactAttempt(original,true);originalProof(original,proof,MyFmUploadJournalKind.WorkPending)
        check(original.originalWorkForCleanup()===work)
        ok(nativeAdmitWork(id(),attempt,work.command.requestId,work.command.sequence,observedWire(original,observed),
            proof.sequence,proof.sha256))
    }
    override fun observeJoinedWork(original:MyFmUploadOpenAttempt,work:RetainedMyFmWork,rawReply:ByteArray,ownerAfter:MyFmUploadObservedRoot?):String{
        check(original.originalWorkForCleanup()===work)
        return digest(nativeObserveJoinedWork(id(),exactAttempt(original,false),work.command.requestId,
            work.command.sequence,rawReply,after(original,ownerAfter)))
    }
    override fun publishJoinedWork(original:MyFmUploadOpenAttempt,work:RetainedMyFmWork,proof:MyFmUploadDurableReceipt):String?{
        originalProof(original,proof,MyFmUploadJournalKind.WorkJoined)
        check(original.originalWorkForCleanup()===work)
        return optionalDigest(nativePublishJoinedWork(id(),exactAttempt(original,false),work.command.requestId,
            work.command.sequence,proof.sequence,proof.sha256))
    }
    override fun retire(original:MyFmUploadOpenAttempt){ok(nativeRetireSession(id(),exactAttempt(original,false)))}
    override fun observeRetirement(original:MyFmUploadOpenAttempt,rawReceipt:ByteArray){
        check(nativeObserveRetirement(id(),exactAttempt(original,false),rawReceipt)==MyFmUploadBrokerWire.receiptDigest(rawReceipt))
    }
    override fun mayAcknowledgeRetirement(original:MyFmUploadOpenAttempt,proof:MyFmUploadDurableReceipt):Boolean{
        originalProof(original,proof,MyFmUploadJournalKind.RetirementObserved)
        return flag(nativeMayAcknowledgeRetirement(id(),exactAttempt(original,false),proof.sequence,proof.sha256))
    }
    override fun confirmRetirementAck(original:MyFmUploadOpenAttempt,exactReceiptDigest:String){
        ok(nativeConfirmRetirementAck(id(),exactAttempt(original,false),digest(exactReceiptDigest)))
    }
    override fun observeOpenNotAdmitted(original:MyFmUploadOpenAttempt,exactPayload:ByteArray){
        // Exact returned binder binding bytes already compared before this
        // canonical payload; retained original journal header supplies bytes.
        val binding=checkNotNull(original.originalBindingBytesForCleanup())
        ok(nativeObserveOpenNotAdmitted(id(),exactAttempt(original,false),original.grantToken,binding,exactPayload))
    }
    override fun mayAcknowledgeOpenNotAdmitted(original:MyFmUploadOpenAttempt,proof:MyFmUploadDurableReceipt):Boolean{
        originalProof(original,proof,MyFmUploadJournalKind.OpenNotAdmitted)
        return flag(nativeMayAcknowledgeOpenNotAdmitted(id(),exactAttempt(original,false),proof.sequence,proof.sha256))
    }
    override fun confirmOpenNotAdmittedAck(original:MyFmUploadOpenAttempt,exactReceiptDigest:String){
        ok(nativeConfirmOpenNotAdmittedAck(id(),exactAttempt(original,false),digest(exactReceiptDigest)))
    }
    override fun closeOriginalGate(){stopOriginalAdmission()}
    private fun exactJoinReceipt(raw:String):MyFmUploadNativeJoinReceipt {
        return MyFmUploadWire.ownerJoinReceipt(raw).also{
            check(it.serial==id() && it.serviceInstance==nativeServiceInstance &&
                it.androidGeneration==nativeOwner.providerGeneration && it.accountGeneration==accountGeneration &&
                it.fgsNonce==fgsOwnerNonce)
        }
    }
    override fun joinOriginalOwner():MyFmUploadNativeJoinReceipt{
        check(!joinEntered);joinEntered=true
        return exactJoinReceipt(nativeJoinOriginalOwner(id()))
    }
    override fun originalJoinStatus():MyFmUploadNativeJoinReceipt=exactJoinReceipt(nativeOriginalJoinStatus(id()))
    override fun releaseJoinedOriginal(receipt:MyFmUploadNativeJoinReceipt){
        check(receipt.fullyJoined() && receipt.serial==id() && receipt.serviceInstance==nativeServiceInstance &&
            receipt.androidGeneration==nativeOwner.providerGeneration && receipt.accountGeneration==accountGeneration &&
            receipt.fgsNonce==fgsOwnerNonce)
        check(nativeReleaseJoinedOwner(id(),receipt.originalWire) in setOf("released","absent"))
    }
    private external fun nativeAllocate(account:String,generation:String,accountGeneration:Long,nonce:String,uid:Int,epoch:String):String
    private external fun nativeAllocationStatus(account:String,generation:String,accountGeneration:Long,nonce:String,uid:Int,epoch:String):String
    private external fun nativeEnsure(serial:Long,context:Context):String
    private external fun nativeEnsureStatus(serial:Long):String
    private external fun nativeCancelUnentered(serial:Long):String
    private external fun nativeReviewTargets(serial:Long):String
    private external fun nativeStopAdmission(serial:Long):String
    private external fun nativePrepareReview(serial:Long,draft:String,target:String,profile:String):String
    private external fun nativeFinalizeReview(serial:Long,actual:String):String
    private external fun nativeRegistrationStatus(serial:Long,actual:String):String
    private external fun nativeSubmitObservation(serial:Long,ticket:String,actual:String):String
    private external fun nativeRejectObservation(serial:Long,ticket:String):String
    private external fun nativeObservationStatus(serial:Long,ticket:String):String
    private external fun nativeAcknowledgeObservation(serial:Long,ticket:String,status:String):String
    private external fun nativeWithdrawReview(serial:Long,draft:String,grant:String,root:String,approval:String):String
    private external fun nativeWithdrawalStatus(serial:Long,draft:String,grant:String,root:String,approval:String):String
    private external fun nativeRetirePendingReview(serial:Long,draft:String):String
    private external fun nativeAdmitOpen(serial:Long,attempt:String,actual:String,revision:Long,digest:String):String
    private external fun nativeObserveJoinedOpen(serial:Long,attempt:String,lease:String,after:String):String
    private external fun nativePublishJoinedOpen(serial:Long,attempt:String,revision:Long,digest:String):String
    private external fun nativeAdmitWork(serial:Long,attempt:String,request:Long,sequence:Long,actual:String,revision:Long,digest:String):String
    private external fun nativeObserveJoinedWork(serial:Long,attempt:String,request:Long,sequence:Long,raw:ByteArray,after:String):String
    private external fun nativePublishJoinedWork(serial:Long,attempt:String,request:Long,sequence:Long,revision:Long,digest:String):String
    private external fun nativeRetireSession(serial:Long,attempt:String):String
    private external fun nativeRetireSetup(serial:Long,attempt:String):String
    private external fun nativeObserveRetirement(serial:Long,attempt:String,raw:ByteArray):String
    private external fun nativeMayAcknowledgeRetirement(serial:Long,attempt:String,revision:Long,digest:String):String
    private external fun nativeConfirmRetirementAck(serial:Long,attempt:String,digest:String):String
    private external fun nativeObserveOpenNotAdmitted(serial:Long,attempt:String,grant:String,binding:ByteArray,payload:ByteArray):String
    private external fun nativeMayAcknowledgeOpenNotAdmitted(serial:Long,attempt:String,revision:Long,digest:String):String
    private external fun nativeConfirmOpenNotAdmittedAck(serial:Long,attempt:String,digest:String):String
    private external fun nativeJoinOriginalOwner(serial:Long):String
    private external fun nativeOriginalJoinStatus(serial:Long):String
    private external fun nativeReleaseJoinedOwner(serial:Long,receipt:String):String
    private external fun nativeNext(serial:Long,deadlineMillis:Long):ByteArray
    private external fun nativeSessionSettlementStatus(serial:Long,attempt:String):String
    private external fun nativeAcknowledgeSessionSettlement(serial:Long,receipt:String):String
}
