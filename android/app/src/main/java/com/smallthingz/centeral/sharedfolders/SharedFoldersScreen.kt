package com.smallthingz.centeral.sharedfolders

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.Checkbox
import androidx.compose.ui.semantics.Role
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.withFrameNanos
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.layout.onPlaced
import androidx.compose.ui.platform.LocalInputModeManager
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.Constraints
import androidx.compose.ui.unit.constrainHeight
import androidx.compose.ui.unit.constrainWidth
import androidx.compose.ui.unit.dp
import androidx.compose.ui.text.style.TextOverflow
import com.smallthingz.centeral.transfer.LocalFilesTabInputEpoch

private data class SharedFolderReturnFocus(val context: SharedFoldersContext, val controlId: String, val input: Any)
private data class SharedFolderReviewFocus(val owner: SharedFoldersOwner, val draftId: String, val input: Any)
private data class SharedFolderPolicyFocus(val owner: SharedFoldersOwner, val export: SharedFolderExport, val input: Any)
private data class SharedFolderPolicyReturn(val owner: SharedFoldersOwner, val controlId: String, val input: Any)
private data class SharedFolderUploadOrigin(val catalogOwner: SharedFoldersOwner, val export: SharedFolderExport,
    val operationId: String? = null, val uploadOwner: SharedFoldersOwner? = null)
private data class SharedFolderUploadEntryFocus(val origin: SharedFolderUploadOrigin, val input: Any)
private data class SharedFolderUploadActionFocus(val owner: SharedFoldersOwner, val export: SharedFolderExport,
    val operationId: String, val input: Any)
private data class SharedFolderUploadReturnFocus(val origin: SharedFolderUploadOrigin, val input: Any)
internal fun sharedFolderControlId(action: String, export: SharedFolderExport): String =
    action + listOf(export.accountId, export.deviceId, export.appId, export.exportId, export.exportRevision.toString(), export.resourceBinding)
        .joinToString(separator = "") { ":${it.length}:$it" }

