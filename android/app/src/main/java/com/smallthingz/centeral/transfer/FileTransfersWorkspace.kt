package com.smallthingz.centeral.transfer

import android.content.Context
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.View
import android.widget.FrameLayout
import android.widget.LinearLayout
import androidx.activity.ComponentActivity
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.repeatOnLifecycle
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.managedsync.ManagedFoldersOwner
import com.smallthingz.centeral.managedsync.NativeManagedFoldersWorkspace
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import com.smallthingz.centeral.sharedfolders.SharedFoldersColdRecovery
import com.smallthingz.centeral.sharedfolders.SharedFoldersColdRecoveryNotice
import com.smallthingz.centeral.sharedfolders.SharedFoldersController
import com.smallthingz.centeral.sharedfolders.SharedFoldersHostBinding
import com.smallthingz.centeral.sharedfolders.SharedFoldersIntent
import com.smallthingz.centeral.sharedfolders.SharedFoldersPresentation
import com.smallthingz.centeral.sharedfolders.SharedFoldersWorkspaceView
import com.smallthingz.centeral.sharedfolders.observeSharedFoldersRoute
import com.smallthingz.centeral.sharedfolders.sharedFoldersRoute
import com.smallthingz.centeralsync.EmbeddedFilesController
import java.util.concurrent.CompletableFuture
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import org.json.JSONObject
import smallthingz.ui.components.ChoiceArrangement
import smallthingz.ui.components.NativeChoice
import smallthingz.ui.components.NativeChoiceSemantics
import smallthingz.ui.components.NativeSegmentedChoice

/** Activity-owned presentation token. Only completed real key dispatch can retarget a pending move. */
internal class FilesTabInputEpoch {
    var current: Any = Any()
        private set
    private var keyDispatchDepth = 0
    private class Observer(val complete: () -> Unit, val cancel: () -> Unit)
    private val observers = linkedSetOf<Observer>()
    fun observe(complete: () -> Unit, cancel: () -> Unit): AutoCloseable {
        val observer = Observer(complete, cancel)
        observers += observer
        return AutoCloseable { observers -= observer }
    }
    fun advance() {
        current = Any()
        // Pointer/other interaction cannot renew a keyboard focus intention.
        if (keyDispatchDepth == 0) observers.toList().forEach { it.cancel() }
    }
    fun cancel() {
        current = Any()
        observers.toList().forEach { it.cancel() }
    }
    fun dispatchKey(dispatch: () -> Boolean): Boolean {
        keyDispatchDepth++
        advance()
        var completed = false
        try { return dispatch().also { completed = true } }
        finally {
            keyDispatchDepth--
            if (!completed) cancel()
            else if (keyDispatchDepth == 0) observers.toList().forEach { it.complete() }
        }
    }
}
internal enum class FilesPane(val wire: String) { FolderSync("sync"), SendFiles("send"), AppFolders("apps"), SharedFolders("shared") }

internal data class DeviceSendSelection(val owner: TransferOwner, val recipient: TransferRecipient, val deviceName: String) {
    init { require(owner.accountId == recipient.accountId && owner.accountGeneration >= 0 && owner.providerGeneration.isNotBlank()) }
    fun toJson(): JSONObject = JSONObject().put("account", owner.accountId).put("generation", owner.accountGeneration)
        .put("provider", owner.providerGeneration).put("device", recipient.deviceId).put("name", deviceName)
    companion object {
        fun fromJson(value: JSONObject): DeviceSendSelection {
            val owner = TransferOwner(value.transferString("account"), value.transferLong("generation"), value.transferString("provider"))
            return DeviceSendSelection(owner, TransferRecipient(owner.accountId, value.transferString("device")), value.getString("name"))
        }
    }
}

