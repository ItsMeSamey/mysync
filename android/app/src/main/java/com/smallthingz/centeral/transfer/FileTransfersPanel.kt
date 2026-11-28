package com.smallthingz.centeral.transfer

import android.content.Context
import android.content.res.Configuration
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Path
import android.graphics.Rect
import android.os.Bundle
import android.icu.lang.UCharacter
import android.icu.lang.UProperty
import android.view.View
import android.view.ViewGroup
import android.view.ViewTreeObserver
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.LinearLayout
import android.widget.ProgressBar
import androidx.core.view.ViewCompat
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import smallthingz.ui.components.NativeClickableRow
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.text.NativeTypographyRole
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.unit.Density
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import kotlin.math.roundToInt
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


/** Attach view to the host viewport. Render on the main thread, save with host state, close at retirement. */
internal class FileTransfersPanelController(
    private val ui: CenteralNativeUi,
    savedState: Bundle? = null,
) : AutoCloseable {
    private var pendingState = savedState?.let { Bundle(it) }
    private var closed = false
    private var binding = Any()
    private data class Disclosure(
        val kind: String, val recipient: TransferRecipient, val id: String? = null,
        val occurrence: Int = 0, val variant: Boolean = false,
    ) {
        fun save() = Bundle().apply {
            putString("kind", kind)
            putString("account", recipient.accountId)
            putString("device", recipient.deviceId)
            putString("id", id)
            putInt("occurrence", occurrence)
            putBoolean("variant", variant)
        }

        companion object {
            fun restore(state: Bundle): Disclosure? {
                return Disclosure(
                    state.getString("kind") ?: return null,
                    TransferRecipient(state.getString("account") ?: return null, state.getString("device") ?: return null),
                    state.getString("id"), state.getInt("occurrence"), state.getBoolean("variant"),
                )
            }
        }
    }

    private val composer = ui.column()
    private val history = ui.column()
    private var wide = false
    private var measured = false
    private var textDensity = ui.environment.textDensity
    val view: ViewGroup = TransferPanelColumns(ui.context, composer, history, ::onColumnsMeasured)
    private val paletteRegistration = ui.observePalette { update?.invoke() }
    private var owner: TransferOwner? = null
    private var observedOutgoing: Pair<String, TransferRecipient>? = null
    private var recipientsExpanded = true
    private var manual = false
    private var restored = false
    private var collapsed: String? = null
    private val expanded = mutableSetOf<Disclosure>()
    private var update: (() -> Unit)? = null
    private var visibilityCheck: (() -> Unit)? = null
    private var handledReview: Pair<IncomingFileReview, String?>? = null
    private var revealed: SubmittedSharedTransfer? = null
    fun save(): Bundle {
        pendingState?.let { return Bundle(it) }
        val current = owner ?: return Bundle()
        return Bundle().apply {
            putString("owner", current.accountId)
            putLong("generation", current.accountGeneration)
            putString("provider", current.providerGeneration)
            putBoolean("expanded", recipientsExpanded)
            putBoolean("manual", manual)
            putBoolean("restored", restored)
            putString("collapsed", collapsed)
            observedOutgoing?.let { (id, recipient) ->
                putString("observed", id)
                putString("account", recipient.accountId)
                putString("device", recipient.deviceId)
            }
            putParcelableArrayList("disclosures", ArrayList(expanded.map { it.save() }))
        }
    }

    @Suppress("DEPRECATION")
    private fun restore(current: TransferOwner) {
        val state = pendingState ?: return
        pendingState = null
        if (state.getString("owner") != current.accountId || state.getLong("generation") != current.accountGeneration ||
            state.getString("provider") != current.providerGeneration) return
        recipientsExpanded = state.getBoolean("expanded", true)
        manual = state.getBoolean("manual")
        restored = state.getBoolean("restored")
        collapsed = state.getString("collapsed")
        val account = state.getString("account")
        val device = state.getString("device")
        if (account != null && device != null) observedOutgoing = state.getString("observed")?.let { it to TransferRecipient(account, device) }
        state.getParcelableArrayList<Bundle>("disclosures")?.mapNotNullTo(expanded) { Disclosure.restore(it) }
    }
    private val preDraw = ViewTreeObserver.OnPreDrawListener { visibilityCheck?.invoke(); true }
    private val attach = object : View.OnAttachStateChangeListener {
        override fun onViewAttachedToWindow(v: View) { v.viewTreeObserver.addOnPreDrawListener(preDraw) }
        override fun onViewDetachedFromWindow(v: View) { v.viewTreeObserver.removeOnPreDrawListener(preDraw) }
    }

    init { view.addOnAttachStateChangeListener(attach) }

    private fun onColumnsMeasured(nextWide: Boolean, metricsChanged: Boolean) {
        val rebind = !measured || wide != nextWide || metricsChanged
        measured = true
        wide = nextWide
        if (rebind) view.post { update?.invoke() }
    }

    // Data rows belong to one owner. Rebind surviving controls in place on progress and callback changes.
    private val nodes = mutableMapOf<List<Any?>, View>()
    private val used = mutableSetOf<List<Any?>>()
    private val positions = mutableMapOf<LinearLayout, Int>()
    private fun <T : View> mount(parent: LinearLayout, key: List<Any?>, create: () -> T): T {
        used.add(key)
        @Suppress("UNCHECKED_CAST")
        val child = nodes.getOrPut(key, create) as T
        val index = positions[parent] ?: 0
        positions[parent] = index + 1
        if (parent.getChildAt(index) !== child) {
            val focused = child.findFocus()
            (child.parent as? LinearLayout)?.removeView(child)
            parent.addView(child, index)
            focused?.requestFocus()
        }
        return child
    }

    private fun retireUnused() {
        val obsolete = nodes.keys.filterNot(used::contains)
        // Children were registered after their parent. Release each helper exactly once.
        for (key in obsolete.asReversed()) {
            val child = nodes.remove(key) ?: continue
            (child.parent as? LinearLayout)?.removeView(child)
            if (child is TransferReceiptTitleView) child.close()
            ui.release(child)
        }
    }

    private fun reveal(child: View) {
        child.requestRectangleOnScreen(Rect(0, 0, child.width, child.height), true)
    }

    fun render(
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
        if (closed) return
        val metrics = ui.context.resources
        if (metrics.displayMetrics.density != textDensity.density || metrics.configuration.fontScale != textDensity.fontScale) {
            textDensity = Density(ui.context)
            // Column mode belongs to the previous text metrics until the next measurement.
            // Wait for that layout before applying a new owner's automatic compact state.
            measured = false
        }
        val currentBinding = Any()
        binding = currentBinding
        update = { render(snapshot,
            recipients,
            loadingRecipients,
            onRefreshRecipients,
            onOpenDevices,
            onOpenPeople,
            onSelectFile,
            onChooseDestination,
            onAcceptSavedDestination,
            onDecline,
            onCancel,
            onResume,
            onResolve,
            onCloseSession,
            emptyRecipientsMessage,
            explicitRecipientSelection,
            restoredComposerReady,
            incomingReview,
            incomingReviewCurrent,
            onIncomingReviewFinished,
            receiptPeers,
            submittedTransfer,
            requestedSubmittedTransfer,
            onSubmittedTransferShown) }
        if (owner != snapshot.owner) {
            used.clear()
            // The static Recipient disclosure is the same keyboard stop across refreshes.
            // Keep that view, then rebind it below; all recipient and transfer rows retire.
            if (owner != null && snapshot.owner != null && recipients.isNotEmpty()) {
                used.add(listOf("composer", "recipient"))
            }
            retireUnused()
            owner = snapshot.owner
            observedOutgoing = null
            recipientsExpanded = true
            manual = false
            restored = false
            collapsed = null
            expanded.clear()
            handledReview = null
            revealed = null
            snapshot.owner?.let(::restore)
        }
        used.clear()
        positions.clear()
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
        val observedEntry = observedOutgoing?.let { (id, recipient) ->
            snapshot.entries.singleOrNull { it.id == id }
                ?.takeIf { !it.incoming && it.recipient == recipient }
        }
        val currentOutgoing = activeOutgoing?.takeIf { active ->
            snapshot.entries.count { it.id == active.id } == 1
        }
        observedOutgoing = if (!ready) null else (currentOutgoing ?: observedEntry)?.let { it.id to it.recipient }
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

        var parent = composer
        var scope = listOf<Any?>("composer")
        fun section(container: LinearLayout, key: List<Any?>): LinearLayout =
            mount(container, key) { ui.column(gapDp = 4) }
        fun wrap(container: LinearLayout, key: List<Any?>): LinearLayout =
            mount(container, key) { TransferWrapRow(ui.context) }

        fun label(id: String, value: String, live: Boolean = false, error: Boolean = false): View {
            val role = when (id) {
                "title", "filename", "recipientLabel" -> NativeTypographyRole.TITLE_MEDIUM
                "device" -> NativeTypographyRole.TITLE_SMALL
                "account", "empty" -> NativeTypographyRole.BODY_MEDIUM
                "phase", "error", "owner", "retiring" -> NativeTypographyRole.BODY_LARGE
                else -> NativeTypographyRole.BODY_SMALL
            }
            val tone = when {
                error -> CenteralTextTone.ERROR
                id == "pausedRef" -> CenteralTextTone.MUTED
                else -> CenteralTextTone.DEFAULT
            }
            val text = mount(parent, scope + id) { ui.text(value, role, tone) }
            text.setTypography(ui.environment.appearance.typography[role], textDensity, ui.environment.sharedFontResolver)
            text.setText(value)
            if (live) text.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            return text
        }
        fun guardedClick(control: View, key: List<Any?>, click: () -> Unit): () -> Unit = {
            if (binding === currentBinding && nodes[key] === control && control.isEnabled &&
                control.isAttachedToWindow && control.isShown && control.hasWindowFocus()) click()
        }
        fun action(id: String, title: String, enabled: Boolean = true, click: () -> Unit): NativeMaterialButtonView {
            val key = scope + id
            val tier = when (id) {
                "choose", "send", "accept", "save" -> CenteralButtonTier.FILLED
                "resume", "resolve", "cleanup", "cancel", "devices" -> CenteralButtonTier.OUTLINED
                else -> CenteralButtonTier.TEXT
            }
            val button = mount(parent, key) { ui.button(title, enabled, tier) {} }
            button.contentDescription = null
            button.bindTypography(textDensity, ui.environment.sharedFontResolver)
            ui.bindButton(button, title, enabled, guardedClick(button, key, click))
            return button
        }
        fun toggleDisclosure(key: Disclosure, open: Boolean) {
            if (open) expanded.remove(key) else expanded.add(key)
            val focused = view.findFocus()
            update?.invoke()
            if (open && focused != null) focused.post { if (focused.hasFocus()) reveal(focused) }
        }
        fun disclosure(id: String, title: String, key: Disclosure): View {
            val open = key in expanded
            val control = action(id, title) { toggleDisclosure(key, open) }
            ViewCompat.setStateDescription(control, if (open) "Expanded" else "Collapsed")
            return control
        }
        fun receiptTitle(filename: String, reference: String?, key: Disclosure, identityOnly: Boolean): View {
            val nodeKey = scope + "titleButton"
            val titleRole = NativeTypographyRole.TITLE_MEDIUM
            val referenceRole = NativeTypographyRole.BODY_SMALL
            val control = mount(parent, nodeKey) {
                TransferReceiptTitleView(ui.text(filename, titleRole), ui.text("", referenceRole, CenteralTextTone.MUTED))
            }
            val environment = ui.environment
            control.label.setTypography(environment.appearance.typography[titleRole], textDensity, environment.sharedFontResolver)
            control.label.setText(filename)
            control.reference.setTypography(environment.appearance.typography[referenceRole], textDensity, environment.sharedFontResolver)
            control.reference.setText(reference?.let { "Transfer $it" }.orEmpty())
            control.reference.visibility = if (reference == null) View.GONE else View.VISIBLE
            val open = key in expanded
            control.bind(open, identityOnly, environment.palette.onSurface, environment.palette.primary,
                guardedClick(control, nodeKey) { toggleDisclosure(key, open) })
            return control
        }
        fun progressBar(id: String, fraction: Float? = null) {
            val bar = mount(parent, scope + id) {
                ProgressBar(ui.context, null, android.R.attr.progressBarStyleHorizontal)
            }
            bar.isIndeterminate = fraction == null
            if (fraction != null) {
                bar.max = 1000
                // Rounding must not turn an unfinished byte count into a full bar.
                bar.progress = (fraction * bar.max).roundToInt()
                    .coerceAtMost(if (fraction < 1f) bar.max - 1 else bar.max)
            }
        }
        val cardsFocused = nodes.any { (key, node) -> key.firstOrNull() == "choice" && node.hasFocus() }
        val collapseNow = measured && !wide && activeOutgoing != null && recipients.isNotEmpty() && collapsed != activeOutgoing.id
        if (activeOutgoing == null) collapsed = null
        if (collapseNow) {
            collapsed = activeOutgoing?.id
            recipientsExpanded = false
        }
        if (!restored && measured && !wide && ready && restoredComposerReady && snapshot.canStartTransfer &&
            snapshot.error == null && !loadingRecipients && recipients.isNotEmpty() && actionable.isNotEmpty()) {
            restored = true
            if (!explicitRecipientSelection && !manual && !cardsFocused) recipientsExpanded = false
        }
        val recipientButton = if (recipients.isEmpty()) {
            label("recipientLabel", "Recipient")
            null
        } else action("recipient", "Recipient") {
            manual = true
            recipientsExpanded = !recipientsExpanded
            update?.invoke()
        }.also {
            ViewCompat.setStateDescription(it, if (recipientsExpanded) "Expanded" else "Collapsed")
            it.contentDescription = if (recipientsExpanded) "Recipient, Hide recipients" else "Recipient, Show recipients"
            if (collapseNow && cardsFocused) it.requestFocus()
        }
        action("refresh", "Refresh devices", ready && !loadingRecipients, onRefreshRecipients)
        if (recipientsExpanded || recipients.isEmpty()) label("intro", "Send a copy without syncing a folder.")
        else {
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

            label("summary", summary)
            if (ready && snapshot.canStartTransfer) action("send", "Send a file") {
                manual = true
                recipientsExpanded = true
                update?.invoke()
                recipientButton?.requestFocus()
            }
        }
        if (snapshot.retiring) label("retiring", "Finishing transfer cleanup…", live = true)
        else if (snapshot.owner == null) label("owner", if (snapshot.error == null)
            "Connecting to your file transfer service…" else "File transfers are unavailable.")
        snapshot.error?.let { label("error", it, error = true) }
        if (ready && !snapshot.canStartTransfer) snapshot.startBlock?.let { block ->
            label("block", when (block) {
                TransferStartBlock.HistoryRecovery -> "Saved transfer history needs recovery before a new file can be chosen."
                TransferStartBlock.DocumentClosing -> "Waiting for a document operation to finish closing before a new file can be chosen."
                TransferStartBlock.IncomingClosing -> "Waiting for an incoming transfer connection to close before a new file can be chosen."
                TransferStartBlock.PreviousTransferRecovery -> "A previous transfer needs attention. Review its status in Transfers."
                TransferStartBlock.ActiveTransfer -> "Finish or cancel the current transfer in Transfers before choosing another file."
                TransferStartBlock.SessionClosing -> "A transfer connection still needs to close. Review its status in Transfers."

            }, live = true)
        }
        if (loadingRecipients) progressBar("loading")
        if (ready && !loadingRecipients && receiptPeers != null && recipients.isEmpty()) {
            label("empty", emptyRecipientsMessage)
            action("devices", "Devices", click = onOpenDevices)
            action("people", "People", click = onOpenPeople)
        }
        val choicesSeen = mutableMapOf<TransferRecipient, Int>()
        if (recipientsExpanded) recipients.forEach { choice ->
            val occurrence = choicesSeen[choice.recipient] ?: 0
            choicesSeen[choice.recipient] = occurrence + 1
            scope = listOf("choice", choice.recipient, occurrence)
            parent = section(composer, scope)
            label("device", choice.deviceName.ifBlank { "Unnamed device" })
            val accountName = choice.accountName.takeUnless {
                it.isBlank() || it.replace("\u200B", "") == choice.recipient.accountId
            }
            val accountLabel = accountName ?: "Account · ${choice.recipient.accountId.take(12)}"

            label("account", accountLabel)
            val shortIdentity = if (accountName == null) "Device ${choice.recipient.deviceId.take(12)}"
                else "Device ${choice.recipient.deviceId.take(12)} · Account ${choice.recipient.accountId.take(12)}"

            label("short", shortIdentity)
            val key = Disclosure("choice", choice.recipient, occurrence = occurrence)
            val recipientCard = parent
            parent = wrap(recipientCard, scope + "actions")
            disclosure("toggle", if (key in expanded) "Hide identity" else "Identity details", key)
            action("choose", "Choose files", ready && snapshot.canStartTransfer) { manual = true; onSelectFile(choice.recipient) }
            parent = recipientCard
            if (key in expanded) label("details", "Account\n${choice.recipient.accountId}\nDevice\n${choice.recipient.deviceId}")
        }
        parent = history
        scope = listOf("history")
        if (displayEntries.isNotEmpty()) label("title", "Transfers")
        val incomingAnchor = incomingReview?.takeIf { ready && it.owner == snapshot.owner }
            ?.let { displayEntries.firstOrNull(it::includes) }
        var incomingHeader: View? = null
        var submittedHeader: View? = null
        val submitted = submittedTransfer?.takeIf { it.matches(snapshot) }
        val idCounts = mutableMapOf<String, Int>()
        displayEntries.forEach { entry ->
            val occurrence = idCounts[entry.id] ?: 0
            idCounts[entry.id] = occurrence + 1
            scope = listOf("entry", entry.id, entry.recipient, entry.incoming, occurrence)
            val card = section(history, scope)
            parent = section(card, scope + "header")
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

            val titleKey = Disclosure("title", entry.recipient, entry.id, occurrence, entry.incoming)
            val title = if (discloseFromTitle) receiptTitle(filename, reference, titleKey, cleanDeliveredReceipt)
            else label("filename", filename)
            if (entry === incomingAnchor) incomingHeader = title
            if (submitted?.id == entry.id) submittedHeader = parent
            if (compactReceipt || pausedReference != null) parent = wrap(parent, scope + "status")
            label("phase", phaseLabel(entry), live = true)
            if (compactReceipt) label("size", formatTransferBytes(checkNotNull(entry.offer).size))
            else if (pausedReference != null) label("pausedRef", "Transfer $pausedReference")
            parent = card
            val progress = transferProgressPresentation(entry.phase, entry.transferredBytes, entry.offer?.size)
            val outgoingCheckpoint = !entry.incoming && entry.phase != TransferPhase.Completed &&
                entry.offer?.size?.let { it > 0 && entry.transferredBytes in 0..it } == true
            val byteLabel = when {
                outgoingCheckpoint && entry.transferredBytes == 0L ->
                    "No file data confirmed in this attempt · ${formatTransferBytes(checkNotNull(entry.offer).size)} file"
                outgoingCheckpoint -> "Last confirmed: ${progress.byteLabel}"
                else -> progress.byteLabel
            }

            if (!compactReceipt && (entry.offer != null || progress.indeterminate))
                label("bytes", byteLabel + (progress.percent?.let { " · $it%" } ?: ""))
            progress.fraction?.let { progressBar("progress", it) }
            if (progress.indeterminate) progressBar("waiting")
            if (progress.awaitingVerification) label("verify", if (entry.incoming)
                "File bytes received; waiting to save and verify." else "File bytes transferred; waiting for the recipient to save and verify.")
            if (entry.historicalReceipt) label("earlier", "Saved earlier · Current file not rechecked")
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
                val direction = if (entry.incoming) "From $peer" else "To $peer"

                label("peer", if (!newIncomingOffer && sameDeviceAccounts.any()) "$direction · Account $account" else direction)
                if (newIncomingOffer) label("account", "Account $account")
            } else {
                val device = recipient.deviceId.take(12)
                val peer = if (name == null) "device $device" else "$name · $device"
                label("peer", if (entry.incoming) "From $peer" else "To $peer")
                label("account", "Account ${recipient.accountId.take(12)}")
            }
            if (!discloseFromTitle && !compactPaused && reference != null) label("reference", "Transfer $reference")
            val identityKey = Disclosure("identity", recipient, entry.id, occurrence, entry.incoming)
            val receiptKey = Disclosure(if (entry.incoming) "incomingReceipt" else "outgoingReceipt", recipient, entry.id, occurrence, entry.historicalReceipt)
            val senderTiming = entry.timing.takeIf { !entry.incoming && entry.phase == TransferPhase.Completed }
            val hasReceipt = entry.historicalReceipt || entry.phase == TransferPhase.SavedToProvider || senderTiming != null
            if (!discloseFromTitle) {
                parent = wrap(card, scope + "actions")
                val identity = if (identityKey in expanded) "Hide identity" else "Identity details"
                disclosure("identityButton", identity, identityKey).contentDescription =
                    pausedReference?.let { "$identity for transfer $it" }
                if (hasReceipt) disclosure("receiptButton", if (receiptKey in expanded) "Hide receipt" else "Receipt details", receiptKey)
                if (compactPaused) action("resume", "Resume", ready && snapshot.canStartTransfer) { onResume(entry.id) }
                    .contentDescription = pausedReference?.let { "Resume transfer $it" }
                parent = card
            }
            if (if (discloseFromTitle) titleKey in expanded else identityKey in expanded) {
                entry.offer?.let { label("fullReference", "Transfer reference\n${it.id}") }
                label("fullIdentity", "Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}")
                if (compactPaused) label("resumeHint", "Resuming checks the recipient's saved position.")
            }
            if (hasReceipt && (if (discloseFromTitle) titleKey in expanded else receiptKey in expanded)) {
                if (senderTiming != null) {
                    val timing = transferTimingPresentation(senderTiming)
                    label("payload", timing.payload)
                    label("rate", timing.rate)
                    label("confirmation", timing.confirmation)
                    label("timingHint", "Confirmation wait includes waiting for the recipient to save and confirm.")
                } else label("receiptDetails", if (entry.historicalReceipt)
                    "Already received and verified earlier. Acknowledging this receipt does not write the document again; its current contents have not been rechecked."
                    else "Saved and verified with your chosen document provider. Cloud upload may finish separately.")
            }
            entry.error?.let { label("error", it, error = true) }
            when {
                entry.incoming && entry.phase == TransferPhase.AwaitingDestination -> {
                    if (entry.destinationUri == null) action("save", "Save to…", ready && snapshot.canStartTransfer) { onChooseDestination(entry.id) }
                    else {
                        if (entry.historicalReceipt) label("ackHint", "Acknowledging this receipt does not write the document again; its current contents have not been rechecked.")
                        action("accept", if (entry.historicalReceipt) "Acknowledge previous receipt" else "Resume save",
                            ready && snapshot.canStartTransfer) { onAcceptSavedDestination(entry.id) }
                    }
                    action("decline", "Decline", ready) { onDecline(entry.id) }
                }
                entry.phase == TransferPhase.OutcomeUnknown -> {
                    if (entry.canResolve) {
                        label("resolveHint", "Check and close the earlier connection. Your saved file is kept; this does not send it again.")
                        action("resolve", "Finish previous attempt", ready) { onResolve(entry.id) }
                    } else label("unknown", "The earlier connection could not be identified. Your saved file is kept and will not be sent again automatically.")
                }
                entry.sessionCleanupPending && entry.phase in setOf(TransferPhase.Interrupted, TransferPhase.Completed,
                    TransferPhase.SavedToProvider, TransferPhase.Cancelled, TransferPhase.Declined) ->
                    action("cleanup", "Finish session cleanup", ready) { onCloseSession(entry.id) }
                !compactPaused && !entry.incoming && entry.phase in setOf(TransferPhase.ReadyToResume, TransferPhase.Interrupted) -> {
                    label("resumeHint", "Resuming checks the recipient's saved position.")
                    action("resume", "Resume", ready && snapshot.canStartTransfer) { onResume(entry.id) }
                }
                entry.phase in setOf(TransferPhase.Preparing, TransferPhase.AwaitingAcceptance, TransferPhase.Sending,
                    TransferPhase.Receiving, TransferPhase.SavingToProvider) -> action("cancel", "Cancel", ready) { onCancel(entry.id) }
            }
        }
        retireUnused()
        if (incomingReview == null) handledReview = null
        if (submitted != requestedSubmittedTransfer || submitted != revealed) revealed = null
        var reported = false
        visibilityCheck = check@{
            if (closed || currentBinding !== binding || !view.isAttachedToWindow || !view.isShown ||
                view.windowVisibility != View.VISIBLE || !view.hasWindowFocus()) {
                revealed = null
                reported = false
                return@check
            }
            if (ready && incomingReview != null && incomingReview.owner == owner && handledReview != (incomingReview to incomingAnchor?.id)) {
                handledReview = incomingReview to incomingAnchor?.id
                incomingHeader?.let { if (incomingReviewCurrent(incomingReview) && currentBinding === binding && it.isShown) reveal(it) }
                if (currentBinding === binding && view.isShown && view.hasWindowFocus()) onIncomingReviewFinished(incomingReview)
                return@check
            }

            val header = submittedHeader ?: return@check
            if (submitted == null || !header.isShown || header.width <= 0 || header.height <= 0) return@check
            if (submitted == requestedSubmittedTransfer && revealed != submitted) {
                revealed = submitted
                reveal(header)
            }
            val bounds = Rect()
            if (header.getLocalVisibleRect(bounds) &&
                bounds.contains(0, 0, header.width, header.height)) {
                if (!reported && binding === currentBinding && header.hasWindowFocus()) {
                    reported = true
                    onSubmittedTransferShown(submitted)
                }
            } else reported = false
        }
        view.invalidate()
    }

    override fun close() {
        if (closed) return
        closed = true
        binding = Any()
        visibilityCheck = null
        update = null
        paletteRegistration.close()
        view.removeOnAttachStateChangeListener(attach)
        if (view.viewTreeObserver.isAlive) view.viewTreeObserver.removeOnPreDrawListener(preDraw)
        nodes.values.filterIsInstance<TransferReceiptTitleView>().forEach(TransferReceiptTitleView::close)
        ui.release(view)
        nodes.clear()
        positions.clear()
        used.clear()
        pendingState = null
        expanded.clear()
    }
}