/** Presentation only; mounted operations are dispatched through the retained controller. */
@Composable
@OptIn(ExperimentalLayoutApi::class)
internal fun SharedFoldersScreen(snapshot: SharedFoldersSnapshot, onIntent: (SharedFoldersIntent) -> Unit, modifier: Modifier = Modifier) {
    val current by rememberUpdatedState(snapshot)
    val send by rememberUpdatedState(onIntent)
    val overviewScroll = rememberScrollState()
    val inputEpoch = LocalFilesTabInputEpoch.current
    val inputMode = LocalInputModeManager.current
    val view = LocalView.current
    var pendingReturn by remember { mutableStateOf<SharedFolderReturnFocus?>(null) }
    var pendingReviewFocus by remember { mutableStateOf<SharedFolderReviewFocus?>(null) }
    var pendingPolicyFocus by remember { mutableStateOf<SharedFolderPolicyFocus?>(null) }
    var pendingPolicyReturn by remember { mutableStateOf<SharedFolderPolicyReturn?>(null) }
    var policyEntryOwner by remember { mutableStateOf<SharedFoldersOwner?>(null) }
    var uploadOrigin by remember { mutableStateOf<SharedFolderUploadOrigin?>(null) }
    var pendingUploadEntry by remember { mutableStateOf<SharedFolderUploadEntryFocus?>(null) }
    var pendingUploadAction by remember { mutableStateOf<SharedFolderUploadActionFocus?>(null) }
    var pendingUploadReturn by remember { mutableStateOf<SharedFolderUploadReturnFocus?>(null) }
    var focused by remember { mutableStateOf<String?>(null) }
    var details by remember(snapshot.context) { mutableStateOf<SharedFolderExport?>(null) }
    val emit: (SharedFoldersIntent) -> Unit = { intent -> if (current.accepts(intent)) send(intent) }
    val keyFinished by rememberUpdatedState<() -> Unit>({
        // Removing Review can relocate focus without input. Only the original key epoch may restore Cancel;
        // a later key or pointer interaction must never renew that intention.
        pendingReviewFocus?.let { pending ->
            val page = current.page as? SharedFoldersPage.Review
            pendingReviewFocus = if (current.context.owner == pending.owner && page?.draftId == pending.draftId &&
                view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard &&
                inputEpoch?.current === pending.input) pending else null
        }
        pendingPolicyFocus?.let { pending ->
            val page = current.page as? SharedFoldersPage.Access
            if (current.context.owner != pending.owner || page?.share?.export != pending.export ||
                inputEpoch?.current !== pending.input || !view.hasWindowFocus() || inputMode.inputMode != InputMode.Keyboard) pendingPolicyFocus = null
        }
        pendingPolicyReturn?.let { pending -> if (inputEpoch?.current !== pending.input) pendingPolicyReturn = null }
        pendingUploadEntry?.let { if (inputEpoch?.current !== it.input || !view.hasWindowFocus() || inputMode.inputMode != InputMode.Keyboard) pendingUploadEntry = null }
        pendingUploadAction?.let { if (inputEpoch?.current !== it.input || !view.hasWindowFocus() || inputMode.inputMode != InputMode.Keyboard) pendingUploadAction = null }
        pendingUploadReturn?.let { if (inputEpoch?.current !== it.input || !view.hasWindowFocus() || inputMode.inputMode != InputMode.Keyboard) pendingUploadReturn = null }
        pendingReturn?.let { pending ->
            pendingReturn = if (current.context == pending.context && view.hasWindowFocus() &&
                inputMode.inputMode == InputMode.Keyboard && inputEpoch != null &&
                focused in setOf("shared:back", "shared:cancel-draft", pending.controlId)) pending.copy(input = inputEpoch.current)
            else null
        }
    })
    DisposableEffect(inputEpoch) {
        val registration = inputEpoch?.observe({ keyFinished() }, { pendingReturn = null; pendingReviewFocus = null; pendingPolicyFocus = null; pendingPolicyReturn = null; pendingUploadEntry = null; pendingUploadAction = null; pendingUploadReturn = null })
        onDispose { registration?.close(); pendingReturn = null; pendingReviewFocus = null; pendingPolicyFocus = null; pendingPolicyReturn = null; pendingUploadEntry = null; pendingUploadAction = null; pendingUploadReturn = null }
    }
    fun focusModifier(id: String): Modifier = Modifier.onFocusChanged { state ->
        if (state.isFocused) focused = id else if (focused == id) focused = null
    }.testTag(id)
    fun returnFocusTo(id: String) {
        pendingReturn = if (inputEpoch != null && view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard)
            SharedFolderReturnFocus(snapshot.context, id, inputEpoch.current) else null
    }
    @Composable
    fun restoringFocus(id: String, enabled: Boolean): Modifier {
        val requester = remember(id) { FocusRequester() }
        return Modifier.focusRequester(requester).then(focusModifier(id)).onPlaced { coordinates ->
            val pending = pendingReturn
            pendingUploadReturn?.takeIf { sharedFolderControlId("check-additions", it.origin.export) == id }?.let { upload ->
                pendingUploadReturn = null
                val check = SharedFoldersIntent.CheckFileAdditions(current.context, upload.origin.export)
                if (enabled && coordinates.isAttached && current.context.owner == upload.origin.catalogOwner &&
                    inputEpoch?.current === upload.input && current.accepts(check) && view.hasWindowFocus() &&
                    inputMode.inputMode == InputMode.Keyboard) requester.requestFocus()
            }
            pendingPolicyReturn?.takeIf { it.controlId == id }?.let { policy ->
                pendingPolicyReturn = null
                if (enabled && coordinates.isAttached && current.context.owner == policy.owner && inputEpoch?.current === policy.input &&
                    view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard) requester.requestFocus()
            }
            if (pending?.controlId == id) {
                pendingReturn = null
                if (enabled && coordinates.isAttached && current.context == pending.context && inputEpoch?.current === pending.input &&
                    view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard) requester.requestFocus()
            }
        }
    }
    Column(modifier.fillMaxSize()) {
        Text("Shared folders", style = MaterialTheme.typography.titleLarge)
        Text("Account: ${snapshot.context.owner.accountId.take(12)}", style = MaterialTheme.typography.bodySmall)
        if (snapshot.availability != SharedFoldersAvailability.Ready) {
            Text("New folder actions are unavailable while this work finishes.", Modifier.padding(vertical = 12.dp))
            // Retained cleanup stays visible after admission is lost.
        }
        if (snapshot.currentOwner != snapshot.context.owner) {
            Text(SharedFolderFailure.AccountChanged.message, color = MaterialTheme.colorScheme.error)
        }
        when (val page = snapshot.page) {
            is SharedFoldersPage.Overview -> Column(
                Modifier.weight(1f).fillMaxWidth().verticalScroll(overviewScroll),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Text("Browse current files from another device, or share a folder from this device.")
                page.catalogWork?.let { work ->
                    Text(if (work.closing) "Closing the folder list..." else if (work.needsCleanup)
                        "The folder list needs cleanup before it can be refreshed." else "Opening the folder list...")
                    val action = if (work.needsCleanup) SharedFoldersIntent.FinishCatalogCleanup(snapshot.context, work.operationId)
                        else SharedFoldersIntent.CancelCatalog(snapshot.context, work.operationId)
                    if (snapshot.accepts(action)) TextButton(onClick = { emit(action) }, modifier = Modifier.heightIn(min = 48.dp)) {
                        Text(if (work.needsCleanup) "Finish cleanup" else "Cancel")
                    }
                }
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(onClick = { emit(SharedFoldersIntent.SelectFolder(snapshot.context)) }, enabled = snapshot.accepts(SharedFoldersIntent.SelectFolder(snapshot.context)),
                        modifier = restoringFocus("shared:select", snapshot.accepts(SharedFoldersIntent.SelectFolder(snapshot.context))).heightIn(min = 48.dp)) { Text("Share folder...") }
                    TextButton(onClick = { emit(SharedFoldersIntent.Refresh(snapshot.context)) }, enabled = snapshot.accepts(SharedFoldersIntent.Refresh(snapshot.context)),
                        modifier = focusModifier("shared:refresh").heightIn(min = 48.dp)) { Text("Refresh") }
                }
                Text("Shared from this device", style = MaterialTheme.typography.titleMedium)
                if (SharedFoldersCapability.Start !in snapshot.capabilities) {
                    Text("Sharing a new folder is unavailable until the current work is ready.")
                }
                SharedListing(page.own, "No folders are shared from this device.") { row ->
                    key(row.export) {
                        SharedFolderCard(row, details == row.export, { details = if (details == row.export) null else row.export }) {
                            if (row.ownerState == SharedFolderOwnerState.Sharing) {
                                val manage = SharedFoldersIntent.ManageAccess(snapshot.context, row.export)
                                OutlinedButton(onClick = { policyEntryOwner = snapshot.context.owner; emit(manage) }, enabled = snapshot.accepts(manage),
                                    modifier = restoringFocus(sharedFolderControlId("manage", row.export), snapshot.accepts(manage)).heightIn(min = 48.dp)) { Text("Manage access") }
                            }
                            if (row.ownerState in setOf(SharedFolderOwnerState.Sharing, SharedFolderOwnerState.Starting, SharedFolderOwnerState.ReviewPending)) {
                                val action = SharedFoldersIntent.Stop(snapshot.context, row.export)
                                OutlinedButton(onClick = { emit(action) }, enabled = snapshot.accepts(action),
                                    modifier = focusModifier(sharedFolderControlId("stop", row.export)).heightIn(min = 48.dp)) {
                                    Text(if (row.ownerState == SharedFolderOwnerState.Sharing) "Stop sharing" else "Cancel sharing")
                                }
                            }
                            val cleanup = SharedFoldersIntent.FinishSharingCleanup(snapshot.context, row.export)
                            if (snapshot.accepts(cleanup)) {
                                OutlinedButton(onClick = { emit(cleanup) },
                                    modifier = focusModifier(sharedFolderControlId("cleanup", row.export)).heightIn(min = 48.dp)) { Text("Finish cleanup") }
                            }
                        }
                    }
                }
                Text("Available to you", style = MaterialTheme.typography.titleMedium)
                SharedListing(page.available, "No shared folders are available in this list.") { row ->
                    key(row.export) {
                        val action = SharedFoldersIntent.Browse(snapshot.context, row.export)
                        SharedFolderCard(row, details == row.export, { details = if (details == row.export) null else row.export }) {
                            OutlinedButton(onClick = { emit(action) }, enabled = snapshot.accepts(action), modifier =
                                restoringFocus(sharedFolderControlId("browse", row.export), snapshot.accepts(action)).heightIn(min = 48.dp)) { Text("Browse") }
                            if (SharedFoldersCapability.CheckAdditions in snapshot.capabilities) {
                                val check = SharedFoldersIntent.CheckFileAdditions(snapshot.context, row.export)
                                val checkId = sharedFolderControlId("check-additions", row.export)
                                OutlinedButton(onClick = {
                                    if (current.accepts(check)) {
                                        val origin = SharedFolderUploadOrigin(snapshot.context.owner, row.export)
                                        uploadOrigin = origin
                                        pendingUploadEntry = if (focused == checkId && inputEpoch != null && view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard)
                                            SharedFolderUploadEntryFocus(origin, inputEpoch.current) else null
                                        emit(check)
                                    }
                                }, enabled = snapshot.accepts(check), modifier =
                                    restoringFocus(checkId, snapshot.accepts(check)).heightIn(min = 48.dp)) { Text("Check file additions") }
                            }
                        }
                        if (!row.browseAllowed && row.unavailableReason == null) Text("Browsing is not currently available.")
                    }
                }
            }
            is SharedFoldersPage.Upload -> {
                val footerFocus = remember(page.work.operationId) { FocusRequester() }
                LaunchedEffect(page.work.operationId, page.work.state, page.work.canDismiss) {
                    val origin = uploadOrigin
                    if (origin != null && origin.export == page.share.export &&
                        origin.catalogOwner.copy(runtimeNonce = current.context.owner.runtimeNonce) == current.context.owner &&
                        (origin.operationId == null || origin.operationId == page.work.operationId && origin.uploadOwner == current.context.owner)) {
                        uploadOrigin = origin.copy(operationId = page.work.operationId, uploadOwner = current.context.owner)
                    }
                    val entry = pendingUploadEntry
                    val action = pendingUploadAction
                    if (entry != null || action != null) {
                        withFrameNanos { }
                        fun consumeFocusIntention() {
                            if (pendingUploadEntry === entry) pendingUploadEntry = null
                            if (pendingUploadAction === action) pendingUploadAction = null
                        }
                        val live = current.page as? SharedFoldersPage.Upload
                        val exactEntry = entry != null && uploadOrigin?.let {
                            it.catalogOwner == entry.origin.catalogOwner && it.export == entry.origin.export &&
                                it.operationId == page.work.operationId && it.uploadOwner == current.context.owner
                        } == true
                        val exactAction = action != null && action.owner == current.context.owner &&
                            action.export == page.share.export && action.operationId == page.work.operationId
                        val input = if (exactAction) action?.input else if (exactEntry) entry?.input else null
                        val safeAction = if (live?.work?.canDismiss == true)
                            SharedFoldersIntent.DismissUpload(current.context, page.share.export, page.work.operationId)
                        else SharedFoldersIntent.CancelUpload(current.context, page.share.export, page.work.operationId)
                        if (live == null || live.work.operationId != page.work.operationId || live.share.export != page.share.export ||
                            input == null || inputEpoch?.current !== input || !view.hasWindowFocus() || inputMode.inputMode != InputMode.Keyboard) {
                            consumeFocusIntention()
                        } else if (current.accepts(safeAction)) {
                            consumeFocusIntention(); footerFocus.requestFocus()
                        }
                    }
                }
                val uploadEmit: (SharedFoldersIntent) -> Unit = { intent ->
                    if (current.accepts(intent)) {
                        if (intent is SharedFoldersIntent.ConfirmUpload) {
                            pendingUploadAction = if (focused == "shared:upload-confirm" && inputEpoch != null &&
                                view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard)
                                SharedFolderUploadActionFocus(current.context.owner, page.share.export, page.work.operationId, inputEpoch.current) else null
                        }
                        if (intent is SharedFoldersIntent.DismissUpload) {
                            val origin = uploadOrigin?.takeIf { it.operationId == page.work.operationId &&
                                it.uploadOwner == current.context.owner && it.export == page.share.export }
                            pendingUploadReturn = if (origin != null && focused == "shared:upload-dismiss" && inputEpoch != null &&
                                view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard)
                                SharedFolderUploadReturnFocus(origin, inputEpoch.current) else null
                        }
                        emit(intent)
                    }
                }
                SharedFolderUploadScreen(page, snapshot, uploadEmit, footerFocus, ::focusModifier)
            }
            is SharedFoldersPage.Review -> {
                var localDetails by remember(page.draftId) { mutableStateOf(false) }
                val reviewScroll = key(page.draftId, page.stage) { rememberScrollState() }
                val cancelFocus = remember(page.draftId) { FocusRequester() }
                LaunchedEffect(page.draftId, page.stage, page.busy) {
                    if (page.stage == SharedFolderReviewStage.Confirmation && !page.busy) {
                        withFrameNanos { }
                        val pending = pendingReviewFocus
                        pendingReviewFocus = null
                        if (pending != null && pending.owner == current.context.owner && pending.draftId == page.draftId &&
                            inputEpoch?.current === pending.input && current.accepts(SharedFoldersIntent.CancelDraft(current.context, page.draftId)) &&
                            view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard) cancelFocus.requestFocus()
                    }
                }
                Column(Modifier.weight(1f).fillMaxWidth().verticalScroll(reviewScroll), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Text(when (page.stage) {
                        SharedFolderReviewStage.Recipients -> "Choose who can read this folder"
                        SharedFolderReviewStage.Confirmation -> "Review folder sharing"
                        SharedFolderReviewStage.Cleanup -> "Finishing folder cleanup"
                        else -> "Share a folder"
                    }, style = MaterialTheme.typography.titleMedium)
                    Text(page.folderName, style = MaterialTheme.typography.titleLarge)
                    Text("Read-only")
                    Text("This share cannot accept edits.")
                    when (page.stage) {
                        SharedFolderReviewStage.Picker -> Text("Choose a folder in the folder picker. Returning here does not choose another folder.")
                        SharedFolderReviewStage.Preparing -> Text("Preparing the selected folder...")
                        SharedFolderReviewStage.Recipients -> {
                            val own = SharedFoldersIntent.SelectRecipient(snapshot.context, page.draftId, null)
                            OutlinedButton(onClick = { emit(own) }, enabled = snapshot.accepts(own),
                                modifier = focusModifier("shared:recipient:own").heightIn(min = 48.dp)) {
                                Text(if (page.selectedGroupId == null) "Selected: My linked devices" else "My linked devices")
                            }
                            Text("Choose access for your linked devices and, optionally, one existing group.")
                            page.groups.forEach { group -> key(group.id, group.revision) {
                                val choose = SharedFoldersIntent.SelectRecipient(snapshot.context, page.draftId, group.id)
                                OutlinedButton(onClick = { emit(choose) }, enabled = snapshot.accepts(choose),
                                    modifier = focusModifier("shared:recipient:${group.id}").heightIn(min = 48.dp)) {
                                    Text(if (page.selectedGroupId == group.id) "Selected: ${group.name}" else group.name)
                                }
                                if (localDetails) Text("Group: ${group.id}", style = MaterialTheme.typography.bodySmall)
                                group.members.forEach { Text(it.label, style = MaterialTheme.typography.bodySmall) }
                            } }
                            Text("Group roles stay unchanged. Review checks this group's current membership before Start.")
                            if (page.policyChoices.isNotEmpty()) {
                                Text("Folder read access", style = MaterialTheme.typography.titleSmall)
                                page.policyChoices.forEach { choice -> key(choice.accountId) {
                                    val select = SharedFoldersIntent.SelectDraftPolicyRead(snapshot.context, page.draftId, choice.accountId, !choice.read)
                                    OutlinedButton(onClick = { emit(select) }, enabled = snapshot.accepts(select),
                                        modifier = focusModifier("shared:policy-draft:${choice.accountId}").heightIn(min = 48.dp)) {
                                        Text("${if (choice.read) "Read allowed" else "No read access"}: ${choice.name ?: "Account ${choice.accountId.take(12)}"}")
                                    }
                                } }
                                Text("Writing is unavailable. These choices apply only to this folder.")
                                Text("Account and group rules add together. Turning off one rule does not remove access granted by another. Turn off folder reading to deny all reads.")
                            }
                        }
                        SharedFolderReviewStage.Confirmation, SharedFolderReviewStage.Starting -> {
                            if (page.policyPreview != null) {
                                SharedFolderPolicyAudience(page.policyPreview)
                            } else {
                                Text("Shared with", style = MaterialTheme.typography.titleSmall)
                                Text("Your linked devices")
                                if (page.linkedDevices.isEmpty()) Text("No linked devices were listed in this review.")
                                page.linkedDevices.forEach { Text(it) }
                                if (page.recipients.isEmpty()) Text("No group access is included.")
                                page.recipients.forEach { recipient ->
                                    Text(recipient.label)
                                    recipient.groupId?.let { Text("Group: $it", style = MaterialTheme.typography.bodySmall) }
                                }
                                if (page.connectedAccounts.isNotEmpty()) {
                                    Text("Currently connected group accounts")
                                    page.connectedAccounts.forEach { Text(it, style = MaterialTheme.typography.bodySmall) }
                                }
                                if (!page.remoteDeviceInventoryComplete)
                                    Text("Connected accounts are not a complete list of the group's devices. Offline members may connect later.")
                                Text("Start uses this review. If access changes, review the folder again; it will not silently add recipients.")
                            }
                        }
                        SharedFolderReviewStage.Cleanup -> Text("This folder has not finished closing. Keep its cleanup here before sharing it again.")
                    }
                    if (page.policyPreview == null && page.stage != SharedFolderReviewStage.Recipients) {
                        Text("From this device: ${snapshot.context.owner.deviceId}")
                        Text("Account: ${snapshot.context.owner.accountId}")
                    }
                    TextButton(onClick = { localDetails = !localDetails },
                        modifier = focusModifier("shared:local-folder-details").heightIn(min = 48.dp)) {
                        Text(if (localDetails) "Hide selected folder details" else "Selected folder details")
                    }
                    if (localDetails) {
                        Text("Local folder: ${page.localLocation}", style = MaterialTheme.typography.bodySmall)
                        if (page.policyPreview != null || page.stage == SharedFolderReviewStage.Recipients) {
                            Text("From this device: ${snapshot.context.owner.deviceId}")
                            Text("Account: ${snapshot.context.owner.accountId}")
                        }
                        if (page.stage == SharedFolderReviewStage.Recipients) page.groups.forEach { group ->
                            Text("Group: ${group.id}", style = MaterialTheme.typography.bodySmall)
                            group.members.forEach { Text("Account: ${it.accountId}", style = MaterialTheme.typography.bodySmall) }
                        }
                    }
                    page.failure?.let { Text("This folder could not finish the requested step. Finish cleanup before trying again.", color = MaterialTheme.colorScheme.error) }
                    if (page.busy) Text(if (page.starting) "Starting sharing..." else "Finishing the requested step...")
                }
                // Confirmation and cancellation stay outside the recipient/audience scroll at large text sizes.
                FlowRow(Modifier.fillMaxWidth().padding(top = 8.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    val cancel = SharedFoldersIntent.CancelDraft(snapshot.context, page.draftId)
                    TextButton(onClick = { returnFocusTo("shared:select"); emit(cancel) }, enabled = snapshot.accepts(cancel),
                        modifier = Modifier.focusRequester(cancelFocus).then(focusModifier("shared:cancel-draft")).heightIn(min = 48.dp)) {
                        Text(if (page.stage == SharedFolderReviewStage.Cleanup) "Finish cleanup" else "Cancel")
                    }
                    if (page.stage == SharedFolderReviewStage.Recipients) {
                        val review = SharedFoldersIntent.ReviewRecipients(snapshot.context, page.draftId)
                        Button(onClick = {
                            pendingReviewFocus = if (focused == "shared:review" && inputEpoch != null && view.hasWindowFocus() &&
                                inputMode.inputMode == InputMode.Keyboard) SharedFolderReviewFocus(snapshot.context.owner, page.draftId, inputEpoch.current) else null
                            emit(review)
                        }, enabled = snapshot.accepts(review),
                            modifier = focusModifier("shared:review").heightIn(min = 48.dp)) { Text("Review access") }
                    } else if (page.stage in setOf(SharedFolderReviewStage.Confirmation, SharedFolderReviewStage.Starting)) {
                        val start = SharedFoldersIntent.Start(snapshot.context, page.draftId)
                        Button(onClick = { emit(start) }, enabled = snapshot.accepts(start),
                            modifier = focusModifier("shared:start").heightIn(min = 48.dp)) { Text("Start sharing") }
                    }
                }
            }
            is SharedFoldersPage.Access -> {
                val scroll = rememberScrollState()
                val closeFocus = remember(page.share.export) { FocusRequester() }
                var policyHelp by remember(snapshot.context.owner, page.share.export) { mutableStateOf(false) }
                LaunchedEffect(page.share.export, page.canApply, page.busy) {
                    if (page.canApply && !page.busy) {
                        withFrameNanos { }
                        val pending = pendingPolicyFocus;pendingPolicyFocus = null
                        if (pending != null && pending.owner == current.context.owner && pending.export == page.share.export &&
                            inputEpoch?.current === pending.input && view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard) closeFocus.requestFocus()
                    }
                }
                Column(Modifier.weight(1f).fillMaxWidth().verticalScroll(scroll), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text("Manage folder access", style = MaterialTheme.typography.titleMedium)
                    Text(page.share.name, style = MaterialTheme.typography.titleLarge)
                    Text("Folder permissions / Read-only", style = MaterialTheme.typography.titleSmall,
                        modifier = Modifier.semantics { heading() })
                    val firstAudienceChoice = page.choices.firstOrNull { it.accountId != POLICY_READ_CEILING }?.accountId
                    page.choices.forEach { choice -> key(choice.accountId) {
                        if (choice.accountId == firstAudienceChoice) {
                            Text("Accounts and groups", style = MaterialTheme.typography.titleSmall,
                                modifier = Modifier.semantics { heading() })
                            Text("Any selected rule may allow access.", style = MaterialTheme.typography.bodySmall)
                        }
                        val select = page.policyRevision?.let { SharedFoldersIntent.SelectPolicyRead(snapshot.context, page.share.export, it, choice.accountId, !choice.read) }
                        Row(focusModifier("shared:policy-account:${choice.accountId}").fillMaxWidth().heightIn(min = 48.dp)
                            .toggleable(value = choice.read, enabled = select != null && snapshot.accepts(select), role = Role.Checkbox,
                                onValueChange = { select?.let(emit) }).padding(vertical = 6.dp),
                            horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            Checkbox(choice.read, onCheckedChange = null, enabled = select != null && snapshot.accepts(select))
                            Text(choice.name ?: "Account ${choice.accountId.take(12)}", modifier = Modifier.weight(1f))
                        }
                        if (choice.accountId == POLICY_READ_CEILING) Text("Off denies all folder reads.", style = MaterialTheme.typography.bodySmall)
                        if (choice.unavailable) Text("This rule is no longer available. You may remove it.")
                        if (choice.retainedWrite) Text("An existing request for write access is retained until this rule is turned off. Writing remains unavailable.")
                    } }
                    page.preview?.let { SharedFolderPolicyAudience(it) }
                    TextButton(onClick = { policyHelp = !policyHelp }, modifier = focusModifier("shared:policy-help")) {
                        Text(if (policyHelp) "Hide access explanation" else "How access rules combine")
                    }
                    if (policyHelp) Text("These rules apply only to this folder; group roles stay unchanged. Group rules follow current and future membership. Removing one rule does not remove access through another. Device and resource permissions still limit access. Writing remains unavailable.",
                        style = MaterialTheme.typography.bodySmall)
                    if (page.busy) Text("Checking or applying folder access...")
                    if (page.failed) Text("Folder access could not be confirmed. Refresh it before reviewing again.", color = MaterialTheme.colorScheme.error)
                    Text("Preview does not change access. Apply uses the exact preview and will not silently add people if access changes.")
                }
                // Keep the consequence beside the fixed decision, independent of audience scrolling.
                // The slot is always present; the existing action row remains its own stable sibling.
                Column(Modifier.fillMaxWidth()) {
                    if (page.canApply) Text("Applying access changes ends current folder transfers. Copies already saved remain on their devices.",
                        modifier = Modifier.padding(top = 8.dp), style = MaterialTheme.typography.bodySmall)
                }
                FlowRow(Modifier.fillMaxWidth().padding(top = 8.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    val close = SharedFoldersIntent.ClosePolicy(snapshot.context, page.share.export)
                    TextButton(onClick = {
                        val owner = policyEntryOwner
                        pendingPolicyReturn = if (owner != null && inputEpoch != null && view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard)
                            SharedFolderPolicyReturn(owner, sharedFolderControlId("manage", page.share.export), inputEpoch.current) else null
                        emit(close)
                    }, enabled = snapshot.accepts(close), modifier = Modifier.focusRequester(closeFocus).then(focusModifier("shared:policy-close")).heightIn(min = 48.dp)) { Text(if (page.busy) "Back" else "Cancel") }
                    val refresh = SharedFoldersIntent.RefreshPolicy(snapshot.context, page.share.export)
                    TextButton(onClick = { emit(refresh) }, enabled = snapshot.accepts(refresh), modifier = focusModifier("shared:policy-refresh").heightIn(min = 48.dp)) { Text("Refresh access") }
                    val revision = page.policyRevision
                    if (page.canApply && revision != null) {
                        val apply = SharedFoldersIntent.ApplyPolicy(snapshot.context, page.share.export, revision)
                        Button(onClick = { emit(apply) }, enabled = snapshot.accepts(apply), modifier = focusModifier("shared:policy-apply").heightIn(min = 48.dp)) { Text("Apply access") }
                    } else {
                        val preview = revision?.let { SharedFoldersIntent.PreviewPolicy(snapshot.context, page.share.export, it) }
                        Button(onClick = {
                            pendingPolicyFocus = if (focused == "shared:policy-preview" && inputEpoch != null && view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard)
                                SharedFolderPolicyFocus(snapshot.context.owner, page.share.export, inputEpoch.current) else null
                            preview?.let(emit)
                        }, enabled = preview != null && snapshot.accepts(preview), modifier = focusModifier("shared:policy-preview").heightIn(min = 48.dp)) { Text("Preview access") }
                    }
                }
            }
            is SharedFoldersPage.Browse -> {
                val back = SharedFoldersIntent.Back(snapshot.context, page.share.export)
                TextButton(onClick = {
                    returnFocusTo(sharedFolderControlId("browse", page.share.export))
                    emit(back)
                }, enabled = snapshot.accepts(back), modifier = focusModifier("shared:back").heightIn(min = 48.dp)) { Text("Back to shared folders") }
                Text(page.share.name, style = MaterialTheme.typography.titleMedium)
                Text("From ${sharedDeviceLabel(page.share)} | Read-only", style = MaterialTheme.typography.bodyMedium)
                if (page.status == SharedFolderBrowseStatus.Closing) Text("Closing this folder...")
                if (page.status == SharedFolderBrowseStatus.Uncertain && page.copy == null) {
                    Text("This folder needs cleanup before you can open another one.")
                    page.requesterOperationId?.let { original ->
                        val cleanup = SharedFoldersIntent.FinishBrowsingCleanup(snapshot.context, page.share.export, original)
                        OutlinedButton(onClick = { emit(cleanup) }, enabled = snapshot.accepts(cleanup),
                            modifier = Modifier.heightIn(min = 48.dp)) { Text("Finish cleanup") }
                    }
                }
                // Copy progress and Cancel stay above the directory scroll, including long listings.
                page.copy?.let { copy -> SharedCopyCard(copy, page.share.export, snapshot, emit) }
                val scroll = key(page.share.export, page.directory.handle) { rememberScrollState() }
                Column(Modifier.weight(1f).fillMaxWidth().verticalScroll(scroll), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Text(page.directory.name, style = MaterialTheme.typography.titleSmall)
                    TextButton(onClick = { details = if (details == page.share.export) null else page.share.export },
                        modifier = Modifier.heightIn(min = 48.dp)) { Text(if (details == page.share.export) "Hide details" else "Details") }
                    if (details == page.share.export) {
                        SharedFolderIdentity(page.share.export)
                        Text("Directory: ${page.directory.handle}")
                        page.copy?.let {
                            Text("File: ${it.fileName}")
                            Text("Destination: ${it.destinationLabel}")
                            Text("Selected file: ${it.fileHandle}")
                        }
                    }
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        page.parent?.let { parent ->
                            val up = SharedFoldersIntent.ListDirectory(snapshot.context, page.share.export, parent.handle)
                            TextButton(onClick = { emit(up) }, enabled = snapshot.accepts(up), modifier = Modifier.heightIn(min = 48.dp)) { Text("Up to ${parent.name}") }
                        }
                        val refresh = SharedFoldersIntent.ListDirectory(snapshot.context, page.share.export, page.directory.handle)
                        TextButton(onClick = { emit(refresh) }, enabled = snapshot.accepts(refresh), modifier = Modifier.heightIn(min = 48.dp)) { Text("Refresh folder") }
                    }
                    SharedListing(page.entries, "This folder is empty.", "Loading folder contents...") { entry ->
                        key(entry.handle) {
                            Card(Modifier.fillMaxWidth()) {
                                // Keep the same summary and action nodes when available width changes.
                                Layout(modifier = Modifier.fillMaxWidth().padding(12.dp), content = {
                                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                                        Text(entry.name, style = MaterialTheme.typography.titleSmall)
                                        Text(if (entry.directory) "Folder" else entry.size?.let { "$it bytes" } ?: "File")
                                    }
                                    val action = if (entry.directory) SharedFoldersIntent.ListDirectory(snapshot.context, page.share.export, entry.handle)
                                        else SharedFoldersIntent.ChooseCopyDestination(snapshot.context, page.share.export, page.directory.handle, entry.handle)
                                    OutlinedButton(onClick = { emit(action) }, enabled = snapshot.accepts(action), modifier = Modifier.heightIn(min = 48.dp)
                                        .testTag("shared:item:${entry.handle}").semantics { contentDescription = "${entry.name}; item ${entry.handle}" }) {
                                        Text(if (entry.directory) "Open folder" else "Save copy...")
                                    }
                                }) { children, constraints ->
                                    val horizontalGap = 12.dp.roundToPx()
                                    val actionWidth = children[1].maxIntrinsicWidth(Constraints.Infinity)
                                    val inline = constraints.hasBoundedWidth && constraints.maxWidth >= 600.dp.roundToPx() && fontScale <= 1f &&
                                        actionWidth.toLong() + horizontalGap + 240.dp.roundToPx() <= constraints.maxWidth.toLong()
                                    val action = children[1].measure(constraints.copy(minWidth = 0, minHeight = 0,
                                        maxWidth = if (inline) actionWidth else constraints.maxWidth))
                                    val summary = children[0].measure(constraints.copy(minWidth = 0, minHeight = 0,
                                        maxWidth = if (inline) constraints.maxWidth - action.width - horizontalGap else constraints.maxWidth))
                                    val stackedGap = 6.dp.roundToPx()
                                    val contentHeight = if (inline) maxOf(summary.height, action.height) else summary.height + stackedGap + action.height
                                    val width = constraints.constrainWidth(if (constraints.hasBoundedWidth) constraints.maxWidth else maxOf(summary.width, action.width))
                                    layout(width, constraints.constrainHeight(contentHeight)) {
                                        summary.placeRelative(0, 0)
                                        action.placeRelative(if (inline) width - action.width else 0,
                                            if (inline) (contentHeight - action.height) / 2 else summary.height + stackedGap)
                                    }
                                }
                            }
                        }
                    }
                    page.nextCursor?.let { cursor ->
                        val more = SharedFoldersIntent.ListDirectory(snapshot.context, page.share.export, page.directory.handle, cursor)
                        TextButton(onClick = { emit(more) }, enabled = snapshot.accepts(more), modifier = Modifier.heightIn(min = 48.dp)) { Text("Load more") }
                    }
                }
            }
        }
    }
}

