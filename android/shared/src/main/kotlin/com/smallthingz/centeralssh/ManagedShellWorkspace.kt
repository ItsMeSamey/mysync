package com.smallthingz.centeralssh

import android.app.Application
import android.content.ClipData
import android.content.ClipboardManager
import android.os.PersistableBundle
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.zIndex
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.ViewModelStoreOwner

/** Private in-process transport supplied by the main app for its fixed shell namespace. */
fun interface ManagedShellRequests {
    fun request(method: String, requestJson: String, expectedAccount: String?, accountGeneration: Long,
        expectedProviderGeneration: String?): String?
}

/** Activity host for a retained outgoing session; updateAccount is called even off-route. */
class ManagedShellFeature private constructor(
    internal val model: TerminalScreenModel,
    private val requests: ManagedShellRequests,
) {
    internal val host = Any()
    private var activityResumed = false
    private var activityFocused = false
    private var configurationPause = false
    private var destroyed = false
    internal var visible by mutableStateOf(false)
        private set
    internal var resumed by mutableStateOf(false)
        private set
    internal var windowFocused by mutableStateOf(false)
        private set

    init { model.editorFocus.attachHost(host) }

    fun updateAccount(accountId: String?, accountGeneration: Long?, enabled: Boolean = true) {
        if (destroyed) return
        model.updateProviderEnabled(enabled)
        // Pending account operations must not impersonate access loss or bind a provisional epoch.
        if (enabled) model.bindProvider(accountId, accountGeneration, requests)
        else model.editorFocus.pauseHost(host, false)
        updateHost()
    }

    fun onResume() {
        if (destroyed) return
        configurationPause = false
        activityResumed = true
        updateHost()
    }

    fun onPause(changingConfigurations: Boolean) {
        if (destroyed) return
        configurationPause = changingConfigurations
        model.editorFocus.pauseHost(host, changingConfigurations && visible && model.providerEnabled)
        activityResumed = false
        resumed = false
    }

    fun onWindowFocusChanged(focused: Boolean) {
        if (destroyed) return
        activityFocused = focused
        windowFocused = focused && visible && model.providerEnabled
        model.editorFocus.windowFocusChanged(host, windowFocused)
    }

    /** Retires only this Activity host, never the retained model/connection. */
    fun onDestroy() {
        if (destroyed) return
        if (!configurationPause) model.editorFocus.pauseHost(host, false)
        destroyed = true
        visible = false
        resumed = false
        windowFocused = false
    }

    internal fun show() {
        if (destroyed) return
        visible = true
        updateHost()
    }

    internal fun hide() {
        if (destroyed) return
        visible = false
        resumed = false
        windowFocused = false
        if (!configurationPause) model.editorFocus.pauseHost(host, false)
    }

    private fun updateHost() {
        resumed = visible && activityResumed && model.providerEnabled
        windowFocused = visible && activityFocused && model.providerEnabled
        if (resumed) model.editorFocus.resumeHost(host)
        model.editorFocus.windowFocusChanged(host, windowFocused)
    }

    companion object {
        fun attach(
            application: Application,
            owner: ViewModelStoreOwner,
            requests: ManagedShellRequests,
        ): ManagedShellFeature {
            val factory = object : ViewModelProvider.Factory {
                override fun <T : ViewModel> create(modelClass: Class<T>): T {
                    require(modelClass == TerminalScreenModel::class.java)
                    @Suppress("UNCHECKED_CAST")
                    return TerminalScreenModel(application) as T
                }
            }
            val model = ViewModelProvider(owner, factory)
                .get("centeral.managed-shell", TerminalScreenModel::class.java)
            return ManagedShellFeature(model, requests)
        }
    }
}

