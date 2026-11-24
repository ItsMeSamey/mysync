package com.smallthingz.centeral

import android.app.Activity
import android.os.SystemClock
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.relocation.BringIntoViewRequester
import androidx.compose.foundation.relocation.bringIntoViewRequester
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.FilterChip
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.layout.boundsInWindow
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.role
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import com.smallthingz.centeral.network.AndroidExitHostControls
import com.smallthingz.centeral.network.AndroidExitHostLifecycle
import com.smallthingz.centeral.network.CenteralVpnController
import com.smallthingz.centeral.network.VpnStatus
import com.smallthingz.centeral.network.VpnOwner
import com.smallthingz.centeral.network.VpnSystemDnsReview
import com.smallthingz.centeral.transfer.TransferAccountTransition

@Composable
internal fun ConnectionCleanupNotice(state: TransferAccountTransition, onRetry: () -> Unit) {
    if (!state.cleanupPending) return
    val running = state.cleanupRunning || state.operation != null
    Card(Modifier.fillMaxWidth().padding(12.dp).semantics { liveRegion = LiveRegionMode.Polite }) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(when {
                state.cleanupRunning -> "Finishing connection cleanup"
                state.operation != null -> "Applying account change"
                else -> "Connection cleanup needs attention"
            },
                style = MaterialTheme.typography.titleSmall)
            Text("Other account actions will be available when this finishes.",
                style = MaterialTheme.typography.bodySmall)
            if (running) LinearProgressIndicator(Modifier.fillMaxWidth())
            if (state.canRetryCleanup) OutlinedButton(onClick = onRetry) { Text("Retry cleanup") }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun NetworkWorkspace(
    tunnels: BuiltInTunnelModel,
    internet: InternetRoutingModel,
    binding: BuiltInTunnelBinding,
    enabled: Boolean,
    onOpenDevices: () -> Unit,
    onOpenPeople: () -> Unit,
    modifier: Modifier = Modifier,
    vpnStatus: StateFlow<VpnStatus> = CenteralVpnController.status,
) {
    val internetSelected by internet.internetSelected.collectAsState()
    Column(modifier.fillMaxSize()) {
        FlowRow(modifier = Modifier.selectableGroup(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            TextButton(onClick = { internet.selectInternet(false) },
                modifier = Modifier.semantics { selected = !internetSelected; role = Role.Tab },
                colors = ButtonDefaults.textButtonColors(
                    containerColor = if (!internetSelected) MaterialTheme.colorScheme.secondaryContainer else Color.Transparent,
                    contentColor = if (!internetSelected) MaterialTheme.colorScheme.onSecondaryContainer else MaterialTheme.colorScheme.primary),
            ) { Text("Tunnels") }
            TextButton(onClick = { internet.selectInternet(true) },
                modifier = Modifier.semantics { selected = internetSelected; role = Role.Tab },
                colors = ButtonDefaults.textButtonColors(
                    containerColor = if (internetSelected) MaterialTheme.colorScheme.secondaryContainer else Color.Transparent,
                    contentColor = if (internetSelected) MaterialTheme.colorScheme.onSecondaryContainer else MaterialTheme.colorScheme.primary),
            ) { Text("Internet") }
        }
        Box(Modifier.weight(1f).fillMaxWidth()) {
            if (internetSelected) InternetRoutingContent(internet, enabled, onOpenDevices, onOpenPeople, vpnStatus)
            else BuiltInTunnels(tunnels, binding, enabled, Modifier.fillMaxSize())
        }
    }
}

/** The ActivityResult registration lives outside navigation so hide/return cannot lose its callback. */
@Composable
internal fun InternetConsentHost(model: InternetRoutingModel) {
    val context = LocalContext.current
    val state by model.state.collectAsState()
    var launchedId by rememberSaveable { mutableStateOf<String?>(null) }
    val launcher = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val id = launchedId
        launchedId = null
        if (id != null) model.consentResult(id, result.resultCode == Activity.RESULT_OK)
    }
    LaunchedEffect(state.consent?.id, state.loading) {
        val pending = state.consent ?: return@LaunchedEffect
        if (state.loading) return@LaunchedEffect
        val request = model.claimConsent(pending.id) ?: return@LaunchedEffect
        try {
            val intent = CenteralVpnController.prepare(context)
            if (intent == null) model.consentResult(request.id, true)
            else {
                launchedId = request.id // Retain the delivery binding before invoking the system UI.
                launcher.launch(intent)
            }
        } catch (_: Exception) {
            launchedId = null
            model.consentLaunchFailed(request.id)
        }
    }
}

private data class InternetPickerReveal(
    val roster: InternetChoices,
    val target: InternetDevice,
    val report: InternetHostObservation?,
    val returnCheckFocus: Boolean = false,
)

private data class InternetConnectionReview(
    val owner: VpnOwner,
    val device: InternetDevice,
    val privateNetwork: Boolean,
    val requireIpv6: Boolean,
    val systemDns: VpnSystemDnsReview?,
)

private fun InternetDevice.pickerKey(): String = "$account:$device"

private fun Rect.fullyContains(other: Rect): Boolean = other.width > 0 && other.height > 0 &&
    left <= other.left && top <= other.top && right >= other.right && bottom >= other.bottom

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun InternetRoutingContent(
    model: InternetRoutingModel,
    enabled: Boolean,
    onOpenDevices: () -> Unit,
    onOpenPeople: () -> Unit,
    vpnStatus: StateFlow<VpnStatus>,
    hostStatus: StateFlow<AndroidExitHostLifecycle.State?> = CenteralVpnController.exitHostStatus,
    hostError: StateFlow<AndroidExitHostEntryError?> = AndroidExitHostEntry.error,
    startHost: ((InternetChoices) -> Unit)? = null,
) {
    val state by model.state.collectAsState()
    val status by vpnStatus.collectAsState()
    var hostPresentation by remember(hostStatus, hostError) { mutableStateOf(hostStatus.value to hostError.value) }
    LaunchedEffect(hostStatus, hostError) {
        combine(hostStatus, hostError) { _, _ -> Unit }.collect {
            hostPresentation = hostStatus.value to hostError.value
        }
    }
    val (exitHost, exitHostError) = hostPresentation
    val exitHostContext = LocalContext.current
    val exitHostIdle = exitHost == null || exitHost == AndroidExitHostLifecycle.State.Stopped || exitHost is AndroidExitHostLifecycle.State.Unavailable
    val exitHostProblem = exitHostError?.forChoices(state.choices)?.takeIf { exitHostIdle && it.isNotBlank() }
    val exitHostFirst = !exitHostIdle || exitHost is AndroidExitHostLifecycle.State.Unavailable || exitHostProblem != null
    var selectedAccount by rememberSaveable(state.binding) { mutableStateOf<String?>(null) }
    var selectedDevice by rememberSaveable(state.binding) { mutableStateOf<String?>(null) }
    var requireIpv6 by rememberSaveable(state.binding, selectedAccount, selectedDevice) { mutableStateOf(false) }
    var privateNetwork by rememberSaveable(state.binding) { mutableStateOf(false) }
    var connectionReview by remember(state.binding) { mutableStateOf<InternetConnectionReview?>(null) }
    val reviewOpen = connectionReview != null
    val choices = state.choices?.devices.orEmpty()
    val selected = choices.singleOrNull { it.account == selectedAccount && it.device == selectedDevice }
    val hostObservation = state.hostObservation?.takeIf { it.device == selected && it.owner == state.choices?.owner }
    val stopped = status is VpnStatus.Stopped || status is VpnStatus.Failed
    val canRequest = enabled && !state.loading && !state.pendingCleanup && state.consent == null && stopped && exitHostIdle
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val localDevice = state.choices?.localDevice
    val selectedAvailability = currentHostAvailability(hostObservation)
    val systemDns = hostObservation?.review(localDevice, SystemClock.elapsedRealtime())
        .takeIf { selectedAvailability == InternetHostAvailability.Accepting }
    val canCheckDevices = canRequest && !reviewOpen && localDevice != null && choices.any {
        it.device != localDevice && it.account.equals(state.choices?.owner?.account, true)
    }
    val listState = rememberLazyListState()
    val sweepReport = state.deviceSweep?.accepting.takeIf { canCheckDevices && !state.checkingDevices }
    val sweepAvailability = currentHostAvailability(sweepReport)
    val candidate = sweepReport?.takeIf { report ->
        sweepAvailability == InternetHostAvailability.Accepting && report.owner == state.choices?.owner &&
            choices.singleOrNull { it.account == report.device.account && it.device == report.device.device } == report.device
    }
    var viewport by remember { mutableStateOf(Rect.Zero) }
    var candidateBounds by remember(state.choices, candidate) { mutableStateOf<Rect?>(null) }
    var pendingReveal by remember { mutableStateOf<InternetPickerReveal?>(null) }
    var readyForReveal by remember { mutableStateOf<InternetPickerReveal?>(null) }
    var revealStartedHost by remember(state.binding, state.choices?.owner, localDevice, enabled) { mutableStateOf(false) }
    LaunchedEffect(revealStartedHost, exitHostFirst) {
        if (revealStartedHost) {
            revealStartedHost = false
            if (exitHostFirst && lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)) {
                listState.requestScrollToItem(0)
            }
        }
    }
    var lastLocated by remember(state.binding, state.choices) { mutableStateOf<InternetPickerReveal?>(null) }
    var restoreCheckFocus by remember { mutableStateOf(false) }
    val currentUi by rememberUpdatedState(enabled && !reviewOpen)
    val firstChoice = 2 + (if (exitHostFirst) 1 else 0) + (if (state.loading) 1 else 0) + (if (state.error != null) 1 else 0) +
        (if (canCheckDevices) 1 else 0)
    fun revealCurrent(reveal: InternetPickerReveal): Boolean {
        val live = model.state.value
        val network = vpnStatus.value
        if (!currentUi || !lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED) ||
            live.choices != reveal.roster || live.loading || live.pendingCleanup || live.consent != null ||
            (network !is VpnStatus.Stopped && network !is VpnStatus.Failed)) return false
        val report = reveal.report ?: return true
        return !live.checkingDevices && live.deviceSweep?.accepting == report &&
            report.current(SystemClock.elapsedRealtime()) == InternetHostAvailability.Accepting
    }
    fun finishReveal(reveal: InternetPickerReveal, reached: Boolean) {
        if (pendingReveal != reveal) return
        if (reveal.returnCheckFocus && !reached && listState.layoutInfo.visibleItemsInfo.any { it.key == "device-sweep" }) {
            restoreCheckFocus = true
        }
        pendingReveal = null
        readyForReveal = null
    }
    fun cancelReview() {
        connectionReview = null
        lastLocated?.takeIf { it.target == selected }?.let { pendingReveal = it.copy(report = null, returnCheckFocus = false) }
    }
    LaunchedEffect(pendingReveal, state.choices, firstChoice) {
        val reveal = pendingReveal ?: return@LaunchedEffect
        val index = choices.indexOf(reveal.target)
        if (index < 0 || !revealCurrent(reveal)) {
            finishReveal(reveal, reached = false)
            return@LaunchedEffect
        }
        listState.scrollToItem(firstChoice + index)
        if (revealCurrent(reveal)) readyForReveal = reveal else finishReveal(reveal, reached = false)
    }
    DisposableEffect(model, lifecycle, canCheckDevices) {
        fun update() = model.setDeviceSweepVisible(canCheckDevices && lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED))
        val observer = LifecycleEventObserver { _, _ -> update() }
        lifecycle.addObserver(observer)
        update()
        onDispose {
            lifecycle.removeObserver(observer)
            model.setDeviceSweepVisible(false)
        }
    }
    LaunchedEffect(model, lifecycle, selected, state.choices, enabled, stopped, state.consent, state.pendingCleanup) {
        if (selected == null || !enabled || !stopped || state.consent != null || state.pendingCleanup) {
            model.selectHostObservation(null)
            return@LaunchedEffect
        }
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            model.selectHostObservation(selected)
            try {
                while (isActive) {
                    model.refreshHostObservation()
                    delay(1_000)
                }
            } finally { model.selectHostObservation(null) }
        }
    }
    LaunchedEffect(model, state.binding, state.loading) {
        if (!state.loading && state.autoLoad && state.choices == null && state.error == null) model.refresh()
    }
    LaunchedEffect(status) {
        if (status is VpnStatus.Stopped || status is VpnStatus.CleanupPending || status is VpnStatus.Failed) model.refresh()
    }

    val hostCard: @Composable () -> Unit = {
        Card(Modifier.fillMaxWidth(),
            colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow)) {
            AndroidExitHostControls(exitHost, canRequest && state.choices?.localDevice != null,
                problem = exitHostProblem,
                enable = {
                    state.choices?.let { choice ->
                        val previousHost = hostStatus.value
                        if (startHost == null) AndroidExitHostEntry.enable(exitHostContext, choice) else startHost(choice)
                        hostPresentation = hostStatus.value to hostError.value
                        if (!exitHostFirst && (hostPresentation.first != previousHost || hostPresentation.second?.forChoices(choice) != null)) {
                            // Start reserves the host (or reports an entry error) before returning.
                            pendingReveal = null
                            readyForReveal = null
                            restoreCheckFocus = false
                            revealStartedHost = true
                        }
                    }
                },
                acceptTransport = CenteralVpnController::exitHostAccept,
                review = CenteralVpnController::exitHostReview,
                confirm = CenteralVpnController::exitHostConfirm,
                dismiss = CenteralVpnController::exitHostDismiss,
                stop = CenteralVpnController::stopExitHost,
                retryCleanup = CenteralVpnController::retryExitHostCleanup,
                modifier = Modifier.padding(16.dp))
        }
    }
    LazyColumn(Modifier.fillMaxSize().padding(vertical = 12.dp)
        .onGloballyPositioned { viewport = it.boundsInWindow() },
        state = listState, verticalArrangement = Arrangement.spacedBy(16.dp)) {
        if (exitHostFirst) item(key = "exit-host") { hostCard() }
        item {
            Card(Modifier.fillMaxWidth(),
                colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow)) {
                Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(statusTitle(status), style = MaterialTheme.typography.titleMedium,
                        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                    when (val current = status) {
                        is VpnStatus.MeshConnected -> Text(if (current.deviceNames)
                            "Selected device routes and device-name DNS are active. Other DNS uses Android’s resolver on the current network. Internet routing is unchanged."
                            else "Only the selected device host routes use Centeral. Internet routing and DNS are unchanged.")
                        is VpnStatus.SubnetConnected -> Text("Only the approved IPv4 prefix ${current.prefix} uses Centeral. Internet routing and DNS are unchanged.")
                        is VpnStatus.Connected -> Text("${if (current.dualStack) "IPv4 and IPv6" else "IPv4"} internet traffic is using the approved device. Centeral's own connections stay on the underlying network.")
                        is VpnStatus.Suspended -> Text("Traffic remains blocked by the VPN while its connection is unavailable. Stop explicitly to restore normal routing.")
                        is VpnStatus.Connecting -> Text("Waiting for the selected device and Android. A request is not a connected VPN.")
                        is VpnStatus.AwaitingDnsApproval -> Text("Review the selected device's DNS service before routing starts.")
                        is VpnStatus.CleanupPending -> Text(current.reason)
                        is VpnStatus.Failed -> Text(current.reason)
                        else -> Text("Your internet connection is using its normal route.")
                    }
                    Text(when (status) {
                        is VpnStatus.MeshConnected -> "IPv4 device connections only. Other IPv4 and IPv6 traffic keeps its normal routing."
                        is VpnStatus.SubnetConnected -> "Only the approved IPv4 prefix uses Centeral. Other IPv4 and IPv6 traffic keeps its normal routing."
                        else -> "While connected, IPv6 is blocked unless you require it and the exit device offers it. Always-on and lockdown are unavailable."
                    },
                        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        if (!stopped || state.consent != null || state.loading) OutlinedButton(onClick = model::stop) {
                            Text(if (stopped && state.consent == null) "Cancel request" else "Stop")
                        }
                        if ((status as? VpnStatus.Suspended)?.allowRetry == true) {
                            OutlinedButton(onClick = model::reconnect, enabled = enabled && !state.loading) { Text("Retry connection") }
                        }
                        if ((stopped && state.pendingCleanup) || status is VpnStatus.CleanupPending) {
                            OutlinedButton(onClick = model::retryCleanup, enabled = enabled) { Text("Retry cleanup") }
                        }
                        OutlinedButton(onClick = model::refresh, enabled = enabled && !state.loading && state.consent == null) { Text("Refresh devices") }
                    }
                }
            }
        }
        if (state.loading) item { LinearProgressIndicator(Modifier.fillMaxWidth()) }
        state.error?.let { error -> item {
            Card(Modifier.fillMaxWidth(),
                colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow)) {
                Column(Modifier.padding(16.dp)) {
                    Text(error, color = MaterialTheme.colorScheme.error, modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                    TextButton(onClick = model::dismissError) { Text("Dismiss") }
                }
            }
        } }
        item {
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text("Use another device's internet", style = MaterialTheme.typography.titleMedium)
                Text("Choose a connected device with Internet sharing enabled. Its owner must approve your request.",
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        if (choices.isEmpty() && !state.loading) item {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text("No connected devices. Connect a device or person, then refresh.",
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(onClick = onOpenDevices, enabled = enabled) { Text("Devices") }
                    TextButton(onClick = onOpenPeople, enabled = enabled) { Text("People") }
                }
            }
        }
        if (canCheckDevices) item(key = "device-sweep") {
            fun needsReveal(device: InternetDevice): Boolean {
                if (viewport.width <= 0 || viewport.height <= 0) return false
                if (listState.layoutInfo.visibleItemsInfo.none { it.key == device.pickerKey() }) return true
                // Wait for a live measurement if the exact item is already attached. Adding Find
                // before that measurement could itself push a visible Choose out of the viewport.
                return candidateBounds?.let { !viewport.fullyContains(it) } == true
            }
            val reveal = candidate?.takeIf { needsReveal(it.device) && pendingReveal == null }
            InternetDeviceSweepControls(state.deviceSweep, state.checkingDevices, state.deviceSweepUnavailable,
                candidate?.device, reveal?.device, pendingReveal != null, viewport, restoreCheckFocus,
                model::checkMyDevices, { restoreCheckFocus = false }) { hadFocus ->
                val roster = state.choices
                if (roster == null || reveal == null) false
                else {
                    val request = InternetPickerReveal(roster, reveal.device, reveal, hadFocus)
                    (revealCurrent(request) && needsReveal(reveal.device)).also { accepted ->
                        if (accepted) pendingReveal = request
                    }
                }
            }
        }
        items(choices, key = InternetDevice::pickerKey) { device ->
            val chooseFocus = remember { FocusRequester() }
            val chooseBounds = remember { BringIntoViewRequester() }
            val rowReveal = readyForReveal?.takeIf { it.target == device && it == pendingReveal }
            LaunchedEffect(rowReveal) {
                if (rowReveal == null) return@LaunchedEffect
                if (revealCurrent(rowReveal)) {
                    chooseBounds.bringIntoView()
                    if (revealCurrent(rowReveal)) {
                        val focused = chooseFocus.requestFocus()
                        if (rowReveal.report != null) lastLocated = rowReveal
                        finishReveal(rowReveal, reached = focused || !rowReveal.returnCheckFocus)
                        return@LaunchedEffect
                    }
                }
                finishReveal(rowReveal, reached = false)
            }
            val measuredTarget = if (candidate?.device == device) Modifier.onGloballyPositioned {
                candidateBounds = it.boundsInWindow(clipBounds = false)
            } else Modifier
            Card(Modifier.fillMaxWidth(),
                colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow)) {
                Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    Text(device.name, style = MaterialTheme.typography.titleMedium)
                    Text(device.accountName, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    Text("Device ${device.device.take(8)}…", style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant)
                    if (device == selected) InternetHostAvailabilityLabel(hostObservation)
                    FilterChip(selected = device == selected, enabled = canRequest,
                        modifier = Modifier.focusRequester(chooseFocus).bringIntoViewRequester(chooseBounds)
                            .then(measuredTarget).semantics { contentDescription = if (device == selected)
                            "Selected device ${device.name}, ${device.accountName}, device ${device.device}"
                            else "Choose ${device.name}, ${device.accountName}, device ${device.device}" },
                        onClick = { selectedAccount = device.account; selectedDevice = device.device },
                        label = { Text(if (device == selected) "Selected" else "Choose device") })
                }
            }
        }
        if (choices.isNotEmpty()) item {
            if (systemDns == null) {
                Row(Modifier.fillMaxWidth().toggleable(value = privateNetwork, enabled = canRequest,
                    role = Role.Checkbox, onValueChange = { privateNetwork = it }).semantics(mergeDescendants = true) {}) {
                    Checkbox(checked = privateNetwork, enabled = canRequest, onCheckedChange = null)
                    Column(Modifier.padding(top = 12.dp)) {
                        Text("Also request its local network")
                        Text("Requires separate approval. Internet-only is the default.", style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
                Row(Modifier.fillMaxWidth().toggleable(value = requireIpv6, enabled = canRequest && selected != null,
                    role = Role.Checkbox, onValueChange = { requireIpv6 = it }).semantics(mergeDescendants = true) {}) {
                    Checkbox(checked = requireIpv6, enabled = canRequest && selected != null, onCheckedChange = null)
                    Text("Require IPv6 as well as IPv4", modifier = Modifier.padding(top = 12.dp))
                }
            } else Text("The selected exit device offers IPv4 internet routing with Android system DNS.")
            Button(onClick = {
                val roster = state.choices ?: return@Button
                val device = selected ?: return@Button
                val dns = hostObservation?.review(roster.localDevice, SystemClock.elapsedRealtime())
                connectionReview = InternetConnectionReview(roster.owner, device,
                    privateNetwork = dns == null && privateNetwork, requireIpv6 = dns == null && requireIpv6, systemDns = dns)
            }, enabled = canRequest && selected != null) { Text("Review connection") }
        }
        if (!exitHostFirst) item(key = "exit-host") { hostCard() }
    }
    connectionReview?.let { review ->
        var expiredAtClick by remember(review) { mutableStateOf(false) }
        val current = !expiredAtClick && review.owner == state.choices?.owner && review.device == selected && review.systemDns == systemDns
        AlertDialog(onDismissRequest = ::cancelReview, title = { Text("Request internet access?") },
            text = { Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(review.device.name)
                Text(review.device.accountName)
                InternetHostAvailabilityLabel(hostObservation)
                Text(if (review.privateNetwork) "Request internet and local-network access." else "Request internet access only.")
                review.systemDns?.let { Text("Use the selected exit device's Android system DNS. Tunnel DNS address ${it.offer.endpoint}.") }
                if (!current) Text("The selected device or DNS offer changed. Cancel and review the connection again.")
                Text("Android will ask for VPN permission if needed. The selected device's owner must approve your request.")
                Text(if (review.requireIpv6) "Connect only if the exit offers both IPv4 and IPv6." else "Route IPv4 and block IPv6.")
                Text("Centeral itself stays on the underlying network.")
                Text("Account ${review.device.account}", style = MaterialTheme.typography.bodySmall)
                Text("Device ${review.device.device}", style = MaterialTheme.typography.bodySmall)
            } },
            confirmButton = { TextButton(enabled = canRequest && current, onClick = {
                val liveOffer = hostObservation?.review(localDevice, SystemClock.elapsedRealtime())
                if (liveOffer == review.systemDns) {
                    connectionReview = null
                    model.request(review.device, review.privateNetwork, review.requireIpv6, review.systemDns, review.owner)
                } else expiredAtClick = true
            }) { Text("Request access") } },
            dismissButton = { TextButton(onClick = ::cancelReview) { Text("Cancel") } })
    }
    val dns = status as? VpnStatus.AwaitingDnsApproval
    if (dns != null) {
        AlertDialog(onDismissRequest = model::stop, title = {
            Text(if (dns.systemProxy) "Use the selected exit device's Android system DNS?" else "Use this device's DNS service?")
        },
            text = { Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                if (dns.systemProxy) {
                    Text("The approved device will resolve requests with Android system DNS.")
                    Text("Tunnel DNS address ${dns.resolvers.single()}. TCP and UDP port 53 only.")
                } else {
                    Text("The approved device offers these DNS resolvers:")
                    dns.resolvers.forEach { Text(it) }
                    Text("Allow DNS requests only, on TCP and UDP port 53. This does not grant other access to the device's private network.")
                }
            } },
            confirmButton = { TextButton(onClick = { model.approveDns(dns.token) }, enabled = enabled) { Text("Allow DNS") } },
            dismissButton = { TextButton(onClick = model::stop) { Text("Stop connection") } })
    }
}

