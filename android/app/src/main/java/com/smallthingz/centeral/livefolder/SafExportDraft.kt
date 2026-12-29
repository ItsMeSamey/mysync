package com.smallthingz.centeral.livefolder

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Looper
import android.provider.DocumentsContract
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.transfer.TransferForegroundSession
import java.util.UUID
import java.util.concurrent.TimeUnit
import java.util.concurrent.CompletableFuture
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONObject

internal enum class SafExportDraftPhase {
    PickerReady, PickerLaunched, Preparing, Recipients, Review, Starting, Published, Stopping, CleanupRequired, RequesterSettled, Settled,
}
internal enum class SafDraftJournalClosure { Pending, NoInitializationEntered, Recorded }
internal class SafFolderPickerClaim internal constructor(val owner: SafExportOwner,val id: String) {
    /** Exact owner retains this claim across Activity recreation; this does not claim a launch. */
    fun intent()=Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or
        Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION or Intent.FLAG_GRANT_PREFIX_URI_PERMISSION)
}
internal class SafFolderDraftReview internal constructor(val owner: SafExportOwner,val id: String,
    val row: SafExportRecord,val recipients: FolderRecipientReview)
internal class SafFolderStartReview internal constructor(val owner: SafExportOwner,val id: String,
    val row: SafExportRecord,val audience: FolderExportAudience)
internal data class SafExportDraftView(val owner: SafExportOwner,val id: String,val phase: SafExportDraftPhase,
    val review: SafFolderDraftReview?,val startReview: SafFolderStartReview?,val requesterJoined: Boolean,val pendingNative: Boolean,
    val localRuntimeId: String?,val rootReviewCompleted: Boolean,val issue: String?,val resourceMayRemain: Boolean,
    val journalClosure: SafDraftJournalClosure=SafDraftJournalClosure.Pending)

/** One retained original picker/resource producer. Calls run on its process owner's serialized
 * worker. It never releases a shared persisted grant, replaces a journal or creates a Sync row. */