/** One keyboard and accessibility stop for the filename and its optional receipt reference. */
internal class TransferReceiptTitleView(val label: ParagraphView, val reference: ParagraphView) :
    NativeClickableRow(label.context, inputRoot = { null }), AutoCloseable {
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.STROKE }
    private val chevron = Path()
    private var onClick: (() -> Unit)? = null
    private var expanded = false
    private var identityOnly = false
    private var outlineColor = 0
    private var chevronColor = 0

    init {
        setWillNotDraw(false)
        defaultFocusHighlightEnabled = false
        label.importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        reference.importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        addView(label)
        addView(reference)
    }

    fun bind(expanded: Boolean, identityOnly: Boolean, ink: Int, accent: Int, onClick: () -> Unit) {
        this.expanded = expanded
        this.identityOnly = identityOnly
        outlineColor = ink
        chevronColor = accent
        this.onClick = onClick
        bindAction(true, ink)
        ViewCompat.setStateDescription(this, if (expanded) "Expanded" else "Collapsed")
        invalidate()
    }

    override val hasRowAction: Boolean get() = onClick != null
    override fun activateRow() { onClick?.invoke() }
    override fun getAccessibilityClassName(): CharSequence = "android.widget.Button"

    override fun onInitializeAccessibilityNodeInfo(info: AccessibilityNodeInfo) {
        super.onInitializeAccessibilityNodeInfo(info)
        info.text = buildString {
            append(label.getText())
            if (reference.visibility == VISIBLE) {
                append('\n')
                append(reference.getText())
            }
        }
        if (identityOnly && isEnabled && isClickable) {
            info.removeAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_CLICK)
            info.addAction(AccessibilityNodeInfo.AccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK,
                if (expanded) "Hide identity details" else "Show identity details"))
        }
    }

    override fun onMeasure(widthSpec: Int, heightSpec: Int) {
        val insets = dp(4) + dp(26)
        val labelWidth = if (MeasureSpec.getMode(widthSpec) == MeasureSpec.UNSPECIFIED) widthSpec else
            MeasureSpec.makeMeasureSpec((MeasureSpec.getSize(widthSpec) - insets).coerceAtLeast(0), MeasureSpec.AT_MOST)
        val unboundedHeight = MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED)
        label.measure(labelWidth, unboundedHeight)
        var contentWidth = label.measuredWidth
        var contentHeight = label.measuredHeight
        if (reference.visibility == VISIBLE) {
            reference.measure(labelWidth, unboundedHeight)
            contentWidth = maxOf(contentWidth, reference.measuredWidth)
            contentHeight += reference.measuredHeight
        }
        setMeasuredDimension(resolveSize(contentWidth + insets, widthSpec),
            resolveSize(maxOf(dp(48), contentHeight + 2 * dp(4)), heightSpec))
    }

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        val rtl = layoutDirection == LAYOUT_DIRECTION_RTL
        val x = if (rtl) width - dp(4) - label.measuredWidth else dp(4)
        val referenceHeight = if (reference.visibility == VISIBLE) reference.measuredHeight else 0
        val y = (height - label.measuredHeight - referenceHeight) / 2
        label.layout(x, y, x + label.measuredWidth, y + label.measuredHeight)
        if (reference.visibility == VISIBLE) {
            val referenceX = if (rtl) width - dp(4) - reference.measuredWidth else dp(4)
            reference.layout(referenceX, label.bottom, referenceX + reference.measuredWidth, label.bottom + referenceHeight)
        }
        layoutRowIndication()
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        val density = resources.displayMetrics.density
        paint.strokeWidth = 2f * density
        if (isFocused && hasWindowFocus() && !isInTouchMode) {
            val radius = 6f * density
            paint.color = outlineColor
            canvas.drawRoundRect(density, density, width - density, height - density, radius, radius, paint)
        }

        val x = if (layoutDirection == LAYOUT_DIRECTION_RTL) 13f * density else width - 13f * density
        val y = height / 2f
        val offset = if (expanded) 2.5f * density else -2.5f * density
        paint.color = chevronColor
        paint.strokeCap = Paint.Cap.ROUND
        paint.strokeJoin = Paint.Join.ROUND
        chevron.rewind()
        chevron.moveTo(x - 4f * density, y + offset)
        chevron.lineTo(x, y - offset)
        chevron.lineTo(x + 4f * density, y + offset)
        canvas.drawPath(chevron, paint)
    }

    override fun onFocusChanged(gain: Boolean, direction: Int, previous: Rect?) {
        super.onFocusChanged(gain, direction, previous)
        invalidate()
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        invalidate()
    }

    override fun close() {
        onClick = null
        retireRow()
    }

    private fun dp(value: Int) = (value * resources.displayMetrics.density).roundToInt()
}

