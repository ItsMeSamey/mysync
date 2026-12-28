package com.smallthingz.centeral

import android.content.Context
import android.os.Looper
import java.security.SecureRandom
import java.util.concurrent.atomic.AtomicBoolean

/** Actual native reviewed upload-only policy owns each opaque slot. These DTOs
 * convey observations, not authority: all native methods must revalidate the
 * original FGS owner and actual native reservation. No generic invoke path. */
/** Exact read-only original registration fact. One dedicated signed reader,
 * no alternate endpoint/credential read on malformed, denied or unknown. */
internal fun exactOriginalRegistrationStatus(
    expected:MyFmUploadGrantFacts,readOriginal:()->MyFmUploadGrantFacts,
):MyFmUploadGrantFacts=readOriginal().also{check(it==expected)}

internal interface MyFmUploadRootReviewNative {
    fun reviewTargets(owner: MyFmUploadHostSession.Capture): List<MyFmUploadReviewTargetFacts>
    // Caller must retain the original attempt before entering: native durably
    // records this attempt and may leave cleanup debt on unknown delivery.
    fun prepare(owner: MyFmUploadHostSession.Capture, attempt: String,
        target: MyFmUploadReviewTargetFacts, profile: MyFmUploadProfile): MyFmUploadApproval
    // Native separately retains genuine reviewed MyFM broker grant observation
    // before effect. The local signed endpoint and exact returned immutable
    // facts are only platform observations: this call may not assert approval
    // without the dedicated native typed gate and its durable owner.
    fun finalizeOriginal(owner: MyFmUploadHostSession.Capture, attempt: String,
        original: MyFmUploadApproval, grant: String, facts: MyFmUploadGrantFacts,
        endpoint: MyFmUploadEndpointIdentity): MyFmUploadRegistrationReceipt
    // Read-only query of exact original native durable publication receipt.
    // Unknown remains debt; never rerun finalize, prepare or create a grant.
    fun observeOriginal(owner: MyFmUploadHostSession.Capture, attempt: String,
        original:MyFmUploadApproval,grant:String,facts:MyFmUploadGrantFacts,
        endpoint:MyFmUploadEndpointIdentity): MyFmUploadRegistrationReceipt?
    // Cleanup-only exact original published/pending registration withdrawal.
    // These methods must use the retained original native owner/debt, never
    // derive authority from a replacement provider or caller boolean.
    fun withdrawOriginal(owner:MyFmUploadHostSession.Capture,draft:String,
        grant:String,rootIdentity:String,approval:MyFmUploadApproval):MyFmUploadWithdrawalReceipt
    fun withdrawalStatus(owner:MyFmUploadHostSession.Capture,draft:String,
        grant:String,rootIdentity:String,approval:MyFmUploadApproval):MyFmUploadWithdrawalReceipt?
    // Exact original retirement, including unknown preparation/publication.
    // It never calls prepare, reissues a grant or resumes a data operation.
    fun retire(owner: MyFmUploadHostSession.Capture, attempt: String)
}

internal class MyFmUploadRegistrationReceipt(
    val draft: String, val grant: String, val rootIdentity: String,
    val approval: MyFmUploadApproval, val published: Boolean,
) {
    init {
        require(listOf(draft, grant, rootIdentity).all { localPermissionHex(it, 64) } &&
            setOf(draft, grant, rootIdentity).size == 3)
    }
    override fun equals(other: Any?): Boolean = other is MyFmUploadRegistrationReceipt &&
        draft == other.draft && grant == other.grant && rootIdentity == other.rootIdentity &&
        approval == other.approval && published == other.published
    override fun hashCode(): Int = listOf(draft, grant, rootIdentity, approval, published).hashCode()
    // Never include original draft, grant, root or approval in diagnostics.
    override fun toString(): String = "Original folder registration receipt"
}

