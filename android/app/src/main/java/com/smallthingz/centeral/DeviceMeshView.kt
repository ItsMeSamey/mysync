package com.smallthingz.centeral

import android.app.Activity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.Card
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.Alignment
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import com.smallthingz.centeral.network.CenteralVpnController
import com.smallthingz.centeral.network.VpnStatus
import com.smallthingz.centeral.network.endpointDnsUpstreamAvailable
import com.smallthingz.centeral.network.endpointDeviceHostname
import kotlinx.coroutines.delay

/** Kept outside navigation so normal Android consent returns to its original request. */
@Composable
internal fun DeviceMeshConsentHost(model: DeviceMeshModel) {
    val context = LocalContext.current
    val state by model.state.collectAsState()
    var launched by rememberSaveable { mutableStateOf<String?>(null) }
    val launcher = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val id = launched; launched = null
        if (id != null) model.consentResult(id, result.resultCode == Activity.RESULT_OK)
    }
    LaunchedEffect(state.consent?.id, state.busy) {
        val pending = state.consent ?: return@LaunchedEffect
        if (state.busy) return@LaunchedEffect
        val request = model.claimConsent(pending.id) ?: return@LaunchedEffect
        try {
            val intent = CenteralVpnController.prepare(context)
            if (intent == null) model.consentResult(request.id, true)
            else { launched = request.id; launcher.launch(intent) }
        } catch (_: Exception) { launched = null; model.consentLaunchFailed(request.id) }
    }
    // Observation only. No restored screen, completed receipt or timer sets requestedStart.
    LaunchedEffect(state.hasOriginalOwner, state.review, state.subnet?.review, state.consent, state.phase) {
        if (!state.hasOriginalOwner || state.review != null || state.subnet?.review != null || state.consent != null || state.phase == "closed") return@LaunchedEffect
        while (true) { delay(1_000); model.refresh() }
    }
    val vpn by CenteralVpnController.status.collectAsState()
    val nativeOwned = vpn != VpnStatus.Stopped && state.owner?.let { CenteralVpnController.meshStatus(it) } != null
    state.review?.let { review ->
        DeviceMeshReviewDialog(review, state.busy, nativeOwned || state.reviewNeedsDisconnect,
            onCancel = model::cancelReview, onConfirm = model::confirm, onStop = model::stop, deviceNames = state.deviceNames)
    }
    state.subnet?.review?.let { review ->
        SubnetReviewDialog(review, state.busy, model::cancelSubnetReview, model::confirmSubnetReview)
    }
}