/** Place the same two columns from the current width spec before measuring their children. */
private class TransferPanelColumns(
    context: Context,
    private val composer: View,
    private val history: View,
    private val onMeasured: (wide: Boolean, metricsChanged: Boolean) -> Unit,
) : ViewGroup(context) {
    private var wide = false
    private var horizontalGap = 0
    private var stackedGap = 0
    private var previousMetrics: Pair<Float, Float>? = null

    init {
        addView(composer)
        addView(history)
    }

    override fun onMeasure(widthSpec: Int, heightSpec: Int) {
        val density = resources.displayMetrics.density
        val fontScale = resources.configuration.fontScale
        val scale = density * fontScale.coerceAtLeast(1f)
        val unboundedHeight = MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED)
        val boundedWidth = MeasureSpec.getMode(widthSpec) != MeasureSpec.UNSPECIFIED
        val width = if (boundedWidth) MeasureSpec.getSize(widthSpec) else {
            composer.measure(widthSpec, unboundedHeight)
            history.measure(widthSpec, unboundedHeight)
            maxOf(composer.measuredWidth, history.measuredWidth)
        }
        horizontalGap = (24 * density).roundToInt()
        val historyMinimum = (360 * scale).roundToInt()
        wide = boundedWidth && width >= (280 * scale).roundToInt() + horizontalGap + historyMinimum
        val composerWidth = if (wide) minOf((320 * scale).roundToInt(),
            width - horizontalGap - historyMinimum) else width
        val historyWidth = if (wide) width - composerWidth - horizontalGap else width
        composer.measure(MeasureSpec.makeMeasureSpec(composerWidth, MeasureSpec.EXACTLY), unboundedHeight)
        history.measure(MeasureSpec.makeMeasureSpec(historyWidth, MeasureSpec.EXACTLY), unboundedHeight)
        stackedGap = if (history.measuredHeight > 0) (12 * density).roundToInt() else 0
        val height = if (wide) maxOf(composer.measuredHeight, history.measuredHeight)
            else composer.measuredHeight + stackedGap + history.measuredHeight
        setMeasuredDimension(resolveSize(width, widthSpec), resolveSize(height, heightSpec))
        if (width > 0) {
            val metrics = density to fontScale
            val metricsChanged = previousMetrics != metrics
            previousMetrics = metrics
            onMeasured(wide, metricsChanged)
        }
    }

    override fun onConfigurationChanged(next: Configuration) {
        super.onConfigurationChanged(next)
        requestLayout()
    }

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        fun place(child: View, start: Int, y: Int) {
            val x = if (layoutDirection == LAYOUT_DIRECTION_RTL) width - start - child.measuredWidth else start
            child.layout(x, y, x + child.measuredWidth, y + child.measuredHeight)
        }
        place(composer, 0, 0)
        if (wide) place(history, composer.measuredWidth + horizontalGap, 0)
        else place(history, 0, composer.measuredHeight + stackedGap)
    }
}

