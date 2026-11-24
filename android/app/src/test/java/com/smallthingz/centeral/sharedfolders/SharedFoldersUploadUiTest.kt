package com.smallthingz.centeral.sharedfolders

import com.smallthingz.centeral.livefolder.*
import org.junit.Assert.*
import org.junit.Test

/** Presentation/admission fixtures, not native session or physical provider acceptance. */
class SharedFoldersUploadUiTest {
    private val owner = SafExportOwner("a".repeat(64), 4, "b".repeat(64), SHARED_FOLDERS_APP, "c".repeat(64), "1".repeat(32))
    private val target = FolderRequesterTarget("d".repeat(64), "e".repeat(64),
        SafExportResource(SHARED_FOLDERS_APP, "resource", "f".repeat(64)), "export", 2)
    private val request = SafUploadPickerRequest(SafUploadSourceClaim(owner, target, "upload-session", "picker-original"), "root", "new.txt")
    private val sha = "1".repeat(64)
    private val row = SharedFolderRow(target.sharedFolderExport(), "Destination", "Other device", "Separate upload connection")
    private fun confirmation() = SafUploadProcessView(
        revision = 7, operationId = owner.nonce, owner = owner, target = target,
        context = FolderUploadContext(owner, target, "upload-session"), phase = SafUploadProcessPhase.AwaitingConfirmation,
        admissionOpen = true, capabilities = SafUploadCapabilities(1024, 512), page = null,
        pickerRequest = request, pickerLaunchClaimed = true, resultSubmitted = true,
        capturedSize = 4, capturedSha256 = sha, sourceJoined = true, sourceAbsent = false,
        uploadIntent = null, remoteOperation = null, receipt = null, uncertainOperation = null,
        remoteNotAdmitted = false, receiptForgotten = false, requesterClosure = null,
        foregroundReleased = false, processJournalSettled = false, controllerTasksCompleted = true,
        stopRequested = false, failureClass = null, canPrepareSource = false, canConfirm = true,
        canReconcile = true, canDismiss = false,
    )
    private fun snapshot(view: SafUploadProcessView) = SharedFoldersSnapshot(
        SharedFoldersContext(owner.sharedFoldersOwner(), 10), owner.sharedFoldersOwner(),
        SharedFoldersPage.Upload(row, SharedFolderDirectory("root", "Destination"), null,
            SharedFolderListing.Ready(emptyList()), null, view.sharedFolderUploadWork()),
        SharedFoldersAvailability.Ready, setOf(SharedFoldersCapability.AddFiles),
    )

    @Test fun confirmationRequiresExactCurrentRequestAndCleanupSurvivesWithdrawal() {
        val original = confirmation()
        val shown = snapshot(original)
        val action = SharedFoldersIntent.ConfirmUpload(shown.context, row.export, owner.nonce, 7, request.claim.pickerId)
        assertTrue(shown.accepts(action))
        assertFalse(shown.accepts(action.copy(operationRevision = 6)))
        assertFalse(shown.accepts(action.copy(pickerId = "another-picker")))
        assertFalse(shown.accepts(action.copy(operationId = "another-operation")))
        assertFalse(shown.copy(context = shown.context.copy(revision = 11)).accepts(action))
        assertFalse(shown.copy(capabilities = emptySet()).accepts(action))
        assertFalse(shown.copy(currentOwner = null).accepts(action))
        assertFalse(snapshot(original.copy(canConfirm = false)).accepts(action))
        assertFalse(snapshot(original.copy(capturedSize = 1025)).accepts(action))
        val stream = SafUploadProfile("stream_v2", 67_108_864, 65_503)
        val large = original.copy(context = original.context!!.copy(profile = stream),
            capabilities = SafUploadCapabilities(67_108_864, 65_503), capturedSize = 16_777_217)
        assertTrue(snapshot(large).accepts(action))
        val mismatched = large.copy(context = original.context)
        assertFalse(snapshot(mismatched).accepts(action))
        assertNull(mismatched.sharedFolderUploadWork().maxFileBytes)
        val sourcePending = snapshot(original.copy(phase = SafUploadProcessPhase.Capturing, capturedSize = null,
            capturedSha256 = null, sourceJoined = false, canConfirm = false, controllerTasksCompleted = false))
        assertFalse(sourcePending.accepts(action))
        assertFalse((sourcePending.page as SharedFoldersPage.Upload).work.committed)
        val withdrawn = shown.copy(currentOwner = null, availability = SharedFoldersAvailability.Unavailable, capabilities = emptySet())
        assertTrue(withdrawn.accepts(SharedFoldersIntent.CancelUpload(shown.context, row.export, owner.nonce)))
        assertTrue(withdrawn.accepts(SharedFoldersIntent.ReconcileUpload(shown.context, row.export, owner.nonce)))
        assertFalse(withdrawn.accepts(SharedFoldersIntent.DismissUpload(shown.context, row.export, owner.nonce)))
        val dispatched = mutableListOf<SharedFoldersIntent>()
        val binding = object : SharedFoldersHostBinding {
            override val state = androidx.compose.runtime.mutableStateOf(SharedFoldersHostState(withdrawn, retainedWork = true))
            override fun dispatch(intent: SharedFoldersIntent) { dispatched += intent }
        }
        val cleanupRoute = checkNotNull(sharedFoldersRoute(null, binding))
        assertEquals(SharedFoldersRouteMode.CleanupOnly, cleanupRoute.mode)
        val cancel = SharedFoldersIntent.CancelUpload(shown.context, row.export, owner.nonce)
        assertTrue(cleanupRoute.dispatch(cancel, null))
        assertEquals(listOf(cancel), dispatched)
        assertFalse(cleanupRoute.dispatch(action, null))
        binding.state.value = binding.state.value.copy(ui = withdrawn.copy(context = withdrawn.context.copy(revision = 11)))
        assertFalse(cleanupRoute.dispatch(cancel, null))
        val browsing = snapshot(original.copy(phase = SafUploadProcessPhase.Browsing, pickerRequest = null,
            canConfirm = false, canPrepareSource = true))
        val choose = SharedFoldersIntent.ChooseUploadSource(browsing.context, row.export, owner.nonce, 7, "root", "new.txt")
        assertTrue(browsing.accepts(choose))
        assertFalse(browsing.accepts(choose.copy(newName = "../new.txt")))
        assertFalse(browsing.accepts(choose.copy(directory = "read-session-handle")))
        assertFalse(browsing.copy(capabilities = emptySet()).accepts(choose))
        val overview = shown.copy(page = SharedFoldersPage.Overview(SharedFolderListing.Ready(emptyList()),
            SharedFolderListing.Ready(listOf(row.copy(browseAllowed = true)))), capabilities = setOf(SharedFoldersCapability.CheckAdditions))
        assertTrue(overview.accepts(SharedFoldersIntent.CheckFileAdditions(overview.context, row.export)))
        assertFalse(overview.accepts(choose)) // Discovery does not supply upload authority.
    }