internal class SafExportDraft private constructor(private val application: CenteralApplication,
    val owner: SafExportOwner,private val foreground: TransferForegroundSession,private val label: String,
    private val retainedTree: LegacySharedFolderMigration.Candidate?=null) {
    // Export ID/revision is the actual peer route. Reusing an old ID
    // with a new nonce resource would admit stale sessions at revision 1.
    // The deterministic legacy identity lives separately in the journal.
    val id=UUID.randomUUID().toString().replace("-","")
    private val rootIdentity=UUID.randomUUID().toString().replace("-","")
    val picker=SafFolderPickerClaim(owner,id)
    private val stopped=AtomicBoolean(false)
    private val explicitlyStopped=AtomicBoolean(false)
    private var explicitStopRecorded=false
    private val journal=SafExportDraftJournal(application,owner)
    private var initializationEntered=false
    private var journalClosure=SafDraftJournalClosure.Pending
    @Volatile private var phase=SafExportDraftPhase.PickerReady
    @Volatile private var requester: NativeFolderRequester?=null
    @Volatile private var runtime: SafExportRuntime?=null
    @Volatile private var reviewFuture: CompletableFuture<Pair<SafExportRuntime,SafExportReview>>?=null
    private var runtimeReview: SafExportReview?=null
    private var reviewed: SafFolderDraftReview?=null
    private var startReview: SafFolderStartReview?=null
    private var recipientsEntered=false
    private var pickerLaunchEntered=false
    private var resultEntered=false
    private var startEntered=false
    private var resourceEntered=false
    @Volatile private var nativePending=false
    private var requesterClosure: FolderRequesterClosure?=null
    private var issue: String?=null
    companion object {
        fun create(application: CenteralApplication,owner: SafExportOwner,foreground: TransferForegroundSession,label: String,
            retain: (SafExportDraft)->Unit): SafExportDraft {
            require(label.isNotBlank() && label.toByteArray(Charsets.UTF_8).size<=255 && label.none(Char::isISOControl))
            val draft=SafExportDraft(application,owner,foreground,label);retain(draft)
            draft.admit();draft.initializationEntered=true;draft.journal.initialize(draft.id,draft.rootIdentity);return draft
        }
        fun createRetained(application: CenteralApplication,owner: SafExportOwner,foreground: TransferForegroundSession,
            selected: LegacySharedFolderMigration.Candidate,retain: (SafExportDraft)->Unit): SafExportDraft {
            require(selected.retainedRead)
            val draft=SafExportDraft(application,owner,foreground,selected.label,selected);retain(draft)
            draft.admit();draft.initializationEntered=true;draft.journal.initialize(draft.id,draft.rootIdentity,selected);return draft
        }
    }
    private fun admit() {
        check(Looper.myLooper()!=Looper.getMainLooper());check(!stopped.get() && foreground.isActive())
        val state=ProcessAccountOperations.get(application).snapshot()
        check(state.operation==null && state.dashboard.operation==null && state.accountGeneration==owner.accountGeneration &&
            state.identity?.let { it.authenticated && it.publicId==owner.account }==true)
    }
    /** Durable once claim precedes Activity launcher invocation. Unknown delivery never relaunches. */
    fun claimPicker(expected: SafFolderPickerClaim): Intent {
        admit();check(retainedTree==null && expected===picker && !pickerLaunchEntered && !resultEntered && phase==SafExportDraftPhase.PickerReady)
        pickerLaunchEntered=true;journal.record("picker_launch_entered");phase=SafExportDraftPhase.PickerLaunched
        return picker.intent()
    }
    fun submitTree(expected: SafFolderPickerClaim,resultCode: Int,data: Intent?): SafFolderDraftReview? {
        admit();check(retainedTree==null && expected===picker && pickerLaunchEntered && !resultEntered && phase==SafExportDraftPhase.PickerLaunched)
        resultEntered=true
        if(resultCode!=Activity.RESULT_OK) {journal.record("picker_cancelled");stopped.set(true);phase=SafExportDraftPhase.Stopping;return null}
        try {
            val result=checkNotNull(data);val tree=checkNotNull(result.data)
            require(tree.scheme=="content" && !tree.authority.isNullOrBlank() && '@' !in tree.authority!! && tree.port==-1 && tree.query==null && tree.fragment==null)
            require(tree.pathSegments.size==2 && tree.pathSegments[0]=="tree" && DocumentsContract.getTreeDocumentId(tree).isNotEmpty())
            check(result.flags and Intent.FLAG_GRANT_READ_URI_PERMISSION!=0)
            phase=SafExportDraftPhase.Preparing
            journal.record("tree_result_entered") { it.put("tree",tree.toString()).put("offered_flags",result.flags) }
            val resolver=application.contentResolver
            val retained=resolver.persistedUriPermissions.any { it.uri==tree && it.isReadPermission }
            if(!retained) {
                check(result.flags and Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION!=0)
                journal.record("read_grant_take_entered")
                resolver.takePersistableUriPermission(tree,Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            check(resolver.persistedUriPermissions.any { it.uri==tree && it.isReadPermission })
            return registerTree(tree)
        } catch(failure: Throwable) {issue=failure.javaClass.simpleName;closeAdmission();phase=SafExportDraftPhase.CleanupRequired;throw failure}
    }
    /** Distinct migration origin: an old exact persisted READ grant is not an Activity result.
     * Re-observe the original account row before registration; never retake a grant or synthesize flags. */
    fun submitRetained(expected: LegacySharedFolderMigration.Candidate): SafFolderDraftReview {
        admit();check(expected===retainedTree && !resultEntered && !pickerLaunchEntered && phase==SafExportDraftPhase.PickerReady)
        resultEntered=true;phase=SafExportDraftPhase.Preparing
        try {
            val current=LegacySharedFolderMigration.inspect(application,owner,application.managedRoots.exportSnapshot())
                .singleOrNull { it.candidate.id==expected.id }
            check(current?.status==LegacySharedFolderMigration.Status.Ready && current.candidate==expected)
            journal.record("legacy_tree_result_entered")
            return registerTree(Uri.parse(expected.tree))
        } catch(failure: Throwable) {issue=failure.javaClass.simpleName;closeAdmission();phase=SafExportDraftPhase.CleanupRequired;throw failure}
    }

    private fun registerTree(tree: Uri): SafFolderDraftReview {
            admit();journal.record("resource_registration_entered");resourceEntered=true
            nativePending=true
            val original=NativeFolderRequester.openCatalog(application,owner) { requester=it }
            val actual=original.registerFolderDraft(label,System.nanoTime()+30_000_000_000L)
            nativePending=false
            journal.record("resource_registered") { it.put("resource",actual.resource.json()) }
            admit()
            val row=SafExportRecord(id,1,owner,actual.resource,tree.toString(),label,rootIdentity,1,SafExportPhase.Reserved,null)
            nativePending=true
            val recipients=original.reviewFolderRecipients(System.nanoTime()+30_000_000_000L)
            nativePending=false
            admit();val review=SafFolderDraftReview(owner,id,row,recipients)
            journal.record("reviewed") { it.put("export",row.json()) }
            reviewed=review;phase=SafExportDraftPhase.Recipients;return review
    }

    /** Explicit recipient Review commits only this new resource's selected group, then captures
     * the actual native audience. Final Start never refreshes or broadens that original review. */
    suspend fun reviewRecipients(selected: SafFolderDraftReview,group: FolderRecipientGroup?,policy: FolderPolicy,
        legacyAutomatic: Boolean=false): SafFolderStartReview {
        check(!legacyAutomatic || retainedTree!=null && group==null)
        admit();check(reviewed===selected && selected.owner==owner && selected.id==id && !recipientsEntered && phase==SafExportDraftPhase.Recipients)
        group?.let {selected.recipients.requireOriginal(it)}
        recipientsEntered=true
        try {
            journal.record("recipient_review_entered") {it.put("group_id",group?.id ?: JSONObject.NULL).put("group_revision",group?.revision ?: JSONObject.NULL)}
            if(group!=null) {
                nativePending=true
                checkNotNull(requester).shareFolderDraft(selected.recipients,group,System.nanoTime()+30_000_000_000L)
                nativePending=false
            }
            admit();val row=selected.row
            val future=application.liveFolders.review(row) { retained ->
                runtime=retained;if(stopped.get())retained.closeAdmission()
            };reviewFuture=future
            future.whenComplete { value,_ ->
                if(value!=null) { runtime=value.first;if(stopped.get())value.first.closeAdmission() }
            }
            val originalReview=future.get(30,TimeUnit.SECONDS)
            runtime=originalReview.first;runtimeReview=originalReview.second
            // ManagedRootBackend's real transaction validates READ and pairwise root separation.
            admit()
            val policyReview = originalReview.first.reviewPolicy(originalReview.second, policy)
            runtimeReview = policyReview
            admit()
            val audience=policyReview.audience
            if(group==null && !legacyAutomatic)check(audience.resourceGroups.isEmpty()) {"Actual audience is not own-devices-only"}
            else if(group!=null)check(audience.resourceGroups.size==1 && audience.resourceGroups.single().id==group.id)
            val actual=SafFolderStartReview(owner,id,row,audience)
            journal.record("ready_for_start")
            startReview=actual;phase=SafExportDraftPhase.Review;return actual
        } catch(failure: Throwable) {issue=failure.javaClass.simpleName;closeAdmission();phase=SafExportDraftPhase.CleanupRequired;throw failure}
    }
    /** The old encrypted service only admitted own nonrevoked linked devices.
     * Native review must return that exact prospective READ audience before
     * using the old explicit approval. A broader review stays visible at Start. */
    suspend fun reviewRetainedAndMaybeStart(selected: SafFolderDraftReview) {
        check(retainedTree!=null)
        val read=FolderPolicyRights(true,false)
        val intended=FolderPolicy(read,listOf(FolderPolicyGrant(FolderPolicyPrincipal.Account(owner.account),read)))
        val actual=reviewRecipients(selected,null,intended,legacyAutomatic=true)
        val audience=actual.audience
        val policy=audience.policy?.policy
        val samePolicy=policy!=null && policy.ceiling==read && policy.grants==intended.grants
        if(LegacySharedFolderMigration.sameScope(owner.account,audience.account,audience.resourceGroups.size,
                audience.currentlyConnectedAccounts,audience.policyCurrent,audience.policyProspective,samePolicy,
                audience.policy?.audience.orEmpty().map { LegacySharedFolderMigration.Effective(it.account,it.effective.read,it.effective.write) })) {
            admit()
            approve(actual)
        }
    }

    /** Mark a user Stop/Cancel, not a foreground shutdown or account transition. */
    fun legacyKey(): LegacySharedFolderMigration.StopKey? = retainedTree?.let {
        LegacySharedFolderMigration.StopKey(owner.account,it.id,it.tree)
    }
    fun stopLegacyExplicitly(): LegacySharedFolderMigration.StopKey? = legacyKey()?.also {
        explicitlyStopped.set(true)
    }

    suspend fun approve(selected: SafFolderStartReview): SafExportRuntimeView {
        admit();check(startReview===selected && selected.owner==owner && selected.id==id && !startEntered && phase==SafExportDraftPhase.Review)
        startEntered=true;phase=SafExportDraftPhase.Starting
        try {
            journal.record("start_entered")
            val actual=checkNotNull(runtime).approve(checkNotNull(runtimeReview))
            runtimeReview=null;check(actual.published)
            journal.record("published")
            phase=SafExportDraftPhase.Published;return actual
        } catch(failure: Throwable) {issue=failure.javaClass.simpleName;closeAdmission();phase=SafExportDraftPhase.CleanupRequired;throw failure}
    }
    fun closeAdmission() {stopped.set(true);requester?.stopAdmission();runtime?.closeAdmission()}
    /** Runtime/root settlement stays owned by application.liveFolders. This joins only the
     * original draft requester, preserving any pending registration/ACL result and its journal. */
    fun settleRequester(): SafExportDraftView {
        check(Looper.myLooper()!=Looper.getMainLooper())
        // One necessary durable write for explicit legacy Stop before any
        // native cleanup. Keep the actual prior phase for cold reconciliation.
        if(retainedTree!=null && explicitlyStopped.get() && !explicitStopRecorded && initializationEntered && journal.healthy()) {
            val original=checkNotNull(journal.snapshot()).text("phase")
            journal.record(original) {it.put("legacy_user_stopped",true)}
            explicitStopRecorded=true
        }
        if(phase==SafExportDraftPhase.Settled)return snapshot()
        closeAdmission();phase=SafExportDraftPhase.Stopping
        if(!initializationEntered) {
            check(requester==null && runtime==null && reviewFuture==null && !nativePending && !pickerLaunchEntered && !resultEntered && !resourceEntered && !startEntered)
            journalClosure=SafDraftJournalClosure.NoInitializationEntered;phase=SafExportDraftPhase.Settled
            return snapshot()
        }
        try {
            val original=requester
            if(original!=null) {
                nativePending=true
                requesterClosure=original.closeAndSettle(System.nanoTime()+5_000_000_000L)
                nativePending=false
            }
            val closed=(reviewFuture?.isDone!=false) && (original==null || requesterClosure?.let { it.nativeTaskJoined && it.journalSettled && (it.nativeOwnerAbsent || it.localSessionClosed && it.durableOperationRetired) }==true)
            if(closed && journal.healthy()) { journal.record("draft_requester_settled");phase=SafExportDraftPhase.RequesterSettled }
            else phase=SafExportDraftPhase.CleanupRequired
        } catch(failure: Throwable) {issue=failure.javaClass.simpleName;phase=SafExportDraftPhase.CleanupRequired}
        return snapshot()
    }
    fun completeSettlement(): SafExportDraftView {
        check(Looper.myLooper()!=Looper.getMainLooper())
        if(phase==SafExportDraftPhase.Settled)return snapshot()
        check(phase==SafExportDraftPhase.RequesterSettled && !nativePending && reviewFuture?.isDone!=false)
        val actual=runtime?.snapshot()
        if(actual!=null)check(actual.status==SafExportStatus.Settled && actual.localIoJoined && actual.hostPumpJoined && actual.copyOwnersJoined &&
            actual.reservationSettled && actual.foregroundReleased && !actual.pendingNativeInvocation && actual.activeTicket==null &&
            (actual.providerClosureKind==SafProviderClosureKind.NoNativeOwner || actual.providerClosureKind==SafProviderClosureKind.NoApprovalEntered ||
                actual.providerClosureKind==SafProviderClosureKind.OriginalProviderJoined && actual.providerJoined))
        journal.record("fully_settled") {it.put("original_requester_settlement_verified",true).put("requester_settled",true)
            .put("root_owner_settled",true).put("resource_may_remain",resourceEntered)
            .also { receipt -> if(retainedTree!=null && explicitlyStopped.get())receipt.put("legacy_user_stopped",true) }}
        journalClosure=SafDraftJournalClosure.Recorded;phase=SafExportDraftPhase.Settled;return snapshot()
    }
    fun snapshot()=SafExportDraftView(owner,id,phase,reviewed,startReview,
        requester==null || requesterClosure?.let {it.nativeTaskJoined && it.journalSettled && (it.nativeOwnerAbsent || it.localSessionClosed && it.durableOperationRetired)}==true,
        nativePending,runtime?.snapshot()?.record?.id,reviewFuture?.isDone!=false,issue,resourceEntered,journalClosure)
}