/** Content only: the application's shared shell owns navigation, theme and window insets. */
@Composable
fun ManagedShellWorkspace(feature: ManagedShellFeature, modifier: Modifier = Modifier) {
    val model = feature.model
    val identity = model.providerIdentity
    val providerEnabled = model.providerEnabled
    DisposableEffect(feature) {
        feature.show()
        onDispose { feature.hide() }
    }
    LaunchedEffect(model, identity, providerEnabled) {
        if (identity != null && providerEnabled) model.ensureDiscovery()
    }
    if (identity == null) {
        Column(modifier.padding(24.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(if (providerEnabled) "Sign in to connect to a shell" else "Preparing your shells",
                style = MaterialTheme.typography.titleLarge)
            Text("Your available shells appear here when Centeral is ready.",
                color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        return
    }
    val screen = model.screen
    val panes by screen.panes
    val selected by screen.selected
    val loading by screen.loading
    val interactionAllowed = {
        feature.visible && feature.resumed && model.providerEnabled && model.providerIdentity == identity
    }
    BackHandler(enabled = interactionAllowed() && (panes.displayed != null || selected != null)) {
        if (interactionAllowed()) screen.closeTerminal()
    }
    if (panes.displayed != null) {
        ManagedTerminalContent(
            model, feature.host, feature.resumed, feature.windowFocused,
            busy = loading || !providerEnabled, displayError = screen.feedbackError,
            closeTerminal = { if (interactionAllowed()) screen.closeTerminal() },
            reconnectTerminal = { id -> if (interactionAllowed() && !screen.loading.value) screen.reconnect(id) },
            modifier = modifier,
            interactionAllowed = interactionAllowed,
        )
        return
    }
    ManagedShellDirectory(model, modifier, interactionAllowed)
}

@Composable
private fun ManagedShellDirectory(
    model: TerminalScreenModel,
    modifier: Modifier,
    interactionAllowed: () -> Boolean,
) {
    val screen = model.screen
    val hosts by screen.hosts
    val loading by screen.loading
    val error = screen.feedbackError
    Column(modifier.fillMaxSize(), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(12.dp)) {
            Column(Modifier.weight(1f)) {
                Text("Remote shells", style = MaterialTheme.typography.titleLarge)
                Text("Connect to a shell on one of your devices or a shared device.",
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            IconButton(enabled = !loading && interactionAllowed(), onClick = { if (interactionAllowed()) model.refresh() }) {
                Icon(Icons.Outlined.Refresh, "Refresh shells")
            }
        }
        if (loading) LinearProgressIndicator(Modifier.fillMaxWidth())
        LazyColumn(Modifier.weight(1f).fillMaxWidth(),
            verticalArrangement = Arrangement.spacedBy(12.dp),
            contentPadding = PaddingValues(bottom = 16.dp)) {
            error?.let { message ->
                item {
                    Surface(color = MaterialTheme.colorScheme.errorContainer,
                        shape = MaterialTheme.shapes.medium) {
                        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                            Text(message, color = MaterialTheme.colorScheme.onErrorContainer,
                                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                            TextButton(enabled = !loading && interactionAllowed(), onClick = { if (interactionAllowed()) model.refresh() }) { Text("Retry") }
                        }
                    }
                }
            }
            if (hosts.isEmpty() && !loading && error == null) item {
                Column(Modifier.fillMaxWidth().padding(vertical = 24.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text("No remote shells yet", style = MaterialTheme.typography.titleMedium)
                    Text("Enable shell sharing on another device, then refresh. Shells shared with your account appear here too.",
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            items(hosts, key = { "${it.accountId}/${it.deviceId}/${it.serviceId}" }) { host ->
                val supportedProtocol = host.terminalProtocol == null ||
                    host.terminalProtocol == TerminalStreamCodec.PROTOCOL
                var detailsOpen by rememberSaveable(host.accountId, host.deviceId, host.serviceId) {
                    mutableStateOf(false)
                }
                OutlinedCard(Modifier.fillMaxWidth()) {
                    Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Text(host.name, style = MaterialTheme.typography.titleMedium)
                        if (!supportedProtocol) Text(
                            "Unsupported terminal protocol. Update Centeral before connecting.",
                            color = MaterialTheme.colorScheme.error)
                        else if (host.terminalProtocol == TerminalStreamCodec.PROTOCOL)
                            Text("PTY terminal", style = MaterialTheme.typography.labelMedium)
                        Text(host.deviceName.ifBlank { "Device ${shortHostId(host.deviceId)}" },
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                        Text("Account ${shortHostId(host.accountId)} · Device ${shortHostId(host.deviceId)}",
                            style = MaterialTheme.typography.bodySmall)
                        if (detailsOpen) SelectionContainer {
                            Text("Account ID\n${host.accountId}\n\nDevice ID\n${host.deviceId}\n\nService ID\n${host.serviceId}",
                                style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                        }
                        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            TextButton(
                                modifier = Modifier.weight(1f).semantics {
                                    stateDescription = if (detailsOpen) "Expanded" else "Collapsed"
                                },
                                enabled = interactionAllowed(),
                                onClick = { if (interactionAllowed()) detailsOpen = !detailsOpen },
                            ) { Text(if (detailsOpen) "Hide details" else "Details") }
                            Button(modifier = Modifier.weight(1f), enabled = !loading && screen.canConnect && supportedProtocol && interactionAllowed(),
                                onClick = {
                                    if (interactionAllowed() && supportedProtocol && !screen.loading.value && screen.canConnect &&
                                        model.providerIdentity?.first == host.localAccountId)
                                        screen.connect(host)
                                }) { Text("Connect") }
                        }
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun ManagedTerminalContent(
    model: TerminalScreenModel,
    commandEditorHost: Any,
    commandEditorResumed: Boolean,
    commandEditorWindowFocused: Boolean,
    busy: Boolean,
    displayError: String?,
    closeTerminal: () -> Unit,
    reconnectTerminal: (String) -> Unit,
    modifier: Modifier = Modifier,
    interactionAllowed: () -> Boolean = { true },
) {
    val screen = model.screen
    val terminalPanes by screen.panes
    val terminalForward = terminalPanes.displayed ?: return
    val selected by screen.selected
    val loading by screen.loading
    val terminalClosed = terminalPanes.displayedClosed
    val forward = terminalForward
    val session = model.pane(forward.id)
    val reader = session.outputReader
    val inputQueue = session.interactiveInput.queue
    val inputState = inputQueue.state
    val retainedInputDraft = session.interactiveInput.retainedDraft
    val recoveredInput by screen.failedReconnectInput
    var reviewInput by remember(session) { mutableStateOf(false) }
    var reviewRecoveredInput by remember(session) { mutableStateOf<RecoveredTerminalPendingInput?>(null) }
    val sessionHost = selected
    val sessionIdentity = sessionHost?.let {
        arrayListOf(forward.id, it.accountId, it.deviceId, it.serviceId, it.tunnelId)
    }
    // Restored saveable values do not validate their previous inputs; save the identity itself.
    var openSessionDetailsIdentity by rememberSaveable(
        forward.id, sessionHost?.accountId, sessionHost?.deviceId,
        sessionHost?.serviceId, sessionHost?.tunnelId,
    ) { mutableStateOf<List<String>?>(null) }
    val sessionDetailsOpen = sessionIdentity != null && openSessionDetailsIdentity == sessionIdentity
    val sessionDetailsFocus = remember(forward.id) { FocusRequester() }
    var restoreSessionDetailsFocus by remember(forward.id) { mutableStateOf(false) }
    LaunchedEffect(forward.id, sessionDetailsOpen) {
        if (!sessionDetailsOpen && restoreSessionDetailsFocus) {
            restoreSessionDetailsFocus = false
            sessionDetailsFocus.requestFocus()
        }
    }
    fun dismissSessionDetails() {
        restoreSessionDetailsFocus = true
        openSessionDetailsIdentity = null
    }
    if (sessionDetailsOpen && sessionHost != null) {
        SessionIdentityDialog(sessionHost, ::dismissSessionDetails)
    }
    val readOutputFocus = remember(reader) { FocusRequester() }
    var restoreReaderFocus by remember(reader) { mutableStateOf(false) }
    LaunchedEffect(reader, reader.showing) {
        if (!reader.showing && restoreReaderFocus) {
            restoreReaderFocus = false
            readOutputFocus.requestFocus()
        }
    }
    fun dismissReader() {
        restoreReaderFocus = true
        reader.dismiss()
    }
    if (reader.showing) OutputReaderDialog(reader, ::dismissReader)

    val currentTerminal = {
        interactionAllowed() &&
            !(sessionIdentity != null && openSessionDetailsIdentity == sessionIdentity) &&
            !reader.showing && !reviewInput && reviewRecoveredInput == null && screen.panes.value.displayed?.id == forward.id &&
            screen.resource(forward.id) === session
    }
    SideEffect {
        session.updateInteractiveHost(commandEditorHost,
            commandEditorResumed && commandEditorWindowFocused && !terminalClosed,
            { currentTerminal() && model.editorFocus.isHostActive(commandEditorHost) })
    }
    DisposableEffect(session, commandEditorHost) {
        onDispose { session.releaseInteractiveHost(commandEditorHost) }
    }
    if (reviewInput) TerminalPendingInputDialog(
        snapshot = TerminalPendingSnapshot(inputQueue.pendingInput(), retainedInputDraft),
        isCurrent = { interactionAllowed() && screen.panes.value.displayed?.id == forward.id &&
            screen.resource(forward.id) === session },
        onDiscard = session::discardInteractiveInput,
        onDismiss = { reviewInput = false },
    )
    reviewRecoveredInput?.let { record ->
        TerminalPendingInputDialog(
            snapshot = record.snapshot,
            isCurrent = { interactionAllowed() && screen.isCurrentRecoveredInput(forward.id, record) },
            onDiscard = { screen.discardRecoveredInput(forward.id, record) },
            onDismiss = { reviewRecoveredInput = null },
        )
    }

    Column(modifier.fillMaxSize(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Column(Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp)) {
            Text(sessionHost?.let { "${it.deviceName.ifBlank { "Device ${shortHostId(it.deviceId)}" }} · ${it.name}" }
                ?: "Terminal", style = MaterialTheme.typography.titleMedium,
                maxLines = 2, overflow = TextOverflow.Ellipsis)
            FlowRow(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                TextButton(enabled = interactionAllowed(), onClick = closeTerminal) { Text("Close shell") }
                TextButton(
                    modifier = Modifier.focusRequester(sessionDetailsFocus),
                    enabled = sessionHost != null && interactionAllowed(),
                    onClick = {
                        if (interactionAllowed() && sessionHost != null && !reader.showing &&
                            screen.panes.value.displayed?.id == forward.id &&
                            screen.selected.value == sessionHost &&
                            screen.resource(forward.id) === session) openSessionDetailsIdentity = sessionIdentity
                    },
                ) { Text("Session details") }
                TextButton(
                    modifier = Modifier.focusRequester(readOutputFocus),
                    enabled = interactionAllowed(),
                    onClick = {
                        if (interactionAllowed() && !sessionDetailsOpen && screen.panes.value.displayed?.id == forward.id &&
                            screen.resource(forward.id) === session) reader.open()
                    },
                ) { Text("Read output") }
                if (session.isPty && (inputState.pending > 0 || retainedInputDraft != null)) {
                    TextButton(enabled = interactionAllowed(), onClick = {
                        if (interactionAllowed() && screen.panes.value.displayed?.id == forward.id &&
                            screen.resource(forward.id) === session) reviewInput = true
                    }) { Text("Review input (${inputState.pending + if (retainedInputDraft != null) 1 else 0})") }
                }
            }
            if (session.isPty) inputState.error?.let { message ->
                Text(message, color = MaterialTheme.colorScheme.error,
                    style = MaterialTheme.typography.bodySmall,
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                if (inputState.canRetry) TextButton(enabled = currentTerminal(), onClick = {
                    if (currentTerminal()) inputQueue.retryRejected()
                }) { Text("Retry unsent input") }
            }
            if (retainedInputDraft != null) Text("Unsent text was kept. Review and copy it, or discard it before entering more input.",
                style = MaterialTheme.typography.bodySmall)
        }
        BoxWithConstraints(Modifier.weight(1f).fillMaxWidth()) {
            // In a short IME/window remainder, command actions take priority; Read output stays available.
            val commandMaxHeight = if (maxHeight < 280.dp) maxHeight else maxHeight / 2
            Column(Modifier.fillMaxSize()) {
            // The fixed actions are measured first; this region receives their finite remainder.
            BoxWithConstraints(Modifier.weight(1f).fillMaxWidth()) {
                val closedFeedbackMaxHeight = maxHeight / 2
                Column(Modifier.fillMaxSize()) {
                    if (terminalClosed) {
                        Surface(
                            modifier = Modifier.fillMaxWidth().heightIn(max = closedFeedbackMaxHeight),
                            tonalElevation = 2.dp,
                        ) {
                            Column(
                                Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(12.dp),
                                verticalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Text("Connection closed", style = MaterialTheme.typography.titleMedium)
                                displayError?.let {
                                    Text(it, color = MaterialTheme.colorScheme.error,
                                        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                                }
                                if (session.commandInput.draft.text.isNotEmpty()) {
                                    TerminalDraftRecovery(
                                        title = "Unsent command",
                                        text = session.commandInput.draft.text,
                                        identity = session,
                                        isCurrent = {
                                            interactionAllowed() && !reader.showing &&
                                                !(sessionIdentity != null && openSessionDetailsIdentity == sessionIdentity) &&
                                                screen.panes.value.displayed?.id == forward.id &&
                                                screen.panes.value.displayedClosed &&
                                                screen.resource(forward.id) === session
                                        },
                                    )
                                    Text("Copy this draft before reconnecting if you need it. A new session starts with an empty command; this draft will not be sent.",
                                        style = MaterialTheme.typography.bodySmall)
                                }
                                screen.failedReconnectDraft.value?.let { draft ->
                                    TerminalDraftRecovery(
                                        title = "Recovered unsent command",
                                        text = draft.text,
                                        identity = draft,
                                        isCurrent = {
                                            interactionAllowed() && !reader.showing &&
                                                !(sessionIdentity != null && openSessionDetailsIdentity == sessionIdentity) &&
                                                screen.isCurrentRecoveredDraft(forward.id, draft)
                                        },
                                        onDiscard = { screen.discardRecoveredDraft(forward.id, draft) },
                                    )
                                    Text("This draft was not sent. Copy this draft if needed, then discard it to reconnect. New sessions start with an empty command. Choosing Close discards both drafts.",
                                        style = MaterialTheme.typography.bodySmall)
                                }
                                recoveredInput?.let { record ->
                                    Text("Input from the failed connection was kept. Review or discard it before reconnecting; it will not be replayed.",
                                        style = MaterialTheme.typography.bodySmall)
                                    TextButton(enabled = interactionAllowed(), onClick = {
                                        if (interactionAllowed() && screen.isCurrentRecoveredInput(forward.id, record))
                                            reviewRecoveredInput = record
                                    }) { Text("Review recovered input") }
                                }
                                if (loading) {
                                    Text("Reconnecting…")
                                    LinearProgressIndicator(Modifier.fillMaxWidth())
                                }
                                Text(if (session.isPty) "PTY terminal session."
                                    else "Command streams only; job control and full-screen apps are unavailable.",
                                    style = MaterialTheme.typography.bodySmall)
                            }
                        }
                    }
                    Box(Modifier.weight(1f).fillMaxWidth()) {
                        // Keep candidate identity at this call site when it becomes visible.
                        listOfNotNull(terminalPanes.visible, terminalPanes.candidate).forEach { pane ->
                            key(pane.id) {
                                XtermTerminalPane(
                                    model.pane(pane.id),
                                    Modifier.fillMaxSize().zIndex(if (terminalPanes.displayed?.id == pane.id) 1f else 0f),
                                    active = terminalPanes.displayed?.id == pane.id,
                                )
                            }
                        }
                    }
                }
            }
            if (terminalClosed) {
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 8.dp),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Button(
                        modifier = Modifier.weight(1f),
                        enabled = interactionAllowed() && !busy && selected != null && screen.failedReconnectDraft.value == null &&
                            recoveredInput == null && screen.panes.value.candidate == null && inputState.pending == 0 && retainedInputDraft == null,
                        onClick = {
                            if (inputQueue.state.pending == 0 && session.interactiveInput.retainedDraft == null &&
                                screen.failedReconnectInput.value == null) reconnectTerminal(forward.id)
                        },
                    ) { Text("Reconnect") }
                    TextButton(modifier = Modifier.weight(1f), enabled = interactionAllowed(), onClick = { closeTerminal() }) { Text("Close") }
                }
            } else if (session.isPty) {
                TerminalInteractiveEditor(
                    input = session.interactiveInput,
                    lease = inputState.lease,
                    enabled = currentTerminal() && inputState.canAccept,
                    restorationEligible = currentTerminal() && !terminalClosed,
                    focus = model.editorFocus,
                    focusHost = commandEditorHost,
                    resumed = commandEditorResumed,
                    windowFocused = commandEditorWindowFocused,
                    isCurrent = currentTerminal,
                    onLocalScroll = session::scrollOutput,
                    modifier = Modifier.fillMaxWidth().heightIn(max = commandMaxHeight),
                    compact = commandMaxHeight < 160.dp,
                    displayError = displayError,
                )
            } else {
                TerminalCommandEditor(
                    input = session.commandInput,
                    focus = model.editorFocus,
                    focusHost = commandEditorHost,
                    resumed = commandEditorResumed,
                    windowFocused = commandEditorWindowFocused,
                    isCurrent = {
                        interactionAllowed() && !(sessionIdentity != null && openSessionDetailsIdentity == sessionIdentity) &&
                            !reader.showing && screen.panes.value.displayed?.id == forward.id &&
                            screen.resource(forward.id) === session
                    },
                    modifier = Modifier.fillMaxWidth().heightIn(max = commandMaxHeight),
                    compact = commandMaxHeight < 160.dp,
                    displayError = displayError,
                )
            }
            }
        }
    }
}

@Composable
internal fun TerminalDraftRecovery(
    title: String,
    text: String,
    identity: Any,
    isCurrent: () -> Boolean,
    onDiscard: (() -> Unit)? = null,
) {
    val context = LocalContext.current
    val clipboard = remember(context) { context.getSystemService(ClipboardManager::class.java) }
    // The complete text is bounded by command admission; derive its preview/size only once per text.
    val preview = remember(text) { terminalDraftPreview(text) }
    var expanded by remember(identity) { mutableStateOf(false) }
    Text(title, style = MaterialTheme.typography.titleSmall)
    Text("${preview.bytes} bytes" + if (preview.truncated && !expanded) " · Preview" else "",
        style = MaterialTheme.typography.labelMedium)
    if (preview.truncated) {
        TextButton(onClick = { if (isCurrent()) expanded = !expanded }) {
            Text(if (expanded) "Hide full draft" else "Show full draft")
        }
    }
    TextButton(onClick = {
        if (isCurrent()) {
            val clip = ClipData.newPlainText("Unsent terminal command", text)
            clip.description.extras = PersistableBundle().apply {
                putBoolean("android.content.extra.IS_SENSITIVE", true)
            }
            clipboard?.setPrimaryClip(clip)
        }
    }) { Text("Copy full draft") }
    if (onDiscard != null) {
        TextButton(onClick = { if (isCurrent()) onDiscard() }) { Text("Discard recovered draft") }
    }
    SelectionContainer {
        Text(if (expanded || !preview.truncated) text else preview.text + "…",
            style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
    }
}

@Composable
private fun TerminalPendingInputDialog(
    snapshot: TerminalPendingSnapshot,
    isCurrent: () -> Boolean,
    onDiscard: () -> Unit,
    onDismiss: () -> Unit,
) {
    val context = LocalContext.current
    val clipboard = remember(context) { context.getSystemService(ClipboardManager::class.java) }
    val pending = snapshot.entries
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Review pending input") },
        text = {
            LazyColumn(Modifier.heightIn(max = 360.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                item {
                    Text("Input from an interrupted session is never replayed automatically. Discarding cannot undo input already delivered.")
                    if (snapshot.isEmpty) Text("No pending input.")
                }
                snapshot.retainedDraft?.let { draft -> item {
                    TerminalDraftRecovery(
                        title = "Unsent text",
                        text = draft,
                        identity = snapshot,
                        isCurrent = isCurrent,
                    )
                }
                }
                items(pending, key = { it.id }) { item ->
                    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text(when (item.status) {
                            TerminalPendingStatus.Queued -> "Queued"
                            TerminalPendingStatus.Dispatched -> "Awaiting confirmation"
                            TerminalPendingStatus.Rejected -> "Not sent"
                            TerminalPendingStatus.Unknown -> "Delivery uncertain"
                        }, style = MaterialTheme.typography.labelLarge)
                        val text = when (val action = item.action) {
                            is TerminalInputAction.Commit -> action.text
                            is TerminalInputAction.Paste -> action.text
                            is TerminalInputAction.Key -> null
                        }
                        if (text != null) {
                            SelectionContainer {
                                Text(text.take(1024) + if (text.length > 1024) "…" else "",
                                    fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
                            }
                            TextButton(enabled = isCurrent(), onClick = {
                                if (isCurrent()) {
                                    val clip = ClipData.newPlainText("Pending terminal input", text)
                                    clip.description.extras = PersistableBundle().apply {
                                        putBoolean("android.content.extra.IS_SENSITIVE", true)
                                    }
                                    clipboard?.setPrimaryClip(clip)
                                }
                            }) { Text("Copy full text") }
                        } else {
                            val key = item.action as TerminalInputAction.Key
                            Text(listOfNotNull(if (key.ctrl) "Ctrl" else null, if (key.alt) "Alt" else null,
                                if (key.shift) "Shift" else null, if (key.meta) "Meta" else null, key.key).joinToString(" + "),
                                style = MaterialTheme.typography.bodySmall)
                        }
                    }
                }
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("Close") } },
        dismissButton = {
            TextButton(enabled = !snapshot.isEmpty && isCurrent(), onClick = {
                if (isCurrent()) { onDiscard(); onDismiss() }
            }) { Text("Discard pending input") }
        },
    )
}

internal fun shortHostId(value: String): String {
    val end = value.offsetByCodePoints(0, minOf(8, value.codePointCount(0, value.length)))
    return value.substring(0, end) + if (end < value.length) "…" else ""
}

@Composable
internal fun SessionIdentityDialog(host: HostRecord, onDismiss: () -> Unit) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Session details") },
        text = {
            SelectionContainer {
                Column(
                    Modifier.heightIn(max = 360.dp).verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Text("Shell\n${host.name}\n\nDevice\n${host.deviceName}")
                    Text(
                        "Account ID\n${host.accountId}\n\nDevice ID\n${host.deviceId}\n\nService ID\n${host.serviceId}",
                        style = MaterialTheme.typography.bodySmall,
                        fontFamily = FontFamily.Monospace,
                    )
                }
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("Close") } },
    )
}

@Composable
internal fun OutputReaderDialog(reader: TerminalOutputReader, onDismiss: () -> Unit) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Recent output") },
        text = {
            Column(
                Modifier.heightIn(max = 360.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Text("A snapshot of recent output. Refresh to update it.")
                reader.snapshot?.let { snapshot ->
                    if (snapshot.truncated) Text("Some earlier or long output is omitted.")
                    if (snapshot.text.isEmpty()) Text(if (snapshot.truncated) "No output in this snapshot." else "No output yet.")
                    else SelectionContainer {
                        Text(snapshot.text, fontFamily = FontFamily.Monospace)
                    }
                }
                if (reader.waiting) {
                    Text("Reading output…")
                    LinearProgressIndicator(Modifier.fillMaxWidth())
                }
                reader.error?.let {
                    Text(it, color = MaterialTheme.colorScheme.error,
                        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                }
            }
        },
        confirmButton = {
            TextButton(enabled = !reader.occupied, onClick = reader::refresh) { Text("Refresh") }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Close") } },
    )
}
