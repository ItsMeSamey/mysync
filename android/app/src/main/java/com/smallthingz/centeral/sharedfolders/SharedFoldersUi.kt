package com.smallthingz.centeral.sharedfolders

import com.smallthingz.centeral.livefolder.uploadNameValid

/** Presentation identities only. The bridge must revalidate its retained lease and Foundation ticket. */
internal data class SharedFoldersOwner(
    val accountId: String,
    val accountGeneration: Long,
    val deviceId: String,
    val providerGeneration: String,
    val appId: String,
    val runtimeNonce: String,
)

internal data class SharedFoldersContext(val owner: SharedFoldersOwner, val revision: Long)

/** No path or document URI. resourceBinding is an opaque bridge-owned ResourceKey binding. */
internal data class SharedFolderExport(
    val accountId: String,
    val deviceId: String,
    val appId: String,
    val exportId: String,
    val exportRevision: Long,
    val resourceBinding: String,
)

internal enum class SharedFoldersAvailability { Unavailable, Ready }
internal enum class SharedFolderFailure(val message: String) {
    Unavailable("This device or folder is unavailable. Refresh when it is available."),
    PermissionLost("Access to this folder was lost. Review its access before trying again."),
    Changed("This folder changed. Refresh its current contents before choosing a file."),
    Unsupported("This folder cannot be opened with this app."),
    Io("Could not finish reading this folder."),
    Cancelled("Cancelled."),
    AccountChanged("The account changed. Finish any pending cleanup before sharing again."),
}

internal sealed interface SharedFolderListing<out T> {
    data object Loading : SharedFolderListing<Nothing>
    data class Ready<T>(val entries: List<T>) : SharedFolderListing<T>
    data class Failed(val reason: SharedFolderFailure, val retryAllowed: Boolean = false) : SharedFolderListing<Nothing>
}

internal enum class SharedFolderOwnerState(val label: String) {
    ReviewPending("Waiting for review"), Starting("Starting"), Sharing("Sharing"), StopRequested("Stopping"),
    IoPending("Finishing file cleanup..."),
    ProviderPending("Closing sharing connections..."),
    Uncertain("Sharing needs attention"), SettlementPending("Finishing cleanup..."),
    Stopped("Stopped"),
}

internal data class SharedFolderRow(
    val export: SharedFolderExport,
    val name: String,
    val deviceName: String?,
    val accessContext: String,
    val ownerState: SharedFolderOwnerState? = null,
    val browseAllowed: Boolean = false,
    val unavailableReason: SharedFolderFailure? = null,
    val manageAccessAllowed: Boolean = false,
)

internal data class SharedFolderEntry(val handle: String, val name: String, val directory: Boolean, val size: Long? = null) {
    init { require(handle.isNotBlank() && name.isNotBlank() && (size == null || size >= 0)); require(!directory || size == null) }
}
internal data class SharedFolderDirectory(val handle: String, val name: String)
internal enum class SharedFolderBrowseStatus { Opening, Ready, Reading, Closing, Uncertain, Closed }
internal data class SharedFolderRecipient(val accountId: String, val groupId: String?, val label: String)
internal data class SharedFolderGroupChoice(val id: String, val name: String, val revision: String,
    val members: List<SharedFolderRecipient>)
internal enum class SharedFolderReviewStage { Picker, Preparing, Recipients, Confirmation, Starting, Cleanup }
internal data class SharedFolderCatalogWork(val operationId: String, val closing: Boolean, val needsCleanup: Boolean)