internal class MyFmUploadWithdrawalReceipt(
    val draft:String,val grant:String,val rootIdentity:String,val approval:MyFmUploadApproval,
    val offerWithdrawn:Boolean,val nativeAdmissionStopped:Boolean,val nativeSessionsJoined:Boolean,
) {
    init {
        require(listOf(draft,grant,rootIdentity).all{localPermissionHex(it,64)} &&
            setOf(draft,grant,rootIdentity).size==3)
        require(!nativeSessionsJoined || nativeAdmissionStopped)
    }
    internal fun sameOriginal(other:MyFmUploadWithdrawalReceipt):Boolean =
        draft==other.draft && grant==other.grant && rootIdentity==other.rootIdentity && approval==other.approval
    internal fun currentOrLater(other:MyFmUploadWithdrawalReceipt):Boolean =
        sameOriginal(other) && (!other.offerWithdrawn || offerWithdrawn) &&
            (!other.nativeAdmissionStopped || nativeAdmissionStopped) &&
            (!other.nativeSessionsJoined || nativeSessionsJoined)
    override fun equals(other:Any?):Boolean=other is MyFmUploadWithdrawalReceipt && sameOriginal(other) &&
        offerWithdrawn==other.offerWithdrawn && nativeAdmissionStopped==other.nativeAdmissionStopped &&
        nativeSessionsJoined==other.nativeSessionsJoined
    override fun hashCode():Int=listOf(draft,grant,rootIdentity,approval,offerWithdrawn,
        nativeAdmissionStopped,nativeSessionsJoined).hashCode()
    override fun toString():String="Original folder withdrawal receipt"
}

internal class MyFmUploadReviewTargetFacts(
    val account: String, val device: String, val label: String, internal val reviewToken: String,
) {
    init {
        require(localPermissionHex(account, 64) && localPermissionHex(device, 64) && localPermissionHex(reviewToken, 64))
        require(label.isNotBlank() && label.encodeToByteArray().size <= 255 && label.none(Char::isISOControl))
    }
}

/** One original FGS-bound review controller. The future signature-protected
 * Activity owns its user choice and calls confirmTarget from its worker only
 * after an explicit local review. No provider or Activity is registered here.
 * Neither this Kotlin object nor caller-supplied DTOs creates a native grant. */