@Composable
internal fun MeshIdentityRows(
    devices: List<MeshDeviceUi>,
    addresses: Map<String, String> = emptyMap(),
    statusFor: ((MeshDeviceUi) -> String)? = null,
) {
    val counts = devices.groupingBy { it.name }.eachCount()
    devices.forEach { device ->
        androidx.compose.runtime.key(device.id) {
            var details by remember(device.id) { mutableStateOf(false) }
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(device.name, style = MaterialTheme.typography.titleSmall)
                if (device.platform.isNotBlank()) Text(device.platform, style = MaterialTheme.typography.bodySmall)
                if (counts[device.name] != 1 || device.name in listOf("Unnamed device", "Device unavailable"))
                    Text("ID ${device.id.take(12)}", style = MaterialTheme.typography.bodySmall)
                addresses[device.id]?.let { address ->
                    Text("Device address", style = MaterialTheme.typography.labelMedium)
                    SelectionContainer { Text(address, style = MaterialTheme.typography.bodyMedium) }
                }
                statusFor?.invoke(device)?.let { Text(it, style = MaterialTheme.typography.bodyMedium) }
                TextButton(onClick = { details = !details }, modifier = Modifier.heightIn(min = 48.dp)) {
                    Text(if (details) "Hide ID ${device.id.take(12)}" else "Show ID ${device.id.take(12)}")
                }
                if (details) SelectionContainer { Text(device.id, style = MaterialTheme.typography.bodySmall) }
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun DeviceMeshReviewDialog(
    review: MeshReviewUi,
    busy: Boolean,
    nativeOwned: Boolean,
    onCancel: () -> Unit,
    onConfirm: () -> Unit,
    onStop: () -> Unit,
    deviceNames: Boolean = false,
) {
    val stops = nativeOwned || review.stops.isNotEmpty()
    AlertDialog(onDismissRequest = { if (!busy) onCancel() },
        title = { Text("Connect selected devices") },
        text = {
            Column(Modifier.heightIn(max = 320.dp).verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text("Devices to connect", style = MaterialTheme.typography.labelLarge)
                MeshIdentityRows(review.devices)
                Text("Each device must enable device connections to this device too.")
                Text(if (deviceNames) "Android will request VPN authorization if needed. Selected devices can be reached by their stable names. Other DNS questions use Android's resolver on your current network, with its existing Private DNS policy. Internet traffic keeps its current route."
                    else "Android will request VPN authorization if needed. Only the selected device routes use this VPN; Internet routing and DNS stay unchanged.")
                if (deviceNames) Text("Device names are unavailable with a named Private DNS provider. You can connect using device addresses with this option off.", style = MaterialTheme.typography.bodySmall)
                if (deviceNames) Text("If the current network changes, disconnect and review this connection again. Device names never grant additional access.", style = MaterialTheme.typography.bodySmall)
                if (stops) Text("All existing device connections must disconnect first. After they close, review your selection again.", color = MaterialTheme.colorScheme.error)
                if (review.stops.isNotEmpty()) {
                    Text("Connections that will close", style = MaterialTheme.typography.labelLarge)
                    MeshIdentityRows(review.stops)
                }
                Text("Changing this selection requires disconnecting all device connections and a new review.", style = MaterialTheme.typography.bodySmall)
            }
        },
        confirmButton = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp), horizontalAlignment = Alignment.End) {
                Button(enabled = !busy, onClick = if (stops) onStop else onConfirm) {
                    Text(if (stops) "Disconnect before reviewing" else "Connect selected devices")
                }
                TextButton(enabled = !busy, onClick = onCancel) { Text("Cancel") }
            }
        })
}

internal fun installedDeviceAddresses(state: DeviceMeshUiState, native: VpnStatus?): Map<String, String> {
    if (native !is VpnStatus.MeshConnected || native.presentationId != state.meshPresentationId ||
        !state.hasOriginalOwner || state.owner == null || state.binding == null || state.cleanupRequired ||
        state.disconnectRequested || state.localCleanupError != null || state.subnet != null ||
        state.phase in setOf("stopping", "closed", "cleanup_pending")) return emptyMap()
    val binding = state.binding
    val owner = state.owner
    if (!owner.account.equals(binding.accountId, true) || owner.accountGeneration != binding.accountGeneration ||
        (binding.providerGeneration != null && binding.providerGeneration != owner.providerGeneration)) return emptyMap()
    return native.peerAddresses.filterKeys { it in state.selected }
}