@Composable
private fun InternetDeviceSweepControls(result: InternetDeviceSweepResult?, checking: Boolean, unavailable: Boolean,
    candidate: InternetDevice?, findTarget: InternetDevice?, locating: Boolean, viewport: Rect,
    restoreCheckFocus: Boolean, check: () -> Unit, consumeRestore: () -> Unit, find: (Boolean) -> Boolean,
) {
    val checkFocus = remember { FocusRequester() }
    var checkBounds by remember { mutableStateOf(Rect.Zero) }
    var findFocused by remember { mutableStateOf(false) }
    val returnFocus = (findTarget == null && !locating && findFocused) || restoreCheckFocus
    LaunchedEffect(returnFocus) {
        if (returnFocus) {
            if (!checking && !unavailable && viewport.fullyContains(checkBounds)) checkFocus.requestFocus()
            consumeRestore()
        }
    }
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        OutlinedButton(onClick = check, enabled = !checking && !unavailable,
            modifier = Modifier.focusRequester(checkFocus).onGloballyPositioned { checkBounds = it.boundsInWindow(clipBounds = false) }) {
            Text(if (result != null && result.checked > 0 && result.checked < result.total) "Check next devices" else "Check my devices")
        }
        val progress = when {
            checking -> "Checking sharing status for your connected devices…"
            unavailable -> "Sharing status could not be checked. Refresh devices, then start a new check."
            result?.let { it.total > 0 && it.checked == 0 } == true -> "Sharing status checks could not start. Try again."
            result?.total == 0 -> "No connected linked devices to check."
            result != null -> "Device checks: ${result.checked} of ${result.total}"
            else -> null
        }
        if (progress != null) Text(progress, modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        if (!checking && result != null && result.checked > 0) {
            Text(candidate?.let { "Accepting requests · ${it.name} · Device ${it.device.take(8)}…" }
                ?: "No device is currently confirmed to accept requests.",
                style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            if (findTarget != null) OutlinedButton(onClick = {
                if (find(findFocused)) findFocused = false
            },
                modifier = Modifier.onFocusChanged { findFocused = it.isFocused }.semantics {
                    contentDescription = "Find ${findTarget.name}, ${findTarget.accountName}, device ${findTarget.device} in list"
                }) { Text("Find ${findTarget.name} in list") }
        }
    }
}

@Composable
private fun currentHostAvailability(report: InternetHostObservation?): InternetHostAvailability {
    var now by remember(report) { mutableStateOf(SystemClock.elapsedRealtime()) }
    LaunchedEffect(report) {
        report?.let {
            delay((it.expiresAtMillis - SystemClock.elapsedRealtime()).coerceAtLeast(0))
            now = SystemClock.elapsedRealtime()
        }
    }
    return report?.current(maxOf(now, SystemClock.elapsedRealtime())) ?: InternetHostAvailability.Unknown
}

@Composable
private fun InternetHostAvailabilityLabel(report: InternetHostObservation?) {
    Text(currentHostAvailability(report).label,
        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    Text("Status received here expires quickly and may lag behind the device. Each request still needs approval.",
        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
}

private fun statusTitle(status: VpnStatus): String = when (status) {
    is VpnStatus.Stopped -> "Not routing"
    is VpnStatus.Connecting -> "Connecting…"
    is VpnStatus.Connected -> "Routing through the approved device"
    is VpnStatus.MeshConnected -> "Selected device routes active"
    is VpnStatus.SubnetConnected -> "Approved network route active"
    is VpnStatus.Suspended -> "Connection interrupted — traffic blocked"
    is VpnStatus.AwaitingDnsApproval -> "DNS approval needed"
    is VpnStatus.CleanupPending -> "Cleanup needs attention"
    is VpnStatus.Failed -> "Connection unavailable"
}