internal enum class SharedCopyState { ChoosingDestination, Copying, Cancelling, IoPending, ProviderPending, Uncertain, Saved, Cancelled, Failed }
/** Observations mapped from the retained process owner; no synthetic receipt or remote-join claim. */
internal data class SharedCopyUiEvidence(
    val localOperationSettled: Boolean,
    val sourceCompletionMatches: Boolean,
    val destinationClosedAndReadbackMatched: Boolean,
    val actualWorkerJoined: Boolean,
    val finishAcknowledged: Boolean,
    val closeAcknowledged: Boolean,
) {
    val saved: Boolean get() = localOperationSettled && sourceCompletionMatches &&
        destinationClosedAndReadbackMatched && actualWorkerJoined && finishAcknowledged && closeAcknowledged
}
internal data class SharedFolderCopy(
    val operationId: String,
    val fileHandle: String,
    val fileName: String,
    val destinationLabel: String,
    val state: SharedCopyState,
    val copiedBytes: Long? = null,
    val totalBytes: Long? = null,
    val evidence: SharedCopyUiEvidence? = null,
) {
    init {
        require(operationId.isNotBlank() && fileHandle.isNotBlank())
        require(copiedBytes == null || copiedBytes >= 0)
        require(totalBytes == null || totalBytes >= 0)
        require(copiedBytes == null || totalBytes == null || copiedBytes <= totalBytes)
        require(state != SharedCopyState.Saved || evidence?.saved == true)
    }
}

internal sealed interface SharedFoldersPage {
    data class Overview(
        val own: SharedFolderListing<SharedFolderRow>,
        val available: SharedFolderListing<SharedFolderRow>,
        val catalogWork: SharedFolderCatalogWork? = null,
    ) : SharedFoldersPage
    data class Browse(
        val share: SharedFolderRow,
        val directory: SharedFolderDirectory,
        val parent: SharedFolderDirectory?,
        val entries: SharedFolderListing<SharedFolderEntry>,
        val nextCursor: String? = null,
        val copy: SharedFolderCopy? = null,
        val status: SharedFolderBrowseStatus = SharedFolderBrowseStatus.Ready,
        val requesterOperationId: String? = null,
    ) : SharedFoldersPage
    data class Upload(
        val share: SharedFolderRow,
        val directory: SharedFolderDirectory,
        val parent: SharedFolderDirectory?,
        val entries: SharedFolderListing<SharedFolderEntry>,
        val nextCursor: String?,
        val work: SharedFolderUploadWork,
    ) : SharedFoldersPage
    data class Review(
        val draftId: String,
        val folderName: String,
        val localLocation: String,
        val recipients: List<SharedFolderRecipient>,
        val canStart: Boolean = false,
        val starting: Boolean = false,
        val failure: SharedFolderFailure? = null,
        val stage: SharedFolderReviewStage = SharedFolderReviewStage.Confirmation,
        val groups: List<SharedFolderGroupChoice> = emptyList(),
        val selectedGroupId: String? = null,
        val canReview: Boolean = false,
        val canCancel: Boolean = true,
        val busy: Boolean = false,
        val linkedDevices: List<String> = emptyList(),
        val connectedAccounts: List<String> = emptyList(),
        val remoteDeviceInventoryComplete: Boolean = false,
        val policyPreview: SharedFolderPolicyPreviewUi? = null,
        val policyChoices: List<SharedFolderPolicyChoiceUi> = emptyList(),
    ) : SharedFoldersPage
    data class Access(
        val share: SharedFolderRow,
        val policyRevision: Long?,
        val choices: List<SharedFolderPolicyChoiceUi>,
        val preview: SharedFolderPolicyPreviewUi?,
        val busy: Boolean,
        val current: Boolean,
        val canApply: Boolean,
        val failed: Boolean,
    ) : SharedFoldersPage
}

/** Ready is presentation, never authority. Production must leave the fourth pane absent until its bridge is usable. */
internal data class SharedFoldersSnapshot(
    val context: SharedFoldersContext,
    val currentOwner: SharedFoldersOwner?,
    val page: SharedFoldersPage,
    val availability: SharedFoldersAvailability = SharedFoldersAvailability.Unavailable,
    val capabilities: Set<SharedFoldersCapability> = emptySet(),
) {
    val acceptsNewWork: Boolean get() = availability == SharedFoldersAvailability.Ready && currentOwner == context.owner
}

