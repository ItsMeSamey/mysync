package com.smallthingz.centeral.sharedfolders

import com.smallthingz.centeral.livefolder.FolderCatalogSnapshot
import com.smallthingz.centeral.livefolder.FolderRequesterReply
import com.smallthingz.centeral.livefolder.FolderRequesterTarget
import com.smallthingz.centeral.livefolder.SafCopyProcessPhase
import com.smallthingz.centeral.livefolder.SafCopyProcessView
import com.smallthingz.centeral.livefolder.SafCopyColdInventory
import com.smallthingz.centeral.livefolder.SafCopyColdStatus
import com.smallthingz.centeral.livefolder.SafCopyColdKind
import com.smallthingz.centeral.livefolder.SafCopyColdReason
import com.smallthingz.centeral.livefolder.SafCopyColdDiagnostic
import org.json.JSONObject

internal fun SafCopyColdInventory.sharedFoldersNotice(): String? = when {
    status == SafCopyColdStatus.Pending -> "Checking earlier Shared-folder browsing and copies..."
    else -> null // Historical settled records do not become new Saved notifications.
}

/** Presentation only: no operation ID, URI, recovered owner, or callable cleanup authority. */
internal data class SharedFoldersColdIssue(val kind: SafCopyColdKind, val reason: SafCopyColdReason, val count: Int,
    val diagnostic: SafCopyColdDiagnostic? = null)
internal data class SharedFoldersColdRecovery(val inventoryFailed: Boolean, val issues: List<SharedFoldersColdIssue>)

internal fun SafCopyColdInventory.sharedFoldersColdRecovery(): SharedFoldersColdRecovery? {
    if (status == SafCopyColdStatus.Pending || !admissionBlocked) return null
    return SharedFoldersColdRecovery(status == SafCopyColdStatus.Failed,
        entries.groupingBy { SharedFoldersColdIssue(it.kind, it.reason, 0, it.diagnostic) }.eachCount().entries
            .sortedWith(compareBy({ it.key.kind.ordinal }, { it.key.reason.ordinal },
                { it.key.diagnostic?.scope?.ordinal ?: -1 }, { it.key.diagnostic?.stage?.ordinal ?: -1 },
                { it.key.diagnostic?.failure?.ordinal ?: -1 }))
            .map { (key, count) -> key.copy(count = count) })
}

internal fun FolderRequesterTarget.sharedFolderExport() = SharedFolderExport(
    peerAccount, peerDevice, resource.appId, exportId, exportRevision,
    listOf(resource.appId, resource.resourceId, resource.publicKey).joinToString("") { "${it.length}:$it" },
)

internal fun FolderCatalogSnapshot.sharedFolderRows(): List<SharedFolderRow> = rows.map {
    SharedFolderRow(it.target.sharedFolderExport(), it.displayName, null,
        "Read-only access from this account", browseAllowed = true)
}

internal data class SharedFolderPageResult(
    val entries: SharedFolderListing<SharedFolderEntry>, val nextCursor: String?,
)

/** Decode the completed original request before acknowledging it. Handles are never paths. */
internal fun FolderRequesterReply.sharedFolderPage(previousCursor: String?): SharedFolderPageResult {
    require(requestId > 0 && results.size == 1)
    val result = results.single()
    fun JSONObject.exact(vararg fields: String) = require(keys().asSequence().toSet() == fields.toSet())
    fun JSONObject.string(field: String): String = (get(field) as? String) ?: error("Invalid folder response")
    fun id(value: String) = value.isNotEmpty() && value.length <= 128 && value.all {
        it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' || it == '_' || it == '-'
    }
    return when (result.string("kind")) {
        "entries" -> {
            result.exact("kind", "entries", "next_cursor")
            val values = result.getJSONArray("entries"); require(values.length() <= 32)
            val entries = List(values.length()) { index ->
                val row = values.getJSONObject(index); row.exact("handle", "name", "directory", "size")
                val handle = row.string("handle"); require(id(handle))
                val name = row.string("name")
                require(name.isNotEmpty() && name.toByteArray(Charsets.UTF_8).size <= 255 && name.none(Char::isISOControl))
                val directory = row.get("directory") as? Boolean ?: error("Invalid folder response")
                val size = if (row.isNull("size")) null else {
                    val value = row.get("size"); require(value is Int || value is Long)
                    (value as Number).toLong().also { require(it >= 0) }
                }
                SharedFolderEntry(handle, name, directory, size)
            }
            require(entries.map { it.handle }.toSet().size == entries.size)
            val cursor = if (result.isNull("next_cursor")) null else result.string("next_cursor").also {
                require(id(it) && it != previousCursor)
            }
            SharedFolderPageResult(SharedFolderListing.Ready(entries), cursor)
        }
        "failed" -> {
            result.exact("kind", "code")
            val reason = when (result.string("code")) {
                "unavailable" -> SharedFolderFailure.Unavailable
                "permission_lost" -> SharedFolderFailure.PermissionLost
                "changed" -> SharedFolderFailure.Changed
                "unsupported" -> SharedFolderFailure.Unsupported
                "io" -> SharedFolderFailure.Io
                "cancelled" -> SharedFolderFailure.Cancelled
                else -> error("Invalid folder response")
            }
            SharedFolderPageResult(SharedFolderListing.Failed(reason, retryAllowed = false), null)
        }
        else -> error("Unexpected folder response")
    }
}

