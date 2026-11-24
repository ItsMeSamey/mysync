package com.smallthingz.centeral.sharedfolders

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.unit.dp
import com.smallthingz.centeral.transfer.formatTransferBytes

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun ColumnScope.SharedFolderUploadScreen(page: SharedFoldersPage.Upload, snapshot: SharedFoldersSnapshot,
    emit: (SharedFoldersIntent) -> Unit, footerFocus: FocusRequester, focusModifier: (String) -> Modifier) {
    val work = page.work
    var newName by remember(work.operationId, page.directory.handle) { mutableStateOf("") }
    var details by remember(work.operationId) { mutableStateOf(false) }
    val scroll = rememberScrollState()
    val prepare = SharedFoldersIntent.ChooseUploadSource(snapshot.context, page.share.export, work.operationId,
        work.operationRevision, page.directory.handle, newName)
    val cancel = SharedFoldersIntent.CancelUpload(snapshot.context, page.share.export, work.operationId)
    val reconcile = SharedFoldersIntent.ReconcileUpload(snapshot.context, page.share.export, work.operationId)
    val dismiss = SharedFoldersIntent.DismissUpload(snapshot.context, page.share.export, work.operationId)
    Text(page.share.name, style = MaterialTheme.typography.titleMedium)
    Text(when (work.state) {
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
    }, style = MaterialTheme.typography.titleSmall, modifier = Modifier.testTag("shared:upload-status"))
    // Keep the same scrolling body and controls across widths. A short normal-text
    // confirmation can use its natural height; expanded content keeps the available cap.
    BoxWithConstraints(Modifier.weight(1f, fill = false).fillMaxWidth()) {
        val wrapConfirmation = work.state == SharedUploadState.Confirmation &&
            maxWidth >= 600.dp && LocalDensity.current.fontScale <= 1f
        Column(Modifier.fillMaxWidth()
            .then(if (wrapConfirmation) Modifier else Modifier.fillMaxHeight())
            .verticalScroll(scroll), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Text("Destination: ${page.directory.name}")
            if (work.state in setOf(SharedUploadState.Browsing, SharedUploadState.Confirmation)) {
                work.maxFileBytes?.let { Text("Maximum file size: ${formatTransferBytes(it)}", modifier = Modifier.testTag("shared:upload-limit")) }
            }
            if (work.state == SharedUploadState.Browsing) {
                Text("Choose the destination folder and enter a new filename, then select one local file.")
                OutlinedTextField(value = newName, onValueChange = { newName = it },
                    label = { Text("New filename") }, singleLine = true,
                    enabled = work.canPrepareSource && !work.busy,
                    modifier = Modifier.fillMaxWidth().then(focusModifier("shared:upload-name")))
                if (newName.isNotEmpty() && !com.smallthingz.centeral.livefolder.uploadNameValid(newName))
                    Text("Use a single filename without path separators or reserved characters.", color = MaterialTheme.colorScheme.error)
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    page.parent?.let { parent ->
                        val up = SharedFoldersIntent.ListUploadDirectory(snapshot.context, page.share.export, work.operationId,
                            work.operationRevision, parent.handle)
                        TextButton(onClick = { emit(up) }, enabled = snapshot.accepts(up), modifier = Modifier.heightIn(min = 48.dp)) {
                            Text("Up to ${parent.name}")
                        }
                    }
                    val refresh = SharedFoldersIntent.ListUploadDirectory(snapshot.context, page.share.export, work.operationId,
                        work.operationRevision, page.directory.handle)
                    TextButton(onClick = { emit(refresh) }, enabled = snapshot.accepts(refresh), modifier = Modifier.heightIn(min = 48.dp)) {
                        Text("Refresh folder")
                    }
                }
                when (val entries = page.entries) {
                    SharedFolderListing.Loading -> Text("Loading destination folders...")
                    is SharedFolderListing.Failed -> Text("Destination folders are unavailable. Finish cleanup before checking again.")
                    is SharedFolderListing.Ready -> {
                        if (entries.entries.isEmpty()) Text("This folder is empty.")
                        entries.entries.forEach { entry ->
                            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                Text(entry.name, style = MaterialTheme.typography.titleSmall)
                                if (entry.directory) {
                                    val open = SharedFoldersIntent.ListUploadDirectory(snapshot.context, page.share.export, work.operationId,
                                        work.operationRevision, entry.handle)
                                    OutlinedButton(onClick = { emit(open) }, enabled = snapshot.accepts(open), modifier = Modifier.heightIn(min = 48.dp)) {
                                        Text("Open folder")
                                    }
                                } else Text("Existing file; cannot be replaced")
                            }
                        }
                        page.nextCursor?.let { cursor ->
                            val more = SharedFoldersIntent.ListUploadDirectory(snapshot.context, page.share.export, work.operationId,
                                work.operationRevision, page.directory.handle, cursor)
                            TextButton(onClick = { emit(more) }, enabled = snapshot.accepts(more), modifier = Modifier.heightIn(min = 48.dp)) { Text("Load more") }
                        }
                    }
                }
            }
            work.destinationName?.let { Text("New file: $it", modifier = Modifier.testTag("shared:upload-destination")) }
            work.capturedSize?.let { Text("Selected file size: $it bytes") }
            if (work.state == SharedUploadState.Capturing) Text("This reads the selected file locally. Nothing is added until you confirm.")
            if (work.state == SharedUploadState.Uploading) {
                work.recipientAcceptedBytes?.let { Text("Recipient has accepted $it bytes. Waiting for the final result.") }
                    ?: Text("Waiting for the recipient's result.")
            }
            if (work.committed && !work.cleanupSettled) Text("The recipient confirmed the file. Local cleanup is still pending.")
            if (work.state == SharedUploadState.RecoveryRequired) Text("The original operation is retained. Check its result or finish cleanup; it will not be sent again automatically.")
            if (work.failed && work.state != SharedUploadState.Added)
                Text("File additions could not finish the requested step.", color = MaterialTheme.colorScheme.error)
            TextButton(onClick = { details = !details }, modifier = focusModifier("shared:upload-details").heightIn(min = 48.dp)) { Text(if (details) "Hide details" else "Details") }
            if (details) {
                if (work.state == SharedUploadState.Confirmation) work.capturedSha256?.let {
                    Text("SHA-256: $it", modifier = Modifier.testTag("shared:upload-sha256"))
                }
                SharedFolderIdentity(page.share.export)
                Text("Operation: ${work.operationId}")
            }
        }
    }
    // The consequence and action remain together at large text, outside the listing scroll.
    if (work.state in setOf(SharedUploadState.Browsing, SharedUploadState.Confirmation))
        Text("Adds a new file only. Existing files cannot be overwritten.", modifier = Modifier.testTag("shared:upload-no-overwrite"))
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        if (snapshot.accepts(cancel)) OutlinedButton(onClick = { emit(cancel) }, modifier = Modifier.focusRequester(footerFocus).then(focusModifier("shared:upload-cancel")).heightIn(min = 48.dp)) { Text("Cancel") }
        if (work.canReconcile && work.state in setOf(SharedUploadState.RecoveryRequired, SharedUploadState.Closing, SharedUploadState.Ended))
            OutlinedButton(onClick = { emit(reconcile) }, enabled = snapshot.accepts(reconcile), modifier = Modifier.heightIn(min = 48.dp)) { Text("Check result / finish cleanup") }
        if (work.state == SharedUploadState.Browsing)
            Button(onClick = { emit(prepare) }, enabled = snapshot.accepts(prepare), modifier = focusModifier("shared:upload-choose").heightIn(min = 48.dp)) { Text("Choose file...") }
        if (work.state == SharedUploadState.Confirmation && work.pickerId != null) {
            val confirm = SharedFoldersIntent.ConfirmUpload(snapshot.context, page.share.export, work.operationId, work.operationRevision, work.pickerId)
            Button(onClick = { emit(confirm) }, enabled = snapshot.accepts(confirm), modifier = focusModifier("shared:upload-confirm").heightIn(min = 48.dp)) { Text("Add file") }
        }
        if (work.canDismiss) TextButton(onClick = { emit(dismiss) }, enabled = snapshot.accepts(dismiss), modifier = Modifier.focusRequester(footerFocus).then(focusModifier("shared:upload-dismiss")).heightIn(min = 48.dp)) { Text("Back to shared folders") }
    }
}