    @Test fun addedRequiresMatchingCommitAndEveryIndependentCleanupFact() {
        val intent = SafUploadIntent("root", "new.txt", 4, sha)
        val committed = confirmation().copy(phase = SafUploadProcessPhase.Added, admissionOpen = false,
            uploadIntent = intent, remoteOperation = 1, receipt = SafUploadReceipt(1, intent, 4, sha, SafUploadRemotePhase.Committed),
            receiptForgotten = true, requesterClosure = FolderRequesterClosure(true, true, true, false, true, false),
            foregroundReleased = true, processJournalSettled = true, canConfirm = false, canDismiss = true,
            localSourceRetired = true)
        assertEquals(SharedUploadState.Added, committed.sharedFolderUploadWork().state)
        assertTrue(committed.sharedFolderUploadWork().canDismiss)
        val closure = checkNotNull(committed.requesterClosure)
        val incomplete: List<SafUploadProcessView> = listOf(
            committed.copy(receipt = null), committed.copy(remoteOperation = 2),
            committed.copy(capabilities = null),
            committed.copy(pickerRequest = request.copy(claim = request.claim.copy(session = "other-session"))),
            committed.copy(pickerRequest = request.copy(claim = request.claim.copy(owner = owner.copy(nonce = "2".repeat(32))))),
            committed.copy(pickerRequest = request.copy(claim = request.claim.copy(target = target.copy(exportRevision = 3)))),
            committed.copy(uploadIntent = intent.copy(name = "different.txt")),
            committed.copy(capturedSha256 = "2".repeat(64)),
            committed.copy(receipt = SafUploadReceipt(1, intent, 4, sha, SafUploadRemotePhase.Receiving)),
            committed.copy(receiptForgotten = false), committed.copy(sourceJoined = false),
            committed.copy(localSourceRetired = false),
            committed.copy(requesterClosure = closure.copy(nativeTaskJoined = false)),
            committed.copy(requesterClosure = closure.copy(localSessionClosed = false)),
            committed.copy(requesterClosure = closure.copy(durableOperationRetired = false)),
            committed.copy(requesterClosure = closure.copy(journalSettled = false)),
            committed.copy(foregroundReleased = false), committed.copy(processJournalSettled = false),
            committed.copy(controllerTasksCompleted = false), committed.copy(canDismiss = false),
        )
        incomplete.forEach { partial ->
            val work = partial.sharedFolderUploadWork()
            assertNotEquals("Incomplete receipt/cleanup cannot become Added", SharedUploadState.Added, work.state)
        }
        val queued = confirmation().copy(phase = SafUploadProcessPhase.Uploading, uploadIntent = intent,
            remoteOperation = 1, receipt = SafUploadReceipt(1, intent, 4, sha, SafUploadRemotePhase.Receiving), canConfirm = false)
        assertEquals(4L, queued.sharedFolderUploadWork().recipientAcceptedBytes)
        assertFalse(queued.sharedFolderUploadWork().committed)
        assertFalse(queued.sharedFolderUploadWork().canDismiss)
        val notEntered = committed.copy(phase = SafUploadProcessPhase.Ended, receipt = null,
            receiptForgotten = false, localBeginNotEntered = true)
        assertTrue(notEntered.sharedFolderUploadWork().canDismiss)
        assertFalse(notEntered.sharedFolderUploadWork().committed)
        assertEquals(SharedUploadState.Ended, notEntered.sharedFolderUploadWork().state)
        assertFalse(notEntered.remoteNotAdmitted)
    }
}