internal fun SafCopyProcessView.localOperationSettled(): Boolean {
    val closure = requesterClosure ?: return false
    return canDismiss && workerOwnershipRetired && controllerTasksCompleted && foregroundReleased && closure.nativeTaskJoined &&
        closure.journalSettled && (closure.nativeOwnerAbsent || closure.localSessionClosed && closure.durableOperationRetired) &&
        (copyJoined == null || copyJoined.let { it.joinReceiptDurable && it.descriptorCloseDebt == 0 })
}

internal fun SafCopyProcessView.sharedFolderCatalogWork(): SharedFolderCatalogWork? {
    if (localOperationSettled() || controllerTasksCompleted && phase == SafCopyProcessPhase.Browsing && admissionOpen && catalog != null) return null
    return SharedFolderCatalogWork(operationId, phase == SafCopyProcessPhase.Stopping && !controllerTasksCompleted,
        stopRequested || phase == SafCopyProcessPhase.CleanupRequired || phase == SafCopyProcessPhase.Ended ||
            phase == SafCopyProcessPhase.Browsing && !admissionOpen)
}

internal fun SafCopyProcessView.sharedFolderBrowseStatus(reading: Boolean): SharedFolderBrowseStatus = when {
    localOperationSettled() -> SharedFolderBrowseStatus.Closed
    controllerTasksCompleted && (stopRequested || phase == SafCopyProcessPhase.Browsing && !admissionOpen) -> SharedFolderBrowseStatus.Uncertain
    phase == SafCopyProcessPhase.CleanupRequired || phase == SafCopyProcessPhase.Ended -> SharedFolderBrowseStatus.Uncertain
    phase == SafCopyProcessPhase.Stopping -> SharedFolderBrowseStatus.Closing
    phase == SafCopyProcessPhase.Opening -> SharedFolderBrowseStatus.Opening
    reading || !controllerTasksCompleted -> SharedFolderBrowseStatus.Reading
    else -> SharedFolderBrowseStatus.Ready
}

internal fun SafCopyProcessView.sharedFolderCopy(): SharedFolderCopy? {
    val request = pickerRequest ?: return null
    val target = checkNotNull(target)
    val original = request.binding
    require(original.owner == owner && original.operation == operationId && original.item == item &&
        original.peerAccount == target.peerAccount && original.peerDevice == target.peerDevice &&
        original.resource == target.resource && original.exportId == target.exportId && original.exportRevision == target.exportRevision)
    context?.let { require(it.owner == owner && it.session == original.session && it.peerAccount == original.peerAccount &&
        it.peerDevice == original.peerDevice && it.resource == original.resource && it.exportId == original.exportId &&
        it.exportRevision == original.exportRevision) }
    val joined = copyJoined?.also { require(it.binding == original) }
    val destination = joined?.destination
    val complete = joined?.sourceComplete
    val opened = copyRecovery?.also { require(it.binding == original) }?.source
    val settled = localOperationSettled()
    val completionMatches = complete != null && opened != null && complete.matches(opened)
    val destinationMatches = destination != null && complete != null && destination.outputClosed &&
        destination.readbackMatched && destination.size == complete.size && destination.sha256 == complete.sha256
    val evidence = SharedCopyUiEvidence(settled, completionMatches, destinationMatches,
        joined?.let { it.joinReceiptDurable && it.descriptorCloseDebt == 0 } == true,
        sourceSettlement?.finishAcknowledged == true,
        sourceSettlement?.closeAcknowledged == true || sourceCleanup?.let { it.tokenReplyObserved && it.closeReplyConsumed } == true)
    val state = when {
        phase == SafCopyProcessPhase.Saved && evidence.saved && joined?.failureClass == null && joined?.cancelled == false &&
            requesterClosure?.nativeOwnerAbsent == false -> SharedCopyState.Saved
        settled && (joined?.cancelled == true || copyRecovery?.phase == "picker_cancelled") -> SharedCopyState.Cancelled
        settled -> SharedCopyState.Failed
        controllerTasksCompleted && stopRequested -> SharedCopyState.Uncertain
        phase == SafCopyProcessPhase.CleanupRequired || phase == SafCopyProcessPhase.Ended || phase == SafCopyProcessPhase.Saved -> SharedCopyState.Uncertain
        phase == SafCopyProcessPhase.Stopping -> SharedCopyState.Cancelling
        phase == SafCopyProcessPhase.AwaitingDestination -> SharedCopyState.ChoosingDestination
        phase == SafCopyProcessPhase.SelectingDestination || phase == SafCopyProcessPhase.Copying -> SharedCopyState.Copying
        else -> SharedCopyState.IoPending
    }
    return SharedFolderCopy(operationId, original.item, request.displayName,
        if (resultSubmitted) "Selected document" else "Choose a destination", state,
        stagedBytes, opened?.size, evidence)
}