internal class MyFmUploadRootReviewController(
    private val context: Context,
    private val originalSession: MyFmUploadHostSession,
    private val originalOwner: MyFmUploadHostSession.Capture,
    private val native: MyFmUploadRootReviewNative,
) {
    private val drafts = LinkedHashMap<String, Draft>()
    private val selectionSets = LinkedHashSet<Selection>()
    private val closed = AtomicBoolean(false)

    internal class Target internal constructor(val facts: MyFmUploadReviewTargetFacts)
    internal class Selection internal constructor(
        internal val owner: MyFmUploadHostSession.Capture,
        internal val endpoint: MyFmUploadEndpointIdentity,
        val targets: List<Target>,
    )
    internal class Prepared internal constructor(val attempt: String, val approval: MyFmUploadApproval)
    private enum class Phase { Preparing, Prepared, Finalizing, Published, Retiring }
    private class Draft(
        val selection: Selection, val attempt: String, val selected: Target, val profile: MyFmUploadProfile,
    ) {
        var phase = Phase.Preparing
        var retirementEntered=false
        var prepared: Prepared? = null
        // Retain actual returned grant witness independently of whether native
        // final publication is acknowledged. Cleanup never substitutes it.
        var observedGrant: Pair<String, MyFmUploadGrantFacts>? = null
        var publication: MyFmUploadRegistrationReceipt? = null
        var withdrawalEntered=false
        var withdrawal:MyFmUploadWithdrawalReceipt?=null
    }

    internal fun belongsTo(epoch: MyFmUploadAccountFence.Epoch, packageEpoch: Any,
        nativeOwner: LocalProviderOwner): Boolean =
        originalOwner.epoch === epoch && originalOwner.packageEpoch === packageEpoch &&
            originalOwner.nativeOwner == nativeOwner

    private fun worker() = check(Looper.myLooper() != Looper.getMainLooper())
    private fun requireCurrent(owner: MyFmUploadHostSession.Capture, endpoint: MyFmUploadEndpointIdentity) {
        worker()
        check(!closed.get() && owner.session === originalSession &&
            belongsTo(owner.epoch, owner.packageEpoch, owner.nativeOwner))
        originalSession.requireOwner(owner)
        check(verifiedMyFmUploadEndpoint(context) == endpoint)
        originalSession.requireOwner(owner)
    }

    /** Activity may render only these genuine native target observations.
     * Caller-supplied peer IDs, app names, resource IDs or profiles never create
     * a permission; native validates the exact current selected peer again. */
    @Synchronized fun targets(originalCaller: MyFmUploadEndpointIdentity): Selection {
        worker()
        check(!closed.get() && selectionSets.size < 16 && drafts.size < 16)
        val owner = originalOwner
        val endpoint = checkNotNull(verifiedMyFmUploadEndpoint(context))
        check(endpoint == originalCaller)
        requireCurrent(owner, endpoint)
        val actual = native.reviewTargets(owner)
        require(actual.size <= 256 && actual.all { it.account == owner.nativeOwner.accountId } &&
            actual.map { it.device }.distinct().size == actual.size &&
            actual.map { it.reviewToken }.distinct().size == actual.size)
        requireCurrent(owner, endpoint)
        return Selection(owner, endpoint, actual.map(::Target)).also { selectionSets.add(it) }
    }

    // No native draft exists before explicit confirmation; this release is
    // only an unentered local UI selection, never cleanup of a native owner.
    @Synchronized fun cancelSelection(selection: Selection) {
        worker()
        check(selectionSets.remove(selection))
    }

    /** Only the retained original Activity selection can be confirmed once.
     * It is not exposed as a provider method or implicit approval on launch. */
    @Synchronized fun confirmTarget(selection: Selection, target: Target,
        profile: MyFmUploadProfile, retainOriginal: (String) -> Unit = {}): Prepared {
        worker()
        requireCurrent(selection.owner, selection.endpoint)
        check(drafts.size < 16 && selection in selectionSets && selection.targets.any { it === target })
        check(selectionSets.remove(selection))
        val attempt = ByteArray(32).also(SecureRandom()::nextBytes).joinToString("") {
            (it.toInt() and 255).toString(16).padStart(2, '0')
        }
        check(attempt !in drafts)
        val draft = Draft(selection, attempt, target, profile)
        drafts[attempt] = draft
        try {
            // Process review worker retains the exact original correlation
            // before native entry, including unknown/lost prepare reply.
            retainOriginal(attempt)
            val actual = native.prepare(selection.owner, attempt, target.facts, profile)
            requireCurrent(selection.owner, selection.endpoint)
            check(actual.account == selection.owner.nativeOwner.accountId &&
                actual.peerAccount == actual.account && actual.peerDevice == target.facts.device &&
                actual.device != actual.peerDevice && actual.profile == profile)
            return Prepared(attempt, actual).also {
                draft.prepared = it
                draft.phase = Phase.Prepared
            }
        } catch (failure: Throwable) {
            draft.phase = Phase.Retiring
            throw failure
        }
    }

    /** Worker-side delivery review immediately before the Activity result.
     * Only exact original prepared object may leave Central. Local main-thread
     * delivery subsequently checks same controller/caller and admission flag;
     * finalize independently revalidates current native owner again.
     */
    @Synchronized fun verifyPreparedDelivery(prepared:Prepared) {
        worker()
        val original=checkNotNull(drafts[prepared.attempt])
        check(original.prepared === prepared && original.phase == Phase.Prepared)
        requireCurrent(original.selection.owner,original.selection.endpoint)
    }

    fun deliveryAdmissionOpen():Boolean = !closed.get()

    /** Dedicated signed provider may eventually resolve the exact opaque original
     * attempt to this controller. It may not pass arbitrary approval JSON or
     * claim the MyFM root grant itself. Use the actual stable signed broker. */
    @Synchronized fun finalizeOriginal(originalCaller: LocalPackagePrincipal, attempt: String,
        grant: String, rootIdentity: String): MyFmUploadRegistrationReceipt {
        worker()
        require(listOf(attempt, grant, rootIdentity).all { localPermissionHex(it, 64) } &&
            setOf(attempt, grant, rootIdentity).size == 3)
        val original = checkNotNull(drafts[attempt])
        check(original.phase == Phase.Prepared && original.selection.endpoint.principal == originalCaller)
        requireCurrent(original.selection.owner, original.selection.endpoint)
        // Once entered, malformed/unknown reply cannot re-open the draft. The
        // native owner must reconcile this original review/attempt explicitly.
        original.phase = Phase.Finalizing
        try {
            val prepared = checkNotNull(original.prepared)
            val observed = MyFmUploadEndpoint.acquire(context, original.selection.owner).use { endpoint ->
                check(endpoint.identity == original.selection.endpoint && endpoint.supportsReviewedUpload())
                endpoint.reviewedRegistrationGrant(attempt, grant)
            }
            original.observedGrant = grant to observed
            requireCurrent(original.selection.owner, original.selection.endpoint)
            check(observed.approval == prepared.approval && observed.rootIdentity == rootIdentity)
            val committed = native.finalizeOriginal(original.selection.owner, attempt, prepared.approval,
                grant, observed, original.selection.endpoint)
            // Retain actual returned exact native receipt before post-effect
            // account/package check. Never return a generic success flag.
            check(committed.draft == attempt && committed.grant == grant && committed.rootIdentity == rootIdentity &&
                committed.approval == prepared.approval)
            original.publication = committed
            original.phase = if (committed.published) Phase.Published else Phase.Retiring
            requireCurrent(original.selection.owner, original.selection.endpoint)
            return committed
        } catch (failure: Throwable) {
            original.phase = Phase.Retiring
            throw failure
        }
    }

    /** Exact read-only reconcile only: a lost native/Binder finalize reply
     * cannot re-enter the publication mutation. Pending MyFM grant remains
     * inactive until it receives the original published receipt. */
    @Synchronized fun observeOriginal(originalCaller: LocalPackagePrincipal, attempt: String,
        grant: String, rootIdentity: String): MyFmUploadRegistrationReceipt? {
        worker()
        val original = checkNotNull(drafts[attempt])
        check(original.selection.endpoint.principal == originalCaller)
        requireCurrent(original.selection.owner, original.selection.endpoint)
        val observed = checkNotNull(original.observedGrant)
        check(observed.first == grant && observed.second.rootIdentity == rootIdentity)
        // Exact original registration proof remains available for both the
        // pending finalize intent and finalized active grant. No fallback
        // to runtime grant or recovery from a malformed registration reply.
        val fresh=MyFmUploadEndpoint.acquire(context,original.selection.owner).use{endpoint->
            check(endpoint.identity==original.selection.endpoint && endpoint.supportsReviewedUpload())
            exactOriginalRegistrationStatus(observed.second){
                endpoint.reviewedRegistrationGrant(attempt,grant)
            }
        }
        requireCurrent(original.selection.owner,original.selection.endpoint)
        val receipt = native.observeOriginal(original.selection.owner, attempt,
            checkNotNull(original.prepared).approval,grant,fresh,original.selection.endpoint) ?: return null
        check(receipt.draft == attempt && receipt.grant == grant && receipt.rootIdentity == rootIdentity &&
            receipt.approval == checkNotNull(original.prepared).approval)
        val previous = original.publication
        if (previous != null) {
            check(previous.draft == receipt.draft && previous.grant == receipt.grant &&
                previous.rootIdentity == receipt.rootIdentity && previous.approval == receipt.approval &&
                (previous.published || !receipt.published))
        }
        // Preserve earlier actual publication evidence for original cleanup.
        // Status may become false when that exact original root retires.
        if(previous==null)original.publication=receipt
        requireCurrent(original.selection.owner, original.selection.endpoint)
        return receipt
    }

    @Synchronized internal fun hasOriginalDraft(attempt:String):Boolean = drafts.containsKey(attempt)

    private fun exactCleanupDraft(originalCaller:LocalPackagePrincipal,attempt:String,grant:String,
        rootIdentity:String):Draft {
        worker()
        val original=checkNotNull(drafts[attempt])
        check(original.selection.endpoint.principal==originalCaller &&
            verifiedMyFmUploadEndpoint(context)==original.selection.endpoint)
        val actual=checkNotNull(original.observedGrant)
        check(actual.first==grant && actual.second.rootIdentity==rootIdentity)
        return original
    }

    private fun retainWithdrawal(original:Draft,attempt:String,grant:String,rootIdentity:String,
        receipt:MyFmUploadWithdrawalReceipt):MyFmUploadWithdrawalReceipt {
        check(receipt.draft==attempt && receipt.grant==grant && receipt.rootIdentity==rootIdentity &&
            receipt.approval==checkNotNull(original.prepared).approval)
        original.withdrawal?.let { check(receipt.currentOrLater(it)) }
        original.withdrawal=receipt
        // Cleanup receipt only; no false local worker/native join or record
        // removal from this Kotlin object. MyFM retains its own separate debt.
        return receipt
    }

    @Synchronized fun revokeOriginal(originalCaller:LocalPackagePrincipal,attempt:String,grant:String,
        rootIdentity:String):MyFmUploadWithdrawalReceipt {
        val original=exactCleanupDraft(originalCaller,attempt,grant,rootIdentity)
        check(!original.withdrawalEntered)
        // Once entered, unknown native reply remains original cleanup debt.
        original.withdrawalEntered=true
        original.phase=Phase.Retiring
        val receipt=native.withdrawOriginal(original.selection.owner,attempt,grant,rootIdentity,checkNotNull(original.prepared).approval)
        return retainWithdrawal(original,attempt,grant,rootIdentity,receipt)
    }

    @Synchronized fun withdrawalStatus(originalCaller:LocalPackagePrincipal,attempt:String,grant:String,
        rootIdentity:String):MyFmUploadWithdrawalReceipt? {
        val original=exactCleanupDraft(originalCaller,attempt,grant,rootIdentity)
        val receipt=native.withdrawalStatus(original.selection.owner,attempt,grant,rootIdentity,checkNotNull(original.prepared).approval) ?:return null
        return retainWithdrawal(original,attempt,grant,rootIdentity,receipt)
    }

    @Synchronized fun retireOriginal(originalCaller: LocalPackagePrincipal, attempt: String) {
        worker()
        val original = checkNotNull(drafts[attempt])
        check(original.selection.endpoint.principal == originalCaller &&
            verifiedMyFmUploadEndpoint(context) == original.selection.endpoint)
        original.phase = Phase.Retiring
        // Cleanup-only native gate: original owner plus draft attempt, never
        // a current successor authorization. No declaration of settlement.
        if(!original.retirementEntered){
            original.retirementEntered=true
            native.retire(original.selection.owner, original.attempt)
        }
    }

    /** Account/service/package retirement closes new admission immediately,
     * without waiting for Binder/native work. Exact retained drafts remain
     * owned until actual native+MyFM retirement proof; no auto-removal/retry. */
    fun stopAdmission() { closed.set(true) }

    @Synchronized internal fun releaseAfterNativeJoin(receipt:MyFmUploadNativeJoinReceipt) {
        worker()
        check(closed.get() && receipt.fullyJoined() && receipt.androidGeneration==originalOwner.nativeOwner.providerGeneration &&
            receipt.accountGeneration==originalOwner.epoch.accountGeneration && receipt.fgsNonce==originalSession.ownerNonce)
        // Actual original native join covers all exact native drafts/roots;
        // clear only local memory, never delete durable review/recovery records.
        drafts.clear();selectionSets.clear()
    }

    @Synchronized fun settleOriginals() {
        worker()
        check(closed.get())
        selectionSets.clear()
        // Native retire only knows original recorded review attempts. Keep
        // all records because this seam does not yet receive a joined receipt.
        var unsettled = false
        drafts.values.forEach {
            it.phase = Phase.Retiring
            try {
                if(!it.retirementEntered){
                    it.retirementEntered=true
                    native.retire(it.selection.owner, it.attempt)
                }
            } catch (cancelled: java.util.concurrent.CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                unsettled = true
            }
        }
        check(!unsettled) { "Original folder review cleanup remains unresolved" }
    }
}