private fun sharedDeviceLabel(row: SharedFolderRow) = row.deviceName?.takeIf { it.isNotBlank() } ?: "Device: ${row.export.deviceId.take(12)}"

@Composable
private fun <T> SharedListing(listing: SharedFolderListing<T>, empty: String, loading: String = "Loading folders...", row: @Composable (T) -> Unit) {
    when (listing) {
        SharedFolderListing.Loading -> Text(loading)
        is SharedFolderListing.Failed -> Text(listing.reason.message, color = MaterialTheme.colorScheme.error)
        is SharedFolderListing.Ready -> if (listing.entries.isEmpty()) Text(empty) else listing.entries.forEach { row(it) }
    }
}

@Composable
@OptIn(ExperimentalLayoutApi::class)
private fun SharedFolderCard(row: SharedFolderRow, expanded: Boolean, onDetails: () -> Unit, actions: @Composable () -> Unit) {
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Text(row.name, style = MaterialTheme.typography.titleSmall)
            Text("Read-only")
            Text("${sharedDeviceLabel(row)} | ${row.accessContext}")
            row.ownerState?.let { Text(it.label, style = MaterialTheme.typography.bodyMedium) }
            row.unavailableReason?.let { Text(it.message, color = MaterialTheme.colorScheme.error) }
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                TextButton(onClick = onDetails, modifier = Modifier.heightIn(min = 48.dp)
                    .testTag(sharedFolderControlId("details", row.export))) { Text(if (expanded) "Hide details" else "Details") }
                actions()
            }
            if (expanded) {
                SharedFolderIdentity(row.export)
                Text("Opening this folder does not start synchronization.")
            }
        }
    }
}

