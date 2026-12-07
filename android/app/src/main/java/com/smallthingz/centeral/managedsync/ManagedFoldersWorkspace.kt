package com.smallthingz.centeral.managedsync

import android.app.Activity
import android.content.Intent
import android.graphics.Rect
import android.os.Bundle
import android.view.View
import android.widget.LinearLayout
import androidx.activity.result.ActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.view.ViewCompat
import androidx.core.view.doOnAttach
import androidx.core.view.doOnNextLayout
import androidx.core.view.children
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.repeatOnLifecycle
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralTextTone
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.decorateMergedAccessibility
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.launch
import smallthingz.ui.MotionDurationScale
import smallthingz.ui.components.NativeForeground
import smallthingz.ui.components.NativeIndeterminateLinearProgress
import smallthingz.ui.geometry.Rect as UiRect
import smallthingz.ui.runtime.MonotonicFrameClock
import smallthingz.ui.text.view.NativePlainTextViewGeometry
import smallthingz.ui.text.view.NativeTextSemanticsClip
import smallthingz.ui.text.view.NativeTextSemanticsClipPolicy
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeFeedbackTone
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.text.NativeTypographyRole

internal class NativeManagedFoldersWorkspace(
    private val ui: CenteralNativeUi,
    private val model: ManagedFoldersUiModel,
    savedState: Bundle? = null,
) : AutoCloseable {
    private val list = ui.column()
    val view = ui.scroll(list)
    private var owner: ManagedFoldersOwner? = null
    private var accountId: String? = null
    private var accountGeneration: Long? = null
    private var hadAccount = false
    private var appId: String? = null
    private var appName: (String) -> String = { it }
    private var bound = false
    private var visible = true
    private var closed = false
    private val details = mutableSetOf<String>()
    private var approval: ManagedSyncRequestRecord? = null
    private var removal: ManagedAttachment? = null
    private var label = ""
    private var direction = ManagedSyncMode.SendReceive
    private var technical = false
    private var sheet: CenteralNativeDialog? = null
    private var sheetKey: Any? = null
    private var pickerToken = savedState?.getString("picker")
    private var registryKey = savedState?.getString("registry") ?: java.util.UUID.randomUUID().toString()
    private var pendingDraft = savedState?.getBundle("draft")
    @Suppress("DEPRECATION")
    private var pendingResult = savedState?.getParcelable<ActivityResult>("result")
    private var refreshOnShow = true

    private fun registerPicker() = ui.activity.activityResultRegistry.register(registryKey,
        ActivityResultContracts.StartActivityForResult()) { result ->
        pendingResult = result
        if (bound) reconcilePicker()
    }

    private var picker = registerPicker()

    private fun ownsPicker(state: ManagedFoldersUiState): Boolean {
        val selection = state.picker ?: return false
        val binding = selection.binding
        return owner != null && owner == ManagedFoldersOwner(binding.account, binding.accountGeneration, binding.providerGeneration) &&
            owner == state.owner && accountId == binding.account && accountGeneration == binding.accountGeneration &&
            state.binding == binding && selection.token == pickerToken
    }

    private fun reconcilePicker() {
        val state = model.state.value
        val token = pickerToken
        val selection = state.picker
        val binding = selection?.binding
        val wrongIdentity = binding != null &&
            ((accountId != null && accountId != binding.account) ||
                (accountGeneration != null && (accountId != null || hadAccount) && accountGeneration != binding.accountGeneration) ||
                (accountId == null && hadAccount))
        // A null owner may mean the Provider has not yet been captured after reattachment.
        if (token != null && selection?.token == token && !wrongIdentity && owner == null) return
        val result = pendingResult
        pendingResult = null
        if (result != null) receivePicker(result)
        else if (token != null && (wrongIdentity || !ownsPicker(state))) {
            model.cancelPicker(token)
            pickerToken = null
        }
    }

    private fun receivePicker(result: ActivityResult) {
        val token = pickerToken
        val admitted = ownsPicker(model.state.value)
        pickerToken = null
        if (token == null) {
            model.showError("The folder selection no longer belongs to a retained request. No folder was approved.")
        } else if (!admitted) {
            model.cancelPicker(token)
            model.showError("The current account changed during this folder selection. No folder was approved.")
        } else {
            val uri = if (result.resultCode == Activity.RESULT_OK) result.data?.data else null
            if (!model.pickerResult(token, uri, result.data?.flags ?: 0))
                model.showError("The account or folder selection changed. No folder was approved; refresh before choosing again.")
            else if (result.resultCode == Activity.RESULT_OK && uri == null)
                model.showError("The document picker returned no folder. No folder was approved.")
        }
    }
    private val job = ui.scope.launch(Dispatchers.Main.immediate) {
        ui.activity.repeatOnLifecycle(Lifecycle.State.STARTED) { model.state.collect { render() } }
    }

    init { view.doOnAttach { render() } }

    fun bind(
        owner: ManagedFoldersOwner?,
        appId: String? = null,
        appName: (String) -> String = { it },
        accountId: String? = owner?.account,
        accountGeneration: Long? = owner?.accountGeneration,
    ) {
        if (closed) return
        val freshOwner = owner?.takeIf { it.account == accountId && it.accountGeneration == accountGeneration }
        val changed = !bound || this.owner != freshOwner
        val conflictingProvider = owner != null && owner != freshOwner
        hadAccount = hadAccount || accountId != null
        this.accountId = accountId
        this.accountGeneration = accountGeneration
        if (changed || this.appId != appId) {
            if (bound) {
                model.hidePeerReports()
                view.scrollToPosition(0)
            }
            clearSheet()
            details.clear()
        }
        this.owner = freshOwner
        this.appId = appId
        this.appName = appName
        bound = true
        if (changed) {
            model.bind(freshOwner)
            refreshOnShow = true
        }
        pendingDraft?.let { draft ->
            if ((accountId != null && draft.getString("account") != accountId) ||
                (accountGeneration != null && (accountId != null || hadAccount) && draft.getLong("generation") != accountGeneration) ||
                (accountId == null && hadAccount) ||
                draft.getString("app") != appId || (freshOwner != null && !draft.matchesScope())) pendingDraft = null
        }
        if (conflictingProvider) pickerToken?.let { token ->
            model.cancelPicker(token)
            pickerToken = null
        }
        reconcilePicker()
        refreshVisible()
        render()
    }

    fun setVisible(visible: Boolean) {
        if (closed || visible == this.visible) return
        this.visible = visible
        view.visibility = if (visible) View.VISIBLE else View.GONE
        if (!visible) {
            retireBusyIndicator()
            clearSheet()
            if (bound) model.hidePeerReports()
            refreshOnShow = true
        } else view.post { refreshVisible(); render() }
    }

    private fun refreshVisible() {
        if (!closed && visible && bound && owner != null && refreshOnShow) {
            refreshOnShow = false
            // Refresh clears model-owned access/copy reviews. Reuse the exact retained page on recreation.
            val nonce = model.state.value.binding?.nonce
            if (nonce == null || pendingDraft?.getString("binding") != nonce) model.refresh()
        }
    }

    fun back(): Boolean {
        val current = sheet ?: return false
        current.requestDismiss()
        return true
    }

    fun save() = Bundle().apply {
        putString("registry", registryKey)
        putString("picker", pickerToken)
        putParcelable("result", pendingResult)
        putBundle("draft", pendingDraft ?: owner?.let { current ->
            val state = model.state.value
            Bundle().apply {
                putString("account", current.account)
                putLong("generation", current.accountGeneration)
                putString("provider", current.providerGeneration)
                putString("app", appId)
                putString("binding", state.binding?.nonce)
                putInt("scroll", view.saveScrollPosition())
                putString("request", approval?.toJson()?.savedIdentity())
                putString("label", label)
                putString("mode", direction.wire)
                putBoolean("technical", technical)
                putString("remove", removal?.toJson()?.savedIdentity())
                putStringArrayList("expandedAttachments", ArrayList(state.folders.filter { it.attachmentId in details }
                    .map { it.attachmentId }))
                sharingKey?.let { (access, review) ->
                    putString("access", access.folder.toJson().savedIdentity())
                    putString("group", review?.group?.id)
                    putString("revision", review?.revision)
                    putBoolean("revoke", review?.revoke == true)
                    putBoolean("verification", sharingDetails)
                }
            }
        })
    }

    private fun Bundle.matchesScope() = owner != null && getString("account") == owner?.account &&
        getLong("generation") == owner?.accountGeneration && getString("provider") == owner?.providerGeneration &&
        getString("app") == appId

    private var restoredScroll: Int? = null

    private fun restoreDraft(state: ManagedFoldersUiState) {
        val draft = pendingDraft ?: return
        if (state.owner != owner || state.binding == null) return
        pendingDraft = null
        if (!draft.matchesScope() || draft.getString("binding") != state.binding.nonce) return
        val expanded = if (draft.containsKey("expandedAttachments")) {
            val attachments = draft.getStringArrayList("expandedAttachments").orEmpty().toSet()
            state.folders.filter { it.attachmentId in attachments }
        } else {
            val identities = draft.getStringArrayList("expanded").orEmpty().toSet()
            state.folders.filter { it.toJson().savedIdentity() in identities }
        }
        expanded.forEach { details.add(it.attachmentId) }
        approval = state.requests.firstOrNull { it.toJson().savedIdentity() == draft.getString("request") &&
            managedReviewIsCurrent(owner, state, it) }
        if (approval != null) {
            label = draft.getString("label").orEmpty()
            direction = ManagedSyncMode.entries.firstOrNull { it.wire == draft.getString("mode") } ?: ManagedSyncMode.SendReceive
            technical = draft.getBoolean("technical")
        }
        removal = state.folders.firstOrNull { it.toJson().savedIdentity() == draft.getString("remove") }
        state.folderAccess?.let { access ->
            val review = state.accessReview
            if (access.folder.toJson().savedIdentity() == draft.getString("access") &&
                review?.group?.id == draft.getString("group") && review?.revision == draft.getString("revision") &&
                (review?.revoke == true) == draft.getBoolean("revoke")) {
                sharingKey = access to review
                sharingDetails = draft.getBoolean("verification")
            }
        }
        restoredScroll = draft.getInt("scroll")
    }

    override fun close() {
        if (closed) return
        closed = true
        job.cancel()
        paletteObserver.close()
        retireBusyIndicator()
        attentionColors.clear()
        clearSheet()
        picker.unregister()
        if (bound && visible) model.hidePeerReports()
        ui.release(view)
    }

    private fun clearSheet() {
        sheet?.close()
        sheet = null
        sheetKey = null
        approval = null
        removal = null
        technical = false
    }

    // Reconcile direct children in place. Inserting status text before an existing button
    // must not detach it: its input handler owns the pressed key and its focus indication.
    private class Children(parent: LinearLayout) {
        val prior = parent.children.mapNotNull { child -> child.tag?.let { it to child } }.toMap()
        val next = mutableListOf<View>()
    }

    private val rendering = mutableMapOf<LinearLayout, Children>()
    private fun LinearLayout.append(child: View) {
        val rows = rendering[this]
        if (rows == null) addView(child) else rows.next.add(child)
    }

    private fun LinearLayout.updateRows(content: LinearLayout.() -> Unit) {
        val rows = Children(this)
        rendering[this] = rows
        try { content() } finally { rendering.remove(this) }
        val keep = rows.next.toHashSet()
        for (index in childCount - 1 downTo 0) {
            val child = getChildAt(index)
            if (child !in keep) {
                removeViewAt(index)
                ui.release(child)
            }
        }
        rows.next.forEachIndexed { index, child ->
            if (getChildAt(index) === child) return@forEachIndexed
            if (child.parent === this && child.hasFocus()) {
                // If folder order changes, move the preceding siblings around the focused card.
                while (getChildAt(index) !== child) {
                    val sibling = getChildAt(index)
                    removeViewAt(index)
                    addView(sibling)
                }
            } else {
                if (child.parent === this) removeView(child)
                addView(child, index)
            }
        }
    }

    private val attentionColors = mutableListOf<() -> Unit>()
    private var busyIndicator: NativeIndeterminateLinearProgress? = null
    private var busyAccessibility: AutoCloseable? = null
    private val paletteObserver = ui.observePalette {
        attentionColors.forEach { it() }
        busyIndicator?.let(::bindBusyColors)
    }

    private fun bindBusyColors(bar: NativeIndeterminateLinearProgress) {
        val environment = ui.environment
        val palette = environment.palette
        NativeForeground.bindProgress(bar, palette.pageControls)
        bar.bindColors(palette.primary, palette.secondaryContainer, environment.textDensity.density)
    }

    private fun retireBusyIndicator() {
        val bar = busyIndicator ?: return
        busyIndicator = null
        busyAccessibility?.close()
        busyAccessibility = null
        if (bar.parent === list) list.removeView(bar)
    }

    // The pane header is directly in the scrolling list, not in a rounded folder card.
    private fun obtainBusyIndicator(): NativeIndeterminateLinearProgress {
        busyIndicator?.let { return it }
        val environment = ui.environment
        val scope = ui.scope
        val frames = requireNotNull(scope.coroutineContext[MonotonicFrameClock])
        val duration = requireNotNull(scope.coroutineContext[MotionDurationScale])
        val bar = NativeIndeterminateLinearProgress(ui.context, environment.palette.primary,
            environment.palette.secondaryContainer, environment.textDensity.density, frames, scope,
            { duration.scaleFactor })
        bar.layoutParams = LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT,
            LinearLayout.LayoutParams.WRAP_CONTENT)
        bindBusyColors(bar)
        val viewport = view.viewport
        val geometry = NativePlainTextViewGeometry(view, NativeTextSemanticsClipPolicy { layer ->
            when (layer) {
                bar, list -> NativeTextSemanticsClip.Unclipped
                viewport -> NativeTextSemanticsClip.Rectangle(UiRect(viewport.paddingLeft.toFloat(),
                    viewport.paddingTop.toFloat(), (viewport.width - viewport.paddingRight).toFloat(),
                    (viewport.height - viewport.paddingBottom).toFloat()))
                else -> null
            }
        })
        busyAccessibility = bar.bindAccessibility(geometry) { !closed && visible && busyIndicator === bar }
        busyIndicator = bar
        return bar
    }

    private fun LinearLayout.line(value: String, tone: CenteralTextTone = CenteralTextTone.DEFAULT) {
        append(ui.text(value, tone = tone))
    }

    private fun LinearLayout.progress() {
        append(android.widget.ProgressBar(ui.context, null, android.R.attr.progressBarStyleHorizontal).apply {
            isIndeterminate = true
        })
    }

    private fun LinearLayout.heading(value: String): ParagraphView {
        val heading = ui.text(value, NativeTypographyRole.TITLE_MEDIUM)
        ViewCompat.setAccessibilityHeading(heading, true)
        append(heading)
        return heading
    }

    private var section = ""
    private fun LinearLayout.action(label: String, enabled: Boolean = true, key: String = label,
        expanded: Boolean? = null, prominent: Boolean = false, retain: Boolean = expanded != null, click: () -> Unit): NativeMaterialButtonView {
        val snapshot = model.state.value
        val boundOwner = owner
        val boundApp = appId
        val admitted = {
            if (bound && visible && !closed && owner == boundOwner && appId == boundApp && model.state.value == snapshot) click()
        }
        val tag = "$section/$key"
        val existing = rendering[this]?.prior?.get(tag) as? NativeMaterialButtonView
        // A tier change requires a fresh native recipe. Disclosure controls keep their tier.
        val button = if (existing != null && retain) {
            ui.bindButton(existing, label, enabled, admitted)
            existing
        } else ui.button(label, enabled, if (prominent) CenteralButtonTier.FILLED else CenteralButtonTier.TEXT, admitted)
        // These full-width row actions own both the painted surface and the keyboard/touch target.
        button.joinActionSurface()
        button.tag = tag
        if (expanded != null) ViewCompat.setStateDescription(button, if (expanded) "Expanded" else "Collapsed")
        append(button)
        return button
    }

    private data class Feedback(val owner: ManagedFoldersOwner?, val binding: ManagedNativeBinding?)
    private data class FolderCard(val owner: ManagedFoldersOwner?, val binding: ManagedNativeBinding?, val app: String?, val id: String)

    private data class PageContent(
        val state: ManagedFoldersUiState,
        val owner: ManagedFoldersOwner?,
        val appId: String?,
        val names: Map<String, String>,
        val expanded: Set<String>,
    )

    private var previousPage: PageContent? = null

    private fun render() {
        if (!bound || !visible || closed) return
        val state = model.state.value
        restoreDraft(state)
        val sameOwner = owner != null && owner == state.owner
        val enabled = sameOwner && state.binding != null && !state.busy && state.picker == null
        val ids = buildSet {
            appId?.let { add(it) }
            if (sameOwner) {
                state.requests.forEach { add(it.appId) }
                state.folders.forEach { add(it.request.appId) }
            }
        }
        val page = PageContent(state, owner, appId, ids.associateWith(appName), details.toSet())
        if (page == previousPage && (!state.busy || busyIndicator?.parent === list)) {
            renderSheet(state, enabled)
            return
        }
        val sameScope = previousPage?.let { it.owner == owner && it.appId == appId && it.state.binding == state.binding } == true
        val focusedView = if (sameScope) list.findFocus() else null
        val focused = focusedView?.tag as? String
        val focusedWasFullyVisible = focusedView?.let {
            val visible = Rect()
            it.getGlobalVisibleRect(visible) && visible.width() == it.width && visible.height() == it.height
        } == true
        val focusedState = focusedView?.let { ViewCompat.getStateDescription(it)?.toString() }
        previousPage = page
        attentionColors.clear()
        section = ""
        if (!sameScope || !state.busy) retireBusyIndicator()
        list.updateRows {
            heading("Managed for your apps")
            action("Refresh", owner != null && !state.busy && state.picker == null) { model.refresh() }
            line(appId?.let { "Folders for ${appName(it)}" } ?: "Apps request folders; you choose what syncs here.")
            if (state.busy) {
                append(obtainBusyIndicator())
                line(if (state.busyAttachment != null) "Finishing the current folder operation..." else "Updating app folders...")
            }
            if (owner == null) line("Application folders are unavailable until this account's connection service is ready.")
            if (state.peerPending && state.peerReview == null) line("The previous device report check is still closing. Folder sync controls remain available.")
            if (state.peerNeedsReconcile) action("Finish report check") { model.reconcilePeerCheck() }
            if (sameOwner && state.binding == null && !state.busy) line("Application folders are not ready. Use Refresh after Centeral's background service is ready.")
            if (sameOwner) {
                if (state.notice != null || state.error != null) {
                    val key = Feedback(owner, state.binding)
                    val feedback = rendering[this]?.prior?.get(key) as? LinearLayout ?: ui.column().also { it.tag = key }
                    feedback.updateRows {
                        state.error?.let { line(it, CenteralTextTone.ERROR) }
                        state.notice?.let { line(it) }
                        action("Dismiss message", retain = true) { model.dismissMessage() }.setOnFocusChangeListener { _, focused ->
                            if (focused) feedback.post {
                                if (feedback.hasFocus()) feedback.requestRectangleOnScreen(Rect(0, 0, feedback.width, feedback.height), true)
                            }
                        }
                    }
                    append(feedback)
                }
                state.picker?.let {
                    line("Waiting for the selected folder. The request has not been approved.")
                    action("Cancel folder selection") { model.cancelPicker(it.token) }
                }
            }
            val folders = state.folders.filter { sameOwner && (appId == null || it.request.appId == appId) }
            val requests = state.requests.filter { sameOwner && (appId == null || it.appId == appId) &&
                it.status == ManagedSyncStatus.Pending && folders.none { f -> f.request.appId == it.appId && f.request.operationId == it.operationId } }
            val empty = managedRequestsEmptyMessage(owner, state)
            if (requests.isNotEmpty() || empty != "No pending requests.") heading("Requests")
            if (requests.isEmpty()) line(empty)
            requests.forEach { request ->
                val card = ui.column()
                append(ui.group(card))
                with(card) {
                    section = "${request.appId}/${request.operationId}"
                    heading(request.intent.descriptor.name)
                    line(appName(request.appId))
                    if (appName(request.appId) != request.appId) line(request.appId)
                    line("Requests access to a folder you choose. Nothing is synced until you approve.")
                    action("Review request", enabled, prominent = true) {
                        approval = request
                        label = request.intent.suggestedName
                        direction = ManagedSyncMode.SendReceive
                        technical = false
                        renderSheet(state, enabled)
                    }
                    action("Decline", enabled) { model.decline(request) }
                }
            }
            if (state.nextPage != null) action("Load more requests", enabled) { model.loadMore() }
            heading("Saved folders")
            if (folders.isEmpty()) line(managedFoldersEmptyMessage(owner, state))
            folders.forEach { folder ->
                section = folder.attachmentId
                val key = FolderCard(owner, state.binding, appId, folder.attachmentId)
                val group = rendering[this]?.prior?.get(key) as? NativeGroupLayout ?: ui.group(ui.column()).also { it.tag = key }
                val card = group.pointerContent.getChildAt(0) as LinearLayout
                card.updateRows { folderRow(folder, state, enabled) }
                append(group)
            }
        }
        val spacing = (8 * list.resources.displayMetrics.density).toInt()
        list.children.forEachIndexed { index, child ->
            val params = child.layoutParams as LinearLayout.LayoutParams
            val margin = if (index == 0) 0 else spacing
            if (params.topMargin != margin) {
                params.topMargin = margin
                child.layoutParams = params
            }
        }
        restoredScroll?.let { view.scrollToPosition(it); restoredScroll = null }
        if (focused != null && view.hasWindowFocus() && !view.isInTouchMode) {
            val target = list.findViewWithTag<View>(focused) ?: if (focused.endsWith("/identity"))
                list.findViewWithTag<View>(focused.substringBeforeLast('/') + "/Refresh devices") else null
            if (target != null && target.isEnabled) {
                // A passive snapshot must not undo scrolling away from a retained focus.
                // Fresh focus and explicit disclosure changes still reveal their target.
                val revealFocus = target !== focusedView || !target.isFocused || focusedWasFullyVisible ||
                    ViewCompat.getStateDescription(target)?.toString() != focusedState
                if ((target.isFocused || target.requestFocus()) && revealFocus) list.doOnNextLayout {
                    if (target.isFocused && target.isAttachedToWindow && target.hasWindowFocus() && !target.isInTouchMode) {
                        val reveal = if (focused == "/Dismiss message") target.parent as View else target
                        reveal.requestRectangleOnScreen(Rect(0, 0, reveal.width, reveal.height), true)
                    }
                }
            }
        }
        renderSheet(state, enabled)
    }

    private fun LinearLayout.folderRow(folder: ManagedAttachment, state: ManagedFoldersUiState, enabled: Boolean) {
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
        heading(folder.localName)
        line(appName(folder.request.appId))
        line(folder.mode.label())
        val attention = pendingUserCleanup && observedRequest.status != ManagedSyncStatus.Stopped
        val status = if (attention) ui.column() else this
        val statusInk = mutableListOf<ParagraphView>()
        statusInk += status.heading(when {
            settledStopped -> "Stopped"
            pendingUserCleanup && observedRequest.status != ManagedSyncStatus.Stopped -> "${observedRequest.status.name} needs attention"
            pendingUserCleanup -> observedRequest.status.name
            else -> folder.phase.label()
        })
        fun statusLine(value: String) {
            val text = ui.text(value)
            statusInk.add(text)
            status.append(text)
        }
        state.activeCycle?.takeIf { it.attachmentId == folder.attachmentId }?.let { cycle ->
            statusLine(cycle.progress?.let { "Syncing · ${it.completedChanges} of ${it.plannedChanges} file actions" } ?: "Syncing...")
        }
        if (settledStopped) statusLine("Configuration and access retained.")
        else if (pendingUserCleanup) statusLine(if (observedRequest.status == ManagedSyncStatus.Stopped)
            "Sync is stopped. Folder configuration and access are retained." else "Recover interrupted sync, then review this folder.")
        folder.lastSyncError?.let { error ->
            when {
                settledStopped -> line("Previous sync error · See details", CenteralTextTone.MUTED)
                attention -> statusLine(error)
                else -> line(error, CenteralTextTone.ERROR)
            }
        }
        if (state.busyAttachment == folder.attachmentId) statusLine("Operation in progress...")
        if (attention) {
            val surface = ui.group(status)
            val style = ui.environment.appearance.groupSurfaces.feedback
            val inset = (style.contentVerticalInsetDp * resources.displayMetrics.density).toInt()
            status.setPadding(inset, inset, inset, inset)
            val bindColors = {
                val ink = style.bind(surface, ui.environment.palette, NativeFeedbackTone.ERROR)
                statusInk.forEach { it.setTextColor(ink) }
            }
            bindColors()
            attentionColors.add(bindColors)
            append(surface)
        }
        if (needsRecovery) action(if (pendingUserCleanup) "Recover interrupted sync" else "Recover cleanup", enabled, prominent = true) { model.act(folder, ManagedFolderAction.Recover) }
        if (canSync) {
            action("Sync now", enabled, prominent = !needsRecovery) { model.act(folder, ManagedFolderAction.Sync) }
            action("Pause", enabled) { model.act(folder, ManagedFolderAction.Pause) }
        }
        if (canResume) action("Resume", enabled, prominent = !needsRecovery) { model.act(folder, ManagedFolderAction.Resume) }
        folder.lastCompletedSyncMs?.let { line("Last synced ${shortDate(it)}") }
        val report = state.peerReview?.takeIf { it.binding == state.binding && it.row == folder }
        if (report != null || state.canReviewPeerReports(folder)) {
            action(if (report != null) "Hide device reports" else "Device reports", key = "reports", expanded = report != null) {
                if (report != null) model.hidePeerReports() else model.showPeerReports(folder)
            }
        }
        if (report != null) peerReport(report, state.peerPending)
        val expanded = folder.attachmentId in details
        fun access() {
            action("Review folder access", enabled && state.binding?.let { managedFolderAccessEligible(it, folder) } == true) {
                model.reviewFolderAccess(folder)
            }
        }
        if (!settledStopped) access()
        val copies = state.copyReview?.takeIf { it.owner == state.binding && it.row == folder }
        action(if (copies != null) "Hide copies" else "Review preserved copies", enabled, "copies", copies != null) {
            if (copies != null) model.hideCopies() else model.reviewCopies(folder)
        }
        action(if (expanded) "Hide details" else "Details and removal", key = "details", expanded = expanded) {
            if (expanded) details.remove(folder.attachmentId) else details.add(folder.attachmentId)
            render()
        }
        if (expanded) {
            if (settledStopped) {
                line("Sync is stopped. Folder configuration and access are retained.")
                access()
                folder.lastSyncError?.let {
                    line("Previous sync error", CenteralTextTone.MUTED)
                    line(it, CenteralTextTone.MUTED)
                }
            }
            line("Application: ${folder.request.appId}\nFolder: ${folder.request.intent.descriptor.name}\nLocation: ${folder.treeUri}\nConfiguration: ${folder.attachmentId}")
            line("Android folder access is retained separately from sync direction.")
            action("Remove...", enabled) { removal = folder; renderSheet(state, enabled) }
        }
        state.copyReview?.takeIf { it.owner == state.binding && it.row == folder }?.details?.let { review ->
            line("Preserved local copies")
            if (!review.existingStore) {
                line("Existing engine history is unavailable for this attachment. Sync may not have run yet; no storage was created to inspect it.")
            } else {
                val hasCopies = review.copies.isNotEmpty()
                if (hasCopies) {
                    line("Recorded locations for review. No files are opened, overwritten or removed here. Copies may have moved or changed since these records were saved.")
                } else {
                    line("No preserved copies recorded for this folder.")
                }
                review.lastConflictCount?.takeIf { it > 0 }?.let { count ->
                    line("Latest recorded conflict count: $count")
                    review.lastConflictMs?.takeIf { it > 0 }?.let { time ->
                        line("Recorded ${java.text.DateFormat.getDateTimeInstance().format(java.util.Date(time))}")
                    }
                }
                if (review.recoveryPending) line("Local replacement recovery is still pending. Reviewing these records does not complete recovery.")
                if (hasCopies) line("Preserved copy records: ${review.copies.size}. These include retained replacement or recovery backups, not only conflicts.")
                review.copies.forEach { copy ->
                    line("Original location: ${copy.originalPath}\nSaved name: ${copy.savedName}")
                    line(when (copy.directory) { true -> "Directory"; false -> "File"; null -> "Kind not recorded" })
                    copy.reason?.takeIf { it.isNotBlank() }?.let { line("Recorded reason: $it") }
                }
            }
        }
    }

    private fun LinearLayout.peerReport(review: ManagedPeerUiReview, pending: Boolean) {
        heading("Device reports")
        line("Check a connected device's last local run. Reports do not show whether every device has the same files.")
        if (pending && !review.checking && !review.loading) line("The previous check is still closing. You can check this device after it returns.")
        if (review.loading) {
            progress()
            line("Reading connected devices...")
        }
        else if (review.inventoryResolved && review.candidates.isEmpty())
            line("No connected devices were found. Connect a device, then refresh this list.")
        action("Refresh devices", !pending) { model.refreshPeerDevices() }
        if (review.candidates.isNotEmpty()) action(if (review.details) "Hide device identities" else "Device identity details",
            key = "identity", expanded = review.details) { model.peerDetails(!review.details) }
        if (!review.details && review.candidates.any { it.needsIdentity })
            line("Some device names are missing or identical. Open identity details to choose the exact device.")
        review.candidates.forEach { candidate ->
            val description = buildString {
                append(candidate.name)
                if (review.inventoryResolved) review.lastReports[candidate.target]?.let { sample ->
                    val status = when (sample.status) {
                        ManagedPeerStatus.ReportedRunning -> "Running when checked"
                        ManagedPeerStatus.ReportedCompleted -> "Last run completed"
                        else -> null
                    }
                    if (status != null) append("\n$status · Last successful check ${shortDate(sample.checkedAtMs)}")
                }
                if (review.details) append("\nAccount: ${candidate.target.accountPublicKey}\nDevice: ${candidate.target.deviceId}")
            }
            action(description, !candidate.needsIdentity || review.details, candidate.target.toString()) {
                model.selectPeer(candidate.target)
            }.apply {
                isSelected = review.selected == candidate.target
                decorateMergedAccessibility { info -> info.isSelected = isSelected }
            }
        }
        action("Check device", !pending && review.selected != null) { model.checkPeer() }
        if (review.checking) {
            progress()
            line("Checking this device... Folder sync controls remain available.")
            action("Cancel check") { model.cancelPeerCheck() }
        }
        review.error?.let { line(it, CenteralTextTone.ERROR) }
        review.receipt?.let { receipt ->
            review.candidates.singleOrNull { it.target == receipt.query.target }?.let {
                line("Report from ${it.name}")
            }
            line(when (receipt.status) {
                ManagedPeerStatus.ReportedRunning -> "Running when checked"
                ManagedPeerStatus.ReportedCompleted -> "Last local run completed"
                ManagedPeerStatus.Unsupported -> "Reports are not supported by this device"
                ManagedPeerStatus.Cancelled, ManagedPeerStatus.NotAdmitted -> "Check cancelled"
                ManagedPeerStatus.Unavailable -> "Report unavailable"
                ManagedPeerStatus.Pending -> "Check is still closing"
            })
            receipt.ageAtPeerSnapshotMs?.let { line("Checked device: last reported sync age when reported: ${managedReportAge(it)}.") }
            review.checkedAtMs?.let { line("Checked ${java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.SHORT,
                java.text.DateFormat.SHORT).format(java.util.Date(it))}") }
            line(managedCompletedComparison(receipt))
            if (managedCompletedComparison(receipt) == "Comparison unavailable")
                line("A comparison needs completed sync reports from both devices. A sync may still be running, or an app may not support reporting.")
            receipt.localCompletedView?.let { local ->
                line("This device: ${local.mode.label()} · last completed sync age at this check: ${managedReportAge(checkNotNull(receipt.localAgeMs))}.")
            }
            receipt.completedView?.let { remote ->
                line("Checked device: ${remote.mode.label()}")
            }
            line("Report age when received: ${managedReportAge(receipt.receiptAgeMs)}.")
            line("These results are from the last reported syncs. Files may have changed since then.")
            receipt.counts?.let { counts ->
                line("Uploaded ${counts.uploaded} · downloaded ${counts.downloaded}\nDeleted on that device ${counts.deletedLocal} · deleted from shared data ${counts.deletedRemote}\nConflicts ${counts.conflicts} · preserved local copies ${counts.preservedLocal}")
            }
        }
    }

    private var sharingDetails = false
    private var sharingKey: Pair<ManagedFolderAccess, ManagedFolderAccessReview?>? = null

    private fun renderSheet(state: ManagedFoldersUiState, enabled: Boolean) {
        if (!view.isAttachedToWindow || !visible || closed) return
        val request = approval
        val folder = removal
        val access = state.folderAccess?.takeIf {
            owner != null && owner == state.owner && it.binding == state.binding && it.folder in state.folders &&
                (appId == null || it.folder.request.appId == appId)
        }
        val review = state.accessReview
        if (sharingKey != access?.let { it to review }) sharingDetails = false
        sharingKey = access?.let { it to review }
        val current = request != null && managedReviewIsCurrent(owner, state, request)
        if (!current) technical = false
        val key = when {
            request != null -> listOf(request, current, enabled, state.error)
            folder != null -> listOf(folder, folder in state.folders, enabled)
            access != null -> listOf(access, review, state.busy)
            else -> null
        }
        if (key == sheetKey) return
        sheet?.close()
        sheet = null
        sheetKey = key
        if (key == null) return
        fun dismiss() {
            clearSheet()
            if (access != null && request == null && folder == null) model.hideFolderAccess()
        }
        if (request != null) {
            sheet = ui.dialog("Approve app folder", ::dismiss) {
                body.heading(appName(request.appId))
                body.line("Shared folder: ${request.intent.descriptor.name}")
                body.line("Choose a local folder for this application. The picker grants Centeral persistent read and write access. Sync direction limits behavior; it does not revoke Android's write permission.")
                state.error?.let { body.line(it, CenteralTextTone.ERROR) }
                fun choose() {
                    val live = model.state.value
                    if (closed || !visible || approval != request || !managedReviewIsCurrent(owner, live, request) ||
                        live.busy || live.picker != null || label.isBlank()) return
                    runCatching {
                        val selection = model.beginApproval(request, label, direction)
                        // An earlier cancelled launch can still deliver a result. Each launch owns its registry key.
                        picker.unregister()
                        registryKey = java.util.UUID.randomUUID().toString()
                        pickerToken = selection.token
                        clearSheet()
                        try {
                            picker = registerPicker()
                            picker.launch(Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).addFlags(
                                Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
                                    Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION or Intent.FLAG_GRANT_PREFIX_URI_PERMISSION))
                        } catch (failure: Exception) {
                            pickerToken = null
                            model.cancelPicker(selection.token)
                            throw failure
                        }
                    }.onFailure { model.showError(it.message ?: "The folder picker could not be opened.") }
                }
                val choose = ui.button("Choose folder and approve", enabled && current && label.isNotBlank(), ::choose)
                body.addView(ui.field("Folder label", label) {
                    label = it
                    ui.bindButton(choose, "Choose folder and approve", enabled && current && it.isNotBlank(), ::choose)
                })
                val modes = android.widget.RadioGroup(ui.context)
                ManagedSyncMode.entries.forEach { mode ->
                    modes.addView(android.widget.RadioButton(ui.context).apply {
                        id = View.generateViewId()
                        text = mode.label()
                        isChecked = mode == direction
                        setOnClickListener { direction = mode }
                    })
                }
                body.addView(modes)
                body.line("Only this application's advertised folder resources are included. Existing local edits follow the selected sync direction and conflict rules.")
                val verification = ui.column()
                fun disclosureLabel() = if (technical) "Hide account and resource details" else "Show account and resource details"
                val disclosure = ui.button(disclosureLabel(), current) {}
                fun updateDisclosure() {
                    verification.visibility = if (technical) View.VISIBLE else View.GONE
                    ViewCompat.setStateDescription(disclosure, if (technical) "Expanded" else "Collapsed")
                    ui.bindButton(disclosure, disclosureLabel(), current) {
                        technical = !technical
                        updateDisclosure()
                    }
                }
                updateDisclosure()
                body.addView(disclosure)
                if (current) managedReviewDetails(request).forEach { verification.addView(ui.selectableText(it)) }
                body.addView(verification)
                actions.addView(choose)
                actions.addView(ui.button("Cancel", onClick = ::dismiss))
            }
        } else if (folder != null) {
            sheet = ui.dialog("Remove ${folder.localName}?", ::dismiss) {
                body.line("Centeral will stop and join this folder's work before removing its saved configuration. Local files and Android folder access will be kept. This does not remove the application's shared data.")
                actions.addView(ui.button("Remove configuration", enabled && folder in state.folders) {
                    val live = model.state.value
                    if (visible && !closed && removal == folder && owner != null && owner == live.owner &&
                        live.binding == state.binding && !live.busy && live.picker == null && folder in live.folders) {
                        dismiss()
                        model.act(folder, ManagedFolderAction.Remove)
                    }
                })
                actions.addView(ui.button("Cancel", onClick = ::dismiss))
            }
        } else if (access != null) {
            sheet = managedFolderSharingDialog(ui, access, review, state.busy, appName, sharingDetails,
                { sharingDetails = it }, ::dismiss, model) {
                val live = model.state.value
                !closed && visible && owner == live.owner && live.binding == access.binding &&
                    access.folder in live.folders && live.folderAccess == access && live.accessReview == review && !live.busy
            }
        }
    }
}

private fun shortDate(time: Long): String = java.text.DateFormat.getDateTimeInstance(
    java.text.DateFormat.SHORT, java.text.DateFormat.SHORT).format(java.util.Date(time))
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


private fun org.json.JSONObject.savedIdentity(): String {
    val digest = java.security.MessageDigest.getInstance("SHA-256").digest(toString().toByteArray(Charsets.UTF_8))
    return android.util.Base64.encodeToString(digest, android.util.Base64.NO_WRAP)
}
