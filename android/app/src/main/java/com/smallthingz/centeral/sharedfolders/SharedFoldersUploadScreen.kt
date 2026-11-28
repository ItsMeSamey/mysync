package com.smallthingz.centeral.sharedfolders

import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.transfer.formatTransferBytes
import smallthingz.ui.text.NativeTypographyRole

internal fun SharedFoldersWorkspaceView.SharedFolderUploadScreen(page: SharedFoldersPage.Upload, snapshot: SharedFoldersSnapshot,
    emit: (SharedFoldersIntent) -> Unit) {
    val work = page.work
    val details = uploadDetails == work.operationId
    fun prepare() = SharedFoldersIntent.ChooseUploadSource(snapshot.context, page.share.export, work.operationId,
        work.operationRevision, page.directory.handle, newName)
    val cancel = SharedFoldersIntent.CancelUpload(snapshot.context, page.share.export, work.operationId)
    val reconcile = SharedFoldersIntent.ReconcileUpload(snapshot.context, page.share.export, work.operationId)
    val dismiss = SharedFoldersIntent.DismissUpload(snapshot.context, page.share.export, work.operationId)
    label(when (work.state) {
        SharedUploadState.Checking -> "Checking file additions..."
        SharedUploadState.Browsing -> "Add files"
        SharedUploadState.ChoosingSource -> "Choose a source file"
        SharedUploadState.Capturing -> "Reading the selected file..."
        SharedUploadState.Confirmation -> "Review new file"
        SharedUploadState.Uploading -> "Sending the new file..."
        SharedUploadState.Closing -> "Finishing file cleanup..."
        SharedUploadState.RecoveryRequired -> "File addition needs attention"
        SharedUploadState.Added -> "Added"
        SharedUploadState.Ended -> "File addition ended"
    }, NativeTypographyRole.TITLE_SMALL, id = "shared:upload-status")
    // Keep the same scrolling body and controls across widths. A short normal-text
    // confirmation can use its natural height; expanded content keeps the available cap.
    scrollBody {
        label(page.share.name, NativeTypographyRole.TITLE_MEDIUM)
        label("Destination: ${page.directory.name}")
        if (work.state in setOf(SharedUploadState.Browsing, SharedUploadState.Confirmation)) {
            work.maxFileBytes?.let { label("Maximum file size: ${formatTransferBytes(it)}", id = "shared:upload-limit") }
        }
        if (work.state == SharedUploadState.Browsing) {
            label("Choose the destination folder and enter a new filename, then select one local file.")
            filenameField(work.canPrepareSource && !work.busy) { name ->
                newName = name
                updateChooseButton(snapshot, ::prepare, emit)
            }
            actionRow("directory") {
                page.parent?.let { parent ->
                    val up = SharedFoldersIntent.ListUploadDirectory(snapshot.context, page.share.export, work.operationId,
                        work.operationRevision, parent.handle)
                    button("Up to ${parent.name}", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(up), click = { emit(up) })
                }
                val refresh = SharedFoldersIntent.ListUploadDirectory(snapshot.context, page.share.export, work.operationId,
                    work.operationRevision, page.directory.handle)
                button("Refresh folder", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(refresh), click = { emit(refresh) })
            }
            when (val entries = page.entries) {
                SharedFolderListing.Loading -> label("Loading destination folders...")
                is SharedFolderListing.Failed -> label("Destination folders are unavailable. Finish cleanup before checking again.")
                is SharedFolderListing.Ready -> {
                    if (entries.entries.isEmpty()) label("This folder is empty.")
                    entries.entries.forEach { entry ->
                        label(entry.name, NativeTypographyRole.TITLE_SMALL)
                        if (entry.directory) {
                            val open = SharedFoldersIntent.ListUploadDirectory(snapshot.context, page.share.export, work.operationId,
                                work.operationRevision, entry.handle)
                            button("Open folder", id = "shared:upload-item:${entry.handle}", description = "Open folder ${entry.name}; item ${entry.handle}",
                                tier = CenteralButtonTier.OUTLINED, enabled = snapshot.accepts(open), click = { emit(open) })
                        } else label("Existing file; cannot be replaced")
                    }
                    page.nextCursor?.let { cursor ->
                        val more = SharedFoldersIntent.ListUploadDirectory(snapshot.context, page.share.export, work.operationId,
                            work.operationRevision, page.directory.handle, cursor)
                        button("Load more", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(more), click = { emit(more) })
                    }
                }
            }
        }
        work.destinationName?.let { label("New file: $it", id = "shared:upload-destination") }
        work.capturedSize?.let { label("Selected file size: $it bytes") }
        if (work.state == SharedUploadState.Capturing) label("This reads the selected file locally. Nothing is added until you confirm.")
        if (work.state == SharedUploadState.Uploading) {
            work.recipientAcceptedBytes?.let { label("Recipient has accepted $it bytes. Waiting for the final result.") }
                ?: label("Waiting for the recipient's result.")
        }
        if (work.committed && !work.cleanupSettled) label("The recipient confirmed the file. Local cleanup is still pending.")
        if (work.state == SharedUploadState.RecoveryRequired) label("The original operation is retained. Check its result or finish cleanup; it will not be sent again automatically.")
        if (work.failed && work.state != SharedUploadState.Added)
            label("File additions could not finish the requested step.", error = true)
        button(if (details) "Hide details" else "Details", tier = CenteralButtonTier.TEXT, id = "shared:upload-details", click = { uploadDetails = if (details) null else work.operationId; redraw() })
        if (details) {
            if (work.state == SharedUploadState.Confirmation) work.capturedSha256?.let {
                label("SHA-256: $it", id = "shared:upload-sha256")
            }
            SharedFolderIdentity(page.share.export)
            label("Operation: ${work.operationId}")
        }
    }
    // The consequence and action remain together at large text, outside the listing scroll.
    if (work.state in setOf(SharedUploadState.Browsing, SharedUploadState.Confirmation))
        label("Adds a new file only. Existing files cannot be overwritten.", id = "shared:upload-no-overwrite")
    actionRow("upload") {
        if (snapshot.accepts(cancel)) button("Cancel", tier = CenteralButtonTier.OUTLINED, id = "shared:upload-cancel", click = { emit(cancel) })
        if (work.canReconcile && work.state in setOf(SharedUploadState.RecoveryRequired, SharedUploadState.Closing, SharedUploadState.Ended))
            button("Check result / finish cleanup", tier = CenteralButtonTier.OUTLINED, enabled = snapshot.accepts(reconcile), click = { emit(reconcile) })
        if (work.state == SharedUploadState.Browsing)
            button("Choose file...", enabled = snapshot.accepts(prepare()), id = "shared:upload-choose", click = { emit(prepare()) })
        if (work.state == SharedUploadState.Confirmation && work.pickerId != null) {
            val confirm = SharedFoldersIntent.ConfirmUpload(snapshot.context, page.share.export, work.operationId, work.operationRevision, work.pickerId)
            button("Add file", enabled = snapshot.accepts(confirm), id = "shared:upload-confirm", click = { emit(confirm) })
        }
        if (work.canDismiss) button("Back to shared folders", tier = CenteralButtonTier.TEXT, enabled = snapshot.accepts(dismiss), id = "shared:upload-dismiss", click = { emit(dismiss) })
    }
}