@Composable
internal fun rememberDeviceMeshOutcome(state: DeviceMeshUiState): VpnStatus? {
    val vpn by CenteralVpnController.status.collectAsState()
    return remember(state.owner, vpn) { state.owner?.let { CenteralVpnController.meshOutcome(it) } }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun DeviceMeshStatusCard(model: DeviceMeshModel, state: DeviceMeshUiState, native: VpnStatus?) {
    if (state.subnet != null) { SubnetConsumerCard(model); return }
    if (!state.hasOriginalOwner) {
        TextButton(enabled = state.binding != null && !state.busy, onClick = model::recoverOwner) {
            Text("Refresh device connections")
        }
        state.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        return
    }
    DeviceMeshStatusCard(state, native, onStop = { model.stop() }, onRefresh = model::refresh)
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun DeviceMeshStatusCard(
    state: DeviceMeshUiState,
    native: VpnStatus?,
    onStop: () -> Unit,
    onRefresh: () -> Unit,
) {
    if (!state.hasOriginalOwner) return
    val nativeError = when (native) {
        is VpnStatus.CleanupPending -> native.reason
        is VpnStatus.Failed -> native.reason
        else -> null
    }
    val disconnectRecovery = state.disconnectRequested || native is VpnStatus.CleanupPending
    val addresses = installedDeviceAddresses(state, native)
    val deviceNamesActive = addresses.isNotEmpty() && (native as? VpnStatus.MeshConnected)?.deviceNames == true
    val title = when {
        state.phase == "stopping" -> "Disconnecting all devices"
        state.phase == "closed" -> "All device connections disconnected"
        disconnectRecovery -> "Finish disconnecting your devices"
        native is VpnStatus.Failed -> "Device connection could not start"
        state.cleanupRequired -> "Disconnect before changing devices"
        addresses.isNotEmpty() -> "Selected device routes active"
        state.consent != null || state.phase == "starting" -> "Waiting for authorization or setup"
        state.phase in listOf("waiting_session", "negotiating", "enrolling") -> "Waiting for selected devices"
        state.phase == "negotiated_no_native" -> "Devices agreed; local routing is not active"
        else -> "Device connections"
    }
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(title, style = MaterialTheme.typography.titleMedium, modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
            if (state.devices.isNotEmpty()) {
                val count = state.devices.size
                Text(if (count == 1) "1 selected device" else "$count selected devices", style = MaterialTheme.typography.bodyMedium)
            }
            if (addresses.isNotEmpty()) Text(if (deviceNamesActive)
                "Selected device routes and device-name DNS are active. Other DNS uses Android's resolver and current Private DNS policy; Internet routing is unchanged."
                else "Only selected device routes are active. Internet routing and DNS are unchanged.")
            else if (state.phase in listOf("waiting_session", "negotiating")) Text("Enable device connections on the other device too. A linked device alone does not activate routing.")
            if (deviceNamesActive) {
                var showNames by remember(state.owner, state.meshPresentationId) { mutableStateOf(false) }
                TextButton(onClick = { showNames = !showNames }, modifier = Modifier.heightIn(min = 48.dp)) {
                    Text(if (showNames) "Hide device names" else "Show device names")
                }
                if (showNames) state.devices.filter { it.id in addresses }.forEach { device ->
                    endpointDeviceHostname(state.owner?.account.orEmpty(), device.id)?.let { hostname ->
                        Text(device.name, style = MaterialTheme.typography.labelLarge)
                        SelectionContainer { Text(hostname, style = MaterialTheme.typography.bodySmall) }
                    }
                }
            }
            val reasons = listOfNotNull(state.error, nativeError).distinct()
            if (reasons.isNotEmpty()) Text(if (state.phase == "closed")
                "Some data may not have arrived. The device connections are disconnected."
                else "The connection needs attention. Disconnect the original device connections before trying again.", color = MaterialTheme.colorScheme.error)
            if (state.busy) LinearProgressIndicator(Modifier.fillMaxWidth())
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                if (state.phase != "closed") OutlinedButton(enabled = state.phase != "stopping", onClick = onStop) {
                    Text(if (disconnectRecovery) "Retry disconnecting all devices" else "Disconnect all devices")
                }
                TextButton(enabled = !state.busy && state.consent == null, onClick = onRefresh) { Text("Refresh") }
            }
            if (reasons.isNotEmpty()) {
                var details by remember(state.owner) { mutableStateOf(false) }
                TextButton(onClick = { details = !details }) { Text(if (details) "Hide connection details" else "Connection details") }
                if (details) reasons.forEach { reason -> SelectionContainer { Text(reason, style = MaterialTheme.typography.bodySmall) } }
            }
            if (state.devices.isNotEmpty()) {
                MeshIdentityRows(state.devices, addresses) { device ->
                    if (device.id in addresses) return@MeshIdentityRows "Route active"
                    val observation = state.observations.singleOrNull { it.device == device.id }
                    if (state.phase == "closed") "Disconnected" else when (observation?.phase) {
                        "negotiated_no_native" -> "Session agreed"
                        "waiting_session", "negotiating" -> "Waiting for this device"
                        "saved_operation", "cleanup_pending", "closed" -> "Needs disconnect"
                        else -> "Status unavailable"
                    }
                }
            }
        }
    }
}

@Composable
internal fun DeviceMeshSelectionToggle(model: DeviceMeshModel, device: String, name: String, enabled: Boolean) {
    val state by model.state.collectAsState()
    val checked = device in state.selected
    Checkbox(checked = checked, onCheckedChange = { model.select(device, it) },
        enabled = enabled && state.canEditSelection && (checked || state.selected.size < 32),
        modifier = Modifier.heightIn(min = 48.dp).semantics { contentDescription = "Select $name, ID ${device.take(12)}" })
}

