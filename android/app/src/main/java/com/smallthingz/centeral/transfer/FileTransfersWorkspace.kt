package com.smallthingz.centeral.transfer

import android.os.Handler
import android.os.Looper
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.movableContentOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.setValue
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.layout.onPlaced
import androidx.compose.ui.platform.LocalInputModeManager
import androidx.compose.ui.platform.LocalView
import com.smallthingz.centeralsync.LocalEmbeddedFilesControlsReady
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import java.util.concurrent.CompletableFuture
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONObject
import com.smallthingz.centeral.sharedfolders.LocalSharedFoldersHost
import com.smallthingz.centeral.sharedfolders.SharedFoldersScreen
import com.smallthingz.centeral.sharedfolders.rememberSharedFoldersRoute
import com.smallthingz.centeral.sharedfolders.sharedFoldersFilesMode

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
internal val LocalFilesTabInputEpoch = staticCompositionLocalOf<FilesTabInputEpoch?> { null }
private data class FilesTabFocusIntent(
    val destinationMode: String, val focusTarget: String, val owner: TransferOwner?, val input: Any,
    val sharedBinding: Any? = null,
)
private class FilesTabFocusRetention {
    var pending: FilesTabFocusIntent? = null
    var focused: String? = null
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

internal val deviceSendSelectionSaver = Saver<DeviceSendSelection?, String>(
    save = { it?.toJson()?.toString() },
    restore = { runCatching { DeviceSendSelection.fromJson(JSONObject(it)) }.getOrNull() },
)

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

/** Report the committed pane to the current owner, including an owner replaced in place. */
@Composable
internal fun ReportFolderSyncVisibility(mode: String, requestedPane: FilesPane?, onChanged: (Boolean) -> Unit) {
    val report by rememberUpdatedState(onChanged)
    // A pending explicit navigation must not admit discovery for the old saved pane.
    val visible = mode == "sync" && (requestedPane == null || requestedPane == FilesPane.FolderSync)
    SideEffect { report(visible) }
    DisposableEffect(Unit) { onDispose { report(false) } }
}

/** Activity result correlation is saved; the transfer worker itself belongs to the process service. */
@Composable
@OptIn(ExperimentalLayoutApi::class)
internal fun FileTransfersWorkspace(
    accountName: (String) -> String,
    deviceName: (TransferRecipient) -> String,
    folderSync: @Composable ((@Composable () -> Unit)?) -> Unit,
    appFolders: @Composable () -> Unit,
    onOpenDevices: () -> Unit,
    onOpenPeople: () -> Unit,
    requestedPane: FilesPane? = null,
    onPaneOpened: () -> Unit = {},
    incomingReview: IncomingFileReview? = null,
    incomingReviewCurrent: (IncomingFileReview) -> Boolean = { false },
    onIncomingReviewFinished: (IncomingFileReview) -> Unit = {},
    requestedRecipient: DeviceSendSelection? = null,
    isRecipientSelectionCurrent: (DeviceSendSelection?) -> Boolean = { it == null },
    onClearRecipientSelection: () -> Unit = {},
    onFolderSyncVisibilityChanged: (Boolean) -> Unit = {},
    coldRecovery: com.smallthingz.centeral.sharedfolders.SharedFoldersColdRecovery? = null,
) {
    val app = LocalContext.current.applicationContext
    val runtime = remember(app) { FileTransferRuntime.get(app) }
    val sharedUi = LocalSharedFileActivity.current
    val composer = sharedUi?.let { sharedFileSnapshot(it) }
    val currentRouteValidator by rememberUpdatedState(isRecipientSelectionCurrent)
    DisposableEffect(sharedUi) {
        val registration = sharedUi?.registerSourceRouteValidator { currentRouteValidator(it) }
        onDispose { registration?.close() }
    }
    val main = remember { Handler(Looper.getMainLooper()) }
    val alive = remember { AtomicBoolean(true) }
    var runtimeState by remember(runtime) { mutableStateOf(runtime.snapshot()) }
    var filesMode by rememberSaveable { mutableStateOf("sync") }
    val sharedFoldersHost = LocalSharedFoldersHost.current
    val sharedFoldersController = com.smallthingz.centeral.sharedfolders.LocalSharedFoldersController.current
    DisposableEffect(sharedFoldersController) {
        val visibility = sharedFoldersController?.attachVisible()
        onDispose { visibility?.close() }
    }
    val sharedFoldersRoute = rememberSharedFoldersRoute(sharedFoldersHost)
    val currentSharedFoldersHost by rememberUpdatedState(sharedFoldersHost)
    val currentSharedFoldersRoute by rememberUpdatedState(sharedFoldersRoute)
    val sharedFoldersVisible = sharedFoldersRoute != null
    val effectiveFilesMode = sharedFoldersFilesMode(filesMode, sharedFoldersVisible)
    val effectiveRequestedPane = if (requestedPane == FilesPane.SharedFolders && !sharedFoldersVisible) FilesPane.FolderSync else requestedPane
    ReportFolderSyncVisibility(effectiveFilesMode, effectiveRequestedPane, onFolderSyncVisibilityChanged)
    LaunchedEffect(incomingReview, effectiveFilesMode, requestedPane) {
        if (incomingReview != null && effectiveFilesMode != FilesPane.SendFiles.wire && requestedPane != FilesPane.SendFiles) {
            onIncomingReviewFinished(incomingReview)
        }
    }
    LaunchedEffect(requestedPane, sharedFoldersVisible) {
        if (requestedPane != null) {
            filesMode = sharedFoldersFilesMode(requestedPane.wire, sharedFoldersVisible)
            onPaneOpened()
        } else if (filesMode != effectiveFilesMode) filesMode = effectiveFilesMode
    }
    var recipients by remember { mutableStateOf(emptyList<TransferRecipient>()) }
    var recipientsOwner by remember { mutableStateOf<TransferOwner?>(null) }
    var loadingRecipients by remember { mutableStateOf(false) }
    var localError by remember { mutableStateOf<String?>(null) }

    DisposableEffect(runtime) {
        alive.set(true)
        val subscription = runtime.subscribe { runtimeState = it }
        onDispose { alive.set(false); subscription.close() }
    }

    fun <T> observe(future: CompletableFuture<T>, success: (T) -> Unit = {}) {
        future.whenComplete { value, failure -> main.post {
            if (alive.get()) {
                if (failure != null) localError = failure.cause?.message ?: failure.message ?: "File transfer did not finish."
                else success(value)
            }
        } }
    }

    val owner = runtimeState.transfer?.owner.takeUnless { runtimeState.retiring || runtimeState.attaching }
    var recipientLookupError by remember(runtime, owner) { mutableStateOf<String?>(null) }
    // Composer choices keep their existing retry behavior. History may name a peer only from a successful current read.
    var confirmedRecipientRevision by remember(runtime, owner) { mutableStateOf<Long?>(null) }
    val recipientRefresh = remember(runtime, owner) {
        var readRevision: Long? = null
        owner?.let { selected -> TransferRecipientRefresh(
            isCurrent = { alive.get() && runtime.snapshot().let {
                it.transfer?.owner == selected && !it.retiring && !it.attaching
            } },
            fetch = { observed ->
                readRevision = runtime.snapshot().transfer?.recipientRevision
                runtime.connectedRecipients(selected, observed)
            },
            post = { action -> main.post { action() } },
            loading = { loading ->
                loadingRecipients = loading
                if (loading) confirmedRecipientRevision = null
            },
            result = { found, failure ->
                val currentRuntime = runtime.snapshot()
                val current = currentRuntime.transfer
                if (!currentRuntime.retiring && !currentRuntime.attaching && current != null &&
                    current.owner == selected && current.recipientRevision == readRevision
                ) {
                    if (failure == null) {
                        recipients = found.orEmpty()
                        recipientsOwner = selected
                        confirmedRecipientRevision = readRevision
                        recipientLookupError = null
                    } else {
                        recipientLookupError = failure.cause?.message ?: failure.message ?: "Could not load connected devices."
                    }
                }
            },
        ) }
    }
    DisposableEffect(recipientRefresh) {
        recipients = emptyList(); recipientsOwner = null; loadingRecipients = false
        onDispose { recipientRefresh?.close() }
    }
    LaunchedEffect(recipientRefresh, runtimeState.transfer?.recipientRevision) { recipientRefresh?.refresh() }
    fun refreshRecipients() { recipientRefresh?.refresh() }

    val currentFilesMode by rememberUpdatedState(effectiveFilesMode)
    val currentTransferOwner by rememberUpdatedState(owner)
    val currentRequestedPane by rememberUpdatedState(requestedPane)
    val inputEpoch = LocalFilesTabInputEpoch.current
    val inputMode = LocalInputModeManager.current
    val view = LocalView.current
    val tabFocus = remember(inputEpoch) { FilesTabFocusRetention() }
    SideEffect {
        val pending = tabFocus.pending
        if (pending != null && (effectiveFilesMode != pending.destinationMode || owner != pending.owner || requestedPane != null ||
            (pending.destinationMode == "shared" && pending.sharedBinding !== sharedFoldersRoute?.binding))) {
            tabFocus.pending = null
        }
    }
    val keyCompleted by rememberUpdatedState<() -> Unit>({
        val pending = tabFocus.pending
        if (pending != null) {
            val focused = tabFocus.focused
            tabFocus.pending = if (focused != null && sharedFoldersFilesMode(filesMode, currentSharedFoldersRoute != null) == pending.destinationMode &&
                currentTransferOwner == pending.owner && runtime.snapshot().transfer?.owner == pending.owner &&
                currentRequestedPane == null && view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard && inputEpoch != null &&
                (pending.destinationMode != "shared" || pending.sharedBinding === currentSharedFoldersRoute?.binding)) {
                // Key-down can move focus; key-up advances the Activity token again.
                // Renew from the actual final choice after each real dispatch only.
                pending.copy(focusTarget = focused, input = inputEpoch.current)
            } else null
        }
    })
    DisposableEffect(inputEpoch, tabFocus) {
        val observer = inputEpoch?.observe({ keyCompleted() }, { tabFocus.pending = null })
        onDispose { observer?.close(); tabFocus.pending = null; tabFocus.focused = null }
    }
    val selectFilesMode by rememberUpdatedState<(String, Boolean) -> Unit>({ next, focused ->
        tabFocus.pending = if (focused && ((next == "sync") != (effectiveFilesMode == "sync") || tabFocus.pending != null) &&
            inputMode.inputMode == InputMode.Keyboard &&
            view.hasWindowFocus() && inputEpoch != null && requestedPane == null) {
            FilesTabFocusIntent(next, next, owner, inputEpoch.current, if (next == "shared") currentSharedFoldersRoute?.binding else null)
        } else null
        filesMode = next
    })
    val currentColdRecovery by rememberUpdatedState(coldRecovery ?: sharedFoldersController?.coldRecovery?.value)
    val sectionTabs = remember(inputEpoch, view, runtime) { movableContentOf {
        val controlsReady = LocalEmbeddedFilesControlsReady.current
        @Composable
        fun tabFocusModifier(mode: String): Pair<Modifier, () -> Boolean> {
            val requester = remember { FocusRequester() }
            var focused by remember { mutableStateOf(false) }
            val modifier = Modifier.focusRequester(requester).onFocusChanged {
                focused = it.isFocused
                if (it.isFocused) tabFocus.focused = mode
                else if (tabFocus.focused == mode) tabFocus.focused = null
            }.onPlaced {
                val pending = tabFocus.pending
                if (pending != null && pending.focusTarget == mode && currentFilesMode == pending.destinationMode && controlsReady) {
                    // Consume before the request. No deferred retry may override a later user choice.
                    tabFocus.pending = null
                    if (inputEpoch?.current === pending.input && currentTransferOwner == pending.owner &&
                        runtime.snapshot().transfer?.owner == pending.owner && currentRequestedPane == null &&
                        (pending.destinationMode != "shared" || pending.sharedBinding === currentSharedFoldersRoute?.binding) &&
                        view.hasWindowFocus() && inputMode.inputMode == InputMode.Keyboard && it.isAttached) {
                        requester.requestFocus()
                    }
                }
            }
            return modifier to { focused }
        }
        val (syncFocus, syncFocused) = tabFocusModifier("sync")
        val (sendFocus, sendFocused) = tabFocusModifier("send")
        val (appsFocus, appsFocused) = tabFocusModifier("apps")
        // Sync embeds these controls in a Box; keep one movable column and one dialog owner.
        Column {
            FlowRow(modifier = Modifier.selectableGroup(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                TextButton(onClick = { selectFilesMode("sync", syncFocused()) },
                    modifier = syncFocus.heightIn(min = 48.dp).semantics { selected = currentFilesMode == "sync"; role = Role.Tab },
                    colors = ButtonDefaults.textButtonColors(containerColor =
                        if (currentFilesMode == "sync") MaterialTheme.colorScheme.secondaryContainer else Color.Transparent,
                        contentColor = if (currentFilesMode == "sync") MaterialTheme.colorScheme.onSecondaryContainer else MaterialTheme.colorScheme.primary),
                ) { Text("Folder sync") }
                TextButton(onClick = { selectFilesMode("send", sendFocused()) },
                    modifier = sendFocus.heightIn(min = 48.dp).semantics { selected = currentFilesMode == "send"; role = Role.Tab },
                    colors = ButtonDefaults.textButtonColors(containerColor =
                        if (currentFilesMode == "send") MaterialTheme.colorScheme.secondaryContainer else Color.Transparent,
                        contentColor = if (currentFilesMode == "send") MaterialTheme.colorScheme.onSecondaryContainer else MaterialTheme.colorScheme.primary),
                ) { Text("Send files") }
                TextButton(onClick = { selectFilesMode("apps", appsFocused()) },
                    modifier = appsFocus.heightIn(min = 48.dp).semantics { selected = currentFilesMode == "apps"; role = Role.Tab },
                    colors = ButtonDefaults.textButtonColors(containerColor =
                        if (currentFilesMode == "apps") MaterialTheme.colorScheme.secondaryContainer else Color.Transparent,
                        contentColor = if (currentFilesMode == "apps") MaterialTheme.colorScheme.onSecondaryContainer else MaterialTheme.colorScheme.primary),
                ) { Text("App folders") }
                if (currentSharedFoldersRoute != null) {
                    val (sharedFocus, sharedFocused) = tabFocusModifier("shared")
                    TextButton(onClick = { if (currentSharedFoldersRoute != null) selectFilesMode("shared", sharedFocused()) },
                        modifier = sharedFocus.heightIn(min = 48.dp).semantics { selected = currentFilesMode == "shared"; role = Role.Tab },
                        colors = ButtonDefaults.textButtonColors(containerColor =
                            if (currentFilesMode == "shared") MaterialTheme.colorScheme.secondaryContainer else Color.Transparent,
                            contentColor = if (currentFilesMode == "shared") MaterialTheme.colorScheme.onSecondaryContainer else MaterialTheme.colorScheme.primary),
                    ) { Text("Shared folders") }
                }
            }
            currentColdRecovery?.let {
                com.smallthingz.centeral.sharedfolders.SharedFoldersColdRecoveryNotice(it,
                    prominent = currentFilesMode == "shared" || currentFilesMode == "apps")
            }
        }
    } }
    Column(Modifier.fillMaxSize()) {
        sharedFoldersController?.notice?.value?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        if (effectiveFilesMode == "sync") folderSync(sectionTabs) else {
          sectionTabs()
          if (effectiveFilesMode == "apps") appFolders() else if (effectiveFilesMode == "shared") {
            sharedFoldersRoute?.let { route ->
                SharedFoldersScreen(route.ui, onIntent = { intent -> route.dispatch(intent, currentSharedFoldersHost) })
            }
          } else {
            Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(bottom = 16.dp)) {
                (localError ?: recipientLookupError)?.let { error ->
                    Text(error, color = MaterialTheme.colorScheme.error)
                    TextButton(onClick = {
                        if (localError != null) localError = null else recipientLookupError = null
                    }) { Text("Dismiss") }
                }
                runtimeState.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                val snapshot = runtimeState.transfer ?: TransferSnapshot(null, emptyList(), runtimeState.error, runtimeState.retiring)
                val choices = deviceSendRecipients(requestedRecipient, owner,
                    recipients.takeIf { recipientsOwner == owner }.orEmpty(), isRecipientSelectionCurrent(requestedRecipient))
                requestedRecipient?.let { selection ->
                    Text("Selected device: ${selection.deviceName}", style = MaterialTheme.typography.titleSmall)
                    if (choices.isEmpty()) TransferIdentityDetails(selection.recipient)
                    TextButton(onClick = onClearRecipientSelection) { Text("Show all connected devices") }
                }
                fun peerLabel(peer: TransferRecipient) = TransferRecipientLabel(peer, accountName(peer.accountId), deviceName(peer))
                val receiptPeers = recipients.takeIf {
                    owner != null && recipientsOwner == owner && confirmedRecipientRevision == snapshot.recipientRevision
                }
                FileTransfersPanel(
                    snapshot = snapshot,
                    submittedTransfer = sharedUi?.submittedTransfer,
                    requestedSubmittedTransfer = sharedUi?.requestedSubmittedTransfer,
                    onSubmittedTransferShown = { sharedUi?.observeSubmittedTransferRow(it) },
                    recipients = choices.map(::peerLabel),
                    receiptPeers = receiptPeers?.map(::peerLabel),
                    loadingRecipients = loadingRecipients,
                    explicitRecipientSelection = requestedRecipient != null,
                    incomingReview = incomingReview,
                    incomingReviewCurrent = incomingReviewCurrent,
                    onIncomingReviewFinished = onIncomingReviewFinished,
                    restoredComposerReady = localError == null && recipientLookupError == null && runtimeState.error == null &&
                        sharedUi != null && composer?.busy == false,
                    emptyRecipientsMessage = if (requestedRecipient != null)
                        "The selected device is unavailable in the current list. Refresh devices or explicitly choose another recipient."
                    else "Connect a device or person to send a file.",
                    onRefreshRecipients = ::refreshRecipients,
                    onOpenDevices = onOpenDevices,
                    onOpenPeople = onOpenPeople,
                    onSelectFile = { recipient ->
                        val selected = owner
                        val currentRuntime = runtime.snapshot()
                        val eligible = deviceSendRecipients(requestedRecipient, selected,
                            recipients.takeIf { recipientsOwner == selected }.orEmpty(), isRecipientSelectionCurrent(requestedRecipient))
                        if (selected == null || currentRuntime.transfer?.owner != selected || currentRuntime.retiring || recipient !in eligible) {
                            localError = "The selected device or account changed. Refresh devices before choosing a file."
                        } else {
                            runCatching {
                                checkNotNull(sharedUi).chooseSource(selected, recipient, requestedRecipient)
                            }.onFailure {
                                localError = "Finish the current file selection before opening another picker."
                            }
                        }
                    },
                    onChooseDestination = { session ->
                        val selected = owner
                        if (selected != null) runCatching {
                            checkNotNull(sharedUi).chooseDestination(selected, session)
                        }.onFailure {
                            localError = "Finish the current file selection before choosing a destination."
                        }
                    },
                    onAcceptSavedDestination = { id -> owner?.let { observe(runtime.acceptSavedDestination(it, id)) } },
                    onDecline = { id -> owner?.let { observe(runtime.decline(it, id)) } },
                    onCancel = { id -> owner?.let { observe(runtime.cancel(it, id)) } },
                    onResume = { id -> owner?.let { observe(runtime.resume(it, id)) } },
                    onResolve = { id -> owner?.let { observe(runtime.reconcile(it, id)) } },
                    onCloseSession = { id -> owner?.let { observe(runtime.retrySessionClose(it, id)) } },
                )
            }
        }
        }
    }
}

