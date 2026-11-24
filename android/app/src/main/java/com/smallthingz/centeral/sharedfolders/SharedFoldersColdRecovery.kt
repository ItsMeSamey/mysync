package com.smallthingz.centeral.sharedfolders

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.withFrameNanos
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.platform.LocalInputModeManager
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.platform.LocalWindowInfo
import com.smallthingz.centeral.transfer.LocalFilesTabInputEpoch
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import com.smallthingz.centeral.livefolder.SafCopyColdKind
import com.smallthingz.centeral.livefolder.SafCopyColdReason
import com.smallthingz.centeral.livefolder.SafCopyColdScope
import com.smallthingz.centeral.livefolder.SafCopyColdStage
import com.smallthingz.centeral.livefolder.SafCopyColdFailure

internal fun SharedFoldersColdIssue.description(): String {
    val diagnostic = diagnostic
    if (diagnostic != null) return when (diagnostic.failure) {
        SafCopyColdFailure.Missing -> if (diagnostic.scope in setOf(SafCopyColdScope.Inventory, SafCopyColdScope.Root))
            "Saved records were unavailable during the check" else "A saved record was missing during the check"
        SafCopyColdFailure.AccessDenied, SafCopyColdFailure.SecurityRefused -> "Access to saved records was denied"
        SafCopyColdFailure.Io -> when (diagnostic.stage) {
            SafCopyColdStage.RootAttributes, SafCopyColdStage.Enumeration -> "Saved records could not be listed"
            SafCopyColdStage.Startup -> "Saved records could not be checked"
            else -> "Saved record could not be read"
        }
        SafCopyColdFailure.UnsupportedOperation -> "Saved records could not be checked on this device"
        SafCopyColdFailure.UnsupportedSchema -> "Saved record format is not supported"
        SafCopyColdFailure.InvalidShape -> if (diagnostic.scope in setOf(SafCopyColdScope.Inventory, SafCopyColdScope.Root))
            "Saved records could not be checked" else "Saved record could not be interpreted"
        SafCopyColdFailure.InvalidJson,
        SafCopyColdFailure.InvalidSchema, SafCopyColdFailure.InvalidBinding -> "Saved record could not be interpreted"
        SafCopyColdFailure.Changed -> "Saved record changed while being checked"
        SafCopyColdFailure.Limit -> "Not all saved records could be checked"
        SafCopyColdFailure.Unexpected -> "Saved-record check could not finish"
    }
    return when (reason) {
        SafCopyColdReason.Unsettled -> "Cleanup is not confirmed"
        SafCopyColdReason.Malformed -> "Record could not be interpreted"
        SafCopyColdReason.Unreadable -> "Record could not be read"
        SafCopyColdReason.UncertainWrite -> "Record update is incomplete or uncertain"
        SafCopyColdReason.UnsupportedEntry -> "Record format is not supported"
        SafCopyColdReason.InventoryLimit -> "Not all records could be checked"
    }
}
internal fun SharedFoldersColdIssue.scopeLabel(): String = when (diagnostic?.scope) {
    SafCopyColdScope.Inventory, SafCopyColdScope.Root -> "Saved-record check"
    else -> when (kind) { SafCopyColdKind.Requester -> "Browsing"; SafCopyColdKind.Copy -> "Copy attempt" }
}

/** Available even when no original live session can supply a SharedFoldersHostBinding. */
@Composable
internal fun SharedFoldersColdRecoveryNotice(recovery: SharedFoldersColdRecovery, prominent: Boolean = true) {
    var details by remember(recovery) { mutableStateOf(false) }
    val view = LocalView.current
    val window = LocalWindowInfo.current
    val inputMode = LocalInputModeManager.current
    val inputEpoch = LocalFilesTabInputEpoch.current
    val actionFocus = remember(recovery, view) { FocusRequester() }
    val currentRecovery by rememberUpdatedState(recovery)
    var actionFocused by remember(recovery, view) { mutableStateOf(false) }
    var keyboardOpener by remember(recovery, view) { mutableStateOf<SharedFoldersColdRecovery?>(null) }
    var returnInput by remember(recovery, view, inputEpoch) { mutableStateOf<Any?>(null) }
    DisposableEffect(recovery, view, inputEpoch) {
        val observer = inputEpoch?.observe({}, { returnInput = null })
        onDispose { observer?.close(); returnInput = null; keyboardOpener = null }
    }
    fun closeDetails() {
        // Arm only an explicit dismissal of this keyboard-opened dialog. Moving
        // or mounting the notice never requests focus.
        returnInput = if (keyboardOpener === recovery && inputMode.inputMode == InputMode.Keyboard)
            inputEpoch?.current else null
        keyboardOpener = null
        details = false
    }
    LaunchedEffect(details, returnInput, window.isWindowFocused) {
        val expectedInput = returnInput
        if (!details && expectedInput != null && window.isWindowFocused) {
            // The Dialog must leave composition before its original action can
            // regain focus. Consume once; subsequent input cancels this intent.
            withFrameNanos { }
            if (returnInput === expectedInput) {
                returnInput = null
                if (currentRecovery === recovery && inputEpoch?.current === expectedInput &&
                    view.isAttachedToWindow && view.hasWindowFocus() &&
                    inputMode.inputMode == InputMode.Keyboard) actionFocus.requestFocus()
            }
        }
    }
    Surface(
        onClick = {
            returnInput = null
            keyboardOpener = if (actionFocused && view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard)
                recovery else null
            details = true
        },
        modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp)
            .focusRequester(actionFocus).onFocusChanged { actionFocused = it.isFocused }
            .semantics(mergeDescendants = true) { role = Role.Button },
        shape = MaterialTheme.shapes.medium,
        color = if (prominent) MaterialTheme.colorScheme.surfaceVariant else Color.Transparent,
        contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
    ) {
        Column(Modifier.padding(horizontal = 12.dp, vertical = if (prominent) 8.dp else 4.dp),
            verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(if (prominent) "Shared-folder copies need attention" else "Shared folders · New copies paused",
                style = if (prominent) MaterialTheme.typography.titleSmall else MaterialTheme.typography.bodySmall)
            Text("View recovery details", style = MaterialTheme.typography.labelLarge,
                color = MaterialTheme.colorScheme.primary)
        }
    }
    if (details) AlertDialog(
        onDismissRequest = { closeDetails() },
        title = { Text("Shared folders status") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text("Browsing shared folders and starting new copies are paused.")
                Text(if (recovery.inventoryFailed) "Some saved records could not be checked." else "Unfinished records were found.")
                recovery.issues.forEach { issue ->
                    val kind = issue.scopeLabel()
                    val reason = issue.description()
                    val count = if (issue.count == 1) "1 reported issue" else "${issue.count} reported issues"
                    Text("$kind · $count · $reason")
                }
                Text("Folder sync and Send files show their own status.")
                Text("Cleanup and retry are unavailable here. Reviewing these details leaves saved records unchanged.")
            }
        },
        confirmButton = { TextButton(onClick = { closeDetails() }, modifier = Modifier.heightIn(min = 48.dp)) { Text("Close") } },
    )
}
