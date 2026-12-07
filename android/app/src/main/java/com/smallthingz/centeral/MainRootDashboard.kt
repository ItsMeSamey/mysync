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
import com.smallthingz.centeral.managedsync.ManagedFoldersOwner
import com.smallthingz.centeral.nativeui.*
import com.smallthingz.centeral.network.CenteralVpnController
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
    private val files: FileTransfersWorkspace,
    private val shares: SharedFileActivity,
    private val account: AccountOperationOwner<Identity>,
    private val transfers: TransferAccountCoordinator,
    private val identity: Identity,
    private val generation: Long,
    private val session: Long,
    private val tunnels: BuiltInTunnelModel,
    private val internet: InternetRoutingModel,
    private val mesh: DeviceMeshModel,
    private val saved: Bundle?,
    debugLogout: Boolean,
    private val navigate: (MobileTab) -> Unit,
    private val setTheme: (ThemeMode) -> Unit,
    private val canChangeTheme: () -> Boolean,
    private val invalidate: () -> Unit,
) : AutoCloseable {
    private val token = Any()
    private val scope = CoroutineScope(ui.scope.coroutineContext + SupervisorJob(ui.scope.coroutineContext[Job]))
    private val application = activity.application as CenteralApplication
    private val binding = BuiltInTunnelBinding(identity.publicId, generation)
    private val runtime = FileTransferRuntime.get(application)
    private val live = DeviceLiveStatusModel(ProviderDeviceLiveStatusReader(account))
    private val dialogs = MainRootDashboardDialogs(activity, ui, account, identity, generation, session,
        token, scope, saved, invalidate)
    private val sensitive = MainRootSensitiveDialogs(activity, ui, account, token,
        transferReady = { transfers.snapshot().let { it.operation == null && !it.cleanupPending } },
        exportOwnerCurrent = { state -> !closed && matches(state.identity, state.accountGeneration, state.sessionGeneration) },
    )
    private val devices = MainRootDevices(activity, ui, saved?.getBundle("devices"))
    private val people = MainRootPeople(activity, ui, saved?.getBundle("people"))
    private val settings = MainRootSettings(ui, saved, debugLogout, canChangeTheme)
    private val savedApps = MainRootSavedApps(ui, saved?.getBundle("apps"))
    private val appAccess = NativeLocalIntegrationAccessSection(ui)
    private val network by lazy { NetworkWorkspace(ui, tunnels, internet,
        { navigate(MobileTab.Overview) }, { navigate(MobileTab.People) }, saved?.getBundle("network")) }
    private var networkUsed = false
    private val spinner = ReverbOnboardingScreenLayout.createLoading(activity, ui.environment, ui.scope)
    private val spinnerPalette = ui.observePalette { ReverbOnboardingScreenLayout.bindLoading(spinner, ui.environment) }
    private val loading = ui.column(gapDp = 8).apply {
        gravity = Gravity.CENTER
        val side = (40 * resources.displayMetrics.density).toInt()
        addView(spinner, LinearLayout.LayoutParams(side, side))
        addView(ui.text("Loading provider data…", tone = CenteralTextTone.MUTED), LinearLayout.LayoutParams(-2, -2))
    }
    private val incomingContainer = FrameLayout(activity)
    private var incomingShown: IncomingFileReview? = null
    private val pages = mutableMapOf<MobileTab, CenteralNativeScroll>()
    private var tab = MobileTab.Overview
    private var busy = false
    private var resumed = false
    private var started = false
    private var closed = false
    private var refreshJob: Job? = null
    private var manualRefresh: Job? = null
    private var statusJob: Job? = null
    private var meshObservation: Job? = null
    private var managedJob: Job? = null
    private var shareObserver: AutoCloseable? = null
    private var offerObserver: AutoCloseable? = null
    private var lastVisibleReview: IncomingFileReview? = null
    private var managedLookedUp = false
    private var managedOwner: ManagedFoldersOwner? = null
    private var managedError: String? = null
    private var managedFilter: String? = saved?.getString("managedFilter")
    private var requestPane = FilesPane.entries.firstOrNull { it.wire == saved?.getString("pane") }
    private var requestRecipient = saved?.getString("recipient")?.let {
        runCatching { DeviceSendSelection.fromJson(JSONObject(it)) }.getOrNull()
    }
    private var requestReview: IncomingFileReview? = null
    private var snapshot: DashboardSnapshot<JSONObject>? = null
    private var refreshError: String? = null
    private var responseError: String? = null
    private var deviceSearch = saved?.getString("deviceSearch").orEmpty()
    private var accountSearch = saved?.getString("accountSearch").orEmpty()

    private val cleanup = ui.button("Review cleanup", onClick = dialogs::reviewCleanup)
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
        chrome.feedback.addView(feedbackRow, LinearLayout.LayoutParams(-1, -2))
        cleanup.accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
    }

    fun matches(current: Identity?, accountGeneration: Long, sessionGeneration: Long): Boolean =
        current == identity && accountGeneration == generation && sessionGeneration == session

    private fun current(): Boolean = account.snapshot().let { !closed && matches(it.identity, it.accountGeneration, it.sessionGeneration) }
    private fun available(): Boolean = current() && !busy && account.snapshot().let { it.operation == null && it.dashboard.operation == null && !it.dashboard.cleanupPending } &&
        transfers.snapshot().let { it.operation == null && !it.cleanupPending }
    private fun responses(displayed: DashboardSnapshot<JSONObject>?) =
        available() && account.requestResponsesReady(identity, token, displayed)

    fun accountName(id: String): String = if (id == identity.publicId) "Your account" else
        snapshot?.value?.array("people")?.singleOrNull { it.optString("public_key") == id }?.connectionDisplayName() ?: "Connected account"
    fun deviceName(recipient: TransferRecipient): String =
        if (recipient.accountId == identity.publicId) snapshot?.value?.array("devices")
            ?.singleOrNull { it.optString("id") == recipient.deviceId }?.optString("name").orEmpty() else "Connected device"
    private fun appName(id: String) = snapshot?.value?.array("apps")?.singleOrNull { it.optString("id") == id }
        ?.optString("display_name")?.takeIf(String::isNotBlank) ?: id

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
        chrome.bind(tab, identity.publicId, when {
            state.dashboard.operation != null -> "Applying change…"
            busy -> "Updating account…"
            else -> null
        })
        bindFeedback(state, transition)
        val displayed = snapshot
        val spinning = displayed == null && refreshError == null
        spinner.visibility = if (spinning) View.VISIBLE else View.GONE
        spinner.setPresentationActive(started && spinning)
        val showFiles = tab == MobileTab.Files && displayed != null
        bindFiles(showFiles)
        chrome.page.visibility = if (showFiles) View.GONE else View.VISIBLE
        if (displayed == null) {
            mount(loading)
            return
        }
        val ready = responses(displayed)
        when (tab) {
            MobileTab.Overview -> {
                mountScroll(devicesPage, tab)
                val incoming = lastVisibleReview?.takeIf { ready && requestPane == null && draftAvailable() }
                bindIncoming(incoming)
                devices.bind(displayed.value, mesh, binding, if (resumed && !busy) live.state.value else DeviceLiveStatusState(),
                    deviceSearch, { deviceSearch = it; invalidate() }, !busy, ready,
                    ready && refreshError == null && displayed.value.optString("local_public_key").equals(identity.publicId, true),
                    dialogs.renamingId, navigate, { selectRecipient(displayed, it) }, ::addDevice, dialogs::rename, dialogs::revoke,
                    { id, accept -> respond(displayed, IncomingRequestKind.DevicePairing, id, accept) })
            }
            MobileTab.People -> {
                mountScroll(people.view, tab)
                people.bind(displayed.value, identity.publicId, generation, state.revision, state.dashboard.error,
                    ::applyPermission, ::createGroup, ::refreshSoon, !busy, ready, dialogs.reviewingConnection,
                    dialogs::openConnect, { id, accept -> respond(displayed, IncomingRequestKind.Connection, id, accept) },
                    { dialogs.removeConnection(it) }, dialogs::removeConnection, dialogs::deleteGroup)
            }
            MobileTab.Account -> {
                mountScroll(settings.view, tab)
                settings.bind(identity, displayed.value, accountSearch, { accountSearch = it; invalidate() },
                    !busy, ready, mode, setTheme,
                    { policy -> mutate(request = JSONObject().put("operation", "set_connection_policy").put("policy", policy)) },
                    { id, accept -> respond(displayed, IncomingRequestKind.Connection, id, accept) },
                    !busy, sensitive::openExport, !busy,
                    { available() && transfers.submit(AccountOperation.Logout) { parseIdentity(RustBridge.nativeLogout()) } },
                    { value -> if (current()) activity.getSystemService(ClipboardManager::class.java)
                        .setPrimaryClip(ClipData.newPlainText("Centeral", value)) })
            }
            MobileTab.Apps -> {
                mountScroll(appsPage, tab)
                appAccess.bind(displayed.value, generation, !busy,
                    { work -> available() && account.submitDashboard(identity, token, DashboardRequest.Mutation) { work(); null } },
                    { owner, appId -> application.managedSync.foldersForOwner(owner.accountId, generation, owner.providerGeneration, appId)?.folders?.size },
                    { appId -> managedFilter = appId; showPane(FilesPane.AppFolders) })
                savedApps.bind(displayed.value, !busy, !busy && dialogs.removalReady, ::manage, dialogs::removeApp,
                    { appId, service -> mutate(appId, JSONObject().put("operation", "remove_tunnel").put("tunnel_id", service)) })
            }
            MobileTab.Tunnels -> {
                networkUsed = true
                mount(network)
                network.bind(binding, !busy)
            }
            MobileTab.Files -> mount(null)
            MobileTab.Ssh, MobileTab.Desktops -> error("Retired destination was not normalized")
        }
    }

    private val devicesPage by lazy { ui.column(incomingContainer, devices.view) }
    private val appsPage by lazy { ui.column(appAccess.view, savedApps.view) }
    private fun mountScroll(content: View, tab: MobileTab) {
        val scroll = pages.getOrPut(tab) {
            val inset = (16 * activity.resources.displayMetrics.density).toInt()
            content.setPaddingRelative(inset, inset / 2, inset, inset + inset / 2)
            ui.scroll(content, saved?.getInt("scroll." + tab.name) ?: 0).also {
                if (tab == MobileTab.Account) settings.bindViewport(it.viewport)
            }
        }
        mount(scroll)
    }

    private fun mount(next: View?) {
        if (chrome.page.getChildAt(0) === next) return
        chrome.page.removeAllViews()
        if (next != null) chrome.page.addView(next, FrameLayout.LayoutParams(-1, -1))
    }

    private fun bindFeedback(state: AccountOperationState<Identity>, transition: TransferAccountTransition) {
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
            state.dashboard.inviteDiscarded -> "Invitation created. Open Add device for a new QR code."
            state.dashboard.connectionSent && tab in setOf(MobileTab.Overview, MobileTab.People) -> "Connection request processed"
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
        if (started && tab == MobileTab.Files) {
            if (!managedLookedUp) refreshManaged()
        } else {
            managedJob?.cancel()
            managedJob = null
            managedLookedUp = false
        }
        if (started && tab == MobileTab.Overview) {
            if (meshObservation == null) meshObservation = scope.launch {
                launch { mesh.state.collect { invalidate() } }
                launch { CenteralVpnController.status.collect { invalidate() } }
            }
        } else {
            meshObservation?.cancel()
            meshObservation = null
        }
        if (started && resumed && tab == MobileTab.Overview && !busy) {
            if (statusJob == null) {
                live.bind(binding)
                offerObserver = observeIncomingFileReview(runtime, identity.publicId, generation) { invalidate() }
                shareObserver = shares.inbox.subscribe(shares.owner) { invalidate() }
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
            lastVisibleReview = runtime.incomingReview(identity.publicId, generation)
        } else {
            stopLive()
        }
    }

    private fun stopLive() {
        statusJob?.cancel()
        statusJob = null
        live.bind(null)
        offerObserver?.close()
        offerObserver = null
        shareObserver?.close()
        shareObserver = null
        lastVisibleReview = null
    }

    private suspend fun refresh() {
        val result = account.readDashboardSnapshot(identity, token, JSONObject::incomingRequestRows) {
            JSONObject(RustBridge.nativeSnapshot())
        } ?: return
        if (!current()) return
        result.onSuccess {
            snapshot = it
            refreshError = null
        }.onFailure { refreshError = it.message ?: "Provider unavailable" }
        invalidate()
    }

    private fun refreshSoon() {
        if (started && current() && manualRefresh?.isActive != true)
            manualRefresh = scope.launch { refresh() }
    }

    private fun refreshManaged() {
        if (!started || tab != MobileTab.Files || !current()) return
        managedJob?.cancel()
        managedLookedUp = true
        managedError = null
        managedJob = scope.launch {
            try {
                val provider = withContext(Dispatchers.IO) {
                    application.builtinRequests.syncTransport().forAccount(identity.publicId, generation).providerGeneration
                }
                managedOwner = ManagedFoldersOwner(identity.publicId, generation, checkNotNull(provider))
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                managedOwner = null
                managedError = failure.message ?: "The current account could not be verified."
            }
            invalidate()
        }
    }

    private fun draftAvailable(): Boolean = shares.inbox.snapshot(shares.owner).let {
        !it.busy && it.slot == null && !it.cleanupPending
    }

    private fun currentIncoming(): IncomingFileReview? {
        if (!resumed || !activity.hasWindowFocus() || tab != MobileTab.Overview || requestPane != null ||
            !draftAvailable() || !responses(snapshot)) return null
        return runtime.incomingReview(identity.publicId, generation)
    }

    private fun bindIncoming(review: IncomingFileReview?) {
        if (review == incomingShown) return
        incomingShown = review
        incomingContainer.getChildAt(0)?.let { view ->
            incomingContainer.removeView(view)
            ui.release(view)
        }
        incomingContainer.visibility = if (review == null) View.GONE else View.VISIBLE
        if (review != null) incomingContainer.addView(ReviewIncomingFilesButton(ui, review, ::currentIncoming) {
            requestReview = it
            showPane(FilesPane.SendFiles)
        })
    }

    private fun bindFiles(visible: Boolean) {
        files.bind(FilesWorkspaceBinding(visible = visible, accountId = identity.publicId, accountGeneration = generation,
            enabled = !busy, accountName = ::accountName, deviceName = ::deviceName, appName = ::appName,
            onOpenDevices = { requestPane = FilesPane.SendFiles; navigate(MobileTab.Overview) },
            onOpenPeople = { requestPane = FilesPane.SendFiles; navigate(MobileTab.People) },
            requestedPane = requestPane,
            onPaneOpened = { requestPane = null; invalidate() },
            requestedRecipient = requestRecipient,
            isRecipientSelectionCurrent = { selection -> selection == requestRecipient &&
                (selection == null || selection == currentSelection(snapshot, selection.recipient.deviceId)) },
            // Reading a retained identity is not permission to send to the device.
            isDisplayedRecipient = { current() && tab == MobileTab.Files && requestRecipient === it },
            onClearRecipientSelection = { requestRecipient = null; invalidate() },
            incomingReview = requestReview, incomingReviewCurrent = { review ->
                tab == MobileTab.Files && resumed && activity.hasWindowFocus() && requestReview == review && draftAvailable() &&
                    responses(snapshot) && runtime.incomingReview(identity.publicId, generation) == review
            },
            onIncomingReviewFinished = { review -> if (requestReview == review) { requestReview = null; invalidate() } },
            managedOwner = managedOwner, managedAppFilter = managedFilter, managedOwnerError = managedError,
            onClearManagedAppFilter = { managedFilter = null; invalidate() }, onRefreshManagedOwner = ::refreshManaged))
    }

    private fun currentSelection(displayed: DashboardSnapshot<JSONObject>?, id: String): DeviceSendSelection? {
        if (displayed == null || !responses(displayed)) return null
        val rt = runtime.snapshot()
        if (rt.attaching || rt.retiring) return null
        return ownDeviceSendSelection(displayed.value, rt.transfer?.owner, identity.publicId, generation, id)
    }

    private fun selectRecipient(displayed: DashboardSnapshot<JSONObject>, id: String) {
        val selection = currentSelection(displayed, id)
        if (selection == null) {
            responseError = "This device or file sending is not ready. Refresh Devices before trying again."
            invalidate()
        } else {
            requestRecipient = selection
            showPane(FilesPane.SendFiles)
        }
    }

    private fun showPane(pane: FilesPane) {
        if (!current()) return
        requestPane = pane
        navigate(MobileTab.Files)
        invalidate()
    }

    fun openSend() = showPane(FilesPane.SendFiles)
    fun exitFiles() { requestReview = null }

    private fun manage(feature: BuiltInIntegration) {
        if (!available()) return
        when (feature) {
            BuiltInIntegration.FolderSync, BuiltInIntegration.FileSending -> {
                managedFilter = null
                showPane(if (feature == BuiltInIntegration.FolderSync) FilesPane.FolderSync else FilesPane.SendFiles)
            }
            BuiltInIntegration.Tunnels, BuiltInIntegration.Internet -> {
                internet.selectInternet(feature == BuiltInIntegration.Internet)
                navigate(MobileTab.Tunnels)
            }
        }
    }

    private fun mutate(appId: String = PROVIDER_APP_ID, request: JSONObject): Boolean =
        available() && account.submitDashboard(identity, token, DashboardRequest.Mutation) {
            checkedProviderRequest(appId, request)
            null
        }

    private fun applyPermission(command: GroupPermissionCommand): Boolean =
        available() && account.submitDashboard(identity, token, DashboardRequest.Mutation) {
            val fresh = JSONObject(RustBridge.nativeSnapshot())
            command.validationError(fresh)?.let { throw IllegalStateException(it) }
            checkedProviderRequest(command.appId(PROVIDER_APP_ID), command.request())
            null
        }

    private fun createGroup(name: String): Boolean =
        available() && account.submitDashboard(identity, token, DashboardRequest.Mutation) {
            val fresh = JSONObject(RustBridge.nativeSnapshot())
            check(fresh.optString("local_public_key").equals(identity.publicId, ignoreCase = true)) {
                "The account changed before group creation. Check the current group list."
            }
            checkedProviderRequest(PROVIDER_APP_ID, JSONObject().put("operation", "create_group").put("name", name),
                expectedResult = "group")
            null
        }

    private fun addDevice() {
        if (available()) account.submitDashboard(identity, token, DashboardRequest.DeviceInvite) {
            checkedProviderRequest(PROVIDER_APP_ID, JSONObject().put("operation", "create_device_invite")
                .put("expires_in_ms", 900_000), expectedResult = "device_invite").getJSONObject("data").getString("pairing_payload")
        }
    }

    private fun respond(displayed: DashboardSnapshot<JSONObject>, kind: IncomingRequestKind, id: String, accept: Boolean) {
        val admitted = available() && account.submitRequestResponse(identity, token, displayed, kind, id) {
            checkedProviderRequest(PROVIDER_APP_ID, JSONObject().put("operation", when (kind) {
                IncomingRequestKind.Connection -> "respond_to_connection"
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
        meshObservation?.cancel()
        meshObservation = null
        spinner.setPresentationActive(false)
        manualRefresh?.cancel()
        manualRefresh = null
        refreshJob?.cancel()
        refreshJob = null
        managedJob?.cancel()
        managedJob = null
        managedLookedUp = false
    }

    fun carryPresentationTo(next: Identity?, nextGeneration: Long, nextSession: Long): Bundle? {
        if (identity != next || session != nextSession) return null
        return Bundle().apply {
            putString("owner", identity.publicId)
            putLong("generation", nextGeneration)
            putLong("session", session)
            putString("deviceSearch", deviceSearch)
            putString("accountSearch", accountSearch)
            for (route in mobileDestinations) putInt("scroll." + route.name,
                pages[route]?.saveScrollPosition() ?: saved?.getInt("scroll." + route.name) ?: 0)
        }
    }

    fun save() = Bundle().apply {
        putString("owner", identity.publicId)
        putLong("generation", generation)
        putLong("session", session)
        putString("deviceSearch", deviceSearch)
        putString("accountSearch", accountSearch)
        putString("managedFilter", managedFilter)
        putString("pane", requestPane?.wire)
        putString("recipient", requestRecipient?.toJson()?.toString())
        putBundle("devices", devices.saveState())
        putBundle("people", people.saveState())
        putBundle("apps", savedApps.saveState())
        putBundle("network", if (networkUsed) network.saveState() else saved?.getBundle("network"))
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
        dialogs.close()
        sensitive.close()
        live.close()
        if (networkUsed) network.close()
        appAccess.close()
        savedApps.close()
        devices.close()
        people.close()
        settings.close()
        pages.values.forEach { ui.release(it) }
        spinnerPalette.close()
        ui.release(loading)
        chrome.notices.removeView(cleanup)
        ui.release(cleanup)
        chrome.feedback.removeView(feedbackRow)
        ui.release(feedbackRow)
        incomingContainer.getChildAt(0)?.let { ui.release(it) }
    }
}
