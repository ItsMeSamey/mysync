package com.smallthingz.centeral

import android.content.Context
import android.os.Looper
import java.util.concurrent.atomic.AtomicBoolean

/** Native typed event from the actual original upload-only route queue.
 * The eventual JNI implementation must use the independently authenticated
 * peer event generation and the retained owner. Never adapt generic events. */
internal sealed interface MyFmUploadHostEvent {
    class Observe internal constructor(val original:MyFmUploadObservationWork):MyFmUploadHostEvent

    class Open internal constructor(val attempt: String, val grant: String,
        bindingBytes: ByteArray) : MyFmUploadHostEvent {
        private val actualBytes = bindingBytes.copyOf()
        val binding = MyFmUploadWire.binding(actualBytes)
        init {
            require(listOf(attempt, grant, binding.rootIdentity).all { localPermissionHex(it, 64) } &&
                setOf(attempt, grant, binding.rootIdentity).size == 3)
        }
        fun originalBinding(): ByteArray = actualBytes.copyOf()
    }
    class Work internal constructor(val attempt: String, val command: MyFmNativeUploadCommand) : MyFmUploadHostEvent {
        init { require(localPermissionHex(attempt, 64)) }
    }
    class Retire internal constructor(val attempt: String) : MyFmUploadHostEvent {
        init { require(localPermissionHex(attempt, 64)) }
    }
    class RetireSetup internal constructor(val attempt:String):MyFmUploadHostEvent {
        init { require(localPermissionHex(attempt,64)) }
    }
}

/** No default or stand-in implementation. Native poll consumes exactly one
 * owned event, waits for change with bounded deadline, no read/generic event
 * fallback. Unknown setup retirement belongs to the original native owner,
 * never another owner or retrying Open. */
internal interface MyFmUploadHostIngress : MyFmUploadNativeOwner {
    fun next(deadlineMillis: Long): MyFmUploadHostEvent?
    /** Native consumes exact retained authenticated work once after actual
     * stable signed platform observations. An empty observation list means
     * no current root authority, never a generic fallback. */
    fun submitObservation(original:MyFmUploadObservationWork,observed:List<MyFmUploadObservedRoot>):MyFmUploadObservationOutcome
    fun rejectObservation(original:MyFmUploadObservationWork):MyFmUploadObservationOutcome
    /** Read-only original status after any uncertain mutation reply. */
    fun observationStatus(original:MyFmUploadObservationWork):MyFmUploadObservationOutcome?
    fun acknowledgeObservation(original:MyFmUploadObservationWork,outcome:MyFmUploadObservationOutcome)

    fun retireSetup(attempt:String):Boolean
    fun sessionSettlementStatus(attempt:String):MyFmUploadSessionSettlement?
    fun acknowledgeSessionSettlement(receipt:MyFmUploadSessionSettlement)
}

/** Service-owned serial worker for the actual typed native queue. Existing FGS
 * lifecycle will retain this pump, not a global generic poll. No new polling
 * thread or capability registration is started by this source. */
