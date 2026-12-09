package com.smallthingz.centeral

import android.graphics.Rect
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.ViewTreeObserver
import android.widget.ScrollView
import androidx.core.view.doOnPreDraw
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import java.util.function.LongSupplier
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import org.json.JSONObject
import smallthingz.ui.components.NativeModalPaintedSurface
import smallthingz.ui.interaction.view.isNativeClickActivationKey
import smallthingz.ui.text.NativeTypography
import smallthingz.ui.text.NativeTypographyRole
import smallthingz.ui.text.PlatformTextStyle
import smallthingz.ui.text.TextStyle
import smallthingz.ui.text.font.FontFamily
import smallthingz.ui.text.font.FontWeight
import smallthingz.ui.text.style.LineHeightStyle
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.unit.TextUnit
import smallthingz.ui.unit.sp

/** The read worker is cancelable. Confirmed permission work belongs to Main's retained owner. */
internal class NativeLocalSharingDialog(
    private val ui: CenteralNativeUi,
    private val permission: LocalPermissionReview,
    private val snapshot: JSONObject,
    private val existing: LocalGrantEntry?,
    private val loadReview: suspend (LocalResourceChoice, String, LocalSharingAction) -> LocalSharingReview,
    private val onConfirm: (LocalSharingReview, LocalResourceChoice) -> Unit,
    onDismiss: () -> Unit,
) : AutoCloseable {
    private enum class Failure { Read, Save }
    private class ReadFailure(val message: String) {
        var needsReveal = true
    }

    // Fixed body controls must not share retained button identities with opaque group IDs.
    private enum class BodyControl { VerificationDetails, ChangeSelection }

    private var choice: LocalResourceChoice? = null
    private var groupId: String? = null
    private var action: LocalSharingAction? = null
    private var reviewed: LocalSharingReview? = null
    private var loading = false
    private var consumed = false
    private var readError: ReadFailure? = null
    private var verificationDetails = false
    private var enabled = false
    private var busy = false
    private var error: String? = null
    private var closed = false
    private var reader: Job? = null
    private var readDismissed = false
    private var discardedReadObserver: ViewTreeObserver? = null

    private val choices = runCatching { localSharingChoices(snapshot, permission.principal.packageName) }
    private val groups = runCatching { localSharingGroups(snapshot, permission.owner.accountId) }
    private val availableChoices = choices.getOrDefault(emptyList())
    private val availableGroups = groups.getOrDefault(emptyList())
    // Leading and trailing whitespace do not distinguish names at the edge of a caption.
    // Fold it for collision detection only; keep the original labels and IDs for actions.
    private val choiceLabelCounts = availableChoices.groupingBy { it.label.trim() }.eachCount()
    private val groupNameCounts = availableGroups.groupingBy { it.name.trim() }.eachCount()
    private val choiceDisplayIds = sharingShortIds(availableChoices.map { it.resources.minOf { resource -> resource.resourceId } })
    private val groupDisplayIds = sharingShortIds(availableGroups.map { it.id })
    private val resourceTitles = sharingDataTitles(snapshot)
    private val pending = existing?.pending == true
    private val canChoose get() = enabled && !busy && !loading && !pending

    private var packageHeading: ParagraphView? = null
    private var actionHeading: ParagraphView? = null

    private var revealAfterResize: (() -> Unit)? = null

    private val keyBounds = Rect()
    private val ignoreClippedActivationKey = View.OnKeyListener { button, code, event ->
        // Reflow can clip a still-focused action without changing scrollY. Retire a held
        // key before it reaches the click controller; a partially visible button stays usable.
        if ((event.action == KeyEvent.ACTION_DOWN || event.action == KeyEvent.ACTION_UP) &&
            isNativeClickActivationKey(code) &&
            (!button.getLocalVisibleRect(keyBounds) || keyBounds.isEmpty)
        ) {
            button.cancelPendingInputEvents()
            true
        } else false
    }

    private val modal = NativeLocalModal(
        ui, "Allow a sharing change", wrapContentWidth = true, pinHeader = true,
        createActionTarget = { label, enabled, tier, activate ->
            ui.sharingActionTarget(label, enabled, tier, activate).also {
                it.button.setOnKeyListener(ignoreClippedActivationKey)
            }
        },
        sheetStyle = ui::sharingReviewSheetStyle,
        bodyToActionsGapDp = 24, stackedActionGapDp = 12,
    ) {
        if (!closed && !busy) onDismiss()
    }.apply {
        // The stock scrolling text column has no platform scrollbar over its content.
        (body.view.parent as? ScrollView)?.apply {
            isVerticalScrollBarEnabled = false
            keepReviewFocusVisible()
            addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
                val retry = revealAfterResize ?: return@addOnLayoutChangeListener
                if (width > paddingLeft + paddingRight && height > paddingTop + paddingBottom) {
                    revealAfterResize = null
                    retry()
                }
            }
        }
        // Keep the pinned actions scrollable when they cannot fit, but don't stretch them
        // or consume rotary ticks just for edge feedback at either end of the footer.
        (actions.view.parent as? ScrollView)?.apply {
            // A scrollbar thumb can intercept primary mouse presses on the end-aligned
            // actions. The stock footer has no thumb; scrolling and paging stay enabled.
            isVerticalScrollBarEnabled = false
            overScrollMode = View.OVER_SCROLL_NEVER
            keepReviewFocusVisible()
        }
        setMinimumMeasuredBodyHeight {
            maxOf(packageHeading?.measuredHeight ?: 0, actionHeading?.measuredHeight ?: 0)
        }
        body.onInteraction = ::render
        actions.onInteraction = ::render
    }

    // Main adds the body rows after the sheet binds its initial content. They sit on the
    // same flat, retained panel; read its current fill rather than the destination theme.
    private val bodyTextSurface = generateSequence<View>(modal.body.view) { it.parent as? View }
        .takeWhile { it.background == null }
        .filterIsInstance<NativeModalPaintedSurface>()
        .firstOrNull()?.let { panel -> LongSupplier { panel.paintedTextSurface } }

    private fun NativeLocalContent.reviewText(
        value: String, role: NativeTypographyRole, style: TextStyle,
        tone: CenteralTextTone = CenteralTextTone.SHARING_SUPPORTING, key: Any = value,
    ): ParagraphView = tonedText(value, role, tone, style, key).also { label ->
        if (label.paintedTextSurface == null) label.paintedTextSurface = bodyTextSurface
    }

    private fun NativeLocalContent.sharingHeading(value: String) =
        reviewText(value, NativeTypographyRole.TITLE_MEDIUM, sharingTitleStyle)

    private fun NativeLocalContent.sectionTitle(value: String) =
        reviewText(value, NativeTypographyRole.TITLE_SMALL, NativeTypography.Default[NativeTypographyRole.TITLE_SMALL])

    private fun NativeLocalContent.bodyText(value: String, error: Boolean = false, key: Any = value) =
        reviewText(value, NativeTypographyRole.BODY_MEDIUM, sharingBodyStyle,
            if (error) CenteralTextTone.ERROR else CenteralTextTone.SHARING_SUPPORTING, key)

    private fun NativeLocalContent.detail(value: String) =
        reviewText(value, NativeTypographyRole.BODY_SMALL, sharingDetailStyle)

    fun bind(enabled: Boolean, busy: Boolean, error: String?) {
        val newRefusal = consumed && !busy && error != null && (this.busy || this.error != error)
        // Back starts the sheet exit without going through the footer's Cancel callback.
        // Remember an accepted exit before the busy bind can interrupt it and reopen this sheet.
        if (busy && loading && modal.isDismissalPending) readDismissed = true
        val resumeReadReveal = this.busy && !busy && readError?.needsReveal == true
        this.enabled = enabled
        this.busy = busy
        this.error = error
        render(when {
            newRefusal -> Failure.Save
            resumeReadReveal -> Failure.Read
            else -> null
        })
    }

    private fun reviewIsOpen() = !closed && !modal.isDismissalPending

    // A completed read discarded during an animated exit must not redraw the outgoing chooser.
    // If that exit is interrupted, settle back to the choices on the first admitted draw.
    private val finishDiscardedRead = ViewTreeObserver.OnPreDrawListener {
        if (discardedReadObserver == null || !reviewIsOpen() || !modal.body.view.isAttachedToWindow) true else {
            stopWatchingExit()
            loading = false
            render()
            false // Lay out the restored chooser before displaying it.
        }
    }

    private fun stopWatchingExit() {
        val original = discardedReadObserver ?: return
        discardedReadObserver = null
        val observer = if (original.isAlive) original else modal.body.view.viewTreeObserver
        observer.removeOnPreDrawListener(finishDiscardedRead)
    }

    private fun cancelReview() {
        modal.requestDismiss()
        // An accepted Cancel abandons this read even if the sheet reopens before it returns.
        if (loading && modal.isDismissalPending) readDismissed = true
    }

    private fun read() {
        val selected = choice?.takeIf { it in availableChoices } ?: return
        val selectedGroup = groupId?.takeIf { id -> availableGroups.any { it.id == id } } ?: return
        val selectedAction = action ?: return
        if (!canChoose || !reviewIsOpen()) return
        reviewed = null
        consumed = false
        readError = null
        loading = true
        readDismissed = false
        reader = ui.scope.launch {
            val result = try {
                readSharingDetailsIfOpen({ !readDismissed && reviewIsOpen() }) {
                    loadReview(selected, selectedGroup, selectedAction)
                }
            } catch (canceled: CancellationException) {
                // The provider can cancel a read without closing its chooser. Drop the spinner,
                // not the selections; never display cancellation as an error or retry the read.
                finishRead(null)
                throw canceled
            }
            finishRead(result)
        }
    }

    private fun finishRead(result: Result<LocalSharingReview>?) {
        if (closed || !ui.scope.isActive) return
        if (result == null && (!reviewIsOpen() || !modal.body.view.isAttachedToWindow)) {
            discardedReadObserver = modal.body.view.viewTreeObserver.also {
                it.addOnPreDrawListener(finishDiscardedRead)
            }
            return
        }
        reviewed = result?.getOrNull()
        readError = result?.exceptionOrNull()?.let { ReadFailure(sharingReadFailureMessage(it.message)) }
        loading = false
        render(if (readError != null) Failure.Read else null)
    }

    private fun render() = render(null)

    private fun render(reveal: Failure?) {
        if (closed) return
        val selected = choice?.takeIf { it in availableChoices }
        val selectedGroup = groupId?.let { id -> availableGroups.firstOrNull { it.id == id } }
        val selectedAction = action
        val sharedResources = reviewed?.group?.resources.orEmpty()
        val sharedTitleCounts = sharedResources.groupingBy {
            it.appId to (resourceTitles[it.appId to it.resourceId] ?: "Unnamed app data").trim()
        }.eachCount()
        val sharedDisplayIds = sharingShortIds(sharedResources.map { it.resourceId })
        modal.setDismissalAllowed(!busy)
        modal.body.render {
            packageHeading = sharingHeading(permission.principal.packageName)
            bodyText("Choose what this app may share and with whom. This does not give it access to the contents or permission to manage group members.")
            detail("Saving updates this app's permissions and may close its active connections or published services.")
            sharingAction(if (verificationDetails) "Hide verification details" else "Show verification details",
                !busy && !loading, key = BodyControl.VerificationDetails) {
                verificationDetails = !verificationDetails
            }
            if (verificationDetails) detail("Account: ${permission.owner.accountId}")
            if (pending) bodyText("A permission change is unresolved. Reconcile it in Review permissions before creating another approval.", error = true)
            error?.let { message ->
                if (consumed && !busy) {
                    val status = failureStatus(Failure.Save, message)
                    if (reveal == Failure.Save) revealStatus(status) { consumed && error == message }
                    detail("To review again, choose Change selection.")
                } else bodyText(message, error = true)
            }
            readError?.let { failure ->
                val status = failureStatus(Failure.Read, failure.message)
                if (reveal == Failure.Read && !busy) {
                    revealStatus(status, onReady = { failure.needsReveal = false }) {
                        readError === failure && failure.needsReveal
                    }
                }
            }
            if (choices.isFailure || groups.isFailure) bodyText("Current folders, resources or groups could not be read. Close this dialog and refresh App access.", error = true)
            if (busy || loading) {
                sharingProgress()
                bodyText(if (busy) "Saving permission..." else "Loading sharing details...")
            }
            val confirmed = reviewed
            if (confirmed == null) {
                actionHeading = null
                sectionTitle("Folder or app data")
                detail("Folder access covers its files and sync information together. Incomplete folders are not available here.")
                if (choices.getOrDefault(emptyList()).isEmpty()) bodyText("No folders or app data are ready to share.")
                for (item in choices.getOrDefault(emptyList())) {
                    val showChoiceId = sharingNameNeedsId(item.label, choiceLabelCounts, resource = true)
                    val label = (if (choice == item) "Selected: " else "Choose: ") + item.label
                    val identity = if (showChoiceId) choiceDisplayIds.getValue(item.resources.minOf { it.resourceId }) else null
                    sharingAction(label, canChoose, key = item, identity = identity) {
                        choice = item
                        readError = null
                    }
                    if (verificationDetails) item.resources.forEach { detail(localPermissionDisplayId(it.resourceId)) }
                }
                divider("groups", sharingReview = true)
                sectionTitle("Group")
                if (groups.getOrDefault(emptyList()).isEmpty()) bodyText("No groups you manage are available.")
                for (group in groups.getOrDefault(emptyList())) {
                    val showChoiceId = sharingNameNeedsId(group.name, groupNameCounts)
                    val label = (if (groupId == group.id) "Selected: " else "Choose: ") + group.name
                    val identity = if (showChoiceId) groupDisplayIds.getValue(group.id) else null
                    sharingAction(label, canChoose, key = group.id, identity = identity) {
                        groupId = group.id
                        readError = null
                    }
                    if (verificationDetails) detail(localPermissionDisplayId(group.id))
                }
                sectionTitle("Action")
                for (value in LocalSharingAction.entries) {
                    sharingAction((if (action == value) "Selected: " else "Choose: ") + value.title,
                        canChoose, key = value) {
                        action = value
                        readError = null
                    }
                }
            } else {
                actionHeading = sharingHeading(confirmed.approval.action.title)
                sectionTitle(confirmed.bundleLabel)
                if (sharingNameNeedsId(confirmed.bundleLabel, choiceLabelCounts, resource = true)) {
                    detail(choiceDisplayIds.getValue(confirmed.approval.resources.minOf { it.resourceId }))
                }
                bodyText("Group: ${confirmed.group.name}")
                // The review has fresh group details; the chooser's name counts predate that read.
                val selectedAs = selectedGroup?.takeIf { it.id == confirmed.group.id && it.name != confirmed.group.name }?.name
                if (!selectedAs.isNullOrBlank()) detail("Selected as: $selectedAs")
                if (selectedAs != null || sharingNameNeedsId(confirmed.group.name, groupNameCounts)) {
                    detail(groupDisplayIds.getValue(confirmed.group.id))
                }
                if (verificationDetails) {
                    detail("Group ID: ${localPermissionDisplayId(confirmed.group.id)}")
                    detail("Reviewed revision: ${localPermissionDisplayId(confirmed.approval.expectedGroupRevision)}")
                    confirmed.approval.resources.forEach { resource ->
                        detail("${localPermissionDisplayId(resource.resourceId)}\n${resource.expectedPublicKey}")
                    }
                }
                divider("reviewed access", sharingReview = true)
                sectionTitle("Who has access in this group")
                confirmed.group.members.forEach { member ->
                    detail("${member.publicKey}\n${member.role.label}: ${member.role.description}")
                }
                detail("Roles apply to everything shared with this group. Other groups or grants can still provide access.")
                sectionTitle("Already shared with this group")
                if (confirmed.group.resources.isEmpty()) bodyText("Nothing is shared with this group yet.")
                confirmed.group.resources.forEach { resource ->
                    val title = resourceTitles[resource.appId to resource.resourceId] ?: "Unnamed app data"
                    detail(title)
                    detail("App: ${localPermissionDisplayId(resource.appId)}")
                    val titleKey = title.trim()
                    if (titleKey == "Unnamed app data" || (sharedTitleCounts[resource.appId to titleKey] ?: 0) > 1) {
                        detail(sharedDisplayIds.getValue(resource.resourceId))
                    }
                    if (verificationDetails) detail("Resource: ${localPermissionDisplayId(resource.resourceId)}")
                }
                detail("The app can see this group's members, roles and shared data names while this approval is valid. It cannot read the contents through this permission.")
                detail("Saving lets the app make this change; it does not change sharing now. If sharing or the group changes, review and approve again.")
                if (existing?.policy?.let { LocalIntegrationScope.GroupAdmin in it.scopes && it.resources.any(LocalResourceGrant::share) } == true) {
                    bodyText("This app already has broader group-management and resource-sharing permissions. This approval does not reduce or replace them.", error = true)
                }
                if (confirmed.approval.action == LocalSharingAction.Unshare) detail("This removes only this group's grant. It does not delete files, settings or access provided by other grants.")
                sharingAction("Change selection", !busy && !loading, key = BodyControl.ChangeSelection) {
                    reviewed = null
                    consumed = false
                    readError = null
                }
            }
        }
        modal.actions.render {
            val confirmed = reviewed
            if (confirmed == null) {
                sharingAction("Review sharing", canChoose && selected != null && selectedGroup != null && selectedAction != null,
                    tier = CenteralButtonTier.FILLED, onClick = ::read)
            } else {
                sharingAction("Save approval", canChoose && !consumed && selected != null, tier = CenteralButtonTier.FILLED) {
                    if (canChoose && !consumed && selected != null && reviewed === confirmed) {
                        consumed = true
                        onConfirm(confirmed, selected)
                    }
                }
            }
            sharingAction("Cancel", !busy, onClick = ::cancelReview)
        }
    }

    // A changed failure updates the same text node. An ordinary warning with identical text
    // must not inherit this live region when the user changes the selection.
    private fun NativeLocalContent.failureStatus(source: Failure, message: String) =
        bodyText(message, error = true, key = source).apply {
            if (accessibilityLiveRegion != View.ACCESSIBILITY_LIVE_REGION_POLITE) {
                accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            }
        }

    // A failure can arrive while the user is reading the end of the review.
    // Reveal it once in the scrolling body, without moving focus or the separate action footer.
    private fun revealStatus(status: ParagraphView, onReady: () -> Unit = {}, stillCurrent: () -> Boolean) {
        revealAfterResize = null
        val body = modal.body.view
        body.doOnPreDraw {
            if (!reviewIsOpen() || busy || !stillCurrent() || status.parent !== body) return@doOnPreDraw
            val viewport = body.parent as? ScrollView ?: return@doOnPreDraw
            val availableHeight = viewport.height - viewport.paddingTop - viewport.paddingBottom
            val paragraph = status.currentParagraph
            // A provider message may start with blank lines. Use the paragraph being drawn,
            // without changing its text; keep the ordinary first-line reveal at the row origin.
            var lineTop = 0
            var lineBottom = 0
            if (paragraph != null && paragraph.lineCount > 0) {
                val offset = paragraph.paragraphIntrinsics.text.indexOfFirst { !it.isWhitespace() }
                val line = paragraph.getLineForOffset(offset.coerceAtLeast(0))
                if (line != 0) lineTop = status.paddingTop + paragraph.getLineTop(line).toInt()
                lineBottom = status.paddingTop + paragraph.getLineBottom(line).toInt()
            }
            if (viewport.width <= viewport.paddingLeft + viewport.paddingRight ||
                lineBottom <= lineTop || availableHeight < lineBottom - lineTop
            ) {
                revealAfterResize = { revealStatus(status, onReady, stillCurrent) }
                return@doOnPreDraw
            }
            val height = minOf(status.height, availableHeight)
            if (!status.isShown || status.width <= 0 || height <= 0) return@doOnPreDraw
            // A busy bind can arrive after scheduling and before this draw. Only consume a
            // read failure's one-shot reveal after its actual view is eligible to be shown.
            onReady()
            val bounds = Rect()
            // Include the following lines too, shifting back only if the slice would run past the row.
            val top = minOf(lineTop, status.height - height)
            if (status.getLocalVisibleRect(bounds) && bounds.contains(0, top, status.width, top + height)) return@doOnPreDraw
            bounds.set(status.left, status.top + top, status.right, status.top + top + height)
            viewport.requestChildRectangleOnScreen(body, bounds, true)
        }
    }

    private fun NativeLocalContent.sharingAction(
        label: String,
        enabled: Boolean,
        key: Any = label,
        identity: String? = null,
        tier: CenteralButtonTier = CenteralButtonTier.TEXT,
        onClick: () -> Unit,
    ) {
        val text = if (identity == null) label else "$label\n$identity"
        val buttonTier = if (identity != null && tier == CenteralButtonTier.TEXT) {
            CenteralButtonTier.TEXT_SMALL_CORNERS
        } else tier
        val button = action(text, enabled, key = key, tier = buttonTier, onClick = onClick)
        val environment = this@NativeLocalSharingDialog.ui.environment
        // Adding an ID must not restyle the choice title. The ID still shares its paragraph.
        button.bindTypography(sharingButtonLabelStyle, environment.textDensity, environment.sharedFontResolver)
    }

    override fun close() {
        closed = true
        revealAfterResize = null
        stopWatchingExit()
        reader?.cancel()
        packageHeading = null
        actionHeading = null
        modal.close()
    }
}