internal sealed interface SharedFoldersIntent {
    val context: SharedFoldersContext
    data class SelectFolder(override val context: SharedFoldersContext) : SharedFoldersIntent
    data class Refresh(override val context: SharedFoldersContext) : SharedFoldersIntent
    data class SelectRecipient(override val context: SharedFoldersContext, val draftId: String, val groupId: String?) : SharedFoldersIntent
    data class ReviewRecipients(override val context: SharedFoldersContext, val draftId: String) : SharedFoldersIntent
    data class SelectDraftPolicyRead(override val context: SharedFoldersContext, val draftId: String, val accountId: String, val read: Boolean) : SharedFoldersIntent
    data class Start(override val context: SharedFoldersContext, val draftId: String) : SharedFoldersIntent
    data class CancelDraft(override val context: SharedFoldersContext, val draftId: String) : SharedFoldersIntent
    data class Browse(override val context: SharedFoldersContext, val export: SharedFolderExport) : SharedFoldersIntent
    data class CheckFileAdditions(override val context: SharedFoldersContext, val export: SharedFolderExport) : SharedFoldersIntent
    data class ListUploadDirectory(override val context: SharedFoldersContext, val export: SharedFolderExport,
        val operationId: String, val operationRevision: Long, val directory: String, val cursor: String? = null) : SharedFoldersIntent
    data class ChooseUploadSource(override val context: SharedFoldersContext, val export: SharedFolderExport,
        val operationId: String, val operationRevision: Long, val directory: String, val newName: String) : SharedFoldersIntent
    data class ConfirmUpload(override val context: SharedFoldersContext, val export: SharedFolderExport,
        val operationId: String, val operationRevision: Long, val pickerId: String) : SharedFoldersIntent
    data class CancelUpload(override val context: SharedFoldersContext, val export: SharedFolderExport, val operationId: String) : SharedFoldersIntent
    data class ReconcileUpload(override val context: SharedFoldersContext, val export: SharedFolderExport, val operationId: String) : SharedFoldersIntent
    data class DismissUpload(override val context: SharedFoldersContext, val export: SharedFolderExport, val operationId: String) : SharedFoldersIntent
    data class ListDirectory(override val context: SharedFoldersContext, val export: SharedFolderExport, val directory: String, val cursor: String? = null) : SharedFoldersIntent
    /** Opens the ordinary destination picker; it does not start a copy or create a Sync attachment. */
    data class ChooseCopyDestination(override val context: SharedFoldersContext, val export: SharedFolderExport, val directory: String, val file: String) : SharedFoldersIntent
    data class Stop(override val context: SharedFoldersContext, val export: SharedFolderExport) : SharedFoldersIntent
    data class FinishSharingCleanup(override val context: SharedFoldersContext, val export: SharedFolderExport) : SharedFoldersIntent
    data class CancelCopy(override val context: SharedFoldersContext, val export: SharedFolderExport, val operationId: String) : SharedFoldersIntent
    data class ReconcileCopy(override val context: SharedFoldersContext, val export: SharedFolderExport, val operationId: String) : SharedFoldersIntent
    data class DismissCopy(override val context: SharedFoldersContext, val export: SharedFolderExport, val operationId: String) : SharedFoldersIntent
    data class Back(override val context: SharedFoldersContext, val export: SharedFolderExport) : SharedFoldersIntent
    data class FinishBrowsingCleanup(override val context: SharedFoldersContext, val export: SharedFolderExport,
        val operationId: String) : SharedFoldersIntent
    data class FinishCatalogCleanup(override val context: SharedFoldersContext, val operationId: String) : SharedFoldersIntent
    data class CancelCatalog(override val context: SharedFoldersContext, val operationId: String) : SharedFoldersIntent
    data class ManageAccess(override val context: SharedFoldersContext, val export: SharedFolderExport) : SharedFoldersIntent
    data class SelectPolicyRead(override val context: SharedFoldersContext, val export: SharedFolderExport, val policyRevision: Long, val accountId: String, val read: Boolean) : SharedFoldersIntent
    data class PreviewPolicy(override val context: SharedFoldersContext, val export: SharedFolderExport, val policyRevision: Long) : SharedFoldersIntent
    data class ApplyPolicy(override val context: SharedFoldersContext, val export: SharedFolderExport, val policyRevision: Long) : SharedFoldersIntent
    data class RefreshPolicy(override val context: SharedFoldersContext, val export: SharedFolderExport) : SharedFoldersIntent
    data class ClosePolicy(override val context: SharedFoldersContext, val export: SharedFolderExport) : SharedFoldersIntent
}

