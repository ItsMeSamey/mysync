package com.smallthingz.centeral

import android.os.Binder
import android.os.IBinder
import android.os.Looper
import java.security.SecureRandom
import java.util.concurrent.atomic.AtomicBoolean

/** Local FGS account fence. Every account transition has a fresh identity,
 * including A→B→A with the same visible account ID. Native provider generation
 * must additionally match at every external call. */
internal class MyFmUploadAccountFence {
    internal class Epoch internal constructor(val account: String, val accountGeneration: Long)
    private var current: Epoch? = null
    private var retired = false

    @Synchronized fun accountChanged(account: String?, generation: Long): Boolean {
        if (retired) return false
        val before = current
        val valid = account?.takeIf { localPermissionHex(it, 64) && generation > 0 }
        if (before?.account == valid && before?.accountGeneration == generation) return false
        current = valid?.let { Epoch(it, generation) }
        return true
    }

    @Synchronized fun capture(): Epoch? = current.takeUnless { retired }
    @Synchronized fun matches(epoch: Epoch): Boolean = !retired && current === epoch

    @Synchronized fun retire() { retired = true; current = null }
}

/** Retain an exact original attempt before a mutating Binder open, including the
 * owner anchor used for cleanup-only abandon if the open reply is lost. This
 * object supplies no native review or right to open a Store by itself. */
internal class MyFmUploadOpenAttempt internal constructor(
    val owner: MyFmUploadHostSession,
    val epoch: MyFmUploadAccountFence.Epoch,
    val packageEpoch: Any,
    val nativeOwner: LocalProviderOwner,
    val endpoint: MyFmUploadEndpointIdentity,
    val binding: MyFmUploadBinding,
    val grantToken: String,
) {
    val anchor: IBinder = Binder()
    fun journalHeader(originalAttempt: String, exactBindingBytes: ByteArray): MyFmUploadJournalHeader =
        MyFmUploadJournalHeader(originalAttempt, grantToken, binding, exactBindingBytes,
            nativeOwner, epoch.accountGeneration, owner.ownerNonce, endpoint)
    val admission = AtomicBoolean(true)
    private var lease: String? = null
    private var attempted = false
    private var originalAttempt: String? = null
    private var originalBindingBytes:ByteArray?=null
    private var lastRequest = 0L
    private var lastSequence = 0L
    private var pendingWork: RetainedMyFmWork? = null

    /** Called immediately before exactly one real transport open. An uncertain
     * reply never permits a second call or a successor token. */
    @Synchronized fun beginOpen(journal: MyFmUploadHostJournal, proof: MyFmUploadDurableReceipt) {
        owner.requireOwner(MyFmUploadHostSession.Capture(owner, epoch, packageEpoch, nativeOwner))
        check(admission.get() && !attempted)
        journal.requireLatest(proof, MyFmUploadJournalKind.OpenPending)
        val header = journal.header
        check(header.grant == grantToken && header.binding == binding && header.androidOwner == nativeOwner &&
            header.accountGeneration == epoch.accountGeneration && header.fgsOwnerNonce == owner.ownerNonce &&
            header.endpoint == endpoint)
        originalAttempt = header.attempt
        originalBindingBytes=header.originalBindingForTransport()
        attempted = true
    }

    /** Retain the original reply even if admission changed concurrently.
     * Only exact cleanup may use a receipt after retirement. */
    @Synchronized fun retainOpenReply(value: String) {
        check(attempted && lease == null && localPermissionHex(value, 64))
        lease = value
    }

    @Synchronized internal fun reserveOriginalWork(command: MyFmNativeUploadCommand,
        journal: MyFmUploadHostJournal, proof: MyFmUploadDurableReceipt): RetainedMyFmWork {
        owner.requireOwner(MyFmUploadHostSession.Capture(owner, epoch, packageEpoch, nativeOwner))
        check(admission.get() && attempted && lease != null && pendingWork == null)
        check(command.requestId > lastRequest && command.sequence == lastSequence + 1)
        journal.requireLatest(proof, MyFmUploadJournalKind.WorkPending)
        check(journal.header.attempt == originalAttempt && journal.header.binding == binding)
        return RetainedMyFmWork(command).also { pendingWork = it }
    }

    @Synchronized internal fun retainOriginalReply(work: RetainedMyFmWork, raw: ByteArray) {
        check(pendingWork === work)
        work.retain(raw)
    }

    @Synchronized internal fun finishOriginalWork(work: RetainedMyFmWork) {
        check(pendingWork === work && work.hasReply())
        lastRequest = work.command.requestId
        lastSequence = work.command.sequence
        pendingWork = null
    }

    @Synchronized internal fun originalWorkForCleanup(): RetainedMyFmWork? = pendingWork

    private var acknowledgementEntered=false
    private var observedAckDigest:String?=null
    // Retained on exact original, not a transient transport or new FGS.
    @Synchronized internal fun ackWasEntered():Boolean=acknowledgementEntered
    @Synchronized internal fun reserveOriginalAck():Boolean {
        check(!admission.get())
        if(acknowledgementEntered)return false
        acknowledgementEntered=true
        return true
    }
    @Synchronized internal fun retainObservedAck(digest:String) {
        check(acknowledgementEntered && observedAckDigest==null && localPermissionHex(digest,64))
        observedAckDigest=digest
    }
    @Synchronized internal fun exactSettlementMatches(receipt:MyFmUploadSessionSettlement):Boolean {
        val knownAttempt=originalAttempt
        return !admission.get() && receipt.nativeWorkersJoined && receipt.session==binding.session &&
            receipt.grant==grantToken && receipt.rootIdentity==binding.rootIdentity &&
            (knownAttempt==null || knownAttempt==receipt.attempt) && receipt.lease==lease &&
            receipt.ackDigest==observedAckDigest &&
            ((receipt.ackDigest!=null && acknowledgementEntered) ||
                (receipt.ackDigest==null && !acknowledgementEntered && lease==null))
    }
    @Synchronized internal fun originalBindingBytesForCleanup():ByteArray?=originalBindingBytes?.copyOf()
    @Synchronized fun originalLeaseForCleanup(): String? = lease
    @Synchronized fun openWasAttempted(): Boolean = attempted
    @Synchronized fun originalAttemptForCleanup(): String? = originalAttempt
    internal fun requireLiveOwner() {
        owner.requireOwner(MyFmUploadHostSession.Capture(owner, epoch, packageEpoch, nativeOwner))
        check(admission.get())
    }
    fun retireAdmission() { admission.set(false) }
}

