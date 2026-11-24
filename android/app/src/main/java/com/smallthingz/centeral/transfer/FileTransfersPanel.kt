package com.smallthingz.centeral.transfer

import android.icu.lang.UCharacter
import android.icu.lang.UProperty
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.focusGroup
import androidx.compose.foundation.relocation.BringIntoViewRequester
import androidx.compose.foundation.relocation.bringIntoViewRequester
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ExpandLess
import androidx.compose.material.icons.filled.ExpandMore
import androidx.compose.material3.Icon
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.boundsInWindow
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.Alignment
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalInputModeManager
import androidx.compose.ui.platform.testTag
import kotlin.math.roundToInt
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.constrainWidth
import androidx.compose.ui.unit.constrainHeight
import com.smallthingz.centeral.deviceNameError
import com.smallthingz.centeral.normalizedDeviceName

internal data class TransferRecipientLabel(val recipient: TransferRecipient, val accountName: String, val deviceName: String)

private fun TransferRecipientLabel.receiptDeviceName(): String? {
    if (deviceName.codePoints().anyMatch { codePoint ->
            Character.isISOControl(codePoint) || UCharacter.hasBinaryProperty(codePoint, UProperty.BIDI_CONTROL) ||
                codePoint == 0x2028 || codePoint == 0x2029 || Character.getType(codePoint) == Character.SURROGATE.toInt()
        }) return null
    val name = normalizedDeviceName(deviceName)
    if (deviceNameError(name) != null || name == "Connected device" || name == "Unnamed device" || name.replace("\u200B", "") == recipient.deviceId) return null
    return name.takeIf { it.codePoints().anyMatch { codePoint ->
        !Character.isWhitespace(codePoint) && !Character.isSpaceChar(codePoint) &&
            !UCharacter.hasBinaryProperty(codePoint, UProperty.DEFAULT_IGNORABLE_CODE_POINT)
    } }
}

internal fun distinguishingTransferIdentityPrefix(identity: String, others: Sequence<String>): String =
    identity.take(maxOf(12, others.filter { it != identity }.maxOfOrNull { identity.commonPrefixWith(it).length + 1 } ?: 0))