// ScrollView handles off-screen focus during arrow navigation, but scrolling its
// contents by other means need not transfer keyboard focus. Don't leave Enter
// bound to an invisible choice or footer action, or redirect it to another action.
private fun ScrollView.keepReviewFocusVisible() {
    val bounds = Rect()
    addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
        if (isInTouchMode) return@addOnLayoutChangeListener
        // A resize can hide and restore an armed action between DOWN and UP, with
        // neither a scroll nor a focus change. Don't let the old press survive it.
        val target = findFocus() ?: return@addOnLayoutChangeListener
        if (target !== this && (!target.getLocalVisibleRect(bounds) || bounds.isEmpty)) {
            target.cancelPendingInputEvents()
        }
    }
    setOnScrollChangeListener { _, _, y, _, oldY ->
        if (y == oldY || isInTouchMode || height <= paddingTop + paddingBottom) return@setOnScrollChangeListener
        val target = findFocus() ?: return@setOnScrollChangeListener
        if (target === this) return@setOnScrollChangeListener
        target.getDrawingRect(bounds)
        if (bounds.isEmpty) return@setOnScrollChangeListener
        offsetDescendantRectToMyCoords(target, bounds)
        fun visibleAt(offset: Int) = bounds.bottom > offset + paddingTop && bounds.top < offset + height - paddingBottom
        if (!visibleAt(oldY) || visibleAt(y)) return@setOnScrollChangeListener

        val policy = descendantFocusability
        descendantFocusability = ViewGroup.FOCUS_BLOCK_DESCENDANTS
        try {
            requestFocus()
        } finally {
            descendantFocusability = policy
        }
    }
}