/** A device name is presentation only; navigation pins the full current account/Provider owner. */
internal fun ownDeviceSendSelection(snapshot: JSONObject, owner: TransferOwner?, account: String,
    generation: Long, deviceId: String): DeviceSendSelection? {
    if (owner == null || owner.accountId != account || owner.accountGeneration != generation ||
        snapshot.opt("local_public_key") != account) return null
    val devices = snapshot.optJSONArray("devices") ?: return null
    val rows = (0 until devices.length()).map { devices.optJSONObject(it) ?: return null }
    val device = rows.singleOrNull { it.opt("id") == deviceId } ?: return null
    if (device.opt("current") != false || device.opt("revoked") != false) return null
    return runCatching { DeviceSendSelection(owner, TransferRecipient(account, deviceId),
        device.optString("name").trim().takeUnless { it.isEmpty() || it == "null" } ?: "Unnamed device") }.getOrNull()
}

internal fun deviceSendRecipients(selection: DeviceSendSelection?, owner: TransferOwner?,
    recipients: List<TransferRecipient>, selectionCurrent: Boolean): List<TransferRecipient> {
    if (!selectionCurrent) return emptyList()
    if (selection == null) return recipients
    if (selection.owner != owner) return emptyList()
    return recipients.singleOrNull { it == selection.recipient }?.let(::listOf).orEmpty()
}


/** Supplied from the currently displayed dashboard. Call bind even when Files is hidden. */
internal data class FilesWorkspaceBinding(
    val visible: Boolean,
    val accountId: String?,
    val accountGeneration: Long,
    val enabled: Boolean = true,
    val accountName: (String) -> String = { it },
    val deviceName: (TransferRecipient) -> String = { it.deviceId },
    val appName: (String) -> String = { it },
    val onOpenDevices: () -> Unit = {},
    val onOpenPeople: () -> Unit = {},
    val requestedPane: FilesPane? = null,
    val onPaneOpened: () -> Unit = {},
    val requestedRecipient: DeviceSendSelection? = null,
    val isRecipientSelectionCurrent: (DeviceSendSelection?) -> Boolean = { it == null },
    val onClearRecipientSelection: () -> Unit = {},
    val incomingReview: IncomingFileReview? = null,
    val incomingReviewCurrent: (IncomingFileReview) -> Boolean = { false },
    val onIncomingReviewFinished: (IncomingFileReview) -> Unit = {},
    val managedOwner: ManagedFoldersOwner? = null,
    val managedAppFilter: String? = null,
    val managedOwnerError: String? = null,
    val onClearManagedAppFilter: () -> Unit = {},
    val onRefreshManagedOwner: () -> Unit = {},
    val isDisplayedRecipient: (DeviceSendSelection) -> Boolean = { false },
)

/**
 * Tabs and their children stay mounted. Switching between standalone Files screens and embedded
 * Sync therefore keeps the *same* tab View focused. There is no deferred focus request that can
 * steal focus after a later key, pointer interaction, route change, or owner replacement.
 */
