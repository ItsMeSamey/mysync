package com.smallthingz.centeral

import android.content.ClipData
import android.content.ClipboardManager
import android.os.Bundle
import android.view.Gravity
import android.view.View
import android.widget.FrameLayout
import android.widget.LinearLayout
import androidx.activity.ComponentActivity
import androidx.core.view.ViewCompat
import com.smallthingz.centeral.nativeui.*
import com.smallthingz.centeral.transfer.*
import kotlinx.coroutines.*
import org.json.JSONObject
import smallthingz.ui.reverb.onboarding.ReverbOnboardingScreenLayout
import smallthingz.ui.text.NativeTypographyRole

/** An authenticated dashboard owns its reads, presentation controls and transient review tokens. */
internal class MainRootDashboard(
    private val activity: ComponentActivity,
    private val ui: CenteralNativeUi,
    private val chrome: WorkspaceChrome,
    private val account: AccountOperationOwner<Identity>,
    private val transfers: TransferAccountCoordinator,
    private val identity: Identity,
    private val generation: Long,
    private val session: Long,
    private val saved: Bundle?,
    debugLogout: Boolean,
    private val setTheme: (ThemeMode) -> Unit,
    private val canChangeTheme: () -> Boolean,
    private val invalidate: () -> Unit,
    private val localNetwork: LocalNetworkConsent,
) : AutoCloseable {
    private val token = Any()
    private val scope = CoroutineScope(ui.scope.coroutineContext + SupervisorJob(ui.scope.coroutineContext[Job]))
    private val application = activity.application as CenteralApplication
    private val transferRuntime = FileTransferRuntime.get(activity)
    private var recovery: TransferRecovery? = null
    private var reclaimBusy = false
    private var reclaimResult: String? = null
    private var lastReclaimOwner: TransferOwner? = null
    private var recoveryBusy = false
    private var recoveryChecked = false
    private val binding = BuiltInTunnelBinding(identity.publicId, generation)
    private val live = DeviceLiveStatusModel(ProviderDeviceLiveStatusReader(account))
    private val dialogs = MainRootDashboardDialogs(activity, ui, account, identity, generation, session,
        token, scope, saved, invalidate)
    private val sensitive = MainRootSensitiveDialogs(activity, ui, account, token,
        transferReady = { transfers.snapshot().let { it.operation == null && !it.cleanupPending } },
        exportOwnerCurrent = { state -> !closed && matches(state.identity, state.accountGeneration, state.sessionGeneration) },
    )
    private val settings = MainRootSettings(ui, saved, debugLogout, canChangeTheme)
    private val overview = MainRootOverview(ui)
    private val spinner = ReverbOnboardingScreenLayout.createLoading(activity, ui.environment, ui.scope)
    private val spinnerPalette = ui.observePalette { ReverbOnboardingScreenLayout.bindLoading(spinner, ui.environment) }
    private val loading = ui.column(gapDp = 8).apply {
        gravity = Gravity.CENTER
        val side = (40 * resources.displayMetrics.density).toInt()
        addView(spinner, LinearLayout.LayoutParams(side, side))
        spinner.contentDescription = "Loading provider data"
    }
    private val pages = mutableMapOf<MobileTab, CenteralNativeScroll>()
    private var tab = MobileTab.Overview
    private var busy = false
    private var resumed = false
    private var started = false
    private var closed = false
    private var refreshJob: Job? = null
    private var statusJob: Job? = null
    private var snapshot: DashboardSnapshot<DashboardPresentation>? = null
    private var refreshError: String? = null
    private var responseError: String? = null

    private val cleanup = ui.button("Review cleanup", onClick = dialogs::reviewCleanup)
    private val transferRecovery = ui.button("Check file transfer", onClick = ::recoverTransfer)
    private val transferRecoveryText = ui.text("Previous transfer is unresolved", tone = CenteralTextTone.MUTED)
    private val transferRecoveryNotice = ui.column(transferRecoveryText, transferRecovery)
    private var transferSubscription: AutoCloseable? = null
    private val responseNotice = Notice(ui)
    private val accountNotice = Notice(ui)
    private val localNotice = Notice(ui)
    private val refreshNotice = Notice(ui)
    private val feedback = ui.text("", NativeTypographyRole.BODY_MEDIUM)
    private val feedbackRow = ui.column(responseNotice.view, accountNotice.view, localNotice.view, refreshNotice.view, feedback)
    private class Notice(private val ui: CenteralNativeUi) {
        private val message = ui.text("", tone = CenteralTextTone.ERROR)
        private val dismiss = ui.button("Dismiss", tier = CenteralButtonTier.TEXT) {}
        val view = ui.column(message, dismiss)
        fun bind(detail: String?, clear: () -> Unit) {
            view.visibility = if (detail == null) View.GONE else View.VISIBLE
            if (detail != null) {
                message.setText(detail)
                ui.bindButton(dismiss, "Dismiss", onClick = clear)
            }
        }
    }

    init {
        account.attachDashboardUi(token, identity, generation)
        chrome.notices.addView(cleanup, LinearLayout.LayoutParams(-1, -2))
        chrome.notices.addView(transferRecoveryNotice, LinearLayout.LayoutParams(-1, -2))
        transferRecoveryNotice.visibility = View.GONE
        transferSubscription = transferRuntime.subscribe {
            if (!closed) {
                // A queued observer publication never authorizes a stale operation.
                val next = currentRecovery()
                if (next != recovery) { recovery = next; recoveryChecked = false; recoveryBusy = false; invalidate() }
                val reclaimOwner = currentReclaimOwner()
                if (lastReclaimOwner != reclaimOwner) {
                    lastReclaimOwner = reclaimOwner
                    if (tab == MobileTab.Account) invalidate()
                }
            }
        }
        chrome.feedback.addView(feedbackRow, LinearLayout.LayoutParams(-1, -2))
        cleanup.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }

    fun matches(current: Identity?, accountGeneration: Long, sessionGeneration: Long): Boolean =
        current == identity && accountGeneration == generation && sessionGeneration == session

    private fun current(): Boolean = account.snapshot().let { !closed && matches(it.identity, it.accountGeneration, it.sessionGeneration) }
    private fun available(): Boolean = current() && !busy && account.snapshot().let { it.operation == null && it.dashboard.operation == null && !it.dashboard.cleanupPending } &&
        transfers.snapshot().let { it.operation == null && !it.cleanupPending }
    private fun responses(displayed: DashboardSnapshot<DashboardPresentation>?) =
        available() && account.requestResponsesReady(identity, token, displayed)

    fun bind(state: AccountOperationState<Identity>, transition: TransferAccountTransition, destination: MobileTab,
             mode: ThemeMode, started: Boolean, resumed: Boolean) {
        if (closed) return
        this.tab = destination
        this.started = started
        this.resumed = resumed
        val accountBusy = state.operation != null || transition.operation != null || transition.cleanupPending ||
            state.dashboard.cleanupPending
        busy = accountBusy || state.dashboard.operation != null
        updateForegroundWork()
        dialogs.bind(snapshot, state, busy, refreshError)
        val invite = if (state.dashboard.inviteAvailable) account.dashboardInvite(token) else null
        sensitive.bind(identity, invite, !accountBusy, { current() && account.dashboardInvite(token) == it },
            { if (current()) account.discardDashboardInvite(token) })
        chrome.bind(tab, when {
            state.dashboard.operation != null -> "Applying change…"
            busy -> "Updating account…"
            else -> null
        })
        bindFeedback(state, transition)
        val displayed = snapshot
        val spinning = tab == MobileTab.Overview && displayed == null && refreshError == null
        spinner.visibility = if (spinning) View.VISIBLE else View.GONE
        spinner.setPresentationActive(started && spinning)
        when (tab) {
            MobileTab.Overview -> {
                // Only the provider-backed overview needs a snapshot. The authenticated
                // account's local settings must remain reachable during loading or failure.
                if (displayed == null) {
                    mount(loading)
                    return
                }
                val ready = responses(displayed)
                mountScroll(overview.view, tab)
                overview.bind(displayed.value.raw, displayed.value.apps, if (resumed && !busy) live.state.value else DeviceLiveStatusState(),
                    ready && refreshError == null && displayed.value.raw.optString("local_public_key").equals(identity.publicId, true),
                    ready && dialogs.removalReady, ::addDevice, dialogs::revoke,
                    { id, accept -> respond(displayed, IncomingRequestKind.DevicePairing, id, accept) }, dialogs::removeApp,
                    localNetwork = LocalNetworkDeviceAction(localNetwork.missing, localNetwork.waiting) {
                        if (resumed && available() && tab == MobileTab.Overview) {
                            localNetwork.explicitlyEnable({ available() && tab == MobileTab.Overview }) { invalidate() }
                        }
                    })
            }
            MobileTab.Account -> {
                mountScroll(settings.view, tab)
                settings.bind(identity, mode, setTheme,
                    !busy, sensitive::openExport, !busy,
                    { available() && transfers.submit(AccountOperation.Logout) { parseIdentity(RustBridge.nativeLogout()) } },
                    { value -> if (current()) activity.getSystemService(ClipboardManager::class.java)
                        .setPrimaryClip(ClipData.newPlainText("MySync", value)) },
                    canReclaim = !reclaimBusy && currentReclaimOwner() != null,
                    reclaimResult = reclaimResult,
                    onReclaim = ::reclaimTransferCopies)
            }
        }
    }

    private fun mountScroll(content: View, tab: MobileTab) {
        val scroll = pages.getOrPut(tab) {
            if (tab == MobileTab.Account) {
                val inset = (16 * activity.resources.displayMetrics.density).toInt()
                content.setPaddingRelative(inset, inset / 2, inset, inset + inset / 2)
            }
            ui.scroll(content, saved?.getInt("scroll." + tab.name) ?: 0)
        }
        mount(scroll)
    }

    private fun mount(next: View?) {
        if (chrome.page.getChildAt(0) === next) return
        chrome.page.removeAllViews()
        if (next != null) chrome.page.addView(next, FrameLayout.LayoutParams(-1, -1))
    }

    private fun currentReclaimOwner(): TransferOwner? {
        if (!resumed || !available()) return null
        val runtime = transferRuntime.snapshot()
        if (runtime.attaching || runtime.retiring) return null
        val transfer = runtime.transfer ?: return null
        val owner = transfer.owner ?: return null
        return owner.takeIf { transfer.canStartTransfer && !transfer.retiring &&
            owner.accountId == identity.publicId && owner.accountGeneration == generation }
    }

    private fun reclaimTransferCopies() {
        if (reclaimBusy || tab != MobileTab.Account) return
        val owner = currentReclaimOwner() ?: return
        reclaimBusy = true
        reclaimResult = "Checking verified copies…"
        invalidate()
        transferRuntime.reclaimSavedDuplicates(owner).whenComplete { result, failure ->
            activity.runOnUiThread {
                if (!closed && current()) {
                    reclaimBusy = false
                    val stillOwner = transferRuntime.snapshot().transfer?.owner == owner
                    reclaimResult = if (failure != null || !stillOwner || result == null)
                        "Transfer copies were not fully checked"
                    else "${android.text.format.Formatter.formatFileSize(activity, result.retiredBytes)} reclaimed; ${result.retained} retained" +
                        if (result.uncertain == 0) "" else "; ${result.uncertain} unconfirmed"
                    invalidate()
                }
            }
        }
    }

    private fun currentRecovery(): TransferRecovery? =
        if (current()) transferRuntime.originalRecovery(identity.publicId, generation) else null

    private fun recoverTransfer() {
        val original = recovery ?: return
        if (recoveryBusy || !available() || currentRecovery() != original) return
        recoveryBusy = true
        invalidate()
        transferRuntime.recoverOriginal(original).whenComplete { resolved, failure ->
            activity.runOnUiThread {
                if (!closed && current() && recovery == original) {
                    recoveryBusy = false
                    recoveryChecked = failure != null || resolved != true
                    recovery = currentRecovery()
                    invalidate()
                }
            }
        }
    }

    private fun bindFeedback(state: AccountOperationState<Identity>, transition: TransferAccountTransition) {
        val actual = currentRecovery()
        if (actual != recovery) { recovery = actual; recoveryBusy = false; recoveryChecked = false }
        transferRecoveryNotice.visibility = if (actual == null) View.GONE else View.VISIBLE
        transferRecoveryText.setText(if (recoveryChecked) "Previous transfer still unresolved" else "Previous transfer is unresolved")
        transferRecovery.isEnabled = actual != null && !recoveryBusy && available()
        val accountError = listOfNotNull(state.error, transition.error).distinct().joinToString("\n").ifEmpty { null }
        accountNotice.bind(accountError) { if (current()) { account.clearError(); transfers.clearError() } }
        localNotice.bind(state.dashboard.error) { if (current()) account.clearDashboardError() }
        refreshNotice.bind(refreshError) { refreshError = null; invalidate() }
        responseNotice.bind(responseError) { responseError = null; invalidate() }
        cleanup.visibility = if (dialogs.showRemovalRecovery) View.VISIBLE else View.GONE
        val recovery = application.managedRemovalRecovery.state.value
        ViewCompat.setStateDescription(cleanup, when {
            recovery.scanning -> "Checking cleanup"
            recovery.active != null -> "Checking saved cleanup"
            else -> "Cleanup needs review"
        })
        val status = when {
            state.dashboard.inviteDiscarded -> "Invitation created. Open Invite device for a new QR code."
            else -> null
        }
        feedback.setText(status.orEmpty())
        feedback.visibility = if (status == null) View.GONE else View.VISIBLE
        chrome.showFeedback(status != null || accountError != null ||
            state.dashboard.error != null || refreshError != null || responseError != null)
    }

    private fun updateForegroundWork() {
        if (started) {
            if (refreshJob == null) refreshJob = scope.launch {
                while (isActive) {
                    refresh()
                    delay(1_000)
                }
            }
        } else {
            refreshJob?.cancel()
            refreshJob = null
        }
        if (started && resumed && tab == MobileTab.Overview && !busy) {
            if (statusJob == null) {
                live.bind(binding)
                statusJob = scope.launch {
                    launch { live.state.collect { invalidate() } }
                    while (isActive) {
                        live.refresh()
                        repeat(8) {
                            delay(250)
                            live.expire()
                        }
                    }
                }
            }
        } else {
            stopLive()
        }
    }

    private fun stopLive() {
        statusJob?.cancel()
        statusJob = null
        live.bind(null)
    }

    private suspend fun refresh() {
        val result = account.readDashboardSnapshot(identity, token, { value: DashboardPresentation -> value.raw.incomingRequestRows() }) {
            JSONObject(RustBridge.nativeSnapshot()).dashboardPresentation()
        } ?: return
        if (!current()) return
        result.onSuccess {
            snapshot = it
            refreshError = null
        }.onFailure { refreshError = it.message ?: "Provider unavailable" }
        invalidate()
    }

    private fun addDevice() {
        if (!resumed || !available() || tab != MobileTab.Overview) return
        val originalCurrent = { available() && tab == MobileTab.Overview }
        localNetwork.forPairing(originalCurrent) {
            // The original explicit invitation is still valid over Internet on denial.
            if (originalCurrent()) account.submitDashboard(identity, token, DashboardRequest.DeviceInvite) {
                checkedProviderRequest(PROVIDER_APP_ID, JSONObject().put("operation", "create_device_invite")
                    .put("expires_in_ms", 900_000), expectedResult = "device_invite").getJSONObject("data").getString("pairing_payload")
            }
        }
    }

    private fun respond(displayed: DashboardSnapshot<DashboardPresentation>, kind: IncomingRequestKind, id: String, accept: Boolean) {
        val admitted = available() && account.submitRequestResponse(identity, token, displayed, kind, id) {
            checkedProviderRequest(PROVIDER_APP_ID, JSONObject().put("operation", when (kind) {
                IncomingRequestKind.DevicePairing -> "respond_to_device_pairing"
            }).put("request_id", id).put("accept", accept))
            null
        }
        responseError = if (admitted) null else
            "This response was not sent. Requests changed or the account is busy. Wait for the list to refresh, then try again."
        invalidate()
    }

    fun pause() {
        resumed = false
        stopLive()
    }

    fun stop() {
        started = false
        pause()
        spinner.setPresentationActive(false)
        refreshJob?.cancel()
        refreshJob = null
    }

    fun carryPresentationTo(next: Identity?, nextGeneration: Long, nextSession: Long): Bundle? {
        if (identity != next || session != nextSession) return null
        return Bundle().apply {
            putString("owner", identity.publicId)
            putLong("generation", nextGeneration)
            putLong("session", session)
            for (route in mobileDestinations) putInt("scroll." + route.name,
                pages[route]?.saveScrollPosition() ?: saved?.getInt("scroll." + route.name) ?: 0)
        }
    }

    fun save() = Bundle().apply {
        putString("owner", identity.publicId)
        putLong("generation", generation)
        putLong("session", session)
        for (route in mobileDestinations) putInt("scroll." + route.name,
            pages[route]?.saveScrollPosition() ?: saved?.getInt("scroll." + route.name) ?: 0)
        settings.save(this)
        dialogs.save(this)
    }

    override fun close() {
        if (closed) return
        closed = true
        stop()
        scope.cancel()
        account.detachDashboardUi(token)
        mount(null)
        transferSubscription?.close()
        transferSubscription = null
        chrome.notices.removeView(transferRecoveryNotice)
        ui.release(transferRecoveryNotice)
        dialogs.close()
        sensitive.close()
        live.close()
        overview.close()
        settings.close()
        pages.values.forEach { ui.release(it) }
        spinnerPalette.close()
        ui.release(loading)
        chrome.notices.removeView(cleanup)
        ui.release(cleanup)
        chrome.feedback.removeView(feedbackRow)
        ui.release(feedbackRow)
    }
}