/** The Android owner is separate from the existing generic native folder and
 * SAF root runtime. It does not receive callers or inspect arbitrary root
 * paths. The future native reviewed-route attachment must retain this session
 * and exact attempt; no mutating provider calls are exposed here yet. */
internal class MyFmUploadHostSession internal constructor(
    private val readOriginalNativeOwner: () -> LocalProviderOwner?,
    private val onRetirement: (MyFmUploadHostSession) -> Unit,
    private val onNativeRetirement: (MyFmUploadHostSession) -> Unit,
) : AutoCloseable {
    private val fence = MyFmUploadAccountFence()
    // Process-owned identity, never reconstructed on restart. Durable cleanup
    // uses the original persisted nonce and MyFM owner-death proof instead.
    internal val ownerNonce: String = ByteArray(32).also(SecureRandom()::nextBytes).joinToString("") {
        (it.toInt() and 255).toString(16).padStart(2, '0')
    }
    private val attempts = LinkedHashMap<Pair<String, String>, MyFmUploadOpenAttempt>()
    private val closed = AtomicBoolean(false)
    private var packageEpoch: Any = Any()
    /** One exact combined worker-created native actor, not independently
     * attachable review/pump or a caller-supplied replacement. */
    private class NativeOwners(val capture:Capture,val native:MyFmUploadNativeFgsOwner,
        val reviews:MyFmUploadRootReviewController,val pump:MyFmUploadHostPump){
        val cleanupEntered=AtomicBoolean(false)
        val joinEntered=AtomicBoolean(false)
    }
    private var currentNativeOwners:NativeOwners?=null
    private val retiredNativeOwners=LinkedHashSet<NativeOwners>()
    private val nativeRetirementPending=AtomicBoolean(false)
    private fun dispatchNativeRetirement(){
        // No session lock held when delegating actual worker cleanup.
        if(nativeRetirementPending.compareAndSet(true,false)) onNativeRetirement(this)
    }


    private fun retireNativeOwnersLocked() {
        val original=currentNativeOwners ?:return
        original.reviews.stopAdmission()
        original.pump.stopAdmission()
        // Actual native scalar stop on the same original handle; ordinary
        // original gate join/cleanup runs separately on retained worker.
        retiredNativeOwners.add(original)
        currentNativeOwners=null
        nativeRetirementPending.set(true)
        original.native.stopHandle.requestStop()
    }

    /** Actual factory has retained original native actor before entering.
     * A failed local attachment must be retired by that original factory;
     * never acquire a replacement or transfer old stop handle.
     */
    internal fun installNativeOwners(capture:Capture,context:android.content.Context,
        native:MyFmUploadNativeFgsOwner){
        requireOwner(capture)
        val app=context.applicationContext
        check(!app.isDeviceProtectedStorage &&
            app.getSystemService(android.os.UserManager::class.java)?.isUserUnlocked==true &&
            native.nativeOwner==capture.nativeOwner && native.accountGeneration==capture.epoch.accountGeneration &&
            native.fgsOwnerNonce==ownerNonce && verifiedMyFmUploadEndpoint(app)==native.endpoint)
        requireOwner(capture)
        synchronized(attempts){
            check(!closed.get() && fence.matches(capture.epoch) && packageEpoch===capture.packageEpoch &&
                currentNativeOwners==null && retiredNativeOwners.size<16)
            val reviews=MyFmUploadRootReviewController(app,this,capture,native)
            val pump=MyFmUploadHostPump(app,capture,native)
            currentNativeOwners=NativeOwners(capture,native,reviews,pump)
        }
    }

    internal fun rootReviewsForCurrentOwner():MyFmUploadRootReviewController?=
        synchronized(attempts){currentNativeOwners?.reviews.takeUnless{closed.get()}}
    internal fun hostPumpForCurrentOwner():MyFmUploadHostPump?=
        synchronized(attempts){currentNativeOwners?.pump.takeUnless{closed.get()}}
    internal fun retainedRootReviewsForCleanup():List<MyFmUploadRootReviewController> =
        synchronized(attempts){retiredNativeOwners.map{it.reviews}}
    internal fun retainedHostPumpsForCleanup():List<MyFmUploadHostPump> =
        synchronized(attempts){retiredNativeOwners.map{it.pump}}

    /** Actual retained original worker closure; UI never invokes this.
     * Snapshot owners outside lock, join exact native gate then original
     * review/broker work and actual native owner separately. A returned call
     * is not proof to remove any durable outstanding receipt/debt.
     */
    internal fun settleRetiredNativeOwners(){
        check(Looper.myLooper()!=Looper.getMainLooper())
        val owners=synchronized(attempts){retiredNativeOwners.toList()}
        var unresolved=false
        fun settle(operation:()->Unit):Boolean{
            return try{operation();true}
            catch(cancelled:java.util.concurrent.CancellationException){throw cancelled}
            catch(_:Exception){unresolved=true;false}
        }
        owners.forEach { original ->
            if(original.cleanupEntered.compareAndSet(false,true)){
                // Short local/scalar fence was already closed synchronously.
                // Only this original worker enters native stop/retire once.
                settle(original.native::closeOriginalGate)
                settle(original.reviews::settleOriginals)
            }
            // Exact old pump cleanup/status only; original external ACK fence
            // prevents another close/abandon acknowledgement on loss.
            val localSettled=settle(original.pump::retireOriginals)
            val receipt=try{
                if(original.joinEntered.compareAndSet(false,true))original.native.joinOriginalOwner()
                else original.native.originalJoinStatus()
            }catch(cancelled:java.util.concurrent.CancellationException){throw cancelled}
            catch(_:Exception){null}
            if(receipt==null || !receipt.fullyJoined() || !localSettled || !original.pump.allOriginalsSettled()){
                unresolved=true
            }else if(settle{original.native.releaseJoinedOriginal(receipt)}){
                // Native exact original actual status is terminal; no longer
                // retain bounded memory slots. Durable debt/journal unchanged.
                original.reviews.releaseAfterNativeJoin(receipt)
                synchronized(attempts){check(retiredNativeOwners.remove(original))}
            }
        }
        check(!unresolved){"Original native folder owner cleanup remains unresolved"}
    }
    internal fun retireExactPump(pump:MyFmUploadHostPump) {
        try{synchronized(attempts){
            if(currentNativeOwners?.pump===pump)retireNativeOwnersLocked()
        }}finally{dispatchNativeRetirement()}
    }

    internal fun hasRetainedNativeOwners():Boolean=synchronized(attempts){
        currentNativeOwners!=null || retiredNativeOwners.isNotEmpty() || attempts.isNotEmpty()
    }

    class Capture internal constructor(
        val session: MyFmUploadHostSession,
        val epoch: MyFmUploadAccountFence.Epoch,
        val packageEpoch: Any,
        val nativeOwner: LocalProviderOwner,
    )

    /** The real FGS account observer calls this synchronously on every state
     * transition, including locked, bootstrap error and account operations.
     * Closing admission never waits on Binder or an I/O worker. */
    fun accountChanged(account:String?,generation:Long) {
        try{
            synchronized(attempts){
                if(fence.accountChanged(account,generation)){
                    attempts.values.forEach{it.retireAdmission()}
                    retireNativeOwnersLocked()
                }
            }
        }finally{dispatchNativeRetirement()}
    }

    /** Actual package add/remove/replace/change/data-clear retires the exact
     * original owner even if Android keeps the same UID and public signer. */
    fun packageChanged(){
        try{
            synchronized(attempts){
                if(!closed.get()){
                    packageEpoch=Any()
                    attempts.values.forEach{it.retireAdmission()}
                    retireNativeOwnersLocked()
                }
            }
        }finally{dispatchNativeRetirement()}
    }

    fun capture(): Capture? {
        try{
        check(Looper.myLooper() != Looper.getMainLooper())
        val (epoch, observedPackageEpoch) = synchronized(attempts) {
            (fence.capture() ?: return null) to packageEpoch
        }
        val nativeOwner = readOriginalNativeOwner() ?: return null
        if (nativeOwner.accountId != epoch.account || !fence.matches(epoch) || closed.get()) return null
        synchronized(attempts) {
            if (!fence.matches(epoch) || closed.get() || packageEpoch !== observedPackageEpoch) return null
            attempts.values.filter { it.epoch !== epoch || it.packageEpoch !== observedPackageEpoch || it.nativeOwner != nativeOwner }
                .forEach { it.retireAdmission() }
            currentNativeOwners?.let { original ->
                if(original.capture.epoch!==epoch || original.capture.packageEpoch!==observedPackageEpoch ||
                    original.capture.nativeOwner!=nativeOwner) retireNativeOwnersLocked()
            }
        }
        return Capture(this, epoch, observedPackageEpoch, nativeOwner)
        }finally{dispatchNativeRetirement()}
    }

    fun requireOwner(capture: Capture) {
        try{
        check(Looper.myLooper() != Looper.getMainLooper())
        check(capture.session === this)
        fun localCurrent() = synchronized(attempts) {
            !closed.get() && fence.matches(capture.epoch) && packageEpoch === capture.packageEpoch
        }
        val current = localCurrent() && readOriginalNativeOwner() == capture.nativeOwner && localCurrent()
        if (!current) synchronized(attempts) {
            attempts.values.filter { it.epoch === capture.epoch && it.packageEpoch === capture.packageEpoch &&
                it.nativeOwner == capture.nativeOwner }
                .forEach { it.retireAdmission() }
            currentNativeOwners?.let {
                if(it.capture.epoch===capture.epoch && it.capture.packageEpoch===capture.packageEpoch &&
                    it.capture.nativeOwner==capture.nativeOwner) retireNativeOwnersLocked()
            }
        }
        check(current)
        }finally{dispatchNativeRetirement()}
    }

    /** Retains only a candidate already matched by the actual native reviewed
     * controller; this method is not an authorization or external Binder entry.
     * Keep original attempts even on uncertain open/close; caller cannot obtain
     * another anchor for the same provider/session until native settlement. */
    fun retainAttempt(capture: Capture, endpoint: MyFmUploadEndpointIdentity,
        binding: MyFmUploadBinding, grantToken: String): MyFmUploadOpenAttempt {
        requireOwner(capture)
        require(binding.approval.account == capture.nativeOwner.accountId &&
            localPermissionHex(grantToken, 64) && binding.rootIdentity != grantToken)
        val key = binding.provider to binding.session
        synchronized(attempts) {
            check(!closed.get() && fence.matches(capture.epoch) && packageEpoch === capture.packageEpoch &&
                key !in attempts && attempts.size < 64)
            return MyFmUploadOpenAttempt(this, capture.epoch, capture.packageEpoch, capture.nativeOwner, endpoint, binding, grantToken)
                .also { attempts[key] = it }
        }
    }

    /** Original cleanup records remain owned even after FGS/account retirement.
     * No removal method is exposed before the exact native + MyFM joined
     * settlement receipt contract is finalized. */
    /** Drop only the exact in-memory original after native and external
     * settlement; the app-private journal and durable native marker remain. */
    internal fun releaseSettledAttempt(original:MyFmUploadOpenAttempt,receipt:MyFmUploadSessionSettlement) {
        check(Looper.myLooper()!=Looper.getMainLooper() && original.owner===this && original.exactSettlementMatches(receipt))
        val key=original.binding.provider to original.binding.session
        synchronized(attempts){
            check(attempts[key]===original)
            attempts.remove(key)
        }
    }

    fun retainedAttemptsForCleanup(): List<MyFmUploadOpenAttempt> = synchronized(attempts) { attempts.values.toList() }

    override fun close() {
        if (!closed.compareAndSet(false, true)) return
        try{
            synchronized(attempts){
                fence.retire()
                attempts.values.forEach{it.retireAdmission()}
                retireNativeOwnersLocked()
            }
        }finally{
            dispatchNativeRetirement()
            onRetirement(this)
        }
    }
}