internal class FileTransfersWorkspace(
    private val activity: ComponentActivity,
    private val ui: CenteralNativeUi,
    private val embeddedView: View,
    private val bindEmbedded: (Boolean, String?, Long, Boolean) -> Unit,
    private val sharedFileActivity: SharedFileActivity,
    private val sharedFoldersController: SharedFoldersPresentation,
    private val inputEpoch: FilesTabInputEpoch,
    savedState: Bundle?,
    private val toolbarActions: View? = null,
) : AutoCloseable {
    constructor(
        activity: ComponentActivity, ui: CenteralNativeUi, embedded: EmbeddedFilesController,
        sharedFileActivity: SharedFileActivity, sharedFoldersController: SharedFoldersController,
        inputEpoch: FilesTabInputEpoch, savedState: Bundle?,
    ) : this(activity, ui, embedded.view, embedded::bind, sharedFileActivity, sharedFoldersController, inputEpoch, savedState,
        embedded.takeToolbarActions())

    private val app = activity.application as CenteralApplication
    private val runtime = FileTransferRuntime.get(app)
    private val main = Handler(Looper.getMainLooper())
    private val restored = savedState?.getBundle(STATE_KEY)
    private var pane = FilesPane.FolderSync
    private var restoredPane = restored?.getString("pane")?.let { wire -> FilesPane.entries.find { it.wire == wire } }
    private val restoredAccount = restored?.getString("account")
    private val restoredGeneration = restored?.getLong("generation")
    private var binding = FilesWorkspaceBinding(false, null, 0)
    private var bound = false
    private var closed = false
    private var routeLifetime = Any()
    private var visibleLease: AutoCloseable? = null
    private var sourceValidator: AutoCloseable? = null
    private var lookup: TransferRecipientRefresh? = null
    private var lookupOwner: TransferOwner? = null
    private var lookupRevision: Long? = null
    private var confirmedRevision: Long? = null
    private var recipients = emptyList<TransferRecipient>()
    private var loading = false
    private var lookupError: String? = null
    private var localError: String? = null
    private var retainedBinding: SharedFoldersHostBinding? = null
    private var requestedHandled: FilesPane? = null
    private var finishingReview: IncomingFileReview? = null

    private val tabs = NativeSegmentedChoice(ui.context, ui.environment.palette.pageControls,
        gapDp = 8f, arrangement = ChoiceArrangement.Wrap, semantics = NativeChoiceSemantics.TAB,
        activateOnFocusNavigation = false)
    private val hostNotice = ui.text("", tone = CenteralTextTone.ERROR)
    private val toolbar = FilesToolbar(tabs, toolbarActions)
    private val header = ui.column(hostNotice, toolbar)
    private val headerScroll = ui.scroll(header, restored?.getInt("headerScroll") ?: 0)
    private val stages = FrameLayout(ui.context)
    val view: View = ui.column(gapDp = 0).apply {
        visibility = View.GONE
        // Cold-recovery evidence and large system fonts can make the header taller than the
        // available window. Keep both the header and active workspace independently reachable.
        val headerFrame = BoundedFilesHeader(context).apply { addView(headerScroll) }
        addView(headerFrame, LinearLayout.LayoutParams(-1, -2))
        addView(stages, LinearLayout.LayoutParams(-1, 0, 1f))
    }
    private val selectedLabel = ui.text("")
    private val selectedDetails = ui.column(gapDp = 0).apply { visibility = View.GONE }
    private var detailsSelection: DeviceSendSelection? = null
    private val clearSelection = ui.button("Show all connected devices") { binding.onClearRecipientSelection() }
    private val sendError = ui.text("", tone = CenteralTextTone.ERROR)
    private val dismissError = ui.button("Dismiss") {
        if (localError != null) localError = null else lookupError = null
        render()
    }
    private val runtimeError = ui.text("", tone = CenteralTextTone.ERROR)
    private val selectedGroup = ui.column(selectedLabel, selectedDetails, clearSelection)
    private val managedFilterLabel = ui.text("")
    private val clearFilter = ui.button("All app folders") { binding.onClearManagedAppFilter() }
    private val manageError = ui.text("", tone = CenteralTextTone.ERROR)
    private val refreshOwner = ui.button("Refresh account status") { binding.onRefreshManagedOwner() }
    private val managedHeader = ui.column(managedFilterLabel, clearFilter, manageError, refreshOwner)

    private fun selectedOwner(snapshot: TransferRuntimeSnapshot = runtime.snapshot()): TransferOwner? {
        val transfer = snapshot.transfer ?: return null
        return transfer.owner?.takeIf {
            binding.visible && it.accountId == binding.accountId && it.accountGeneration == binding.accountGeneration &&
                !snapshot.attaching && !snapshot.retiring && !transfer.retiring
        }
    }

    private fun syncLookup(snapshot: TransferRuntimeSnapshot) {
        val selected = selectedOwner(snapshot)
        if (selected != lookupOwner) {
            clearLookup()
            lookupOwner = selected
            if (selected != null) {
                var readRevision: Long? = null
                lookup = TransferRecipientRefresh(
                    isCurrent = { !closed && selectedOwner() == selected },
                    fetch = { active ->
                        readRevision = runtime.snapshot().transfer?.recipientRevision
                        runtime.connectedRecipients(selected, active)
                    },
                    post = { action -> main.post { action() } },
                    loading = {
                        loading = it
                        if (it) confirmedRevision = null
                        invalidate()
                    },
                    result = { found, failure ->
                        val now = runtime.snapshot()
                        if (selectedOwner(now) == selected && now.transfer?.recipientRevision == readRevision) {
                            if (failure == null) {
                                recipients = found.orEmpty()
                                confirmedRevision = readRevision
                                lookupError = null
                            } else lookupError = failure.cause?.message ?: failure.message ?: "Could not load connected devices."
                            invalidate()
                        }
                    },
                )
            }
        }
        val revision = snapshot.transfer?.recipientRevision
        if (selected != null && lookupRevision != revision) {
            lookupRevision = revision
            lookup?.refresh()
        }
    }

    private fun clearLookup() {
        lookup?.close()
        lookup = null
        lookupOwner = null
        lookupRevision = null
        confirmedRevision = null
        recipients = emptyList()
        lookupError = null
        loading = false
    }

    fun bind(next: FilesWorkspaceBinding) {
        if (closed) return
        val replaced = bound && (binding.accountId != next.accountId || binding.accountGeneration != next.accountGeneration)
        if (replaced || binding.visible && !next.visible) {
            routeLifetime = Any()
            sourceValidator?.close()
            sourceValidator = null
            clearLookup()
            localError = null
            finishingReview = null
            requestedHandled = null
            inputEpoch.cancel()
            if (replaced) pane = FilesPane.FolderSync
        }
        if (next.accountId != null && restoredPane != null) {
            if (restoredAccount == next.accountId && restoredGeneration == next.accountGeneration)
                pane = checkNotNull(restoredPane)
            restoredPane = null
        }
        binding = next
        bound = true
        val showing = next.visible && next.accountId != null
        if (showing && visibleLease == null) visibleLease = sharedFoldersController.attachVisible()
        if (!showing) { visibleLease?.close(); visibleLease = null }
        if (showing && sourceValidator == null) sourceValidator =
            sharedFileActivity.registerSourceRouteValidator { selection ->
                binding.visible && selectedOwner() == selection.owner && binding.isRecipientSelectionCurrent(selection)
            }
        if (next.requestedPane == null) requestedHandled = null
        if (finishingReview != next.incomingReview) finishingReview = null
        render()
    }

    private fun invalidate() {
        if (!closed && bound && binding.visible && !renderQueued) {
            renderQueued = true
            main.post(repaintQueued)
        }
    }
    private var renderQueued = false
    private val repaintQueued = Runnable { renderQueued = false; if (!closed && bound) render() }

    private fun select(next: FilesPane): Boolean {
        if (closed || !binding.visible || !view.isShown) return false
        if (next == FilesPane.SharedFolders && route() == null) return false
        pane = next
        render()
        return true
    }

    private fun route() = sharedFoldersRoute(
        sharedFoldersController.binding.value, retainedBinding)

    private fun chooseSource(expected: TransferOwner?, recipient: TransferRecipient) {
        val selection = binding.requestedRecipient
        val choices = deviceSendRecipients(selection, selectedOwner(), recipients,
            binding.isRecipientSelectionCurrent(selection))
        if (pane != FilesPane.SendFiles || expected == null || selectedOwner() != expected || recipient !in choices) {
            localError = "The selected device or account changed. Refresh devices before choosing a file."
        } else runCatching { sharedFileActivity.chooseSource(expected, recipient, selection) }.onFailure {
            localError = "Finish the current file selection before opening another picker."
        }
        invalidate()
    }

    private fun withSession(expected: TransferOwner?, id: String, action: (TransferOwner, String) -> CompletableFuture<Unit>) {
        if (expected == null || expected != selectedOwner() || pane != FilesPane.SendFiles) return
        val lifetime = routeLifetime
        action(expected, id).whenComplete { _, failure -> main.post {
            if (!closed && lifetime === routeLifetime && selectedOwner() == expected && failure != null) {
                localError = failure.cause?.message ?: failure.message ?: "File transfer did not finish."
                invalidate()
            }
        } }
    }

    private val panel = FileTransfersPanelController(ui, restored?.getBundle("sendPanel"))
    private val sendScroll = ui.scroll(ui.column(sendError, dismissError, runtimeError, selectedGroup, panel.view),
        restored?.getInt("sendScroll") ?: 0)
    private val managed = NativeManagedFoldersWorkspace(ui, app.managedFoldersUi, restored?.getBundle("managed"))
    private val apps = ui.column().apply {
        addView(BoundedFilesHeader(context).apply { addView(ui.scroll(managedHeader)) }, LinearLayout.LayoutParams(-1, -2))
        addView(managed.view, LinearLayout.LayoutParams(-1, 0, 1f))
    }
    private var lastManagedBinding: FilesWorkspaceBinding? = null
    private var shared: SharedFoldersWorkspaceView? = null
    private var sharedOwner: SharedFoldersHostBinding? = null
    private var sharedSaved = restored?.getBundle("shared")
    private var coldKey: SharedFoldersColdRecovery? = null
    private var coldNotice: SharedFoldersColdRecoveryNotice? = null
    private val subscriptions = mutableListOf<AutoCloseable>()
    private val modelUpdates: Job

    init {
        stages.addView(embeddedView)
        stages.addView(sendScroll)
        stages.addView(apps)
        managed.setVisible(false)
        tabs.onSelectionRequest = { id -> FilesPane.entries.find { it.wire == id }?.let(::select) == true }
        subscriptions += ui.observePalette { tabs.applyPalette(ui.environment.palette.pageControls) }
        subscriptions += observeSharedFoldersRoute(sharedFoldersController) { latest ->
            retainedBinding = latest?.binding
            invalidate()
        }
        subscriptions += sharedFoldersController.notice.observe(::invalidate)
        subscriptions += sharedFoldersController.coldRecovery.observe(::invalidate)
        subscriptions += runtime.subscribe { invalidate() }
        subscriptions += sharedFileActivity.observePresentation(::invalidate)
        modelUpdates = ui.scope.launch {
            activity.repeatOnLifecycle(Lifecycle.State.STARTED) {
                app.managedFoldersUi.state.map { it.owner to it.error }.distinctUntilChanged().collect {
                    if (binding.visible && pane == FilesPane.AppFolders) invalidate()
                }
            }
        }
    }

    private fun render() {
        if (closed || !bound) return
        val state = binding
        val visible = state.visible && state.accountId != null
        val route = route()
        val request = state.requestedPane.takeIf { visible && requestedHandled != it }
        if (request != null) { requestedHandled = request; pane = request }
        if (pane == FilesPane.SharedFolders && route == null && visible) pane = FilesPane.FolderSync
        if (!visible || pane != FilesPane.SendFiles) bindSelectedDetails(null)
        view.show(visible)
        bindEmbedded(visible && pane == FilesPane.FolderSync, state.accountId, state.accountGeneration, state.enabled)
        sendScroll.show(visible && pane == FilesPane.SendFiles)
        val showApps = visible && pane == FilesPane.AppFolders
        apps.show(showApps)
        if (!showApps) managed.setVisible(false)
        val managedOwner = state.managedOwner?.takeIf {
            it.account == state.accountId && it.accountGeneration == state.accountGeneration
        }
        if (state !== lastManagedBinding) {
            lastManagedBinding = state
            managed.bind(managedOwner, state.managedAppFilter, state.appName, state.accountId, state.accountGeneration)
        }
        if (showApps) managed.setVisible(true)
        val showShared = visible && pane == FilesPane.SharedFolders && route != null
        if (shared != null && (route == null || sharedOwner !== route.binding)) {
            val previous = checkNotNull(shared)
            stages.removeView(previous)
            previous.close()
            shared = null
            sharedOwner = null
            sharedSaved = null
        }
        shared?.show(showShared)
        if (showShared && route != null) {
            val dispatch: (SharedFoldersIntent) -> Unit = { intent ->
                if (binding.visible && pane == FilesPane.SharedFolders) {
                    route.dispatch(intent, sharedFoldersController.binding.value)
                }
            }
            val existing = shared
            if (existing == null) {
                sharedOwner = route.binding
                shared = SharedFoldersWorkspaceView(ui, route.ui, inputEpoch, dispatch, sharedSaved).also { stages.addView(it) }
                sharedSaved = null
            } else existing.bind(route.ui, dispatch)
        }
        bindCold(if (visible) sharedFoldersController.coldRecovery.value else null,
            pane == FilesPane.SharedFolders || pane == FilesPane.AppFolders)
        if (!visible) return
        tabs.bind(if (route == null) ordinaryTabs else allTabs, pane.wire)
        val notice = sharedFoldersController.notice.value
        hostNotice.show(notice != null)
        hostNotice.setText(notice.orEmpty())
        val live = runtime.snapshot()
        syncLookup(live)
        if (showApps) {
            val appId = state.managedAppFilter
            managedFilterLabel.show(appId != null)
            managedFilterLabel.setText(appId?.let(state.appName).orEmpty())
            clearFilter.show(appId != null)
            manageError.show(state.managedOwnerError != null)
            manageError.setText(state.managedOwnerError.orEmpty())
            val managedState = app.managedFoldersUi.state.value
            refreshOwner.show(managedOwner == null || state.managedOwnerError != null ||
                managedState.owner == managedOwner && managedState.error != null)
            ui.bindButton(refreshOwner, "Refresh account status", state.enabled, state.onRefreshManagedOwner)
        }
        if (pane == FilesPane.SendFiles) bindPanel(live)
        val review = state.incomingReview
        if (pane != FilesPane.SendFiles && review != null && finishingReview != review) {
            finishingReview = review
            state.onIncomingReviewFinished(review)
        }
        if (request != null && binding === state) state.onPaneOpened()
    }

    private fun bindCold(recovery: SharedFoldersColdRecovery?, prominent: Boolean) {
        if (recovery === coldKey) {
            coldNotice?.setProminent(prominent)
            return
        }
        coldNotice?.view?.let { header.removeView(it); ui.release(it) }
        coldKey = recovery
        coldNotice = recovery?.let { SharedFoldersColdRecoveryNotice(ui, it, prominent, inputEpoch) }
        coldNotice?.view?.let { header.addView(it) }
    }

    // A physical button belongs to one unavailable selection occurrence, never to its replacement.
    private fun bindSelectedDetails(next: DeviceSendSelection?) {
        if (detailsSelection === next) return
        detailsSelection = null
        selectedDetails.getChildAt(0)?.let { old ->
            selectedDetails.removeView(old)
            ui.release(old)
        }
        selectedDetails.show(next != null)
        if (next == null) return

        val button = ui.button("Identity details", tier = CenteralButtonTier.TEXT) {}
        val account = ui.selectableText("Account: ${next.recipient.accountId}").apply { show(false) }
        val device = ui.selectableText("Device: ${next.recipient.deviceId}").apply { show(false) }
        val content = ui.column(ui.row(button), account, device)
        var expanded = false
        fun toggle() {
            val state = binding
            if (closed || !state.visible || pane != FilesPane.SendFiles || detailsSelection !== next ||
                state.requestedRecipient !== next || !button.isShown || !button.isAttachedToWindow ||
                !button.hasWindowFocus() || state.accountId != next.owner.accountId ||
                state.accountGeneration != next.owner.accountGeneration) return
            // Only a current connected choice replaces this read-only disclosure.
            val current = state.isRecipientSelectionCurrent(next)
            val owner = selectedOwner()
            val peers = if (lookupOwner == owner) recipients else emptyList()
            if (deviceSendRecipients(next, owner, peers, current).isNotEmpty()) return
            if (!state.isDisplayedRecipient(next) || state !== binding || closed || pane != FilesPane.SendFiles ||
                detailsSelection !== next || content.parent !== selectedDetails) return
            expanded = !expanded
            ui.bindButton(button, if (expanded) "Hide identity" else "Identity details", onClick = ::toggle)
            account.show(expanded)
            device.show(expanded)
        }
        ui.bindButton(button, "Identity details", onClick = ::toggle)
        detailsSelection = next
        selectedDetails.addView(content)
    }

    private fun bindPanel(live: TransferRuntimeSnapshot) {
        val state = binding
        val owner = selectedOwner(live)
        val actual = live.transfer
        // A retirement snapshot from another generation must never appear in the next account.
        val snapshot = actual?.takeIf {
            it.owner == null || it.owner.accountId == state.accountId && it.owner.accountGeneration == state.accountGeneration
        } ?: TransferSnapshot(null, emptyList(), live.error, live.retiring)
        val selection = state.requestedRecipient
        val choices = deviceSendRecipients(selection, owner, recipients, state.isRecipientSelectionCurrent(selection))
        val error = localError ?: lookupError
        sendError.show(error != null)
        sendError.setText(error.orEmpty())
        dismissError.show(error != null)
        runtimeError.show(live.error != null)
        runtimeError.setText(live.error.orEmpty())
        val displaySelection = selection?.takeIf {
            it.owner.accountId == state.accountId && it.owner.accountGeneration == state.accountGeneration
        }
        selectedGroup.show(displaySelection != null)
        if (displaySelection != null) {
            selectedLabel.setText("Selected device: ${displaySelection.deviceName}")
        }
        bindSelectedDetails(displaySelection?.takeIf {
            choices.isEmpty() && state.isDisplayedRecipient(it)
        })
        fun label(peer: TransferRecipient) = TransferRecipientLabel(peer, state.accountName(peer.accountId), state.deviceName(peer))
        val receiptPeers = recipients.takeIf { owner != null && lookupOwner == owner && confirmedRevision == snapshot.recipientRevision }
        panel.render(
            snapshot = snapshot,
            recipients = choices.map(::label),
            receiptPeers = receiptPeers?.map(::label),
            explicitRecipientSelection = selection != null,
            restoredComposerReady = error == null && live.error == null && !sharedFileActivity.inbox.snapshot(sharedFileActivity.owner).busy,
            loadingRecipients = loading,
            emptyRecipientsMessage = if (selection == null) "Connect a device or person to send a file."
                else "The selected device is unavailable in the current list. Refresh devices or explicitly choose another recipient.",
            submittedTransfer = sharedFileActivity.submittedTransfer,
            requestedSubmittedTransfer = sharedFileActivity.requestedSubmittedTransfer,
            onSubmittedTransferShown = { if (binding.visible && pane == FilesPane.SendFiles && selectedOwner() == it.owner)
                sharedFileActivity.observeSubmittedTransferRow(it) },
            incomingReview = state.incomingReview,
            incomingReviewCurrent = { binding.visible && pane == FilesPane.SendFiles && binding.incomingReviewCurrent(it) },
            onIncomingReviewFinished = { binding.onIncomingReviewFinished(it) },
            onRefreshRecipients = { lookup?.refresh() },
            onOpenDevices = state.onOpenDevices,
            onOpenPeople = state.onOpenPeople,
            onSelectFile = { chooseSource(owner, it) },
            onChooseDestination = { session ->
                if (pane == FilesPane.SendFiles && owner != null && selectedOwner() == owner) {
                    runCatching { sharedFileActivity.chooseDestination(owner, session) }.onFailure {
                        localError = "Finish the current file selection before choosing a destination."
                        invalidate()
                    }
                }
            },
            onAcceptSavedDestination = { withSession(owner, it, runtime::acceptSavedDestination) },
            onDecline = { withSession(owner, it, runtime::decline) },
            onCancel = { withSession(owner, it, runtime::cancel) },
            onResume = { withSession(owner, it, runtime::resume) },
            onResolve = { withSession(owner, it, runtime::reconcile) },
            onCloseSession = { withSession(owner, it, runtime::retrySessionClose) },
        )
    }

    fun onBack(): Boolean = if (!binding.visible || closed) false else when (pane) {
        FilesPane.AppFolders -> managed.back()
        FilesPane.SharedFolders -> shared?.onBack() == true
        else -> false
    }

    fun save(outState: Bundle) {
        outState.putBundle(STATE_KEY, Bundle().apply {
            putString("pane", (restoredPane ?: pane).wire)
            putString("account", if (restoredPane != null) restoredAccount else binding.accountId)
            putLong("generation", if (restoredPane != null) restoredGeneration ?: 0 else binding.accountGeneration)
            putInt("headerScroll", headerScroll.saveScrollPosition())
            putInt("sendScroll", sendScroll.saveScrollPosition())
            putBundle("sendPanel", panel.save())
            putBundle("managed", managed.save())
            putBundle("shared", shared?.save() ?: sharedSaved)
        })
    }

    override fun close() {
        if (closed) return
        closed = true
        bindSelectedDetails(null)
        main.removeCallbacks(repaintQueued)
        modelUpdates.cancel()
        subscriptions.forEach { it.close() }
        sourceValidator?.close()
        visibleLease?.close()
        clearLookup()
        panel.close()
        managed.close()
        shared?.close()
        bindCold(null, false)
        if (bound && binding.visible && pane == FilesPane.FolderSync)
            bindEmbedded(false, binding.accountId, binding.accountGeneration, binding.enabled)
        toolbarActions?.let(toolbar::removeView)
        tabs.close()
        stages.removeView(embeddedView)
        ui.release(view)
    }

    private fun View.show(show: Boolean) {
        visibility = if (show) View.VISIBLE else View.GONE
    }

    /** Both owners keep their original controls mounted. Measuring labels at the current font
     * scale lets split-screen and larger text stack the action pair without shortening labels.
     */
    private class FilesToolbar(private val tabs: View, private val actions: View?) : LinearLayout(tabs.context) {
        private val gap = (8 * resources.displayMetrics.density + 0.5f).toInt()

        init {
            isBaselineAligned = false
            addView(tabs, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT))
            actions?.let { addView(it, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT)) }
        }

        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val natural = View.MeasureSpec.makeMeasureSpec(0, View.MeasureSpec.UNSPECIFIED)
            val pair = actions?.takeIf { it.visibility != GONE }
            val sideBySide = if (pair == null) false else {
                tabs.measure(natural, natural)
                pair.measure(natural, natural)
                View.MeasureSpec.getMode(widthMeasureSpec) == View.MeasureSpec.UNSPECIFIED ||
                    tabs.measuredWidth.toLong() + gap + pair.measuredWidth <= View.MeasureSpec.getSize(widthMeasureSpec)
            }
            orientation = if (sideBySide) HORIZONTAL else VERTICAL
            gravity = Gravity.START or Gravity.CENTER_VERTICAL
            (tabs.layoutParams as LayoutParams).width = if (sideBySide) LayoutParams.WRAP_CONTENT else LayoutParams.MATCH_PARENT
            if (pair != null) {
                (pair.layoutParams as LayoutParams).apply {
                    marginStart = if (sideBySide) gap else 0
                    topMargin = if (sideBySide) 0 else gap
                    resolveLayoutDirection(this@FilesToolbar.layoutDirection)
                }
            }
            super.onMeasure(widthMeasureSpec, heightMeasureSpec)
        }
    }

    private class BoundedFilesHeader(context: Context) : FrameLayout(context) {
        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val bounded = View.MeasureSpec.getMode(heightMeasureSpec) != View.MeasureSpec.UNSPECIFIED
            val available = View.MeasureSpec.getSize(heightMeasureSpec)
            val minimumBody = (96 * resources.displayMetrics.density).toInt()
            val cap = maxOf(available / 2, available - minimumBody)
            val spec = if (bounded) View.MeasureSpec.makeMeasureSpec(cap, View.MeasureSpec.AT_MOST) else heightMeasureSpec
            super.onMeasure(widthMeasureSpec, spec)
        }
    }

    private companion object {
        const val STATE_KEY = "centeral.native.files.workspace"
        val ordinaryTabs = listOf(NativeChoice("sync", "Folder sync"), NativeChoice("send", "Send files"), NativeChoice("apps", "App folders"))
        val allTabs = ordinaryTabs + NativeChoice("shared", "Shared folders")
    }
}
