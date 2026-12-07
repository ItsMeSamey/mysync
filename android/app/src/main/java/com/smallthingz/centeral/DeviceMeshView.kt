package com.smallthingz.centeral

import android.app.Activity
import android.os.Bundle
import android.widget.FrameLayout
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.view.ViewCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.repeatOnLifecycle
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.network.CenteralVpnController
import com.smallthingz.centeral.network.VpnStatus
import com.smallthingz.centeral.network.endpointDnsUpstreamAvailable
import com.smallthingz.centeral.network.endpointDeviceHostname
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import org.json.JSONObject
import smallthingz.ui.text.NativeTypographyRole.*

/** Kept outside navigation so Android consent returns to the original request. */
internal class DeviceMeshConsentHost(
    private val ui: CenteralNativeUi,
    private val model: DeviceMeshModel,
    savedState: Bundle? = null,
) : AutoCloseable {
    private var launched = savedState?.getString("launched")
    private val meshSheet = NetworkSheet(ui)
    private val subnetSheet = NetworkSheet(ui)
    private val launcher = ui.activity.activityResultRegistry.register(
        "centeral.device-mesh-consent", ui.activity, ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        val id = launched
        launched = null
        if (id != null) model.consentResult(id, result.resultCode == Activity.RESULT_OK)
    }
    private val observer = ui.scope.launch {
        ui.activity.repeatOnLifecycle(Lifecycle.State.STARTED) {
            launch {
                model.state.map { it.consent?.id to it.busy }.distinctUntilChanged().collect { (id, busy) ->
                    if (id == null || busy) return@collect
                    val request = model.claimConsent(id) ?: return@collect
                    try {
                        val intent = CenteralVpnController.prepare(ui.context)
                        if (intent == null) model.consentResult(request.id, true)
                        else {
                            launched = request.id
                            launcher.launch(intent)
                        }
                    } catch (_: Exception) {
                        launched = null
                        model.consentLaunchFailed(request.id)
                    }
                }
            }
            launch {
                // Observation only. Restored presentation does not set requestedStart.
                model.state.map {
                    MeshObservation(it.hasOriginalOwner, it.review, it.subnet?.review, it.consent, it.phase)
                }.distinctUntilChanged().collectLatest { observed ->
                    if (!observed.hasOriginalOwner || observed.review != null || observed.subnetReview != null ||
                        observed.consent != null || observed.phase == "closed") return@collectLatest
                    while (true) {
                        delay(1_000)
                        model.refresh()
                    }
                }
            }
            combine(model.state, CenteralVpnController.status) { state, vpn -> state to vpn }.collect { (state, vpn) ->
                val nativeOwned = vpn != VpnStatus.Stopped && state.owner?.let { CenteralVpnController.meshStatus(it) } != null
                val review = state.review
                if (review == null) meshSheet.close() else bindMeshReviewDialog(
                    meshSheet, review, state.busy, nativeOwned || state.reviewNeedsDisconnect,
                    model::cancelReview, model::confirm, model::stop, state.deviceNames,
                )
                val subnetReview = state.subnet?.review
                if (subnetReview == null) subnetSheet.close() else bindSubnetReviewDialog(
                    subnetSheet, subnetReview, state.busy, model::cancelSubnetReview, model::confirmSubnetReview,
                )
            }
        }
    }

    fun saveState() = Bundle().apply { putString("launched", launched) }

    override fun close() {
        observer.cancel()
        meshSheet.close()
        subnetSheet.close()
        launcher.unregister()
    }
}

private data class MeshObservation(
    val hasOriginalOwner: Boolean,
    val review: MeshReviewUi?,
    val subnetReview: SubnetReviewUi?,
    val consent: MeshConsent?,
    val phase: String,
)

private class MeshIdentityDisclosure {
    private val expanded = mutableSetOf<String>()

    fun toggle(id: String) {
        if (!expanded.add(id)) expanded.remove(id)
    }

    fun shows(id: String) = id in expanded
    fun retain(devices: List<MeshDeviceUi>) = expanded.retainAll(devices.map { it.id }.toSet())
    fun reset() = expanded.clear()
}

