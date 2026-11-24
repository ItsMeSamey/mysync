package com.smallthingz.centeral.sharedfolders

import com.smallthingz.centeral.livefolder.*

internal enum class SharedUploadState {
    Checking, Browsing, ChoosingSource, Capturing, Confirmation, Uploading, Closing, RecoveryRequired, Added, Ended,
}

/** Presentation of an original upload owner. Local capture and bytes accepted are never a commit. */
internal data class SharedFolderUploadWork(
    val operationId: String,
    val operationRevision: Long,
    val state: SharedUploadState,
    val destinationName: String?,
    val pickerId: String?,
    val capturedSize: Long?,
    val capturedSha256: String?,
    val recipientAcceptedBytes: Long?,
    val committed: Boolean,
    val cleanupSettled: Boolean,
    val canPrepareSource: Boolean,
    val canConfirm: Boolean,
    val canReconcile: Boolean,
    val canDismiss: Boolean,
    val busy: Boolean,
    val maxFileBytes: Long?,
    val failed: Boolean,
) {
    init {
        require(state != SharedUploadState.Added || committed && cleanupSettled)
        require(!canDismiss || cleanupSettled)
        require(!canConfirm || capturedSize != null && capturedSha256 != null && pickerId != null)
    }
}

internal fun SafUploadProcessView.sharedFolderUploadWork(): SharedFolderUploadWork {
    val request = pickerRequest?.takeIf {
        operationId == owner.nonce && it.claim.owner == owner && it.claim.target == target &&
            context?.let { original -> original.owner == owner && original.target == target && original.session == it.claim.session } == true
    }
    val capability = capabilities?.takeIf { limits -> context?.let { original ->
        limits.maxFileBytes <= original.profile.maxFileBytes && limits.maxChunkBytes <= original.profile.maxChunkBytes
    } == true }
    val captured = request != null && capturedSize != null && capturedSha256 != null && sourceJoined &&
        capability?.let { capturedSize in 0..it.maxFileBytes } == true
    val exactIntent = uploadIntent?.takeIf {
        captured && request != null && it.parent == request.parent && it.name == request.newName &&
            it.size == capturedSize && it.sha256 == capturedSha256
    }
    val originalReceipt = receipt?.takeIf { it.operation == remoteOperation && it.intent == exactIntent }
    val committed = originalReceipt?.let {
        it.phase == SafUploadRemotePhase.Committed && it.bytes == it.intent.size && it.sha256 == it.intent.sha256
    } == true
    val closed = requesterClosure?.let {
        it.nativeTaskJoined && it.journalSettled &&
            (it.nativeOwnerAbsent || it.localSessionClosed && it.durableOperationRetired)
    } == true
    val remoteSettled = remoteOperation == null || localBeginNotEntered || remoteNotAdmitted ||
        originalReceipt?.terminal == true && receiptForgotten
    val settled = canDismiss && controllerTasksCompleted && processJournalSettled && foregroundReleased &&
        (sourceJoined || sourceAbsent) && localSourceRetired && closed && remoteSettled
    val state = when (phase) {
        SafUploadProcessPhase.Opening -> SharedUploadState.Checking
        SafUploadProcessPhase.Browsing -> SharedUploadState.Browsing
        SafUploadProcessPhase.AwaitingSource -> SharedUploadState.ChoosingSource
        SafUploadProcessPhase.Capturing -> SharedUploadState.Capturing
        SafUploadProcessPhase.AwaitingConfirmation -> SharedUploadState.Confirmation
        SafUploadProcessPhase.Uploading -> SharedUploadState.Uploading
        SafUploadProcessPhase.Stopping -> SharedUploadState.Closing
        SafUploadProcessPhase.CleanupRequired -> SharedUploadState.RecoveryRequired
        SafUploadProcessPhase.Added -> if (committed && settled) SharedUploadState.Added else SharedUploadState.RecoveryRequired
        SafUploadProcessPhase.Ended -> SharedUploadState.Ended
    }
    return SharedFolderUploadWork(operationId, revision, state, request?.newName, request?.claim?.pickerId,
        capturedSize.takeIf { captured }, capturedSha256.takeIf { captured }, originalReceipt?.bytes,
        committed, settled, canPrepareSource && admissionOpen && capability != null,
        canConfirm && captured && request != null && admissionOpen,
        canReconcile, canDismiss && settled, !controllerTasksCompleted, capability?.maxFileBytes, failureClass != null)
}