/** Presentation only. The service-owned runtime and Activity result adapter own all work and grants. */
internal fun Modifier.reportVisibleTransferHeader(onShown: () -> Unit): Modifier =
    onGloballyPositioned { coordinates ->
        if (coordinates.isAttached) {
            val full = coordinates.boundsInWindow(clipBounds = false)
            val clipped = coordinates.boundsInWindow()
            if (clipped.width > 0f && clipped.height > 0f &&
                clipped.width >= full.width - 0.5f && clipped.height >= full.height - 0.5f) {
                onShown()
            }
        }
    }

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun FileTransfersPanel(
    snapshot: TransferSnapshot,
    recipients: List<TransferRecipientLabel>,
    loadingRecipients: Boolean,
    onRefreshRecipients: () -> Unit,
    onOpenDevices: () -> Unit,
    onOpenPeople: () -> Unit,
    onSelectFile: (TransferRecipient) -> Unit,
    onChooseDestination: (String) -> Unit,
    onAcceptSavedDestination: (String) -> Unit,
    onDecline: (String) -> Unit,
    onCancel: (String) -> Unit,
    onResume: (String) -> Unit,
    onResolve: (String) -> Unit,
    onCloseSession: (String) -> Unit,
    emptyRecipientsMessage: String = "Connect a device or person to send a file.",
    explicitRecipientSelection: Boolean = false,
    restoredComposerReady: Boolean = true,
    incomingReview: IncomingFileReview? = null,
    incomingReviewCurrent: (IncomingFileReview) -> Boolean = { false },
    onIncomingReviewFinished: (IncomingFileReview) -> Unit = {},
    receiptPeers: List<TransferRecipientLabel>?,
    submittedTransfer: SubmittedSharedTransfer? = null,
    requestedSubmittedTransfer: SubmittedSharedTransfer? = null,
    onSubmittedTransferShown: (SubmittedSharedTransfer) -> Unit = {},
) {
    val windowInfo = LocalWindowInfo.current
    val windowFocused = windowInfo.isWindowFocused
    val ready = snapshot.owner != null && !snapshot.retiring
    val activeOutgoing = snapshot.entries.lastOrNull { entry ->
        !entry.incoming && entry.phase in setOf(TransferPhase.Preparing,
            TransferPhase.AwaitingAcceptance, TransferPhase.Sending)
    }.takeIf { ready && !snapshot.canStartTransfer && snapshot.startBlock == TransferStartBlock.ActiveTransfer }
    // Replayed receipts may arrive last after restore; keep unfinished work ahead of them.
    val (actionable, receipts) = snapshot.entries.asReversed().partition { entry ->
        entry.phase !in setOf(TransferPhase.Completed, TransferPhase.SavedToProvider, TransferPhase.Cancelled, TransferPhase.Declined) ||
            entry.sessionCleanupPending || entry.canResolve || entry.error != null
    }
    // Keep an attempt observed here in place when its result arrives. Restored
    // receipts still follow unfinished work; this does not classify work as active.
    var observedOutgoing by remember(snapshot.owner) {
        mutableStateOf<Pair<String, TransferRecipient>?>(null)
    }
    val observedEntry = observedOutgoing?.let { (id, recipient) ->
        snapshot.entries.singleOrNull { it.id == id }
            ?.takeIf { !it.incoming && it.recipient == recipient }
    }
    val currentOutgoing = activeOutgoing?.takeIf { active ->
        snapshot.entries.count { it.id == active.id } == 1
    }
    LaunchedEffect(snapshot.owner, ready, currentOutgoing?.id, currentOutgoing?.recipient, observedEntry != null) {
        observedOutgoing = when {
            !ready -> null
            currentOutgoing != null -> currentOutgoing.id to currentOutgoing.recipient
            observedEntry == null -> null
            else -> observedOutgoing
        }
    }
    val foregroundEntry = (currentOutgoing ?: observedEntry).takeIf { ready }
    val displayEntries = if (foregroundEntry == null) actionable + receipts
        else listOf(foregroundEntry) + (actionable + receipts).filterNot { it === foregroundEntry }
    // Include exact peers already in history as well as current choices. Several receipts for one peer are not a collision.
    val peersByDevicePrefix = (displayEntries.map { it.recipient } + receiptPeers.orEmpty().map { it.recipient })
        .distinct().groupBy { it.deviceId.take(12) }
    // A protocol offer reference distinguishes repeated files without inventing a timestamp or attempt order.
    val referencesByFile = displayEntries.filter { it.offer != null }
        .groupBy { Triple(it.incoming, it.recipient, checkNotNull(it.offer).fileName) }
        .mapValues { (_, entries) -> entries.map { checkNotNull(it.offer).id }.distinct() }
    var recipientsExpanded by remember(snapshot.owner) { mutableStateOf(true) }
    var recipientsManuallyChosen by remember(snapshot.owner) { mutableStateOf(false) }
    var restoredHistoryHandled by remember(snapshot.owner) { mutableStateOf(false) }
    var collapsedTransfer by remember(snapshot.owner) { mutableStateOf<String?>(null) }
    var recipientCardsHaveFocus by remember(snapshot.owner) { mutableStateOf(false) }
    val recipientDisclosureFocus = remember { FocusRequester() }
    val incomingAnchor = incomingReview?.takeIf { ready && it.owner == snapshot.owner }
        ?.let { review -> displayEntries.firstOrNull(review::includes) }
    val incomingBounds = remember(incomingReview) { BringIntoViewRequester() }
    val verifyReview by androidx.compose.runtime.rememberUpdatedState(incomingReviewCurrent)
    val finishReview by androidx.compose.runtime.rememberUpdatedState(onIncomingReviewFinished)
    LaunchedEffect(incomingReview, incomingAnchor?.id) {
        val review = incomingReview ?: return@LaunchedEffect
        androidx.compose.runtime.withFrameNanos { }
        if (incomingAnchor != null && verifyReview(review)) incomingBounds.bringIntoView()
        finishReview(review)
    }
    AdaptiveTransferColumns(
        composer = { compact ->
        // Disabling Choose file during apply can clear focus before this effect runs.
        val cardsFocusedBeforeTransition = recipientCardsHaveFocus
        LaunchedEffect(activeOutgoing?.id, compact, recipients.isNotEmpty()) {
            if (activeOutgoing == null) {
                // Keep the user's choice at terminal; a later attempt gets its own compact default.
                collapsedTransfer = null
            } else if (compact && recipients.isNotEmpty() && collapsedTransfer != activeOutgoing.id) {
                // Preserve user expansion across checkpoints; default collapse only for a new active attempt.
                if (cardsFocusedBeforeTransition) recipientDisclosureFocus.requestFocus()
                recipientsExpanded = false
                collapsedTransfer = activeOutgoing.id
            }
        }
        LaunchedEffect(snapshot.owner, compact, ready, snapshot.canStartTransfer, snapshot.error,
            restoredComposerReady, loadingRecipients, recipients.isNotEmpty(), actionable.isNotEmpty(), explicitRecipientSelection,
            recipientsManuallyChosen, recipientCardsHaveFocus) {
            if (!restoredHistoryHandled && compact && ready && restoredComposerReady && snapshot.canStartTransfer && snapshot.error == null &&
                !loadingRecipients && recipients.isNotEmpty() && actionable.isNotEmpty()) {
                // Wait for a meaningful restored result. Never hide a deliberate
                // device route, manual disclosure choice, or focused chooser.
                restoredHistoryHandled = true
                if (!explicitRecipientSelection && !recipientsManuallyChosen && !recipientCardsHaveFocus) {
                    recipientsExpanded = false
                }
            }
        }
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            FlowRow(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween,
                verticalArrangement = Arrangement.spacedBy(4.dp)) {
                if (recipients.isEmpty()) {
                    Text("Recipient", style = MaterialTheme.typography.titleMedium,
                        modifier = Modifier.align(Alignment.CenterVertically))
                } else {
                    TextButton(onClick = { recipientsManuallyChosen = true; recipientsExpanded = !recipientsExpanded },
                        modifier = Modifier.focusRequester(recipientDisclosureFocus).semantics {
                            stateDescription = if (recipientsExpanded) "Expanded" else "Collapsed"
                        }) {
                        Text("Recipient", style = MaterialTheme.typography.titleMedium)
                        Icon(if (recipientsExpanded) Icons.Default.ExpandLess else Icons.Default.ExpandMore,
                            contentDescription = if (recipientsExpanded) "Hide recipients" else "Show recipients")
                    }
                }
                TextButton(onClick = onRefreshRecipients, enabled = ready && !loadingRecipients) { Text("Refresh devices") }
            }
            if (recipientsExpanded || recipients.isEmpty()) {
                Text("Send a copy without syncing a folder.", style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
            } else {
                val activeRecipient = activeOutgoing?.recipient
                val choice = recipients.singleOrNull { it.recipient == activeRecipient }
                val deviceName = choice?.deviceName?.trim()?.takeUnless {
                    it.isBlank() || it.replace("\u200B", "") == activeRecipient?.deviceId
                }
                val accountName = choice?.accountName?.trim()?.takeUnless {
                    it.isBlank() || it.replace("\u200B", "") == activeRecipient?.accountId
                }
                val summary = activeRecipient?.let {
                    "To ${deviceName ?: "device ${it.deviceId.take(12)}"} · ${accountName ?: "Account ${it.accountId.take(12)}"}"
                } ?: if (recipients.size == 1) "1 recipient" else "${recipients.size} recipients"
                Text(summary, style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                if (ready && snapshot.canStartTransfer) {
                    Button(onClick = {
                        recipientsManuallyChosen = true
                        recipientsExpanded = true
                        recipientDisclosureFocus.requestFocus()
                    }) { Text("Send a file") }
                }
            }
        }
        if (snapshot.retiring) {
            Text("Finishing transfer cleanup…", modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
        } else if (snapshot.owner == null) {
            Text(if (snapshot.error == null) "Connecting to your file transfer service…" else "File transfers are unavailable.")
        }
        snapshot.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        if (ready && !snapshot.canStartTransfer) {
            snapshot.startBlock?.let { block ->
                Text(when (block) {
                    TransferStartBlock.HistoryRecovery -> "Saved transfer history needs recovery before a new file can be chosen."
                    TransferStartBlock.DocumentClosing -> "Waiting for a document operation to finish closing before a new file can be chosen."
                    TransferStartBlock.IncomingClosing -> "Waiting for an incoming transfer connection to close before a new file can be chosen."
                    TransferStartBlock.PreviousTransferRecovery -> "A previous transfer needs attention. Review its status in Transfers."
                    TransferStartBlock.ActiveTransfer -> "Finish or cancel the current transfer in Transfers before choosing another file."
                    TransferStartBlock.SessionClosing -> "A transfer connection still needs to close. Review its status in Transfers."
                }, modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                    style = MaterialTheme.typography.bodySmall)
            }
        }
        if (loadingRecipients) LinearProgressIndicator(Modifier.fillMaxWidth())
        if (ready && !loadingRecipients && receiptPeers != null && recipients.isEmpty()) {
            Text(emptyRecipientsMessage,
                style = MaterialTheme.typography.bodyMedium)
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedButton(onClick = onOpenDevices,
                    colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.primary),
                ) { Text("Devices") }
                TextButton(onClick = onOpenPeople) { Text("People") }
            }
        }
        if (recipientsExpanded) {
            Column(Modifier.onFocusChanged { recipientCardsHaveFocus = it.hasFocus }.focusGroup(),
                verticalArrangement = Arrangement.spacedBy(12.dp)) {
                recipients.forEach { choice ->
                    Card(Modifier.fillMaxWidth(),
                        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow)) {
                        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text(choice.deviceName.ifBlank { "Unnamed device" }, style = MaterialTheme.typography.titleSmall)
                            // A missing name arrives as the full verification key; keep that in identity details.
                            val accountName = choice.accountName.takeUnless {
                                it.isBlank() || it.replace("\u200B", "") == choice.recipient.accountId
                            }
                            val accountLabel = accountName ?: "Account · ${choice.recipient.accountId.take(12)}"
                            Text(accountLabel, style = MaterialTheme.typography.bodyMedium)
                            val shortIdentity = if (accountName == null) "Device ${choice.recipient.deviceId.take(12)}"
                                else "Device ${choice.recipient.deviceId.take(12)} · Account ${choice.recipient.accountId.take(12)}"
                            Text(shortIdentity,
                                style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                            TransferIdentityDetails(choice.recipient) {
                                Button(onClick = {
                                    recipientsManuallyChosen = true
                                    onSelectFile(choice.recipient)
                                }, enabled = ready && snapshot.canStartTransfer) { Text("Choose files") }
                            }
                        }
                    }
                }
            }
        }
        },
        history = {
        if (snapshot.entries.isNotEmpty()) Text("Transfers", style = MaterialTheme.typography.titleMedium)
        displayEntries.forEach { entry ->
            key(snapshot.owner, entry.id) {
                val submitted = submittedTransfer?.takeIf { it.id == entry.id && it.matches(snapshot) }
                val reveal = remember { BringIntoViewRequester() }
                var headerPlaced by remember(submitted, windowFocused) { mutableStateOf(false) }
                val submittedRow = if (submitted == null || !windowFocused) Modifier else Modifier
                    .bringIntoViewRequester(reveal)
                    .onGloballyPositioned { headerPlaced = it.isAttached }
                    .reportVisibleTransferHeader {
                        if (windowInfo.isWindowFocused) onSubmittedTransferShown(submitted)
                    }
                LaunchedEffect(submitted, requestedSubmittedTransfer, windowFocused, headerPlaced) {
                    if (windowFocused && headerPlaced && submitted != null && submitted == requestedSubmittedTransfer) reveal.bringIntoView()
                }
                Card(Modifier.fillMaxWidth(),
                    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow)) {
                    Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        val filename = entry.offer?.fileName ?: if (entry.phase == TransferPhase.Preparing)
                            "Preparing selected file" else "Selected file"
                        val compactReceipt = entry.phase in setOf(TransferPhase.Completed, TransferPhase.SavedToProvider) &&
                            entry.error == null && !entry.sessionCleanupPending && !entry.canResolve &&
                            entry.offer?.let { it.size >= 0 && entry.transferredBytes == it.size } == true
                        val cleanSavedReceipt = compactReceipt && entry.historicalReceipt
                        val cleanDeliveredReceipt = compactReceipt && !entry.incoming && entry.phase == TransferPhase.Completed &&
                            entry.restoredVerifiedOutgoing && entry !== foregroundEntry && entry.timing == null
                        val discloseFromTitle = cleanSavedReceipt || cleanDeliveredReceipt
                        val reference = entry.offer?.let { offer ->
                            val references = referencesByFile[Triple(entry.incoming, entry.recipient, offer.fileName)].orEmpty()
                            if (references.size <= 1) null else {
                                val prefix = offer.id.take(8)
                                if (references.count { it.startsWith(prefix) } == 1) "$prefix…" else offer.id
                            }
                        }
                        val compactPaused = !entry.incoming && entry.phase == TransferPhase.ReadyToResume &&
                            entry.error == null && !entry.sessionCleanupPending && !entry.canResolve
                        val pausedReference = reference.takeIf { compactPaused }
                        var receiptDetailsOpen by remember(discloseFromTitle) { mutableStateOf(false) }
                        Column(submittedRow, verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            if (discloseFromTitle) {
                                TransferReceiptTitle(filename, reference, receiptDetailsOpen,
                                    identityOnly = cleanDeliveredReceipt) { receiptDetailsOpen = !receiptDetailsOpen }
                            } else {
                                Text(filename, style = MaterialTheme.typography.titleMedium,
                                    modifier = if (entry === incomingAnchor) Modifier.bringIntoViewRequester(incomingBounds) else Modifier)
                            }
                            if (compactReceipt || pausedReference != null) {
                                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                    Text(phaseLabel(entry), modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                                    if (compactReceipt) {
                                        Text(formatTransferBytes(checkNotNull(entry.offer).size), style = MaterialTheme.typography.bodySmall,
                                            modifier = Modifier.align(Alignment.CenterVertically))
                                    } else {
                                        Text("Transfer $pausedReference", style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                            modifier = Modifier.align(Alignment.CenterVertically))
                                    }
                                }
                            } else {
                                Text(phaseLabel(entry), modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                            }
                        }
                        val progress = transferProgressPresentation(entry.phase, entry.transferredBytes, entry.offer?.size)
                        val outgoingCheckpoint = !entry.incoming && entry.phase != TransferPhase.Completed &&
                            entry.offer?.size?.let { it > 0 && entry.transferredBytes in 0..it } == true
                        val byteLabel = when {
                            outgoingCheckpoint && entry.transferredBytes == 0L ->
                                "No file data confirmed in this attempt · ${formatTransferBytes(checkNotNull(entry.offer).size)} file"
                            outgoingCheckpoint -> "Last confirmed: ${progress.byteLabel}"
                            else -> progress.byteLabel
                        }
                        if (!compactReceipt && (entry.offer != null || progress.indeterminate)) {
                            Text(byteLabel + (progress.percent?.let { " · $it%" } ?: ""),
                                style = MaterialTheme.typography.bodySmall)
                        }
                        progress.fraction?.let { fraction ->
                            LinearProgressIndicator(progress = { fraction }, modifier = Modifier.fillMaxWidth())
                        }
                        if (progress.indeterminate) LinearProgressIndicator(Modifier.fillMaxWidth())
                        if (progress.awaitingVerification) {
                            Text(if (entry.incoming) "File bytes received; waiting to save and verify."
                                else "File bytes transferred; waiting for the recipient to save and verify.",
                                style = MaterialTheme.typography.bodySmall)
                        }
                        if (entry.historicalReceipt) {
                            Text("Saved earlier · Current file not rechecked", style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                        val newIncomingOffer = entry.incoming && entry.phase == TransferPhase.AwaitingDestination &&
                            entry.destinationUri == null && !entry.historicalReceipt
                        val pausedOutgoing = !entry.incoming && entry.phase == TransferPhase.ReadyToResume
                        val recipient = entry.recipient
                        val name = if (ready && (compactReceipt || newIncomingOffer || pausedOutgoing)) {
                            receiptPeers?.singleOrNull { it.recipient == recipient }?.receiptDeviceName()
                        } else null
                        if (compactReceipt || newIncomingOffer) {
                            val peers = peersByDevicePrefix[recipient.deviceId.take(12)].orEmpty().asSequence()
                            val device = distinguishingTransferIdentityPrefix(recipient.deviceId, peers.map { it.deviceId })
                            val sameDeviceAccounts = peers.filter { it.deviceId == recipient.deviceId && it.accountId != recipient.accountId }
                            val account = distinguishingTransferIdentityPrefix(recipient.accountId, sameDeviceAccounts.map { it.accountId })
                            val peer = if (name == null) "device $device" else "$name · $device"
                            val label = if (entry.incoming) "From $peer" else "To $peer"
                            Text(if (!newIncomingOffer && sameDeviceAccounts.any()) "$label · Account $account" else label,
                                style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                            if (newIncomingOffer) {
                                Text("Account $account", style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                            }
                        } else {
                            Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                val device = recipient.deviceId.take(12)
                                val peer = if (name == null) "device $device" else "$name · $device"
                                Text(if (entry.incoming) "From $peer" else "To $peer", style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                                Text("Account ${entry.recipient.accountId.take(12)}", style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                            }
                        }
                        if (!discloseFromTitle && !compactPaused && reference != null) {
                            Text("Transfer $reference", style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                        TransferHistoryDetails(entry,
                            receiptTitleExpanded = receiptDetailsOpen.takeIf { discloseFromTitle },
                            pausedReference = pausedReference,
                            onResume = if (compactPaused) ({ onResume(entry.id) }) else null,
                            resumeEnabled = ready && snapshot.canStartTransfer)
                        entry.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                        when {
                            entry.incoming && entry.phase == TransferPhase.AwaitingDestination ->
                                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                    if (entry.destinationUri == null) {
                                        Button(onClick = { onChooseDestination(entry.id) }, enabled = ready && snapshot.canStartTransfer) { Text("Save to…") }
                                    } else {
                                        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                            if (entry.historicalReceipt) {
                                                Text("Acknowledging this receipt does not write the document again; its current contents have not been rechecked.",
                                                    style = MaterialTheme.typography.bodySmall)
                                            }
                                            Button(onClick = { onAcceptSavedDestination(entry.id) }, enabled = ready && snapshot.canStartTransfer) {
                                                Text(if (entry.historicalReceipt) "Acknowledge previous receipt" else "Resume save")
                                            }
                                        }
                                    }
                                    TextButton(onClick = { onDecline(entry.id) }, enabled = ready) { Text("Decline") }
                                }
                            entry.phase == TransferPhase.OutcomeUnknown -> {
                                if (entry.canResolve) {
                                    Text("Check and close the earlier connection. Your saved file is kept; this does not send it again.", style = MaterialTheme.typography.bodySmall)
                                    OutlinedButton(onClick = { onResolve(entry.id) }, enabled = ready,
                                        colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.primary)) { Text("Finish previous attempt") }
                                } else {
                                    Text("The earlier connection could not be identified. Your saved file is kept and will not be sent again automatically.",
                                        style = MaterialTheme.typography.bodySmall)
                                }
                            }
                            entry.sessionCleanupPending && entry.phase in setOf(TransferPhase.Interrupted,
                                TransferPhase.Completed, TransferPhase.SavedToProvider, TransferPhase.Cancelled, TransferPhase.Declined) -> {
                                OutlinedButton(onClick = { onCloseSession(entry.id) }, enabled = ready) { Text("Finish session cleanup") }
                            }
                            !compactPaused && !entry.incoming && entry.phase in setOf(TransferPhase.ReadyToResume, TransferPhase.Interrupted) -> {
                                Text("Resuming checks the recipient's saved position.", style = MaterialTheme.typography.bodySmall)
                                OutlinedButton(onClick = { onResume(entry.id) }, enabled = ready && snapshot.canStartTransfer,
                                    colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.primary)) { Text("Resume") }
                            }
                            entry.phase in setOf(TransferPhase.Preparing, TransferPhase.AwaitingAcceptance, TransferPhase.Sending,
                                TransferPhase.Receiving, TransferPhase.SavingToProvider) -> {
                                OutlinedButton(onClick = { onCancel(entry.id) }, enabled = ready) { Text("Cancel") }
                            }
                        }
                    }
                }
            }
        }
        },
    )
}

/** Keep the same composition and focus nodes while only their measured placement changes. */
@Composable
private fun AdaptiveTransferColumns(
    composer: @Composable ColumnScope.(Boolean) -> Unit,
    history: @Composable ColumnScope.() -> Unit,
) {
    BoxWithConstraints(Modifier.fillMaxWidth()) {
        val density = LocalDensity.current
        val wide = with(density) {
            val textScale = fontScale.coerceAtLeast(1f)
            constraints.hasBoundedWidth && constraints.maxWidth >=
                (280.dp.toPx() * textScale).roundToInt() + 24.dp.roundToPx() +
                (360.dp.toPx() * textScale).roundToInt()
        }
        Layout(modifier = Modifier.fillMaxWidth(), content = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) { composer(!wide) }
            Column(verticalArrangement = Arrangement.spacedBy(12.dp), content = history)
        }) { children, constraints ->
        val textScale = fontScale.coerceAtLeast(1f)
        val gap = 24.dp.roundToPx()
        val historyMinimum = (360.dp.toPx() * textScale).roundToInt()
        val composerWidth = if (wide) minOf((320.dp.toPx() * textScale).roundToInt(),
            constraints.maxWidth - gap - historyMinimum) else constraints.maxWidth
        val composerPlaceable = children[0].measure(constraints.copy(minWidth = 0, maxWidth = composerWidth, minHeight = 0))
        val historyWidth = if (wide) constraints.maxWidth - composerWidth - gap else constraints.maxWidth
        val historyPlaceable = children[1].measure(constraints.copy(minWidth = 0, maxWidth = historyWidth, minHeight = 0))
        val stackedGap = if (historyPlaceable.height > 0) 12.dp.roundToPx() else 0
        val contentHeight = if (wide) maxOf(composerPlaceable.height, historyPlaceable.height)
            else composerPlaceable.height + stackedGap + historyPlaceable.height
        layout(constraints.constrainWidth(if (wide) composerWidth + gap + historyPlaceable.width
            else maxOf(composerPlaceable.width, historyPlaceable.width)), constraints.constrainHeight(contentHeight)) {
            composerPlaceable.placeRelative(0, 0)
            historyPlaceable.placeRelative(if (wide) composerWidth + gap else 0,
                if (wide) 0 else composerPlaceable.height + stackedGap)
        }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun TransferHistoryDetails(
    entry: TransferView,
    receiptTitleExpanded: Boolean?,
    pausedReference: String?,
    onResume: (() -> Unit)? = null,
    resumeEnabled: Boolean = false,
) {
    var identityExpanded by remember(entry.id, entry.recipient) { mutableStateOf(false) }
    val identityBounds = remember(entry.id, entry.recipient) { BringIntoViewRequester() }
    var identityFocused by remember(entry.id, entry.recipient) { mutableStateOf(false) }
    var identitySize by remember(entry.id, entry.recipient) { mutableStateOf(IntSize.Zero) }
    LaunchedEffect(identityFocused, identityExpanded, identitySize) {
        // Collapsing long details changes the scroll range while this same control keeps focus.
        // Reveal its measured collapsed bounds; do not move focus or fight ordinary scrolling.
        if (identityFocused && !identityExpanded && identitySize.width > 0 && identitySize.height > 0) {
            identityBounds.bringIntoView()
        }
    }
    var receiptExpanded by remember(entry.id, entry.historicalReceipt) { mutableStateOf(false) }
    val senderTiming = entry.timing.takeIf { !entry.incoming && entry.phase == TransferPhase.Completed }
    val hasReceipt = entry.historicalReceipt || entry.phase == TransferPhase.SavedToProvider || senderTiming != null
    if (receiptTitleExpanded == null) FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalArrangement = Arrangement.spacedBy(4.dp)) {
        val identityLabel = if (identityExpanded) "Hide identity" else "Identity details"
        TextButton(onClick = { identityExpanded = !identityExpanded }, modifier = Modifier
            .bringIntoViewRequester(identityBounds)
            .onSizeChanged { identitySize = it }
            .onFocusChanged { identityFocused = it.isFocused }
            .semantics {
                stateDescription = if (identityExpanded) "Expanded" else "Collapsed"
                if (pausedReference != null) contentDescription = "$identityLabel for transfer $pausedReference"
            }) { Text(identityLabel) }
        if (hasReceipt) {
            TextButton(onClick = { receiptExpanded = !receiptExpanded }, modifier = Modifier.semantics {
                stateDescription = if (receiptExpanded) "Expanded" else "Collapsed"
            }) { Text(if (receiptExpanded) "Hide receipt" else "Receipt details") }
        }
        if (onResume != null) {
            OutlinedButton(onClick = onResume, enabled = resumeEnabled,
                modifier = if (pausedReference == null) Modifier else Modifier.semantics {
                    contentDescription = "Resume transfer $pausedReference"
                },
                colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.primary)) { Text("Resume") }
        }
    }
    if (receiptTitleExpanded ?: identityExpanded) {
        entry.offer?.let { Text("Transfer reference\n${it.id}", style = MaterialTheme.typography.bodySmall) }
        Text("Account\n${entry.recipient.accountId}\nDevice\n${entry.recipient.deviceId}",
            style = MaterialTheme.typography.bodySmall)
        if (onResume != null) {
            Text("Resuming checks the recipient's saved position.", style = MaterialTheme.typography.bodySmall)
        }
    }
    val showReceipt = hasReceipt && (receiptTitleExpanded ?: receiptExpanded)
    if (showReceipt && senderTiming != null) {
        val timing = transferTimingPresentation(senderTiming)
        Text(timing.payload, style = MaterialTheme.typography.bodySmall)
        Text(timing.rate, style = MaterialTheme.typography.bodySmall)
        Text(timing.confirmation, style = MaterialTheme.typography.bodySmall)
        Text("Confirmation wait includes waiting for the recipient to save and confirm.",
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    } else if (showReceipt) {
        Text(if (entry.historicalReceipt)
            "Already received and verified earlier. Acknowledging this receipt does not write the document again; its current contents have not been rechecked."
            else "Saved and verified with your chosen document provider. Cloud upload may finish separately.",
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

@Composable
private fun TransferReceiptTitle(
    filename: String,
    reference: String?,
    expanded: Boolean,
    identityOnly: Boolean,
    onToggle: () -> Unit,
) {
    val bounds = remember { BringIntoViewRequester() }
    var focused by remember { mutableStateOf(false) }
    var size by remember { mutableStateOf(IntSize.Zero) }
    LaunchedEffect(focused, expanded, size) {
        if (focused && !expanded && size.width > 0 && size.height > 0) bounds.bringIntoView()
    }
    val keyboardOutline = focused && LocalInputModeManager.current.inputMode == InputMode.Keyboard
    val outline = if (keyboardOutline) Modifier.border(2.dp, MaterialTheme.colorScheme.onSurface, MaterialTheme.shapes.small)
        else Modifier
    Row(Modifier.fillMaxWidth().heightIn(min = 48.dp)
        .bringIntoViewRequester(bounds)
        .onSizeChanged { size = it }
        .onFocusChanged { focused = it.isFocused }
        .clickable(role = Role.Button, onClick = onToggle,
            onClickLabel = if (!identityOnly) null else if (expanded) "Hide identity details" else "Show identity details")
        .semantics { stateDescription = if (expanded) "Expanded" else "Collapsed" }
        .then(outline)
        .padding(4.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(filename, style = MaterialTheme.typography.titleMedium)
            if (reference != null) Text("Transfer $reference", style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Icon(if (expanded) Icons.Default.ExpandLess else Icons.Default.ExpandMore,
            contentDescription = null, modifier = Modifier.size(18.dp), tint = MaterialTheme.colorScheme.primary)
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun TransferIdentityDetails(
    recipient: TransferRecipient,
    action: @Composable () -> Unit = {},
) {
    var expanded by remember(recipient) { mutableStateOf(false) }
    FlowRow(Modifier.fillMaxWidth().testTag("transfer-recipient-actions"),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalArrangement = Arrangement.spacedBy(4.dp)) {
        TextButton(onClick = { expanded = !expanded }) { Text(if (expanded) "Hide identity" else "Identity details") }
        action()
    }
    if (expanded) {
        Text("Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}",
            style = MaterialTheme.typography.bodySmall)
    }
}

private fun phaseLabel(entry: TransferView): String = when (entry.phase) {
    TransferPhase.Preparing -> "Preparing a resumable copy"
    TransferPhase.AwaitingAcceptance -> "Waiting for the recipient"
    TransferPhase.AwaitingDestination -> when {
        !entry.incoming || entry.destinationUri == null -> "Choose where to save this incoming file"
        entry.historicalReceipt -> "Previous receipt awaiting acknowledgement"
        else -> "Ready to resume saving to the selected location"
    }
    TransferPhase.ReadyToResume -> "Ready to resume"
    TransferPhase.Sending -> "Sending"
    TransferPhase.Receiving -> "Receiving"
    TransferPhase.SavingToProvider -> "Saving and verifying"
    TransferPhase.SavedToProvider -> "Saved to selected location"
    TransferPhase.Completed -> "Delivered and verified"
    TransferPhase.Interrupted -> "Interrupted"
    TransferPhase.Cancelled -> "Cancelled"
    TransferPhase.Declined -> "Declined by the recipient"
    TransferPhase.OutcomeUnknown -> "Previous transfer needs attention"
}
