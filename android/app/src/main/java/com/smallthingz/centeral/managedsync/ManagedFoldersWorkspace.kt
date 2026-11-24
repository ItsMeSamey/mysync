package com.smallthingz.centeral.managedsync

import android.app.Activity
import android.content.Intent
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.relocation.BringIntoViewRequester
import androidx.compose.foundation.relocation.bringIntoViewRequester
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.Alignment
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.platform.LocalInputModeManager
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.unit.dp
import com.smallthingz.centeral.CenteralApplication

/** Main mounts this alongside native Folder sync; it does not replace the native folder manager. */
@Composable
@OptIn(ExperimentalLayoutApi::class)
internal fun ManagedFoldersWorkspace(
    owner: ManagedFoldersOwner?,
    appId: String? = null,
    appName: (String) -> String = { it },
    modifier: Modifier = Modifier,
) {
    val application = LocalContext.current.applicationContext as CenteralApplication
    val model = remember(application) { application.managedFoldersUi }
    ManagedFoldersWorkspaceContent(owner, model, appId, appName, modifier)
}

@Composable
@OptIn(ExperimentalLayoutApi::class)
internal fun ManagedFoldersWorkspaceContent(
    owner: ManagedFoldersOwner?,
    model: ManagedFoldersUiModel,
    appId: String? = null,
    appName: (String) -> String = { it },
    modifier: Modifier = Modifier,
) {
    val state by model.state.collectAsState()
    DisposableEffect(model, owner, appId) { onDispose { model.hidePeerReports() } }
    var pickerToken by rememberSaveable { mutableStateOf<String?>(null) }
    var approval by remember { mutableStateOf<ManagedSyncRequestRecord?>(null) }
    var removal by remember { mutableStateOf<ManagedAttachment?>(null) }
    var localName by rememberSaveable { mutableStateOf("") }
    var direction by rememberSaveable { mutableStateOf(ManagedSyncMode.SendReceive.wire) }
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val token = pickerToken
        pickerToken = null
        if (token == null) {
            model.showError("The folder selection no longer belongs to a retained request. No folder was approved.")
        } else if (owner != null && state.owner != owner) {
            model.cancelPicker(token)
            model.showError("The current account changed during this folder selection. No folder was approved.")
        } else {
            val uri = if (result.resultCode == Activity.RESULT_OK) result.data?.data else null
            if (!model.pickerResult(token, uri, result.data?.flags ?: 0)) {
                model.showError("The account or folder selection changed. No folder was approved; refresh before choosing again.")
            } else if (result.resultCode == Activity.RESULT_OK && uri == null) {
                model.showError("The document picker returned no folder. No folder was approved.")
            }
        }
    }
    LaunchedEffect(owner) {
        approval = null
        removal = null
        model.bind(owner)
        if (owner != null) model.refresh()
    }
    val sameOwner = state.owner == owner && owner != null
    val enabled = sameOwner && state.binding != null && !state.busy && state.picker == null
    val folders = if (sameOwner) state.folders.filter { appId == null || it.request.appId == appId } else emptyList()
    val requests = if (sameOwner) state.requests.filter { (appId == null || it.appId == appId) &&
        it.status == ManagedSyncStatus.Pending && folders.none { folder -> folder.request.appId == it.appId &&
            folder.request.operationId == it.operationId } } else emptyList()

    LazyColumn(modifier.fillMaxSize(), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        item {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text("Managed for your apps", Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
                    TextButton(onClick = { model.refresh() }, enabled = owner != null && !state.busy && state.picker == null) { Text("Refresh") }
                }
                Text(if (appId == null) "Apps request folders; you choose what syncs here."
                    else "Folders for ${appName(appId)}", style = MaterialTheme.typography.bodyMedium)
                if (state.busy) {
                    LinearProgressIndicator(Modifier.fillMaxWidth())
                    Text(if (state.busyAttachment != null) "Finishing the current folder operation..." else "Updating app folders...", style = MaterialTheme.typography.bodySmall)
                }
                if (owner == null) Text("Application folders are unavailable until this account's connection service is ready.")
                if (state.peerPending && state.peerReview == null) {
                    Text("The previous device report check is still closing. Folder sync controls remain available.",
                        style = MaterialTheme.typography.bodySmall)
                }
                if (state.peerNeedsReconcile) TextButton(onClick = { model.reconcilePeerCheck() },
                    modifier = Modifier.heightIn(min = 48.dp)) { Text("Finish report check") }
                if (sameOwner && state.binding == null && !state.busy) Text("Application folders are not ready. Use Refresh after Centeral's background service is ready.")
                if (sameOwner && (state.error != null || state.notice != null)) {
                    val feedbackContainer = remember { BringIntoViewRequester() }
                    var dismissFocused by remember { mutableStateOf(false) }
                    LaunchedEffect(dismissFocused, state.error, state.notice) {
                        // Reveal the message and full action together on focus or content
                        // changes; ordinary scrolling does not restart this request.
                        if (dismissFocused) feedbackContainer.bringIntoView()
                    }
                    Surface(modifier = Modifier.bringIntoViewRequester(feedbackContainer),
                        shape = MaterialTheme.shapes.small,
                        color = MaterialTheme.colorScheme.surfaceContainerLow,
                        contentColor = MaterialTheme.colorScheme.onSurface) {
                        Row(Modifier.fillMaxWidth().padding(8.dp),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalAlignment = Alignment.Top) {
                            Column(Modifier.weight(1f).padding(vertical = 4.dp),
                                verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                state.error?.let { Text(it, style = MaterialTheme.typography.bodyMedium,
                                    color = MaterialTheme.colorScheme.error) }
                                state.notice?.let { Text(it, style = MaterialTheme.typography.bodyMedium) }
                            }
                            IconButton(onClick = model::dismissMessage,
                                modifier = Modifier.onFocusChanged { dismissFocused = it.isFocused }) {
                                Icon(Icons.Default.Close, contentDescription = "Dismiss message")
                            }
                        }
                    }
                }
                if (sameOwner && state.picker != null) {
                    Text("Waiting for the selected folder. The request has not been approved.")
                    TextButton(onClick = { state.picker?.let { model.cancelPicker(it.token) } }) { Text("Cancel folder selection") }
                }
            }
        }
        val settledEmptyRequests = requests.isEmpty() &&
            managedRequestsEmptyMessage(owner, state) == "No pending requests."
        if (!settledEmptyRequests) item { Text("Requests", style = MaterialTheme.typography.titleMedium) }
        if (requests.isEmpty()) item { Text(managedRequestsEmptyMessage(owner, state),
            style = if (settledEmptyRequests) MaterialTheme.typography.bodySmall else MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant) }
        items(requests, key = { "request:${it.appId}:${it.operationId.namespace}:${it.operationId.sequence}" }) { request ->
            Card(Modifier.fillMaxWidth()) {
                Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Text(request.intent.descriptor.name, style = MaterialTheme.typography.titleMedium)
                    Text(appName(request.appId), style = MaterialTheme.typography.bodyMedium)
                    if (appName(request.appId) != request.appId) Text(request.appId, style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                    Text("Requests access to a folder you choose. Nothing is synced until you approve.")
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Button(onClick = { approval = request; localName = request.intent.suggestedName; direction = ManagedSyncMode.SendReceive.wire },
                            enabled = enabled) { Text("Review request") }
                        TextButton(onClick = { model.decline(request) }, enabled = enabled) { Text("Decline") }
                    }
                }
            }
        }
        if (state.nextPage != null) item {
            TextButton(onClick = { model.loadMore() }, enabled = enabled) { Text("Load more requests") }
        }
        item { HorizontalDivider(); Text("Saved folders", Modifier.padding(top = 12.dp), style = MaterialTheme.typography.titleMedium) }
        if (folders.isEmpty()) item { Text(managedFoldersEmptyMessage(owner, state),
            color = MaterialTheme.colorScheme.onSurfaceVariant) }
        items(folders, key = { it.attachmentId }) { folder ->
            Card(Modifier.fillMaxWidth(), colors = CardDefaults.cardColors(
                containerColor = MaterialTheme.colorScheme.surfaceContainerLow,
                contentColor = MaterialTheme.colorScheme.onSurface,
            )) {
                var details by remember(owner, folder.attachmentId) { mutableStateOf(false) }
                val observedRequest = state.observedRequest(folder)
                val pendingUserCleanup = observedRequest.status in setOf(ManagedSyncStatus.Pausing, ManagedSyncStatus.Stopping, ManagedSyncStatus.Stopped)
                val canSync = folder.phase == ManagedLocalPhase.Active && observedRequest.status == ManagedSyncStatus.Approved
                val canResume = folder.phase == ManagedLocalPhase.Paused && observedRequest.status == ManagedSyncStatus.Paused
                val retainedStopped = observedRequest.status == ManagedSyncStatus.Stopped &&
                    folder.request.status == ManagedSyncStatus.Stopped && folder.phase == ManagedLocalPhase.Stopping
                val needsRecovery = !retainedStopped && (folder.phase == ManagedLocalPhase.NeedsReview || folder.phase == ManagedLocalPhase.ApprovalPending ||
                    folder.phase == ManagedLocalPhase.Stopping || pendingUserCleanup) ||
                    state.failedAttachment == folder.attachmentId
                val settledStopped = retainedStopped && !needsRecovery &&
                    state.activeAttachmentId != folder.attachmentId && state.busyAttachment != folder.attachmentId
                Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    if (settledStopped) {
                        Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Text(folder.localName, style = MaterialTheme.typography.titleMedium)
                            Text(appName(folder.request.appId), style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                    } else {
                        Text(folder.localName, style = MaterialTheme.typography.titleMedium)
                        Text(appName(folder.request.appId), style = MaterialTheme.typography.bodyMedium)
                        Text(folder.mode.label(), style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                    val attention = pendingUserCleanup && observedRequest.status != ManagedSyncStatus.Stopped
                    Surface(Modifier.fillMaxWidth(), shape = MaterialTheme.shapes.medium,
                        color = if (attention) MaterialTheme.colorScheme.errorContainer else MaterialTheme.colorScheme.surfaceContainerLow,
                        contentColor = if (attention) MaterialTheme.colorScheme.onErrorContainer else MaterialTheme.colorScheme.onSurface) {
                        Column(Modifier.padding(if (attention) 12.dp else 0.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                            if (settledStopped) {
                                FlowRow(horizontalArrangement = Arrangement.spacedBy(12.dp),
                                    verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                    Text("Stopped", style = MaterialTheme.typography.titleSmall,
                                        modifier = Modifier.semantics { heading() })
                                    Text(folder.mode.label(), style = MaterialTheme.typography.bodyMedium,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                                }
                                Text("Configuration and access retained.", style = MaterialTheme.typography.bodySmall)
                            } else Text(if (attention) "${observedRequest.status.name} needs attention"
                                else if (pendingUserCleanup) observedRequest.status.name else folder.phase.label(),
                                style = MaterialTheme.typography.titleSmall, modifier = Modifier.semantics { heading() })
                            state.activeCycle?.takeIf { it.attachmentId == folder.attachmentId }?.let { cycle ->
                                val progress = cycle.progress
                                Text(if (progress == null) "Syncing..." else
                                    "Syncing · ${progress.completedChanges} of ${progress.plannedChanges} file actions",
                                    style = MaterialTheme.typography.bodySmall)
                            }
                            if (pendingUserCleanup && !settledStopped) {
                                Text(if (observedRequest.status == ManagedSyncStatus.Stopped) "Sync is stopped. Folder configuration and access are retained."
                                    else "Recover interrupted sync, then review this folder.")
                            }
                            folder.lastSyncError?.let { lastError ->
                                if (settledStopped) {
                                    Text("Previous sync error · See details", style = MaterialTheme.typography.labelMedium,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                                } else {
                                    Text(lastError, color = if (attention) MaterialTheme.colorScheme.onErrorContainer
                                        else MaterialTheme.colorScheme.error)
                                }
                            }
                            if (state.busyAttachment == folder.attachmentId) Text("Operation in progress...", style = MaterialTheme.typography.bodySmall)
                            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                if (needsRecovery) {
                                    Button(onClick = { model.act(folder, ManagedFolderAction.Recover) }, enabled = enabled,
                                        modifier = Modifier.heightIn(min = 48.dp)) {
                                            Text(if (pendingUserCleanup) "Recover interrupted sync" else "Recover cleanup")
                                        }
                                } else if (canSync) {
                                    Button(onClick = { model.act(folder, ManagedFolderAction.Sync) }, enabled = enabled,
                                        modifier = Modifier.heightIn(min = 48.dp)) { Text("Sync now") }
                                } else if (canResume) {
                                    Button(onClick = { model.act(folder, ManagedFolderAction.Resume) }, enabled = enabled,
                                        modifier = Modifier.heightIn(min = 48.dp)) { Text("Resume") }
                                }
                                // Recovery can coexist with the original action predicates. Keep those
                                // actions available, but give recovery the only prominent treatment.
                                if (needsRecovery && canSync) {
                                    TextButton(onClick = { model.act(folder, ManagedFolderAction.Sync) }, enabled = enabled,
                                        modifier = Modifier.heightIn(min = 48.dp)) { Text("Sync now") }
                                }
                                if (needsRecovery && canResume) {
                                    TextButton(onClick = { model.act(folder, ManagedFolderAction.Resume) }, enabled = enabled,
                                        modifier = Modifier.heightIn(min = 48.dp)) { Text("Resume") }
                                }
                                if (canSync) {
                                    TextButton(onClick = { model.act(folder, ManagedFolderAction.Pause) }, enabled = enabled,
                                        modifier = Modifier.heightIn(min = 48.dp)) { Text("Pause") }
                                }
                            }
                        }
                    }
                    folder.lastCompletedSyncMs?.let { completedAt ->
                        Text("Last synced ${java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.SHORT,
                            java.text.DateFormat.SHORT).format(java.util.Date(completedAt))}",
                            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                    val report = state.peerReview?.takeIf { it.binding == state.binding && it.row == folder }
                    val canReviewPeer = state.canReviewPeerReports(folder)
                    if (report != null || canReviewPeer) {
                        TextButton(onClick = { if (report != null) model.hidePeerReports() else model.showPeerReports(folder) },
                            enabled = report != null || (sameOwner && canReviewPeer),
                            modifier = Modifier.heightIn(min = 48.dp).semantics {
                                stateDescription = if (report != null) "Expanded" else "Collapsed"
                            }) { Text(if (report != null) "Hide device reports" else "Device reports") }
                    }
                    if (report != null) ManagedPeerReportContent(report, state.peerPending, model)
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        if (!settledStopped) TextButton(onClick = { model.reviewFolderAccess(folder) },
                            modifier = Modifier.heightIn(min = 48.dp),
                            enabled = enabled && state.binding?.let { managedFolderAccessEligible(it, folder) } == true) {
                            Text("Review folder access")
                        }
                        val reviewing = state.copyReview?.let { it.owner == state.binding && it.row == folder } == true
                        TextButton(onClick = { if (reviewing) model.hideCopies() else model.reviewCopies(folder) }, enabled = enabled,
                            modifier = Modifier.heightIn(min = 48.dp)) {
                            Text(if (reviewing) "Hide copies" else "Review preserved copies")
                        }
                        TextButton(onClick = { details = !details }, modifier = Modifier.heightIn(min = 48.dp).semantics {
                            stateDescription = if (details) "Expanded" else "Collapsed"
                        }) { Text(if (details) "Hide details" else "Details and removal") }
                    }
                    if (details) {
                        if (settledStopped) {
                            Text("Sync is stopped. Folder configuration and access are retained.",
                                style = MaterialTheme.typography.bodySmall)
                            TextButton(onClick = { model.reviewFolderAccess(folder) },
                                modifier = Modifier.heightIn(min = 48.dp),
                                enabled = enabled && state.binding?.let { managedFolderAccessEligible(it, folder) } == true) {
                                Text("Review folder access")
                            }
                        }
                        if (settledStopped) folder.lastSyncError?.let { lastError ->
                            Text("Previous sync error", style = MaterialTheme.typography.labelMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant)
                            Text(lastError, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                        Text("Application: ${folder.request.appId}\nFolder: ${folder.request.intent.descriptor.name}\nLocation: ${folder.treeUri}\nConfiguration: ${folder.attachmentId}",
                            style = MaterialTheme.typography.bodySmall)
                        Text("Android folder access is retained separately from sync direction.", style = MaterialTheme.typography.bodySmall)
                        HorizontalDivider(Modifier.padding(top = 8.dp))
                        TextButton(onClick = { removal = folder }, enabled = enabled,
                            colors = ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.error),
                            modifier = Modifier.heightIn(min = 48.dp)) {
                            Text("Remove...")
                        }
                    }
                    state.copyReview?.takeIf { it.owner == state.binding && it.row == folder }?.details?.let { review ->
                        Text("Preserved local copies", style = MaterialTheme.typography.titleSmall)
                        if (!review.existingStore) {
                            Text("Existing engine history is unavailable for this attachment. Sync may not have run yet; no storage was created to inspect it.")
                        } else {
                            val hasCopies = review.copies.isNotEmpty()
                            if (hasCopies) {
                                Text("Recorded locations for review. No files are opened, overwritten or removed here. Copies may have moved or changed since these records were saved.",
                                    style = MaterialTheme.typography.bodySmall)
                            } else {
                                Text("No preserved copies recorded for this folder.")
                            }
                            review.lastConflictCount?.takeIf { it > 0 }?.let { count ->
                                Text("Latest recorded conflict count: $count")
                                review.lastConflictMs?.takeIf { it > 0 }?.let { time ->
                                    Text("Recorded ${java.text.DateFormat.getDateTimeInstance().format(java.util.Date(time))}", style = MaterialTheme.typography.bodySmall)
                                }
                            }
                            if (review.recoveryPending) Text("Local replacement recovery is still pending. Reviewing these records does not complete recovery.",
                                color = MaterialTheme.colorScheme.error)
                            if (hasCopies) Text("Preserved copy records: ${review.copies.size}. These include retained replacement or recovery backups, not only conflicts.")
                            review.copies.forEach { copy ->
                                Text("Original location: ${copy.originalPath}\nSaved name: ${copy.savedName}", style = MaterialTheme.typography.bodyMedium)
                                Text(when (copy.directory) { true -> "Directory"; false -> "File"; null -> "Kind not recorded" },
                                    style = MaterialTheme.typography.bodySmall)
                                copy.reason?.takeIf { it.isNotBlank() }?.let { Text("Recorded reason: $it", style = MaterialTheme.typography.bodySmall) }
                            }
                        }
                    }
                }
            }
        }
    }

    ManagedFolderSharingDialog(state, owner, model, appName)
    approval?.let { request ->
        val reviewCurrent = managedReviewIsCurrent(owner, state, request)
        // Disclosure state belongs to this exact owner/request, not a later picker or review.
        var technicalDetails by remember(owner, state.owner, state.binding, request, reviewCurrent) {
            mutableStateOf(false)
        }
        AlertDialog(onDismissRequest = { approval = null }, title = { Text("Approve app folder") },
            text = {
                Column(Modifier.heightIn(max = 360.dp).verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(appName(request.appId), style = MaterialTheme.typography.titleMedium)
                    Text("Shared folder: ${request.intent.descriptor.name}")
                    Text("Choose a local folder for this application. The picker grants Centeral persistent read and write access. Sync direction limits behavior; it does not revoke Android's write permission.")
                    state.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                    OutlinedTextField(value = localName, onValueChange = { localName = it }, label = { Text("Folder label") },
                        modifier = Modifier.fillMaxWidth(), singleLine = true)
                    ManagedSyncMode.entries.forEach { mode ->
                        FlowRow(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                            RadioButton(selected = direction == mode.wire, onClick = { direction = mode.wire })
                            TextButton(onClick = { direction = mode.wire }) { Text(mode.label()) }
                        }
                    }
                    Text("Only this application's advertised folder resources are included. Existing local edits follow the selected sync direction and conflict rules.",
                        style = MaterialTheme.typography.bodySmall)
                    TextButton(
                        onClick = { technicalDetails = !technicalDetails },
                        enabled = reviewCurrent,
                        modifier = Modifier.semantics {
                            stateDescription = if (technicalDetails && reviewCurrent) "Expanded" else "Collapsed"
                        },
                    ) { Text(if (technicalDetails && reviewCurrent) "Hide account and resource details" else "Show account and resource details") }
                    if (technicalDetails && reviewCurrent) {
                        managedReviewDetails(request).forEach { detail ->
                            Text(detail, Modifier.fillMaxWidth(), style = MaterialTheme.typography.bodySmall)
                        }
                    }
                }
            }, confirmButton = {
                Button(enabled = enabled && localName.isNotBlank(), onClick = {
                    runCatching {
                        val selection = model.beginApproval(request, localName, ManagedSyncMode.parse(direction))
                        pickerToken = selection.token
                        approval = null
                        try { picker.launch(Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).addFlags(
                            Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
                                Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION or Intent.FLAG_GRANT_PREFIX_URI_PERMISSION)) }
                        catch (failure: Throwable) { pickerToken = null; model.cancelPicker(selection.token); throw failure }
                    }.onFailure { model.showError(it.message ?: "The folder picker could not be opened.") }
                }) { Text("Choose folder and approve") }
            }, dismissButton = { TextButton(onClick = { approval = null }) { Text("Cancel") } })
    }
    removal?.let { folder ->
        AlertDialog(onDismissRequest = { removal = null }, title = { Text("Remove ${folder.localName}?") },
            text = { Text("Centeral will stop and join this folder's work before removing its saved configuration. Local files and Android folder access will be kept. This does not remove the application's shared data.") },
            confirmButton = { TextButton(enabled = enabled, onClick = { removal = null; model.act(folder, ManagedFolderAction.Remove) }) { Text("Remove configuration") } },
            dismissButton = { TextButton(onClick = { removal = null }) { Text("Cancel") } })
    }
}

@Composable
@OptIn(ExperimentalLayoutApi::class)
private fun ManagedPeerReportContent(review: ManagedPeerUiReview, pending: Boolean, model: ManagedFoldersUiModel) {
    val hasCandidates = review.candidates.isNotEmpty()
    val refreshFocus = remember(review.binding, review.row) { FocusRequester() }
    var identityFocused by remember(review.binding, review.row) { mutableStateOf(false) }
    val windowInfo = LocalWindowInfo.current
    val inputMode = LocalInputModeManager.current
    val disclosureHadFocus = identityFocused
    LaunchedEffect(hasCandidates, refreshFocus) {
        if (!hasCandidates) {
            identityFocused = false
            if (disclosureHadFocus && !pending && windowInfo.isWindowFocused && inputMode.inputMode == InputMode.Keyboard) {
                refreshFocus.requestFocus()
            }
        }
    }
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text("Device reports", style = MaterialTheme.typography.titleSmall, modifier = Modifier.semantics { heading() })
        Text("Check a connected device's last local run. Reports do not show whether every device has the same files.",
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        if (pending && !review.checking && !review.loading) Text("The previous check is still closing. You can check this device after it returns.",
            style = MaterialTheme.typography.bodySmall)
        if (review.loading) {
            LinearProgressIndicator(Modifier.fillMaxWidth())
            Text("Reading connected devices...", style = MaterialTheme.typography.bodySmall)
        } else if (review.inventoryResolved && review.candidates.isEmpty()) {
            Text("No connected devices were found. Connect a device, then refresh this list.")
        }
        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            TextButton(onClick = { model.refreshPeerDevices() }, enabled = !pending,
                modifier = Modifier.heightIn(min = 48.dp).focusRequester(refreshFocus)) { Text("Refresh devices") }
            if (hasCandidates) {
                TextButton(onClick = { model.peerDetails(!review.details) },
                    modifier = Modifier.heightIn(min = 48.dp).onFocusChanged { identityFocused = it.isFocused }.semantics {
                        stateDescription = if (review.details) "Expanded" else "Collapsed"
                    }) { Text(if (review.details) "Hide device identities" else "Device identity details") }
            }
        }
        if (review.candidates.any { it.needsIdentity } && !review.details) {
            Text("Some device names are missing or identical. Open identity details to choose the exact device.",
                style = MaterialTheme.typography.bodySmall)
        }
        review.candidates.forEach { candidate ->
            val reveal = remember(candidate.target) { BringIntoViewRequester() }
            var focused by remember(candidate.target) { mutableStateOf(false) }
            LaunchedEffect(focused) { if (focused) reveal.bringIntoView() }
            TextButton(onClick = { model.selectPeer(candidate.target) },
                shape = MaterialTheme.shapes.medium,
                enabled = !candidate.needsIdentity || review.details,
                modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp).bringIntoViewRequester(reveal)
                    .onFocusChanged { focused = it.isFocused }.semantics { selected = review.selected == candidate.target }) {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.Top) {
                    RadioButton(selected = review.selected == candidate.target, onClick = null)
                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text(candidate.name)
                        if (review.inventoryResolved) {
                            review.lastReports[candidate.target]?.let { sample ->
                                val status = when (sample.status) {
                                    ManagedPeerStatus.ReportedRunning -> "Running when checked"
                                    ManagedPeerStatus.ReportedCompleted -> "Last run completed"
                                    else -> null
                                }
                                if (status != null) {
                                    val checked = java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.SHORT,
                                        java.text.DateFormat.SHORT).format(java.util.Date(sample.checkedAtMs))
                                    Text("$status · Last successful check $checked", style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                                }
                            }
                        }
                        if (review.details) Text("Account: ${candidate.target.accountPublicKey}\nDevice: ${candidate.target.deviceId}",
                            style = MaterialTheme.typography.bodySmall)
                    }
                }
            }
        }
        Button(onClick = { model.checkPeer() }, enabled = !pending && review.selected != null,
            modifier = Modifier.heightIn(min = 48.dp)) { Text("Check device") }
        if (review.checking) {
            LinearProgressIndicator(Modifier.fillMaxWidth())
            Text("Checking this device... Folder sync controls remain available.", style = MaterialTheme.typography.bodySmall)
            TextButton(onClick = { model.cancelPeerCheck() }, modifier = Modifier.heightIn(min = 48.dp)) { Text("Cancel check") }
        }
        review.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        review.receipt?.let { receipt ->
            review.candidates.singleOrNull { it.target == receipt.query.target }?.let {
                Text("Report from ${it.name}", style = MaterialTheme.typography.labelLarge)
            }
            Text(when (receipt.status) {
                ManagedPeerStatus.ReportedRunning -> "Running when checked"
                ManagedPeerStatus.ReportedCompleted -> "Last local run completed"
                ManagedPeerStatus.Unsupported -> "Reports are not supported by this device"
                ManagedPeerStatus.Cancelled, ManagedPeerStatus.NotAdmitted -> "Check cancelled"
                ManagedPeerStatus.Unavailable -> "Report unavailable"
                ManagedPeerStatus.Pending -> "Check is still closing"
            }, style = MaterialTheme.typography.titleSmall)
            receipt.ageAtPeerSnapshotMs?.let { Text("Checked device: last reported sync age when reported: ${managedReportAge(it)}.",
                style = MaterialTheme.typography.bodySmall) }
            review.checkedAtMs?.let { Text("Checked ${java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.SHORT,
                java.text.DateFormat.SHORT).format(java.util.Date(it))}", style = MaterialTheme.typography.bodySmall) }
            Text(managedCompletedComparison(receipt), style = MaterialTheme.typography.titleSmall)
            if (managedCompletedComparison(receipt) == "Comparison unavailable")
                Text("A comparison needs completed sync reports from both devices. A sync may still be running, or an app may not support reporting.", style = MaterialTheme.typography.bodySmall)
            receipt.localCompletedView?.let { local ->
                Text("This device: ${local.mode.label()} · last completed sync age at this check: ${managedReportAge(checkNotNull(receipt.localAgeMs))}.",
                    style = MaterialTheme.typography.bodySmall)
            }
            receipt.completedView?.let { remote ->
                Text("Checked device: ${remote.mode.label()}", style = MaterialTheme.typography.bodySmall)
            }
            Text("Report age when received: ${managedReportAge(receipt.receiptAgeMs)}.",
                style = MaterialTheme.typography.bodySmall)
            Text("These results are from the last reported syncs. Files may have changed since then.",
                style = MaterialTheme.typography.bodySmall)
            receipt.counts?.let { counts ->
                Text("Uploaded ${counts.uploaded} · downloaded ${counts.downloaded}\nDeleted on that device ${counts.deletedLocal} · deleted from shared data ${counts.deletedRemote}\nConflicts ${counts.conflicts} · preserved local copies ${counts.preservedLocal}",
                    style = MaterialTheme.typography.bodyMedium)
            }
        }
    }
}

private fun managedReportAge(milliseconds: Long): String = when {
    milliseconds < 1_000 -> "less than a second"
    milliseconds < 60_000 -> "${milliseconds / 1_000} seconds"
    milliseconds < 3_600_000 -> "${milliseconds / 60_000} minutes"
    else -> "${milliseconds / 3_600_000} hours"
}

private fun ManagedSyncMode.label(): String = when (this) {
    ManagedSyncMode.SendReceive -> "Send and receive"
    ManagedSyncMode.SendOnly -> "Send only"
    ManagedSyncMode.ReceiveOnly -> "Receive only"
}
private fun ManagedLocalPhase.label(): String = when (this) {
    ManagedLocalPhase.ApprovalPending -> "Approval needs review"
    ManagedLocalPhase.Active -> "Enabled"
    ManagedLocalPhase.Paused -> "Paused"
    ManagedLocalPhase.Stopping -> "Stopping"
    ManagedLocalPhase.NeedsReview -> "Needs attention"
}