/** Flow the retained labels and controls without changing reading or keyboard order. */
private class TransferWrapRow(context: Context) : LinearLayout(context) {
    private class Line {
        val children = mutableListOf<View>()
        var width = 0
        var height = 0
    }

    private val lines = mutableListOf<Line>()
    private var horizontalGap = 0
    private var verticalGap = 0

    init { orientation = HORIZONTAL }

    override fun onMeasure(widthSpec: Int, heightSpec: Int) {
        lines.clear()
        val density = resources.displayMetrics.density
        horizontalGap = (8 * density).roundToInt()
        verticalGap = (4 * density).roundToInt()
        val bounded = MeasureSpec.getMode(widthSpec) != MeasureSpec.UNSPECIFIED
        val width = if (bounded) MeasureSpec.getSize(widthSpec) else Int.MAX_VALUE
        val childWidthSpec = if (bounded) MeasureSpec.makeMeasureSpec(width, MeasureSpec.AT_MOST) else widthSpec
        val unboundedHeight = MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED)

        for (index in 0 until childCount) {
            val child = getChildAt(index)
            if (child.visibility == GONE) continue
            child.measure(childWidthSpec, unboundedHeight)
            if (child is NativeMaterialButtonView) {
                val minimum = (child.minimumTouchTargetDp * density).roundToInt()
                val touchWidth = maxOf(minimum, child.measuredWidth).coerceAtMost(width)
                val touchHeight = maxOf(minimum, child.measuredHeight)
                child.measure(MeasureSpec.makeMeasureSpec(touchWidth, MeasureSpec.EXACTLY),
                    MeasureSpec.makeMeasureSpec(touchHeight, MeasureSpec.EXACTLY))
            }

            val last = lines.lastOrNull()
            val line = if (last == null || last.width + horizontalGap + child.measuredWidth > width) {
                Line().also(lines::add)
            } else last
            if (line.children.isNotEmpty()) line.width += horizontalGap
            line.children.add(child)
            line.width += child.measuredWidth
            line.height = maxOf(line.height, child.measuredHeight)
        }
        val measuredWidth = lines.maxOfOrNull { it.width } ?: 0
        val measuredHeight = lines.sumOf { it.height } + (lines.size - 1).coerceAtLeast(0) * verticalGap
        setMeasuredDimension(resolveSize(measuredWidth, widthSpec), resolveSize(measuredHeight, heightSpec))
    }

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        var y = 0
        for (line in lines) {
            var start = 0
            for (child in line.children) {
                val x = if (layoutDirection == LAYOUT_DIRECTION_RTL) width - start - child.measuredWidth else start
                val childTop = y + (line.height - child.measuredHeight) / 2
                child.layout(x, childTop, x + child.measuredWidth, childTop + child.measuredHeight)
                start += child.measuredWidth + horizontalGap
            }
            y += line.height + verticalGap
        }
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