private fun NetworkRows.meshIdentityRows(
    devices: List<MeshDeviceUi>,
    disclosure: MeshIdentityDisclosure,
    refresh: () -> Unit,
    addresses: Map<String, String> = emptyMap(),
    statusFor: ((MeshDeviceUi) -> String)? = null,
) {
    disclosure.retain(devices)
    val counts = devices.groupingBy { it.name }.eachCount()
    for (device in devices) {
        section("mesh-device:" + device.id) {
            text(device.name, TITLE_SMALL)
            if (device.platform.isNotBlank()) hint(device.platform)
            if (counts[device.name] != 1 || device.name in listOf("Unnamed device", "Device unavailable"))
                hint("ID " + device.id.take(12))
            addresses[device.id]?.let { address ->
                text("Device address", LABEL_MEDIUM)
                selectable(address)
            }
            statusFor?.invoke(device)?.let { text(it, BODY_MEDIUM) }
            val details = disclosure.shows(device.id)
            val button = button((if (details) "Hide ID " else "Show ID ") + device.id.take(12),
                tier = CenteralButtonTier.TEXT, key = "id-disclosure") {
                disclosure.toggle(device.id)
                refresh()
            }
            ViewCompat.setStateDescription(button, if (details) "Expanded" else "Collapsed")
            if (details) selectable(device.id)
        }
    }
}

internal fun bindMeshReviewDialog(
    sheet: NetworkSheet,
    review: MeshReviewUi,
    busy: Boolean,
    nativeOwned: Boolean,
    onCancel: () -> Unit,
    onConfirm: () -> Unit,
    onStop: () -> Unit,
    deviceNames: Boolean = false,
) {
    val disclosures = sheet.state(review.token) { MeshReviewDisclosure() }
    val stops = nativeOwned || review.stops.isNotEmpty()
    fun render() {
        sheet.bind(review.token, "Connect selected devices", !busy, onCancel, content = {
            text("Devices to connect", LABEL_LARGE)
            section("connect") { meshIdentityRows(review.devices, disclosures.connections, ::render) }
            text("Each device must enable device connections to this device too.")
            text(if (deviceNames)
                "Android will request VPN authorization if needed. Selected devices can be reached by their stable names. Other DNS questions use Android's resolver on your current network, with its existing Private DNS policy. Internet traffic keeps its current route."
                else "Android will request VPN authorization if needed. Only the selected device routes use this VPN; Internet routing and DNS stay unchanged.")
            if (deviceNames) {
                hint("Device names are unavailable with a named Private DNS provider. You can connect using device addresses with this option off.")
                hint("If the current network changes, disconnect and review this connection again. Device names never grant additional access.")
            }
            if (stops) error("All existing device connections must disconnect first. After they close, review your selection again.")
            if (review.stops.isNotEmpty()) {
                text("Connections that will close", LABEL_LARGE)
                section("closing") { meshIdentityRows(review.stops, disclosures.closing, ::render) }
            }
            hint("Changing this selection requires disconnecting all device connections and a new review.")
        }, buttons = {
            button(if (stops) "Disconnect before reviewing" else "Connect selected devices", !busy,
                CenteralButtonTier.FILLED, action = if (stops) onStop else onConfirm)
            button("Cancel", !busy, CenteralButtonTier.TEXT, action = onCancel)
        })
    }
    render()
}