/** Reject stale UI callbacks before forwarding. This never substitutes for adapter admission. */
internal fun SharedFoldersSnapshot.accepts(intent: SharedFoldersIntent): Boolean {
    if (intent.context != context) return false
    val required = when (intent) {
        is SharedFoldersIntent.SelectFolder, is SharedFoldersIntent.Start,
        is SharedFoldersIntent.SelectRecipient, is SharedFoldersIntent.ReviewRecipients,
        is SharedFoldersIntent.SelectDraftPolicyRead -> SharedFoldersCapability.Start
        is SharedFoldersIntent.Refresh, is SharedFoldersIntent.Browse, is SharedFoldersIntent.ListDirectory -> SharedFoldersCapability.Browse
        is SharedFoldersIntent.ChooseCopyDestination -> SharedFoldersCapability.SaveCopy
        is SharedFoldersIntent.CheckFileAdditions -> SharedFoldersCapability.CheckAdditions
        is SharedFoldersIntent.ListUploadDirectory, is SharedFoldersIntent.ChooseUploadSource,
        is SharedFoldersIntent.ConfirmUpload -> SharedFoldersCapability.AddFiles
        is SharedFoldersIntent.ManageAccess, is SharedFoldersIntent.SelectPolicyRead,
        is SharedFoldersIntent.PreviewPolicy, is SharedFoldersIntent.ApplyPolicy,
        is SharedFoldersIntent.RefreshPolicy -> SharedFoldersCapability.ManageAccess
        else -> null // Original cleanup remains available after new-work admission is withdrawn.
    }
    if (required != null && required !in capabilities) return false
    fun rows(value: SharedFolderListing<SharedFolderRow>) = (value as? SharedFolderListing.Ready<SharedFolderRow>)?.entries.orEmpty()
    return when (intent) {
        is SharedFoldersIntent.CheckFileAdditions -> acceptsNewWork && page is SharedFoldersPage.Overview &&
            rows(page.available).singleOrNull { it.export == intent.export }?.let { it.browseAllowed && it.unavailableReason == null } == true
        is SharedFoldersIntent.ListUploadDirectory -> acceptsNewWork && page is SharedFoldersPage.Upload && page.share.export == intent.export &&
            page.work.operationId == intent.operationId && page.work.operationRevision == intent.operationRevision &&
            page.work.state == SharedUploadState.Browsing && page.work.canPrepareSource && !page.work.busy &&
            page.entries is SharedFolderListing.Ready<*> &&
            (if (intent.cursor != null) intent.directory == page.directory.handle && intent.cursor == page.nextCursor
             else intent.directory == page.directory.handle || intent.directory == page.parent?.handle ||
                page.entries.entries.filterIsInstance<SharedFolderEntry>().singleOrNull { it.handle == intent.directory }?.directory == true)
        is SharedFoldersIntent.ChooseUploadSource -> acceptsNewWork && page is SharedFoldersPage.Upload && page.share.export == intent.export &&
            page.work.operationId == intent.operationId && page.work.operationRevision == intent.operationRevision &&
            page.work.state == SharedUploadState.Browsing && page.work.canPrepareSource && !page.work.busy &&
            page.directory.handle == intent.directory && uploadNameValid(intent.newName)
        is SharedFoldersIntent.ConfirmUpload -> acceptsNewWork && page is SharedFoldersPage.Upload && page.share.export == intent.export &&
            page.work.operationId == intent.operationId && page.work.operationRevision == intent.operationRevision &&
            page.work.state == SharedUploadState.Confirmation && page.work.canConfirm && !page.work.busy && page.work.pickerId == intent.pickerId
        is SharedFoldersIntent.CancelUpload -> page is SharedFoldersPage.Upload && page.share.export == intent.export &&
            page.work.operationId == intent.operationId && !page.work.cleanupSettled && page.work.state != SharedUploadState.Closing
        is SharedFoldersIntent.ReconcileUpload -> page is SharedFoldersPage.Upload && page.share.export == intent.export &&
            page.work.operationId == intent.operationId && page.work.canReconcile && !page.work.busy
        is SharedFoldersIntent.DismissUpload -> page is SharedFoldersPage.Upload && page.share.export == intent.export &&
            page.work.operationId == intent.operationId && page.work.canDismiss && page.work.cleanupSettled
        is SharedFoldersIntent.ManageAccess -> acceptsNewWork && page is SharedFoldersPage.Overview &&
            rows(page.own).singleOrNull { it.export == intent.export }?.let { it.manageAccessAllowed && it.ownerState == SharedFolderOwnerState.Sharing } == true
        is SharedFoldersIntent.ClosePolicy -> page is SharedFoldersPage.Access && page.share.export == intent.export
        is SharedFoldersIntent.RefreshPolicy -> acceptsNewWork && page is SharedFoldersPage.Access && page.share.export == intent.export && !page.busy
        is SharedFoldersIntent.SelectPolicyRead -> acceptsNewWork && page is SharedFoldersPage.Access && page.share.export == intent.export &&
            page.policyRevision == intent.policyRevision && page.current && !page.busy &&
            page.choices.singleOrNull { it.accountId == intent.accountId }?.let { !it.unavailable || !intent.read } == true
        is SharedFoldersIntent.PreviewPolicy -> acceptsNewWork && page is SharedFoldersPage.Access && page.share.export == intent.export &&
            page.policyRevision == intent.policyRevision && page.current && !page.busy
        is SharedFoldersIntent.ApplyPolicy -> acceptsNewWork && page is SharedFoldersPage.Access && page.share.export == intent.export &&
            page.policyRevision == intent.policyRevision && page.current && !page.busy && page.canApply && page.preview?.current == true
        is SharedFoldersIntent.SelectDraftPolicyRead -> acceptsNewWork && page is SharedFoldersPage.Review && page.draftId == intent.draftId &&
            page.stage == SharedFolderReviewStage.Recipients && page.canReview && !page.busy && page.policyChoices.count { it.accountId == intent.accountId } == 1
        is SharedFoldersIntent.FinishCatalogCleanup -> page is SharedFoldersPage.Overview &&
            page.catalogWork?.let { it.operationId == intent.operationId && it.needsCleanup && !it.closing } == true
        is SharedFoldersIntent.CancelCatalog -> page is SharedFoldersPage.Overview &&
            page.catalogWork?.let { it.operationId == intent.operationId && !it.closing && !it.needsCleanup } == true
        is SharedFoldersIntent.SelectFolder -> acceptsNewWork && page is SharedFoldersPage.Overview
        is SharedFoldersIntent.Refresh -> acceptsNewWork && page is SharedFoldersPage.Overview &&
            page.own !is SharedFolderListing.Loading && page.available !is SharedFolderListing.Loading &&
            (page.own as? SharedFolderListing.Failed)?.retryAllowed != false &&
            (page.available as? SharedFolderListing.Failed)?.retryAllowed != false
        is SharedFoldersIntent.SelectRecipient -> acceptsNewWork && page is SharedFoldersPage.Review &&
            page.draftId == intent.draftId && page.stage == SharedFolderReviewStage.Recipients && page.canReview && !page.busy &&
            (intent.groupId == null || page.groups.count { it.id == intent.groupId } == 1)
        is SharedFoldersIntent.ReviewRecipients -> acceptsNewWork && page is SharedFoldersPage.Review &&
            page.draftId == intent.draftId && page.stage == SharedFolderReviewStage.Recipients && page.canReview && !page.busy
        is SharedFoldersIntent.Start -> acceptsNewWork && page is SharedFoldersPage.Review &&
            page.draftId == intent.draftId && page.canStart && !page.starting && !page.busy &&
            page.policyPreview?.current != false &&
            page.stage == SharedFolderReviewStage.Confirmation
        is SharedFoldersIntent.CancelDraft -> page is SharedFoldersPage.Review && page.draftId == intent.draftId && page.canCancel
        is SharedFoldersIntent.Browse -> acceptsNewWork && page is SharedFoldersPage.Overview &&
            rows(page.available).singleOrNull { it.export == intent.export }?.let { it.browseAllowed && it.unavailableReason == null } == true
        is SharedFoldersIntent.Stop -> page is SharedFoldersPage.Overview && rows(page.own)
            .singleOrNull { it.export == intent.export }?.ownerState in setOf(SharedFolderOwnerState.Sharing,
                SharedFolderOwnerState.Starting, SharedFolderOwnerState.ReviewPending)
        is SharedFoldersIntent.FinishSharingCleanup -> page is SharedFoldersPage.Overview && rows(page.own)
            .singleOrNull { it.export == intent.export }?.ownerState in setOf(SharedFolderOwnerState.Uncertain,
                SharedFolderOwnerState.IoPending, SharedFolderOwnerState.ProviderPending, SharedFolderOwnerState.SettlementPending)
        is SharedFoldersIntent.Back -> page is SharedFoldersPage.Browse && page.share.export == intent.export && page.copy == null &&
            page.status in setOf(SharedFolderBrowseStatus.Opening, SharedFolderBrowseStatus.Ready, SharedFolderBrowseStatus.Reading, SharedFolderBrowseStatus.Closed)
        is SharedFoldersIntent.FinishBrowsingCleanup -> page is SharedFoldersPage.Browse && page.share.export == intent.export &&
            page.copy == null && page.status == SharedFolderBrowseStatus.Uncertain && page.requesterOperationId == intent.operationId
        is SharedFoldersIntent.CancelCopy -> page is SharedFoldersPage.Browse && page.share.export == intent.export &&
            page.copy?.let { it.operationId == intent.operationId && it.state in setOf(SharedCopyState.Copying, SharedCopyState.ChoosingDestination) } == true
        is SharedFoldersIntent.ReconcileCopy -> page is SharedFoldersPage.Browse && page.share.export == intent.export &&
            page.copy?.let { it.operationId == intent.operationId && it.state == SharedCopyState.Uncertain } == true
        is SharedFoldersIntent.DismissCopy -> page is SharedFoldersPage.Browse && page.share.export == intent.export &&
            page.copy?.let { it.operationId == intent.operationId && it.evidence?.localOperationSettled == true &&
                it.state in setOf(SharedCopyState.Saved, SharedCopyState.Cancelled, SharedCopyState.Failed) } == true
        is SharedFoldersIntent.ListDirectory -> acceptsNewWork && page is SharedFoldersPage.Browse && page.share.export == intent.export &&
            page.status == SharedFolderBrowseStatus.Ready &&
            page.share.browseAllowed && page.share.unavailableReason == null && page.copy == null &&
            page.entries !is SharedFolderListing.Loading && (page.entries as? SharedFolderListing.Failed)?.retryAllowed != false &&
            (if (intent.cursor != null) page.entries is SharedFolderListing.Ready<*> &&
                intent.directory == page.directory.handle && intent.cursor == page.nextCursor
             else intent.directory == page.directory.handle || intent.directory == page.parent?.handle ||
                (page.entries as? SharedFolderListing.Ready<SharedFolderEntry>)?.entries?.singleOrNull { it.handle == intent.directory }?.directory == true)
        is SharedFoldersIntent.ChooseCopyDestination -> acceptsNewWork && page is SharedFoldersPage.Browse &&
            page.status == SharedFolderBrowseStatus.Ready &&
            page.share.browseAllowed && page.share.unavailableReason == null &&
            page.share.export == intent.export && page.directory.handle == intent.directory && page.copy == null &&
            (page.entries as? SharedFolderListing.Ready<SharedFolderEntry>)?.entries?.singleOrNull { it.handle == intent.file }?.directory == false
    }
}