@Composable
internal fun DeviceMeshSelectionActions(model: DeviceMeshModel, enabled: Boolean, snapshot: org.json.JSONObject,
    showEmptyHint: Boolean = true) {
    val state by model.state.collectAsState()
    val vpn by CenteralVpnController.status.collectAsState()
    val canStart = vpn is VpnStatus.Stopped || vpn is VpnStatus.Failed
    DeviceMeshSelectionActions(state, enabled, meshSelectionKnownEmpty(snapshot, state.binding), canStart,
        onRemoveSelection = { model.select(it, false) }, onReview = { model.reviewSelected() },
        showEmptyHint = showEmptyHint, onDeviceNames = model::setDeviceNames)
}

// An absent list or another account's snapshot is unknown, not an empty selection.
internal fun meshSelectionKnownEmpty(snapshot: org.json.JSONObject, binding: BuiltInTunnelBinding?): Boolean {
    if (binding == null || !snapshot.optString("local_public_key").equals(binding.accountId, true)) return false
    val devices = snapshot.optJSONArray("devices") ?: return false
    return (0 until devices.length()).all { index ->
        val device = devices.optJSONObject(index) ?: return false
        device.optBoolean("current") || device.optBoolean("revoked")
    }
}

@Composable
internal fun DeviceMeshSelectionActions(
    state: DeviceMeshUiState,
    enabled: Boolean,
    noOtherDevices: Boolean,
    canStart: Boolean,
    onRemoveSelection: (String) -> Unit,
    onReview: () -> Unit,
    showEmptyHint: Boolean = true,
    onDeviceNames: ((Boolean) -> Unit)? = null,
) {
    val missing = state.selected.filter { id -> state.available.none { it.id == id } }
    val empty = noOtherDevices && state.canEditSelection && state.phase == "idle" && canStart &&
        state.available.isEmpty() && state.selected.isEmpty() && state.devices.isEmpty() &&
        state.observations.isEmpty() && state.owner == null && !state.hasOriginalOwner &&
        !state.disconnectRequested && state.error == null && state.localCleanupError == null
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        if (state.selectionLocked || state.cleanupRequired)
            Text("Disconnect all device connections before changing the selection.", style = MaterialTheme.typography.bodyMedium)
        else if (empty) {
            if (showEmptyHint) Text("Add another device to connect your devices.", style = MaterialTheme.typography.bodySmall)
        } else {
            Text("Select up to 32 of your other devices to connect together.", style = MaterialTheme.typography.bodySmall)
            if (onDeviceNames != null) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Checkbox(checked = state.deviceNames, onCheckedChange = onDeviceNames,
                        enabled = enabled && state.canEditSelection && canStart && endpointDnsUpstreamAvailable(),
                        modifier = Modifier.heightIn(min = 48.dp).semantics { contentDescription = "Use device names" })
                    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text("Use device names", style = MaterialTheme.typography.labelLarge)
                        Text(if (endpointDnsUpstreamAvailable()) "Optional. Use stable names unless Android has a named Private DNS provider. Connecting using device addresses remains available."
                            else "Device names require Android 10 or later. Device connections remain available.", style = MaterialTheme.typography.bodySmall)
                    }
                }
            }
            missing.forEach { id ->
                Text("Selected device unavailable: ${id.take(12)}", color = MaterialTheme.colorScheme.error)
                SelectionContainer { Text(id, style = MaterialTheme.typography.bodySmall) }
                TextButton(enabled = state.canEditSelection, onClick = { onRemoveSelection(id) }) { Text("Remove unavailable selection ${id.take(12)}") }
            }
            Button(enabled = enabled && state.canEditSelection && state.selected.isNotEmpty() && missing.isEmpty() && canStart,
                onClick = onReview) { Text("Review selected devices (${state.selected.size})") }
            if (!canStart) Text("Disconnect the current VPN role before connecting these devices.", style = MaterialTheme.typography.bodySmall)
        }
    }
}
