package com.smallthingz.centeral

import android.os.Bundle
import android.text.InputType
import android.view.KeyEvent
import android.view.View
import android.view.ViewTreeObserver
import android.view.inputmethod.EditorInfo
import androidx.activity.ComponentActivity
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.repeatOnLifecycle
import com.smallthingz.centeral.managedsync.AppRemovalReview
import com.smallthingz.centeral.managedsync.AppRemovalReviewGate
import com.smallthingz.centeral.managedsync.ManagedAppRemoval
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryOwner
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryRow
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.launch
import org.json.JSONObject
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.reverb.onboarding.ReverbOnboardingScreenLayout
import smallthingz.ui.runtime.withFrameNanos
import smallthingz.ui.scroll.NativeVerticalViewport

internal class MainRootDashboardDialogs(
    private val activity: ComponentActivity,
    private val ui: CenteralNativeUi,
    private val accountOwner: AccountOperationOwner<Identity>,
    private val identity: Identity,
    private val accountGeneration: Long,
    private val sessionGeneration: Long,
    private val dashboardUi: Any,
    scope: CoroutineScope,
    saved: Bundle?,
    private val invalidate: () -> Unit,
) : AutoCloseable {
    private enum class Kind { CONNECT, RENAME, CONNECTION, DEVICE, GROUP, APP_LOAD, APP, CLEANUP }

    private data class Rename(
        val target: DeviceRenameTarget,
        val draft: String = target.name,
        val error: String? = null,
        val submitting: Boolean = false,
        val unknown: Boolean = false,
    )

    private val jobs = CoroutineScope(scope.coroutineContext + SupervisorJob(scope.coroutineContext[Job]))
    private val application = activity.applicationContext as CenteralApplication
    private val recovery = application.managedRemovalRecovery
    private val removal = ManagedAppRemoval.create(application)
    private val recoveryOwner = ManagedRemovalRecoveryOwner(identity.publicId, accountGeneration)
    private val reviewGate = AppRemovalReviewGate()
    private val connections = ConnectionRemoveConfirmationController(identity.publicId, accountGeneration, dashboardUi)
    private val devices = DeviceRevokeConfirmationController(identity.publicId, accountGeneration, dashboardUi)
    private val groups = GroupDeleteConfirmationController(identity.publicId, accountGeneration, dashboardUi)
    private val apps = AppRemoveConfirmationController(identity.publicId, accountGeneration, dashboardUi)

    private var snapshot: DashboardSnapshot<JSONObject>? = null
    private var busy = false
    private var refreshError: String? = null
    private var kind: Kind? = null
    private var sheet: Sheet? = null
    private var closed = false
    private var bound = false
    private var connectDraft = ""
    private var connectError: String? = null
    private var renameEditor: Rename? = null
    private var pendingRenameWindow: Bundle? = null
    private var load: Pair<Any, AppRemoveTarget>? = null
    private var loadJob: Job? = null
    private var loadError: String? = null
    private var reviewed: AppRemovalReview? = null
    private var recoveryDisclosure: ManagedRemovalRecoveryOwner? = null
    private var recoveryAdmissionError: String? = null
    private val decor get() = activity.window.decorView

    val renamingId: String? get() = renameEditor?.target?.deviceId
    val reviewingConnection: Boolean get() = connections.snapshot() != null
    val removalReady: Boolean get() = recovery.canStartRemoval(identity.publicId, accountGeneration)
    val showRemovalRecovery: Boolean get() = recovery.state.value.let {
        it.owner == recoveryOwner && (it.scanning || it.rows.isNotEmpty() || it.active != null || it.error != null)
    }

    private val palette = ui.observePalette { render() }

    init {
        saved?.getBundle(SAVED)?.takeIf {
            it.getString("account") == identity.publicId && it.getLong("generation", -1L) == accountGeneration
        }?.let { state ->
            if (state.containsKey("connectionDraft")) {
                connectDraft = state.getString("connectionDraft").orEmpty()
                kind = Kind.CONNECT
            } else if (state.getLong("session", -1L) == sessionGeneration) {
                state.getString("renameId")?.let { id ->
                    val target = DeviceRenameTarget(identity.publicId, id, state.getString("original").orEmpty())
                    val unknown = state.getBoolean("unknown")
                    renameEditor = Rename(target, state.getString("draft") ?: target.name,
                        if (unknown) RENAME_UNKNOWN else state.getString("error"), unknown = unknown)
                    pendingRenameWindow = state.getBundle("renameWindow")
                    kind = Kind.RENAME
                }
            }
        }
        jobs.launch {
            activity.repeatOnLifecycle(Lifecycle.State.STARTED) {
                recovery.state.collect {
                    if (bound && !closed) {
                        render()
                        invalidate()
                    }
                }
            }
        }
    }

    fun save(out: Bundle) {
        out.putBundle(SAVED, Bundle().apply {
            putString("account", identity.publicId)
            putLong("generation", accountGeneration)
            putLong("session", sessionGeneration)
            // Cancel retires restoration immediately; the live window may still finish its exit.
            if (kind == Kind.CONNECT &&
                sheet?.let { it.type == Kind.CONNECT && it.handle.isDismissalPending } != true
            ) putString("connectionDraft", connectDraft)
            renameEditor?.takeUnless {
                sheet?.let { it.type == Kind.RENAME && it.handle.isDismissalPending } == true
            }?.let {
                putString("renameId", it.target.deviceId)
                putString("original", it.target.name)
                putString("draft", it.draft)
                putString("error", it.error)
                sheet?.discardRenamePlacementAfterAccessibilityScroll()
                putBundle("renameWindow", pendingRenameWindow ?: sheet?.saveRenameWindow())
                // A recreated editor cannot prove the result of an accepted save.
                putBoolean("unknown", it.unknown || it.submitting)
            }
        })
    }

    fun bind(snapshot: DashboardSnapshot<JSONObject>?, accountState: AccountOperationState<Identity>,
        busy: Boolean, refreshError: String?) {
        if (closed) return
        val owned = accountOwner.snapshot()
        if (!current(owned)) {
            close()
            return
        }
        if (!current(accountState)) return
        this.snapshot = snapshot
        this.busy = busy
        this.refreshError = refreshError
        bound = true
        // Notifications can arrive after another operation completed.
        val running = owned.dashboard.operation != null
        val error = owned.dashboard.error
        connections.observe(identity.publicId, accountGeneration, dashboardUi, running, error)
        devices.observe(identity.publicId, accountGeneration, dashboardUi, running, error)
        groups.observe(identity.publicId, accountGeneration, dashboardUi, running, error)
        apps.observe(identity.publicId, accountGeneration, dashboardUi, running, error)
        render()
    }

    private fun current(owned: AccountOperationState<Identity> = accountOwner.snapshot()) =
        !closed && owned.identity == identity && owned.accountGeneration == accountGeneration &&
            owned.sessionGeneration == sessionGeneration

    private fun idle(owned: AccountOperationState<Identity> = accountOwner.snapshot()) =
        current(owned) && !busy && owned.operation == null && owned.dashboard.operation == null

    private fun mayOpen() = bound && kind == null && idle()

    private fun open(next: Kind) {
        kind = next
        // Once the review wins, don't leave a superseded Cancel target mounted until the posted render.
        if (next == Kind.APP && sheet?.type == Kind.APP_LOAD) retireSheet()
        // Allow the host to hide its underlying detail sheet before attaching the review.
        invalidate()
        scheduleRender()
    }

    private val pendingRender = Runnable { if (!closed && bound && decor.isAttachedToWindow) renderNow() }

    private fun scheduleRender() {
        decor.removeCallbacks(pendingRender)
        decor.post(pendingRender)
    }

    fun openConnect() {
        if (!mayOpen()) return
        accountOwner.clearDashboardFeedback()
        connectDraft = ""
        connectError = null
        open(Kind.CONNECT)
    }

    fun rename(id: String) {
        if (!mayOpen() || refreshError != null || !accountOwner.requestResponsesReady(identity, dashboardUi, snapshot)) return
        val target = snapshot?.value?.activeDeviceRenameTarget(identity.publicId, id) ?: return
        renameEditor = Rename(target)
        open(Kind.RENAME)
    }

    fun revoke(id: String) {
        if (!mayOpen()) return
        val target = snapshot?.value?.deviceRevokeTarget(id) ?: return
        if (devices.open(target)) {
            accountOwner.clearDashboardFeedback()
            open(Kind.DEVICE)
        }
    }

    fun removeConnection(publicKey: String, outgoingRequestId: String? = null) {
        if (!mayOpen()) return
        val target = snapshot?.value?.connectionRemoveTarget(publicKey, outgoingRequestId) ?: return
        if (connections.open(target)) {
            accountOwner.clearDashboardFeedback()
            open(Kind.CONNECTION)
        }
    }

    fun deleteGroup(id: String) {
        if (!mayOpen()) return
        val target = snapshot?.value?.groupDeleteTarget(id) ?: return
        if (groups.open(id, target.name)) {
            accountOwner.clearDashboardFeedback()
            open(Kind.GROUP)
        }
    }

    fun removeApp(appId: String) {
        if (!mayOpen() || !removalReady) return
        val target = snapshot?.value?.appRemoveTarget(appId) ?: return
        val token = reviewGate.begin() ?: return
        val revision = accountOwner.snapshot().revision
        load = token to target
        loadError = null
        reviewed = null
        open(Kind.APP_LOAD)
        loadJob = jobs.launch {
            try {
                val result = removal.review(accountOwner, identity, accountGeneration, appId)
                // Dismissal owns the loading sheet until its animated exit completes or is interrupted.
                // Keep the result local; never publish confirmation through a pending Cancel/Back/scrim exit.
                val loading = sheet?.takeIf { it.type == Kind.APP_LOAD }
                while (loading != null && sheet === loading && reviewGate.accepts(token) && loading.handle.isDismissalPending) {
                    withFrameNanos { }
                }
                if (!reviewGate.accepts(token)) return@launch
                val owned = accountOwner.snapshot()
                check(idle(owned) && owned.revision == revision) {
                    "The account changed while checking this integration. Close and review it again."
                }
                check(snapshot?.value?.appRemoveTarget(appId) != null) {
                    "This integration is no longer listed. Close and refresh the list."
                }
                check(apps.open(AppRemoveTarget(result.appId, result.displayName))) {
                    "The app review is no longer current. Open it again."
                }
                reviewGate.complete(token)
                load = null
                reviewed = result
                accountOwner.clearDashboardFeedback()
                open(Kind.APP)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                if (reviewGate.accepts(token)) {
                    loadError = failure.message ?: "This integration could not be checked."
                    render()
                }
            }
        }
    }

    fun reviewCleanup() {
        if (!bound || kind != null || !current() || !showRemovalRecovery) return
        recoveryDisclosure = recovery.state.value.owner
        open(Kind.CLEANUP)
    }

    private fun mutate(operation: String, key: String, value: String): Boolean {
        val request = JSONObject().put("operation", operation).put(key, value)
        val type = if (operation == "connect") DashboardRequest.Connect else DashboardRequest.Mutation
        return accountOwner.submitDashboard(identity, dashboardUi, type) {
            checkedProviderRequest(PROVIDER_APP_ID, request)
            null
        }
    }

    // Each sheet keeps its controls, focus, selection and scroll throughout model changes.
    private inner class Sheet(
        val type: Kind,
        title: String,
        identifier: String?,
        explanation: String?,
        fieldLabel: String?,
    ) {
        val name = ui.text("")
        val progress = if (type == Kind.APP_LOAD)
            ReverbOnboardingScreenLayout.createLoading(activity, ui.environment, ui.scope) else null
        val checking = progress?.let {
            ui.text("Checking the current registration before you review removal. No data is being removed.")
        }
        val field = fieldLabel?.let { label ->
            ui.field(label, "") {}.apply {
                if (type == Kind.RENAME) {
                    editor.imeOptions = EditorInfo.IME_ACTION_DONE
                } else {
                    editor.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE or
                        InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
                    editor.setSingleLine(false)
                    editor.setOnKeyListener { editorView, key, event ->
                        if (key == KeyEvent.KEYCODE_TAB && !event.isCtrlPressed && !event.isAltPressed && !event.isMetaPressed) {
                            if (event.action == KeyEvent.ACTION_DOWN) {
                                val direction = if (event.isShiftPressed) View.FOCUS_BACKWARD else View.FOCUS_FORWARD
                                editorView.focusSearch(direction)?.requestFocus()
                            }
                            true
                        } else false
                    }
                }
            }
        }
        private val editingKeys = field?.editor?.keyListener
        private val editingInputType = field?.editor?.inputType ?: InputType.TYPE_CLASS_TEXT
        val status = ui.text("", tone = CenteralTextTone.ERROR).apply {
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        val rows = if (type == Kind.CLEANUP) ui.column() else null
        val recoveryButtons = linkedMapOf<ManagedRemovalRecoveryRow, NativeMaterialButtonView>()
        val dismissError = if (type == Kind.CLEANUP) ui.button("Dismiss", tier = CenteralButtonTier.TEXT) {
            if (sheet === this && recoveryCurrent()) {
                recoveryAdmissionError = null
                render()
            }
        } else null
        val cancel = ui.button("Cancel", tier = CenteralButtonTier.TEXT) { }
        val confirm = ui.button("") {}
        private var displayedConsent: Any? = null
        private var requestedConsent: Any? = null
        private var cancelRenamePlacement: (() -> Unit)? = null
        private var renameScrollOrigin: Pair<NativeVerticalViewport, Long>? = null
        private var renameScrollRestore: MainRootDialogScrollRestore? = null

        // This route owns the review even if its launching page closes a person-detail sheet.
        val handle: CenteralNativeDialog = ui.dialog(title, anchor = decor, onDismiss = {
            releaseRenameRestore()
            if (sheet === this) {
                sheet = null
                // A Cancel animation can finish after a newer, equal rejection has been bound.
                if ((requestedConsent ?: displayedConsent) === consent(type)) dismiss(type) else render()
            }
        }) {
            val elements = listOfNotNull(name, identifier?.let { ui.selectableText(it) }, progress,
                checking, explanation?.let { ui.text(it) }, field, rows, status, dismissError)
            body.addView(ui.column(*elements.toTypedArray(), gapDp = 12))
            progress?.let {
                val size = ui.dp(40f)
                it.layoutParams = it.layoutParams.apply {
                    width = size
                    height = size
                }
            }
            actions.addView(ui.column(cancel, confirm, gapDp = 4))
        }

        init {
            if (type in listOf(Kind.CONNECTION, Kind.DEVICE, Kind.APP)) {
                cancel.post { if (sheet === this && !cancel.isInTouchMode) cancel.requestFocus() }
            }
            field?.supportingView?.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }

        fun saveRenameWindow(): Bundle? {
            if (type != Kind.RENAME) return null
            val editor = checkNotNull(field).editor
            return Bundle().apply {
                putString("focus", when {
                    editor.isFocused -> "editor"
                    cancel.hasFocus() -> "cancel"
                    confirm.hasFocus() -> "save"
                    else -> null
                })
                putInt("start", editor.selectionStart)
                putInt("end", editor.selectionEnd)
                val offset = renameScrollRestore?.pendingPosition ?: handle.body.mainRootDialogScrollPosition()
                offset?.let { putInt("scroll", it) }
            }
        }

        fun restoreRenameWindow(state: Bundle) {
            if (cancelRenamePlacement != null) return
            val editor = checkNotNull(field).editor
            val body = handle.body
            val observer = body.viewTreeObserver
            renameScrollOrigin = generateSequence(body.parent as? View) { it.parent as? View }
                .filterIsInstance<NativeVerticalViewport>().firstOrNull()
                ?.let { it to it.accessibilityScrollGeneration }
            // Initial layout can precede window focus. Restore the editor's focus and range
            // after the dialog owns input, so initial focus dispatch cannot replace them.
            val onFocus = ViewTreeObserver.OnWindowFocusChangeListener { focused ->
                if (focused) body.invalidate()
            }
            val onDraw = ViewTreeObserver.OnPreDrawListener {
                if (!body.hasWindowFocus()) return@OnPreDrawListener true
                discardRenamePlacementAfterAccessibilityScroll()
                cancelRenamePlacement?.invoke()
                if (sheet !== this || pendingRenameWindow !== state || !current()) return@OnPreDrawListener true
                when (state.getString("focus")) {
                    "editor" -> editor.requestFocus()
                    "cancel" -> cancel.requestFocus()
                    "save" -> if (confirm.isEnabled) confirm.requestFocus()
                }
                val start = state.getInt("start", -1)
                val end = state.getInt("end", -1)
                if (start >= 0 && end >= 0) {
                    val length = editor.length()
                    val anchor = start.coerceIn(0, length)
                    val caret = end.coerceIn(0, length)
                    editor.setSelection(anchor, caret)
                    // Creating Android's selection handles can synchronously sort a backward
                    // range. Once initialized, restore the original anchor and caret once.
                    if (anchor > caret && editor.selectionStart == caret && editor.selectionEnd == anchor) {
                        editor.setSelection(anchor, caret)
                    }
                }
                // Focus and caret placement can scroll the form. Restore the reviewed position last.
                if (state.containsKey("scroll")) {
                    renameScrollRestore = handle.body.restoreMainRootDialogScroll(state.getInt("scroll"))
                }
                pendingRenameWindow = null
                renameScrollOrigin = null
                true
            }
            cancelRenamePlacement = {
                // On attach Android merges a detached View's observer into the window observer.
                val tree = if (observer.isAlive) observer else body.viewTreeObserver
                if (tree.isAlive) {
                    tree.removeOnWindowFocusChangeListener(onFocus)
                    tree.removeOnPreDrawListener(onDraw)
                }
                cancelRenamePlacement = null
            }
            observer.addOnWindowFocusChangeListener(onFocus)
            observer.addOnPreDrawListener(onDraw)
            body.invalidate()
        }

        fun discardRenamePlacementAfterAccessibilityScroll() {
            val (viewport, generation) = renameScrollOrigin ?: return
            if (sheet !== this || viewport.accessibilityScrollGeneration == generation) return
            // Accepted paging owns placement; focus-induced movement alone does not.
            pendingRenameWindow = null
            releaseRenameRestore()
        }

        fun releaseRenameRestore() {
            cancelRenamePlacement?.invoke()
            renameScrollOrigin = null
            renameScrollRestore?.close()
            renameScrollRestore = null
        }

        fun setRenameEditable(editable: Boolean) {
            val editor = field?.editor ?: return
            if (editable == (editor.keyListener != null)) return
            editor.setTextIsSelectable(!editable)
            editor.keyListener = if (editable) editingKeys else null
            editor.setRawInputType(editingInputType)
            editor.isCursorVisible = editable
            editor.showSoftInputOnFocus = editable
        }

        fun labels(nameText: String?, vararg errors: String?) {
            name.visibility = if (nameText.isNullOrBlank()) View.GONE else View.VISIBLE
            name.setText(nameText.orEmpty())
            val message = errors.filterNotNull().distinct().joinToString("\n")
            status.setText(message)
            status.visibility = if (message.isEmpty()) View.GONE else View.VISIBLE
        }

        fun actions(cancelLabel: String, dismissible: Boolean, confirmLabel: String? = null,
            enabled: Boolean = false, destructive: Boolean = false, action: () -> Unit = {}) {
            val expected = consent(type)
            displayedConsent = expected
            if (!dismissible) requestedConsent = null
            handle.setDismissalAllowed(dismissible)
            ui.bindButton(cancel, cancelLabel, dismissible) {
                if (sheet === this && current() && dismissible && consent(type) === expected) {
                    requestedConsent = expected
                    handle.requestDismiss()
                }
            }
            confirm.visibility = if (confirmLabel == null) View.GONE else View.VISIBLE
            if (confirmLabel == null) return
            val admit: () -> Unit = {
                if (sheet === this && current() && enabled) {
                    action()
                    render()
                }
            }
            if (destructive && enabled) {
                val colors = ui.environment.palette
                confirm.bind(confirmLabel, true, colors.error, colors.onError, admit)
            } else {
                ui.bindButton(confirm, confirmLabel, enabled, admit)
            }
        }
    }

    private fun sheet(type: Kind, title: String, identifier: String? = null,
        explanation: String? = null, fieldLabel: String? = null): Sheet {
        sheet?.takeIf { it.type == type }?.let { return it }
        retireSheet()
        return Sheet(type, title, identifier, explanation, fieldLabel).also { sheet = it }
    }

    private fun retireSheet() {
        val old = sheet
        sheet = null
        old?.releaseRenameRestore()
        old?.handle?.close()
    }

    private fun finish() {
        kind = null
        pendingRenameWindow = null
        reviewed = null
        recoveryDisclosure = null
        retireSheet()
        invalidate()
    }

    private fun consent(type: Kind): Any? = when (type) {
        Kind.CONNECTION -> connections.snapshot()
        Kind.DEVICE -> devices.snapshot()
        Kind.GROUP -> groups.snapshot()
        Kind.APP -> apps.snapshot()
        else -> null
    }

    private fun dismiss(type: Kind) {
        if (kind != type || !current()) return
        val allowed = when (type) {
            Kind.CONNECT -> accountOwner.snapshot().connectDialogControls(identity, accountGeneration).draftEnabled
            Kind.RENAME -> renameEditor?.submitting != true
            Kind.CONNECTION -> connections.snapshot()?.let(connections::dismiss) == true
            Kind.DEVICE -> devices.snapshot()?.let(devices::dismiss) == true
            Kind.GROUP -> groups.snapshot()?.let(groups::dismiss) == true
            Kind.APP -> apps.snapshot()?.let {
                if (it.submitting && accountOwner.snapshot().dashboard.cleanupPending) apps.dismissOwnedFeedback(it)
                else apps.dismiss(it)
            } == true
            Kind.APP_LOAD -> load?.let { reviewGate.cancel(it.first) } == true
            Kind.CLEANUP -> true
        }
        if (!allowed) {
            render()
            return
        }
        if (type == Kind.APP_LOAD) {
            loadJob?.cancel()
            load = null
            loadError = null
        }
        renameEditor = null
        connectDraft = ""
        finish()
    }

    private fun render() {
        if (closed || kind == null) return
        if (sheet?.type == kind && decor.isAttachedToWindow) renderNow() else scheduleRender()
    }

    private fun renderNow() {
        if (!current()) return
        when (kind) {
            Kind.CONNECT -> bindConnect()
            Kind.RENAME -> renameEditor?.let(::bindRename) ?: finish()
            Kind.CONNECTION -> connections.snapshot()?.let(::bindConnection) ?: finish()
            Kind.DEVICE -> devices.snapshot()?.let(::bindDevice) ?: finish()
            Kind.GROUP -> groups.snapshot()?.let(::bindGroup) ?: finish()
            Kind.APP_LOAD -> load?.let { bindReviewLoad(it.second) } ?: finish()
            Kind.APP -> apps.snapshot()?.let(::bindApp) ?: finish()
            Kind.CLEANUP -> if (showRemovalRecovery && recoveryCurrent()) bindCleanup() else finish()
            null -> Unit
        }
    }

    private fun bindConnect() {
        val owned = accountOwner.snapshot()
        if (owned.dashboard.connectionSent) {
            connectDraft = ""
            finish()
            return
        }
        val controls = owned.connectDialogControls(identity, accountGeneration)
        val view = sheet(Kind.CONNECT, "Connect to an account", fieldLabel = "Public connection ID")
        val field = checkNotNull(view.field)
        field.isEnabled = controls.draftEnabled
        ui.bindField(field, connectDraft) { proposed ->
            if (sheet === view && current()) {
                if (accountOwner.acceptConnectDraftEdit(identity, dashboardUi, accountGeneration,
                        owned.dashboard, connectDraft, proposed)) {
                    connectDraft = proposed.trim()
                    connectError = null
                }
                render()
            }
        }
        field.setError(connectError ?: owned.dashboard.error)
        view.labels(null)
        view.actions("Cancel", controls.draftEnabled, if (controls.sending) "Sending…" else "Send request",
            controls.submitEnabled) {
            if (accountOwner.snapshot().connectDialogControls(identity, accountGeneration).submitEnabled) {
                if (connectDraft.length != 64 || connectDraft.any { it !in "0123456789abcdefABCDEF" }) {
                    connectError = "Enter the 64-character public connection ID"
                } else {
                    mutate("connect", "public_key", connectDraft.lowercase())
                }
            }
        }
    }

    private fun bindRename(editor: Rename) {
        val view = sheet(Kind.RENAME, "Rename device", fieldLabel = "Device name")
        val field = checkNotNull(view.field)
        val editable = !editor.submitting && !editor.unknown
        val name = normalizedDeviceName(editor.draft)
        val validation = deviceNameError(name)
        view.setRenameEditable(editable)
        ui.bindField(field, editor.draft) { draft ->
            if (sheet === view && current() && renameEditor === editor && editable) {
                pendingRenameWindow = null
                view.releaseRenameRestore()
                renameEditor = editor.copy(draft = draft, error = null)
                render()
            }
        }
        field.setError(editor.error ?: validation)
        view.labels(null)
        view.actions(if (editor.unknown) "Close" else "Cancel", !editor.submitting,
            if (editor.submitting) "Saving…" else "Save",
            editable && idle() && refreshError == null && validation == null && name != editor.target.name &&
                accountOwner.requestResponsesReady(identity, dashboardUi, snapshot)) {
            saveRename(editor)
        }
        pendingRenameWindow?.let(view::restoreRenameWindow)
    }

    private fun saveRename(editor: Rename) {
        if (renameEditor !== editor || editor.unknown || editor.submitting) return
        if (!current() || refreshError != null || !accountOwner.requestResponsesReady(identity, dashboardUi, snapshot)) {
            renameEditor = editor.copy(error = "Devices are updating. Try again after they refresh.")
            return
        }
        val receipt = CompletableDeferred<DeviceRenameOutcome>()
        val admitted = accountOwner.submitDashboard(identity, dashboardUi, DashboardRequest.Mutation) {
            receipt.complete(renameLinkedDevice(editor.target, editor.draft,
                readInventory = { JSONObject(RustBridge.nativeSnapshot()) },
                requestForAccount = { request, account ->
                    RustBridge.nativeRequestForAccount(PROVIDER_APP_ID, request, account)
                }))
            null
        }
        if (!admitted) {
            renameEditor = editor.copy(error = "The account is busy. Try again after Devices refresh.")
            return
        }
        val submitting = editor.copy(submitting = true, error = null)
        renameEditor = submitting
        jobs.launch {
            val result = receipt.await()
            if (!current() || renameEditor !== submitting) return@launch
            renameEditor = when (result) {
                DeviceRenameOutcome.Applied -> null
                is DeviceRenameOutcome.Rejected -> editor.copy(error = result.message)
                DeviceRenameOutcome.Unknown -> editor.copy(error = RENAME_UNKNOWN, unknown = true)
            }
            render()
        }
    }

    private fun bindConnection(confirmation: ConnectionRemoveConfirmationState) {
        val target = confirmation.target
        val cancelling = target.outgoingRequestId != null
        val latest = snapshot?.value?.connectionRemoveTarget(target.publicKey, target.outgoingRequestId)
        val validation = connections.validationError(confirmation, latest)
        val view = sheet(Kind.CONNECTION, if (cancelling) "Cancel connection request?" else "Remove connection?",
            "Account ID\n" + target.publicKey, if (cancelling)
                "Cancelling removes this pending request. Reconnecting may require the other account to be online."
            else "This removes the connection and closes its active sessions. Reconnecting may require the other account to be online.")
        view.labels((latest?.displayName ?: target.displayName).takeUnless {
            it == target.publicKey || it == softKey(target.publicKey)
        }, confirmation.error, validation)
        val label = when {
            cancelling && confirmation.submitting -> "Cancelling…"
            cancelling -> "Cancel request"
            confirmation.submitting -> "Removing…"
            else -> "Remove connection"
        }
        view.actions(if (cancelling) "Keep request" else "Cancel", !confirmation.submitting, label,
            idle() && !confirmation.submitting && validation == null, destructive = true) {
            val owned = accountOwner.snapshot()
            connections.confirm(confirmation, owned.identity?.publicId, owned.accountGeneration, dashboardUi,
                snapshot?.value?.connectionRemoveTarget(target.publicKey, target.outgoingRequestId), idle(owned)) { key ->
                mutate("disconnect", "public_key", key)
            }
        }
    }

    private fun bindDevice(confirmation: DeviceRevokeConfirmationState) {
        val target = confirmation.target
        val latest = snapshot?.value?.deviceRevokeTarget(target.id)
        val validation = devices.validationError(confirmation, latest)
        val view = sheet(Kind.DEVICE, "Remove device?", "Device ID\n" + target.id,
            "This device will lose access to the account and its active sessions will close. It must be paired again to regain access.")
        view.labels(latest?.name ?: target.name, confirmation.error, validation)
        view.actions("Cancel", !confirmation.submitting, if (confirmation.submitting) "Removing…" else "Remove device",
            idle() && !confirmation.submitting && validation == null, destructive = true) {
            val owned = accountOwner.snapshot()
            devices.confirm(confirmation, owned.identity?.publicId, owned.accountGeneration, dashboardUi,
                snapshot?.value?.deviceRevokeTarget(target.id), idle(owned)) { id ->
                mutate("revoke_device", "device_id", id)
            }
        }
    }

    private fun bindGroup(confirmation: GroupDeleteConfirmationState) {
        val id = confirmation.groupId
        val latest = snapshot?.value
        val group = latest?.groupDeleteTarget(id)
        val validation = groups.validationError(confirmation, group, latest?.optString("local_public_key").orEmpty())
        val view = sheet(Kind.GROUP, "Delete group?", "Group ID\n$id",
            "Group membership and group-based access grants will be removed. Active group sessions will close.")
        view.labels(group?.name ?: confirmation.groupName, confirmation.error, validation)
        view.actions("Cancel", !confirmation.submitting, if (confirmation.submitting) "Deleting…" else "Delete group",
            idle() && !confirmation.submitting && validation == null) {
            val owned = accountOwner.snapshot()
            val data = snapshot?.value
            groups.confirm(confirmation, owned.identity?.publicId, owned.accountGeneration, dashboardUi,
                data?.groupDeleteTarget(id), data?.optString("local_public_key").orEmpty(), idle(owned)) { groupId ->
                mutate("delete_group", "group_id", groupId)
            }
        }
    }

    private fun bindReviewLoad(target: AppRemoveTarget) {
        val view = sheet(Kind.APP_LOAD, "Check integration")
        view.labels(target.displayName.ifBlank { target.id }, loadError)
        val visibility = if (loadError == null) View.VISIBLE else View.GONE
        view.checking?.visibility = visibility
        view.progress?.let {
            it.visibility = visibility
            ReverbOnboardingScreenLayout.bindLoading(it, ui.environment)
        }
        view.actions(if (loadError == null) "Cancel" else "Close", true)
    }

    private fun bindApp(confirmation: AppRemoveConfirmationState) {
        val target = confirmation.target
        val request = accountOwner.snapshot().dashboard
        val review = reviewed
        val validation = apps.validationError(confirmation, snapshot?.value?.appRemoveTarget(target.id))
            ?: builtInIntegration(target.id)?.let { "Manage this built-in service from Files or Network." }
            ?: if (!confirmation.submitting && !request.cleanupPending &&
                (review?.appId != target.id || review.accountId != identity.publicId || review.accountGeneration != accountGeneration)) {
                "This review is no longer current. Close this dialog and review the integration again."
            } else null
        val view = sheet(Kind.APP, "Remove saved integration data?", "App ID\n" + target.id,
            "Centeral will first stop this app's managed folder jobs. Its saved folder configuration, registration, shared data stored by Centeral, access grants, and provider-owned tunnels will then be removed. Active sessions will close. Files in your chosen folders and Android folder permissions are kept. This does not revoke the app's Android permission to use Centeral. An app with the required local access can register again.")
        view.labels(target.displayName, confirmation.error, request.error, validation)
        if (confirmation.submitting && request.cleanupPending) {
            view.actions("Close dialog", true, if (request.cleanupRunning) "Finishing cleanup..." else "Retry cleanup",
                request.canRetryCleanup) {
                if (apps.snapshot() === confirmation && accountOwner.snapshot().dashboard === request && request.canRetryCleanup) {
                    accountOwner.retryDashboardCleanup(identity, accountGeneration)
                }
            }
        } else {
            view.actions("Cancel", !confirmation.submitting, if (confirmation.submitting) "Removing…" else "Remove saved data",
                idle() && !confirmation.submitting && validation == null, destructive = true) {
                val owned = accountOwner.snapshot()
                apps.confirm(confirmation, owned.identity?.publicId, owned.accountGeneration, dashboardUi,
                    snapshot?.value?.appRemoveTarget(target.id), idle(owned)) { id ->
                    val bound = reviewed
                    bound != null && bound === review && bound.appId == id &&
                        removal.submit(accountOwner, identity, accountGeneration, dashboardUi, bound).also { admitted ->
                            if (admitted) reviewed = null
                        }
                }
            }
        }
    }

    private fun recoveryCurrent() = current() && recoveryDisclosure == recoveryOwner &&
        recovery.state.value.owner == recoveryDisclosure

    private fun recoveryIdle(): Boolean {
        val state = recovery.state.value
        return recoveryCurrent() && idle() && !state.scanning && state.active == null
    }

    private fun bindCleanup() {
        val state = recovery.state.value
        val request = accountOwner.snapshot().dashboard
        val view = sheet(Kind.CLEANUP, "Integration cleanup", explanation =
            "These are saved removal requests. Checking them does not remove an integration again.")
        view.labels(when {
            state.scanning -> "Checking unfinished integration removals"
            state.active != null -> "Checking saved removal"
            else -> "Integration cleanup needs attention"
        }, state.error, request.error.takeIf { request.cleanupPending }, recoveryAdmissionError)
        view.dismissError?.visibility = if (recoveryAdmissionError == null) View.GONE else View.VISIBLE
        val rows = checkNotNull(view.rows)
        if (view.recoveryButtons.keys.toList() != state.rows) {
            for (index in 0 until rows.childCount) ui.release(rows.getChildAt(index))
            rows.removeAllViews()
            view.recoveryButtons.clear()
            for (row in state.rows) {
                val retry = ui.button("Retry cleanup", tier = CenteralButtonTier.TEXT) { }
                view.recoveryButtons[row] = retry
                rows.addView(ui.column(ui.text(row.displayName.ifBlank { row.appId }), ui.text(row.appId), retry))
            }
        }
        view.recoveryButtons.forEach { (row, retry) ->
            ui.bindButton(retry, "Retry cleanup", recoveryIdle()) {
                if (sheet === view && recoveryIdle() && recovery.state.value.rows.any { it === row }) {
                    recoveryAdmissionError = if (recovery.recover(dashboardUi, row)) null else
                        "Cleanup was not started. Finish any current account change, then retry."
                    render()
                }
            }
        }
        if (state.active != null && request.cleanupPending) {
            view.actions("Close", true, if (request.cleanupRunning) "Finishing cleanup..." else "Retry cleanup",
                request.canRetryCleanup) {
                if (recoveryCurrent() && recovery.state.value.active === state.active &&
                    accountOwner.snapshot().dashboard === request && request.canRetryCleanup) {
                    accountOwner.retryDashboardCleanup(identity, accountGeneration)
                }
            }
        } else {
            view.actions("Close", true, "Check again", recoveryIdle()) {
                if (recoveryIdle()) {
                    recoveryAdmissionError = null
                    recovery.refresh()
                }
            }
        }
    }

    override fun close() {
        if (closed) return
        closed = true
        decor.removeCallbacks(pendingRender)
        reviewGate.invalidate()
        jobs.cancel()
        palette.close()
        connections.invalidate()
        devices.invalidate()
        groups.invalidate()
        apps.invalidate()
        retireSheet()
        pendingRenameWindow = null
        renameEditor = null
        reviewed = null
        load = null
        connectDraft = ""
        kind = null
    }

    private companion object {
        const val SAVED = "main.root.dashboard.dialogs"
        const val RENAME_UNKNOWN =
            "Could not confirm the rename. Close this dialog and check the current device name before trying again."
    }
}