@Composable
internal fun SharedFolderIdentity(export: SharedFolderExport) {
    Text("Account: ${export.accountId}")
    Text("Device: ${export.deviceId}")
    Text("Export: ${export.exportId} (revision ${export.exportRevision})")
    Text("Application: ${export.appId}")
}

@Composable
private fun SharedCopyCard(copy: SharedFolderCopy, export: SharedFolderExport, snapshot: SharedFoldersSnapshot, emit: (SharedFoldersIntent) -> Unit) {
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Text(copy.fileName, style = MaterialTheme.typography.bodySmall, maxLines = 1, overflow = TextOverflow.Ellipsis)
            Text("Destination: ${copy.destinationLabel}", style = MaterialTheme.typography.bodySmall, maxLines = 1, overflow = TextOverflow.Ellipsis)
            Text(when (copy.state) {
                SharedCopyState.Copying -> if (copy.copiedBytes != null && copy.totalBytes != null)
                    "Copying: ${copy.copiedBytes} of ${copy.totalBytes} bytes" else "Copying..."
                SharedCopyState.Cancelling -> "Cancelling copy..."
                SharedCopyState.IoPending -> "Finishing file cleanup..."
                SharedCopyState.ProviderPending -> "Closing the connection..."
                SharedCopyState.Uncertain -> "The copy may not have finished. Check its status before trying again."
                SharedCopyState.ChoosingDestination -> "Choose where to save this copy"
                SharedCopyState.Saved -> "Saved"
                SharedCopyState.Cancelled -> "Cancelled"
                SharedCopyState.Failed -> "Copy failed"
            })
            if (copy.state == SharedCopyState.Copying || copy.state == SharedCopyState.ChoosingDestination) {
                val cancel = SharedFoldersIntent.CancelCopy(snapshot.context, export, copy.operationId)
                TextButton(onClick = { emit(cancel) }, modifier = Modifier.heightIn(min = 48.dp)) { Text("Cancel copy") }
            }
            if (copy.state == SharedCopyState.Uncertain) {
                val reconcile = SharedFoldersIntent.ReconcileCopy(snapshot.context, export, copy.operationId)
                TextButton(onClick = { emit(reconcile) }, modifier = Modifier.heightIn(min = 48.dp)) { Text("Check copy status") }
            }
            val dismiss = SharedFoldersIntent.DismissCopy(snapshot.context, export, copy.operationId)
            if (snapshot.accepts(dismiss)) {
                TextButton(onClick = { emit(dismiss) }, modifier = Modifier.heightIn(min = 48.dp)) { Text("Done") }
            }
        }
    }
}