internal class MyFmUploadHostPump(
    private val app: Context,
    private val owner: MyFmUploadHostSession.Capture,
    private val native: MyFmUploadHostIngress,
) {
    private class Original(val event: MyFmUploadHostEvent.Open) {
        var attempt: MyFmUploadOpenAttempt? = null
        var endpoint: MyFmUploadEndpoint? = null
        var journal: MyFmUploadHostJournal? = null
        var transport: MyFmUploadOriginalTransport? = null
        var live = false
        var stopped = false
        var localHandlesClosed=false
    }
    private val originals = LinkedHashMap<String, Original>()
    private class OriginalObservation(val work:MyFmUploadObservationWork){
        var submitEntered=false
        var rejectEntered=false
        var terminal:MyFmUploadObservationOutcome?=null
        var terminalAckEntered=false
        var reconciliationRejectEntered=false
    }
    private val observations=LinkedHashMap<String,OriginalObservation>()

    private val admission = AtomicBoolean(true)

    internal fun belongsTo(epoch: MyFmUploadAccountFence.Epoch, packageEpoch: Any,
        nativeOwner: LocalProviderOwner): Boolean =
        owner.epoch === epoch && owner.packageEpoch === packageEpoch && owner.nativeOwner == nativeOwner

    private fun requireWorker() = check(Looper.myLooper() != Looper.getMainLooper())
    private fun requireCurrent() {
        requireWorker()
        check(admission.get())
        owner.session.requireOwner(owner)
    }

    /** Call from actual service serial worker only. Bounded native wait, no
     * busy-loop or callback from a caller. One effect per consumed event. */
    @Synchronized fun step(deadlineMillis: Long): Boolean {
        requireCurrent()
        require(deadlineMillis in 1..1000)
        val event = native.next(deadlineMillis) ?: return false
        try{
            when (event) {
                is MyFmUploadHostEvent.Observe -> observe(event.original)
                is MyFmUploadHostEvent.Open -> open(event)
                is MyFmUploadHostEvent.Work -> work(event)
                is MyFmUploadHostEvent.Retire -> retire(checkNotNull(originals[event.attempt]))
                is MyFmUploadHostEvent.RetireSetup -> retireNeverDispatched(event.attempt)
            }
        }catch(scoped:MyFmUploadScopedOutcome){
            // Only explicit stable-original signed broker refusal or missing
            // response, and only while the actual FGS owner remains current.
            // Other errors (including malformed bytes) fail closed globally.
            requireCurrent()
            val attempt=when(event){
                is MyFmUploadHostEvent.Open->event.attempt
                is MyFmUploadHostEvent.Work->event.attempt
                is MyFmUploadHostEvent.Retire->event.attempt
                else->throw scoped
            }
            val original=checkNotNull(originals[attempt])
            stop(original)
            try{
                if(event is MyFmUploadHostEvent.Retire){
                    // A cleanup call already entered on this exact native
                    // retired original. Observe status only, don't re-ACK.
                    check(original.transport?.hasExactNativeRetirement()==true)
                    native.sessionSettlementStatus(attempt)?.let{settleOriginal(original,it)}
                }else retire(original,requireDispatchedProof=true)
            }catch(_:MyFmUploadScopedOutcome){
                requireCurrent()
                check(original.transport?.hasExactNativeRetirement()==true)
                // Actual native retirement retained; broker result remains
                // exact original debt. Continue unrelated native queue.
            }
        }
        // True means one actual event was handled, not that its peer effect
        // succeeded. A denied offer or unresolved original must not stop
        // draining unrelated original native events or become a busy retry.
        return true
    }

    private fun settleObservation(original:OriginalObservation,outcome:MyFmUploadObservationOutcome?):Boolean {
        if(outcome==null && original.terminalAckEntered && original.terminal!=null){
            // Exact terminal result was already retained; native slot absence
            // after internal ACK only reconciles local memory, not remote success.
            check(observations.remove(original.work.ticket)===original)
            return original.terminal==MyFmUploadObservationOutcome.Committed
        }
        if(outcome==null || outcome==MyFmUploadObservationOutcome.Unresolved)return false
        check(original.terminal==null || original.terminal==outcome)
        original.terminal=outcome
        original.terminalAckEntered=true
        // Exact native terminal slot acknowledgement only, never remote effect.
        native.acknowledgeObservation(original.work,outcome)
        check(observations.remove(original.work.ticket)===original)
        return outcome==MyFmUploadObservationOutcome.Committed
    }

    private fun cleanupObservation(original:OriginalObservation,repeatedNativeDelivery:Boolean=false):Boolean {
        val outcome=if(original.submitEntered || original.rejectEntered){
            val status=native.observationStatus(original.work)
            if(status==null && repeatedNativeDelivery && original.terminal==null){
                // Actual same pending native work was re-delivered. None
                // alone is never evidence of no mutation. This one cleanup
                // asks native to reject ONLY its exact still-unentered slot
                // (native refuses any existing outcome/consumed ticket).
                check(!original.reconciliationRejectEntered)
                original.reconciliationRejectEntered=true
                native.rejectObservation(original.work)
            }else{
                if(repeatedNativeDelivery && status==MyFmUploadObservationOutcome.Unresolved)
                    error("Original observation made no progress")
                status
            }
        }else{
            original.rejectEntered=true
            native.rejectObservation(original.work)
        }
        return settleObservation(original,outcome)
    }

    private fun observe(work:MyFmUploadObservationWork):Boolean {
        observations[work.ticket]?.let { existing->
            check(existing.work.same(work))
            // Native retained slot may repeat delivery after a lost JNI
            // response. Never repeat an already received mutation.
            return cleanupObservation(existing,repeatedNativeDelivery=true)
        }
        check(observations.size<64)
        val original=OriginalObservation(work).also{observations[work.ticket]=it}
        try{
            requireCurrent()
            val observed=ArrayList<MyFmUploadObservedRoot>()
            try{
                if(work.roots.isNotEmpty())MyFmUploadEndpoint.acquire(app,owner).use { endpoint->
                    if(endpoint.supportsReviewedUpload()){
                        work.roots.forEach { expected->
                            try{
                                val actual=endpoint.reviewedGrantFacts(expected.grant)
                                if(actual.approval==expected.approval && actual.rootIdentity==expected.rootIdentity){
                                    observed.add(MyFmUploadObservedRoot(expected,actual,endpoint.identity))
                                }
                            }catch(cancelled:java.util.concurrent.CancellationException){throw cancelled}
                            catch(_:Exception){/* No positive current observation for this original root. */}
                        }
                    }
                    // A later root observation may have failed because the
                    // original provider was replaced. Do not send earlier
                    // positive observations from an invalidated installation.
                    if(verifiedMyFmUploadEndpoint(app)!=endpoint.identity)observed.clear()
                }
            }catch(cancelled:java.util.concurrent.CancellationException){throw cancelled}
            catch(_:Exception){observed.clear()}
            // Exact owner after actual broker observation, before native
            // query reply or admission effect. Native rechecks again.
            requireCurrent()
            original.submitEntered=true
            return settleObservation(original,native.submitObservation(work,observed))
        }catch(failure:Throwable){
            // Actual entered mutation may have lost its return. A native
            // retained outcome (including Unresolved) fences this original;
            // None or corrupt status never justifies continuation/replay.
            if(failure is java.util.concurrent.CancellationException)throw failure
            if(failure is Exception && original.submitEntered){
                requireCurrent()
                val status=native.observationStatus(original.work)
                if(status!=null || (original.terminalAckEntered && original.terminal!=null))
                    return settleObservation(original,status)
            }
            throw failure
        }
    }

    private fun open(event: MyFmUploadHostEvent.Open): Boolean {
        check(event.attempt !in originals && originals.size < 64)
        // Retain native original event before any potentially failing read,
        // journal creation or actual external effect.
        val original = Original(event).also { originals[event.attempt] = it }
        try {
            requireCurrent()
            val endpoint = MyFmUploadEndpoint.acquire(app, owner).also { original.endpoint = it }
            check(endpoint.supportsReviewedUpload())
            // The transport performs one actual fresh signed grant check
            // after the original durable journal proof, immediately before
            // native Open admission. No redundant initial grant lookup.
            requireCurrent()
            val attempt = owner.session.retainAttempt(owner, endpoint.identity, event.binding, event.grant)
                .also { original.attempt = it }
            val journal = MyFmUploadHostJournal.create(app, attempt.journalHeader(event.attempt, event.originalBinding()))
                .also { original.journal = it }
            val transport = MyFmUploadOriginalTransport(attempt, journal, endpoint, native)
                .also { original.transport = it }
            original.live = transport.open()
            if (!original.live) stop(original)
            return original.live
        } catch (failure: Throwable) {
            stop(original)
            // No second open or replacement session. Exact pre-effect state
            // may be unresolved until native observes its original record.
            throw failure
        }
    }

    private fun work(event: MyFmUploadHostEvent.Work): Boolean {
        val original = checkNotNull(originals[event.attempt])
        try {
            requireCurrent()
            check(original.live && !original.stopped)
            val joined = checkNotNull(original.transport).request(event.command)
            if (!joined) stop(original)
            return joined
        } catch (failure: Throwable) {
            stop(original)
            throw failure
        }
    }

    private fun stop(original: Original) {
        original.live = false
        original.stopped = true
        original.attempt?.retireAdmission()
    }

    /** Original retained cleanup only. Setup may fail before a transport is
     * constructed; native separately reconciles exact journal/open state and
     * must never claim no effect from these caller observations alone. */
    private fun settleOriginal(original:Original,receipt:MyFmUploadSessionSettlement):Boolean {
        val event=original.event
        check(receipt.attempt==event.attempt && receipt.session==event.binding.session && receipt.grant==event.grant &&
            receipt.rootIdentity==event.binding.rootIdentity && receipt.nativeWorkersJoined)
        val attempt=original.attempt
        check(if(attempt==null)receipt.lease==null && receipt.ackDigest==null else attempt.exactSettlementMatches(receipt))
        if(!original.localHandlesClosed){
            // Close actual handles, but never unlink the durable original journal.
            original.endpoint?.close()
            original.journal?.close()
            original.localHandlesClosed=true
        }
        // Exact internal native acknowledgement reconciles bounded slot
        // lifetime. The durable marker/ACK receipt survives a lost return.
        native.acknowledgeSessionSettlement(receipt)
        attempt?.let{owner.session.releaseSettledAttempt(it,receipt)}
        check(originals.remove(event.attempt)===original)
        return true
    }
    private fun retireNeverDispatched(attempt:String) {
        val local=originals[attempt]
        local?.let(::stop)
        val receipt=native.sessionSettlementStatus(attempt) ?: run {
            check(native.retireSetup(attempt))
            checkNotNull(native.sessionSettlementStatus(attempt))
        }
        check(receipt.attempt==attempt && receipt.lease==null && receipt.ackDigest==null && receipt.nativeWorkersJoined)
        if(local!=null)settleOriginal(local,receipt)
        else native.acknowledgeSessionSettlement(receipt)
    }
    private fun retire(original: Original,requireDispatchedProof:Boolean=false):Boolean {
        stop(original)
        val attempt=original.event.attempt
        native.sessionSettlementStatus(attempt)?.let{return settleOriginal(original,it)}
        if(native.retireSetup(attempt)){
            return settleOriginal(original,checkNotNull(native.sessionSettlementStatus(attempt)))
        }
        // Native confirms actual dispatch; a null local transport is unresolved,
        // never authority to reconstruct an external anchor. Once exact external
        // ACK entered, query only native status after uncertain return.
        val transport=original.transport ?:run{check(!requireDispatchedProof);return false}
        if(original.attempt?.ackWasEntered()!=true)transport.observeRetirement()
        if(requireDispatchedProof)check(transport.hasExactNativeRetirement())
        val receipt=native.sessionSettlementStatus(attempt) ?:return false
        return settleOriginal(original,receipt)
    }

    @Synchronized internal fun allOriginalsSettled():Boolean=
        !admission.get() && originals.isEmpty() && observations.isEmpty()

    /** Synchronous lifecycle fence: never waits on a Binder call or executor.
     * The existing serial worker joins/retireOriginals after in-flight work. */
    fun stopAdmission() {
        admission.set(false)
    }

    @Synchronized fun retireOriginals() {
        requireWorker()
        check(!admission.get())
        var unresolved = false
        observations.values.toList().forEach {
            try { if(!cleanupObservation(it) && observations.containsKey(it.work.ticket))unresolved=true }
            catch(cancelled:java.util.concurrent.CancellationException){throw cancelled}
            catch(_:Exception){unresolved=true}
        }
        originals.values.toList().forEach {
            try { if(!retire(it))unresolved=true }
            catch (cancelled: java.util.concurrent.CancellationException) { throw cancelled }
            catch (_: Exception) { unresolved = true }
        }
        check(!unresolved) { "Original folder upload cleanup remains unresolved" }
    }
}
