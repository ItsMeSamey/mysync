package com.smallthingz.centeral.sharedfolders

import com.smallthingz.centeral.livefolder.SafExportOwner
import com.smallthingz.centeral.livefolder.SafExportRuntimeView
import com.smallthingz.centeral.livefolder.SafExportStatus
import com.smallthingz.centeral.livefolder.SafProviderClosureKind

/** Maps observed original-Runtime cleanup, never the persisted phase or the current global Runtime.
 * This primitive owner has no visitor/copy destination transaction; all new-work capabilities stay absent. */
internal fun SafExportRuntimeView.sharedFoldersHostState(
    snapshotRevision: Long,
    currentOwner: SafExportOwner?,
    deviceName: String?,
    accessContext: String,
): SharedFoldersHostState {
    require(snapshotRevision >= 0)
    val closureKind = when (providerClosureKind) {
        SafProviderClosureKind.Pending -> SharedFoldersProviderClosureKind.Pending
        SafProviderClosureKind.NoNativeOwner -> SharedFoldersProviderClosureKind.NoNativeOwner
        SafProviderClosureKind.NoApprovalEntered -> SharedFoldersProviderClosureKind.NoApprovalEntered
        SafProviderClosureKind.OriginalProviderJoined -> SharedFoldersProviderClosureKind.OriginalProviderJoined
    }
    val providerClosed = when (providerClosureKind) {
        SafProviderClosureKind.Pending -> false
        SafProviderClosureKind.NoNativeOwner -> true
        SafProviderClosureKind.NoApprovalEntered, SafProviderClosureKind.OriginalProviderJoined -> providerJoined
    }
    val terminal = status == SafExportStatus.Settled && localIoJoined && hostPumpJoined && copyOwnersJoined && providerClosed && reservationSettled &&
        foregroundReleased && !pendingNativeInvocation && activeTicket == null
    val display = when {
        terminal -> SharedFolderOwnerState.Stopped
        hostPumpFailure != null -> SharedFolderOwnerState.Uncertain
        pendingNativeInvocation -> SharedFolderOwnerState.Uncertain
        status == SafExportStatus.Settled && (!localIoJoined || !hostPumpJoined || !copyOwnersJoined) -> SharedFolderOwnerState.IoPending
        status == SafExportStatus.Settled && !providerClosed -> SharedFolderOwnerState.ProviderPending
        status == SafExportStatus.Settled -> SharedFolderOwnerState.SettlementPending
        else -> when (status) {
            SafExportStatus.Reserved, SafExportStatus.Reviewed -> SharedFolderOwnerState.ReviewPending
            SafExportStatus.Active -> if (published) SharedFolderOwnerState.Sharing else SharedFolderOwnerState.Starting
            SafExportStatus.Stopping -> SharedFolderOwnerState.StopRequested
            SafExportStatus.IoPending -> SharedFolderOwnerState.IoPending
            SafExportStatus.ProviderPending -> if (localIoJoined) SharedFolderOwnerState.ProviderPending else SharedFolderOwnerState.IoPending
            SafExportStatus.Uncertain -> SharedFolderOwnerState.Uncertain
            SafExportStatus.Settled -> error("Handled above")
        }
    }
    val row = SharedFolderRow(record.sharedFolderExport(), record.label, deviceName, accessContext,
        ownerState = display, browseAllowed = false)
    return SharedFoldersHostState(
        ui = SharedFoldersSnapshot(
            context = SharedFoldersContext(record.owner.sharedFoldersOwner(), snapshotRevision),
            currentOwner = currentOwner?.sharedFoldersOwner(),
            page = SharedFoldersPage.Overview(SharedFolderListing.Ready(listOf(row)),
                SharedFolderListing.Failed(SharedFolderFailure.Unsupported)),
            availability = SharedFoldersAvailability.Unavailable,
        ),
        capabilities = emptySet(), // copySupported alone supplies neither a destination owner nor its commit receipt.
        retainedWork = !terminal,
        cleanupEvidence = SharedFoldersCleanupEvidence(localIoJoined, providerJoined, reservationSettled,
            foregroundReleased, pendingNativeInvocation, activeTicket, closureKind, hostPumpJoined, hostPumpFailure, copyOwnersJoined),
    )
}