private class MeshReviewDisclosure {
    val connections = MeshIdentityDisclosure()
    val closing = MeshIdentityDisclosure()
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
internal fun meshSelectionKnownEmpty(snapshot: org.json.JSONObject, binding: BuiltInTunnelBinding?): Boolean {
    if (binding == null || !snapshot.optString("local_public_key").equals(binding.accountId, true)) return false
    val devices = snapshot.optJSONArray("devices") ?: return false
    return (0 until devices.length()).all { index ->
        val device = devices.optJSONObject(index) ?: return false
        device.optBoolean("current") || device.optBoolean("revoked")
    }
}

/** The supplied status flow value tells the caller when to refresh the owner projection. */
@Suppress("UNUSED_PARAMETER")
internal fun deviceMeshOutcome(state: DeviceMeshUiState, vpn: VpnStatus): VpnStatus? =
    state.owner?.let(CenteralVpnController::meshOutcome)

internal class DeviceMeshStatusCard(
    ui: CenteralNativeUi,
    private val model: DeviceMeshModel? = null,
) : FrameLayout(ui.context) {
    private val rows = NetworkRows(ui)
    private var namesKey: Pair<Any?, String?>? = null
    private var detailsOwner: Any? = null
    private var identityOwner: Any? = null
    private var showNames = false
    private var showDetails = false
    private val disclosure = MeshIdentityDisclosure()

    init {
        addView(rows.root, LayoutParams(-1, -2))
    }

    fun bind(state: DeviceMeshUiState, native: VpnStatus?) {
        val owner = checkNotNull(model)
        when {
            state.subnet != null -> rows.render { subnetConsumerCard(owner, state, native) }
            !state.hasOriginalOwner -> rows.render {
                button("Refresh device connections", state.binding != null && !state.busy, CenteralButtonTier.TEXT,
                    action = owner::recoverOwner)
                state.error?.let { error(it) }
            }
            else -> bind(state, native, owner::stop, owner::refresh)
        }
    }

    fun bind(state: DeviceMeshUiState, native: VpnStatus?, onStop: () -> Unit, onRefresh: () -> Unit) {
        val namesIdentity = state.owner to state.meshPresentationId
        if (namesKey != namesIdentity) {
            namesKey = namesIdentity
            showNames = false
        }
        if (detailsOwner != state.owner) {
            showDetails = false
            detailsOwner = state.owner
        }
        val identity = state.owner to state.binding
        if (identityOwner != identity) {
            disclosure.reset()
            identityOwner = identity
        }
        val nativeError = when (native) {
            is VpnStatus.CleanupPending -> native.reason
            is VpnStatus.Failed -> native.reason
            else -> null
        }
        val disconnectRecovery = state.disconnectRequested || native is VpnStatus.CleanupPending
        val addresses = installedDeviceAddresses(state, native)
        val deviceNamesActive = addresses.isNotEmpty() && (native as? VpnStatus.MeshConnected)?.deviceNames == true
        if (!deviceNamesActive) showNames = false
        val reasons = listOfNotNull(state.error, nativeError).distinct()
        if (reasons.isEmpty()) showDetails = false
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
        fun refresh() = bind(state, native, onStop, onRefresh)
        rows.render {
            if (!state.hasOriginalOwner) return@render
            section("mesh-status", card = true) {
                text(title, TITLE_MEDIUM, live = true)
                if (state.devices.isNotEmpty()) {
                    val count = state.devices.size
                    text(if (count == 1) "1 selected device" else "$count selected devices", BODY_MEDIUM)
                }
                if (addresses.isNotEmpty()) text(if (deviceNamesActive)
                    "Selected device routes and device-name DNS are active. Other DNS uses Android's resolver and current Private DNS policy; Internet routing is unchanged."
                    else "Only selected device routes are active. Internet routing and DNS are unchanged.")
                else if (state.phase in listOf("waiting_session", "negotiating"))
                    text("Enable device connections on the other device too. A linked device alone does not activate routing.")
                if (deviceNamesActive) {
                    button(if (showNames) "Hide device names" else "Show device names",
                        tier = CenteralButtonTier.TEXT, key = "device-names") {
                        showNames = !showNames
                        refresh()
                    }
                    if (showNames) state.devices.filter { it.id in addresses }.forEach { device ->
                        endpointDeviceHostname(state.owner?.account.orEmpty(), device.id)?.let { hostname ->
                            text(device.name, LABEL_LARGE)
                            selectable(hostname)
                        }
                    }
                }
                if (reasons.isNotEmpty()) error(if (state.phase == "closed")
                    "Some data may not have arrived. The device connections are disconnected."
                    else "The connection needs attention. Disconnect the original device connections before trying again.")
                if (state.busy) progress()
                if (state.phase != "closed")
                    button(if (disconnectRecovery) "Retry disconnecting all devices" else "Disconnect all devices",
                        state.phase != "stopping", key = "stop", action = onStop)
                button("Refresh", !state.busy && state.consent == null, CenteralButtonTier.TEXT, action = onRefresh)
                if (reasons.isNotEmpty()) {
                    button(if (showDetails) "Hide connection details" else "Connection details",
                        tier = CenteralButtonTier.TEXT, key = "connection-details") {
                        showDetails = !showDetails
                        refresh()
                    }
                    if (showDetails) reasons.forEach { selectable(it) }
                }
                meshIdentityRows(state.devices, disclosure, ::refresh, addresses) { device ->
                    if (device.id in addresses) return@meshIdentityRows "Route active"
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

internal class DeviceMeshSelectionToggle(
    ui: CenteralNativeUi,
    private val model: DeviceMeshModel,
    private val device: String,
    private var name: String,
    private var enabled: Boolean,
) : FrameLayout(ui.context) {
    private val rows = NetworkRows(ui)

    init {
        addView(rows.root, LayoutParams(-1, -2))
        observeNetworkView(ui) { model.state.collect { render(it) } }
        render(model.state.value)
    }

    fun bind(name: String, enabled: Boolean) {
        this.name = name
        this.enabled = enabled
        render(model.state.value)
    }

    private fun render(state: DeviceMeshUiState) = rows.render {
        val checked = device in state.selected
        toggle("Select " + name, checked, enabled && state.canEditSelection && (checked || state.selected.size < 32)) {
            model.select(device, it)
        }.contentDescription = "Select " + name + ", ID " + device.take(12)
    }
}

internal class DeviceMeshSelectionActions(ui: CenteralNativeUi, private val model: DeviceMeshModel) :
    FrameLayout(ui.context) {
    private val rows = NetworkRows(ui)
    private var enabled = false
    private var snapshot = JSONObject()
    private var emptyHint = true

    init {
        addView(rows.root, LayoutParams(-1, -2))
        observeNetworkView(ui) {
            combine(model.state, CenteralVpnController.status) { state, vpn -> state to vpn }.collect { (state, vpn) ->
                render(state, vpn)
            }
        }
    }

    fun bind(enabled: Boolean, snapshot: JSONObject, showEmptyHint: Boolean = true) {
        this.enabled = enabled
        this.snapshot = snapshot
        this.emptyHint = showEmptyHint
        render(model.state.value, CenteralVpnController.status.value)
    }

    private fun render(state: DeviceMeshUiState, vpn: VpnStatus) {
        rows.render {
            meshSelectionActions(state, enabled, meshSelectionKnownEmpty(snapshot, state.binding),
                vpn is VpnStatus.Stopped || vpn is VpnStatus.Failed,
                onRemoveSelection = { model.select(it, false) }, onReview = { model.reviewSelected() },
                showEmptyHint = emptyHint, onDeviceNames = model::setDeviceNames)
        }
    }
}

internal fun NetworkRows.meshSelectionActions(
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
    if (state.selectionLocked || state.cleanupRequired) {
        text("Disconnect all device connections before changing the selection.", BODY_MEDIUM)
    } else if (empty) {
        if (showEmptyHint) hint("Add another device to connect your devices.")
    } else {
        hint("Select up to 32 of your other devices to connect together.")
        if (onDeviceNames != null) {
            toggle("Use device names", state.deviceNames,
                enabled && state.canEditSelection && canStart && endpointDnsUpstreamAvailable(), onDeviceNames)
                .contentDescription = "Use device names"
            hint(if (endpointDnsUpstreamAvailable())
                "Optional. Use stable names unless Android has a named Private DNS provider. Connecting using device addresses remains available."
                else "Device names require Android 10 or later. Device connections remain available.")
        }
        for (id in missing) {
            section("missing:" + id) {
                error("Selected device unavailable: " + id.take(12))
                selectable(id)
                button("Remove unavailable selection " + id.take(12), state.canEditSelection, CenteralButtonTier.TEXT) {
                    onRemoveSelection(id)
                }
            }
        }
        button("Review selected devices (" + state.selected.size + ")",
            enabled && state.canEditSelection && state.selected.isNotEmpty() && missing.isEmpty() && canStart,
            CenteralButtonTier.FILLED, key = "review-selected-devices", action = onReview)
        if (!canStart) hint("Disconnect the current VPN role before connecting these devices.")
    }
}