// The stock AlertDialog text slot uses Material typography, not the Reverb text overrides.
private fun sharingTextStyle(role: NativeTypographyRole, tracking: TextUnit) = NativeTypography.Default[role].copy(
    fontFamily = FontFamily.SansSerif,
    letterSpacing = tracking,
    platformStyle = PlatformTextStyle(includeFontPadding = false),
    lineHeightStyle = LineHeightStyle(LineHeightStyle.Alignment.Center, LineHeightStyle.Trim.None),
)

private val sharingTitleStyle = sharingTextStyle(NativeTypographyRole.TITLE_MEDIUM, 0.2.sp)
private val sharingBodyStyle = sharingTextStyle(NativeTypographyRole.BODY_MEDIUM, 0.2.sp)
private val sharingDetailStyle = sharingTextStyle(NativeTypographyRole.BODY_SMALL, 0.4.sp)

// Stock Button and TextButton use Material labelLarge, not Reverb's semibold label.
private val sharingButtonLabelStyle = NativeTypography.Default.buttonLabelStyle.copy(
    fontFamily = FontFamily.SansSerif,
    fontWeight = FontWeight(500),
)

private fun sharingDataTitles(snapshot: JSONObject): Map<Pair<String, String>, String> {
    val titles = mutableMapOf<Pair<String, String>, String>()
    val rows = snapshot.optJSONArray("resources") ?: return titles
    for (index in 0 until rows.length()) {
        val row = rows.optJSONObject(index) ?: continue
        val key = row.optJSONObject("key") ?: continue
        titles[key.optString("app_id") to key.optString("resource_id")] = row.optString("display_name").ifBlank { "Unnamed app data" }
    }
    return titles
}

private fun sharingNameNeedsId(label: String, counts: Map<String, Int>, resource: Boolean = false): Boolean {
    val key = label.trim()
    return key.isEmpty() || (counts[key] ?: 0) > 1 || (resource && (key == "Resource" || key == "Shared folder"))
}
