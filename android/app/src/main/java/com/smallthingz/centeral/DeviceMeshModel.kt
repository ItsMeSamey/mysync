package com.smallthingz.centeral

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import com.smallthingz.centeral.network.CenteralVpnController
import com.smallthingz.centeral.network.VpnOwner
import com.smallthingz.centeral.network.endpointDnsUpstreamAvailable
import java.util.UUID
import java.util.concurrent.Executors
import java.util.concurrent.ExecutorService
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONObject

internal data class MeshConsent(val id: String, val devices: List<String>, val epoch: Long, val subnetConnection: String? = null, val deviceNames: Boolean = false)
internal data class MeshUiOwner(val owner: VpnOwner, val closed: Boolean)
internal data class DeviceMeshUiState(
    val binding: BuiltInTunnelBinding? = null,
    val meshPresentationId: String? = null,
    val owner: VpnOwner? = null,
    val available: List<MeshDeviceUi> = emptyList(),
    val selected: List<String> = emptyList(),
    val devices: List<MeshDeviceUi> = emptyList(),
    val observations: List<MeshPeerUi> = emptyList(),
    val selectionLocked: Boolean = false,
    val busy: Boolean = false,
    val review: MeshReviewUi? = null,
    val consent: MeshConsent? = null,
    val phase: String = "idle",
    val error: String? = null,
    val localCleanupError: String? = null,
    val cleanupRequired: Boolean = false,
    val disconnectRequested: Boolean = false, // Presentation only; never grants admission.
    val hasOriginalOwner: Boolean = false,
    val subnet: SubnetUiState? = null,
    val deviceNames: Boolean = false,
)

internal val DeviceMeshUiState.reviewNeedsDisconnect: Boolean
    get() = selectionLocked || cleanupRequired || localCleanupError != null || review?.stops?.isNotEmpty() == true

internal val DeviceMeshUiState.canEditSelection: Boolean
    get() = binding != null && !busy && !selectionLocked && !cleanupRequired && review == null && subnet?.review == null && consent == null && phase in listOf("idle", "closed")

/** Activity recreation retains the command owner; process recreation restores no Start intent. */
internal class DeviceMeshModel(
    private val application: Application,
    private val executor: ExecutorService = Executors.newSingleThreadExecutor { Thread(it, "CenteralDeviceMeshControl") },
) : AndroidViewModel(application) {
    private val busy = AtomicBoolean(false)
    private val stopping = AtomicBoolean(false)
    private val closed = AtomicBoolean(false)
    private val mutable = MutableStateFlow(DeviceMeshUiState())
    val state = mutable.asStateFlow()
    @Volatile private var epoch = 0L
    private var control: DeviceMeshControl? = null // accessed only on the retained executor
    private var retainedUiOwner: MeshUiOwner? = null // data projection only; never authorizes a JNI call
    private var pendingUi: String? = null
    private var pendingDevices: List<MeshDeviceUi> = emptyList()
    private var pendingSubnetGrant: Long? = null
    @Volatile private var requestedStart = false
    private var claimedConsent: String? = null

    @Synchronized fun bind(binding: BuiltInTunnelBinding?) {
        if (mutable.value.binding == binding) return
        epoch++; requestedStart = false; claimedConsent = null
        mutable.value = mutable.value.copy(binding = binding, meshPresentationId = null, selected = emptyList(), available = emptyList(), review = null, consent = null, deviceNames = false,
            subnet = mutable.value.subnet?.copy(review = null, selectedGrant = null),
            selectionLocked = mutable.value.hasOriginalOwner && mutable.value.phase != "closed",
            cleanupRequired = mutable.value.hasOriginalOwner, error = mutable.value.localCleanupError)
    }
    @Synchronized fun updateDevices(binding: BuiltInTunnelBinding?, devices: List<MeshDeviceUi>) {
        if (binding == null || mutable.value.binding != binding) return
        require(devices.map { it.id }.distinct().size == devices.size)
        mutable.value = mutable.value.copy(available = devices.sortedBy { it.id })
        // A revoked/missing selection is retained visibly; it is never silently removed.
    }
    @Synchronized fun select(device: String, selected: Boolean) {
        val state = mutable.value
        if (!state.canEditSelection) return
        if (selected && state.available.none { it.id == device }) return
        val next = (if (selected) state.selected + device else state.selected - device).distinct().sorted()
        if (next.size <= 32) mutable.value = state.copy(selected = next)
    }
    @Synchronized fun setDeviceNames(enabled: Boolean) {
        val state = mutable.value
        if (state.canEditSelection && (!enabled || endpointDnsUpstreamAvailable()))
            mutable.value = state.copy(deviceNames = enabled)
    }
    internal fun publish(expected: Long, change: (DeviceMeshUiState) -> DeviceMeshUiState) = synchronized(this) {
        if (!closed.get() && epoch == expected) mutable.value = change(mutable.value)
    }
    private fun publishOccupancy(expected: Long) = synchronized(this) {
        if (!closed.get()) {
            control?.let { retainedUiOwner = MeshUiOwner(it.owner, it.closedConfirmed) }
            val original = retainedUiOwner
            mutable.value = mutable.value.copy(busy = busy.get() || stopping.get(),
                owner = original?.owner ?: mutable.value.owner,
                hasOriginalOwner = original != null || mutable.value.hasOriginalOwner,
                cleanupRequired = mutable.value.cleanupRequired ||
                    (epoch != expected && original != null && !original.closed),
                selectionLocked = mutable.value.selectionLocked || (epoch != expected && original != null && !original.closed))
        }
    }
    // These data-only scheduling seams are also used by the owned executor regression.
    internal fun retainUiOwner(value: MeshUiOwner) = synchronized(this) { retainedUiOwner = value }
    internal fun execute(action: (Long) -> Unit): Boolean {
        if (closed.get() || stopping.get() || !busy.compareAndSet(false, true)) return false
        val expected = epoch
        mutable.value = mutable.value.copy(busy = true, error = mutable.value.localCleanupError)
        try { executor.execute {
            try { action(expected) }
            catch (failure: Exception) {
                publish(expected) { state ->
                    val reason = failure.message ?: "Device connection operation failed"
                    val retained = state.selectionLocked || control?.hasPending == true || pendingUi?.startsWith("subnet_confirm") == true
                    if (retained) requestedStart = false
                    state.copy(error = reason, consent = if (retained && state.subnet != null) null else state.consent,
                        cleanupRequired = retained || state.cleanupRequired,
                        selectionLocked = retained, localCleanupError = if (retained) state.localCleanupError ?: reason else state.localCleanupError)
                }
            }
            finally { busy.set(false); publishOccupancy(expected) }
        } } catch (failure: Exception) {
            busy.set(false); publish(expected) { it.copy(error = failure.message) }; publishOccupancy(expected)
            return false
        }
        return true
    }
    private fun original(): DeviceMeshControl = checkNotNull(control) { "Refresh the original device connection owner" }
    private fun current(expected: Long): Boolean = !closed.get() && !stopping.get() && epoch == expected && control?.current() == true
    fun recoverOwner() { execute { expected ->
        val binding = mutable.value.binding ?: error("The account is unavailable")
        val original = control ?: DeviceMeshControl.open(application, binding).also {
            control = it; retainUiOwner(MeshUiOwner(it.owner, it.closedConfirmed))
        }
        val receipt = original.reconcile()
        publish(expected) { it.copy(owner = original.owner, hasOriginalOwner = true,
            phase = if (original.closedConfirmed) "closed" else "restored",
            observations = if (original.closedConfirmed) emptyList() else it.observations,
            cleanupRequired = !original.closedConfirmed, selectionLocked = !original.closedConfirmed,
            disconnectRequested = !original.closedConfirmed && it.disconnectRequested,
            localCleanupError = if (original.closedConfirmed) null else it.localCleanupError,
            error = if (receipt?.optBoolean("closed") == true) null else it.localCleanupError ?:
                "The original connection owner is retained. Stop its device connections before starting a new selection.") }
    } }
    fun reviewSelected() = execute { expected ->
        val state = mutable.value
        check(state.subnet?.review == null) { "Finish the original network review first" }
        check(!state.selectionLocked && !state.cleanupRequired && state.localCleanupError == null) {
            "Disconnect all devices before reviewing a new selection"
        }
        val selected = state.selected.map { id -> state.available.singleOrNull { it.id == id }
            ?: error("A selected device is no longer available. Review the selection before connecting.") }
        meshDeviceIds(selected)
        val binding = state.binding ?: error("The account is unavailable")
        val existing = control?.takeUnless { it.closedConfirmed }
        if (existing != null) check(existing.accountBinding == binding) { "Disconnect the original account's devices first" }
        val owner = existing ?: DeviceMeshControl.open(application, binding).also {
            control = it; retainUiOwner(MeshUiOwner(it.owner, it.closedConfirmed))
        }
        check(current(expected)) { "Device review was cancelled" }
        pendingUi = "review"; pendingDevices = selected.toList()
        publish(expected) { it.copy(owner = owner.owner, meshPresentationId = null, devices = selected, observations = emptyList(), hasOriginalOwner = true, subnet = null) }
        val review = owner.review(selected, state.available)
        if (review != null) { pendingUi = null; reviewed(expected, review) }
        else publish(expected) { it.copy(phase = "pending") }
    }
    internal fun reviewed(expected: Long, review: MeshReviewUi) = publish(expected) { state ->
        state.copy(review = review, phase = "review", cleanupRequired = state.cleanupRequired || review.stops.isNotEmpty(),
            selectionLocked = state.selectionLocked || review.stops.isNotEmpty())
    }
    internal fun cancelledReview(expected: Long) = publish(expected) { it.copy(review = null, phase = "idle") }
    fun cancelReview() {
        val review = mutable.value.review ?: return
        execute { expected ->
            check(mutable.value.review === review && current(expected)) { "The device review changed" }
            pendingUi = "cancel"
            val result = original().cancel(review)
            if (result != null) { pendingUi = null; cancelledReview(expected) }
        }
    }
    fun confirm() {
        val review = mutable.value.review ?: return
        if (review.stops.isNotEmpty()) return // UI must explicitly stop/drain and obtain a fresh review.
        execute { expected ->
            check(mutable.value.review === review && current(expected)) { "The device review changed" }
            check(!mutable.value.reviewNeedsDisconnect) {
                "Disconnect the original device operation before confirming a new connection"
            }
            check(CenteralVpnController.meshStatus(original().owner) == null) { "Disconnect all device routes and obtain a fresh review before changing the selection" }
            val vpn = CenteralVpnController.status.value
            check(vpn is com.smallthingz.centeral.network.VpnStatus.Stopped || vpn is com.smallthingz.centeral.network.VpnStatus.Failed) { "Disconnect the current VPN role before connecting these devices" }
            synchronized(this) {
                check(epoch == expected && !stopping.get() && !closed.get()) { "The connection request changed" }
                requestedStart = true
            }
            pendingUi = "confirm"
            publish(expected) { it.copy(review = null, phase = "enrolling", selectionLocked = true) }
            val result = original().confirm(review)
            if (result != null) { pendingUi = null; snapshot(expected, result) }
        }
    }
    internal fun snapshot(expected: Long, value: JSONObject) {
        val peers = meshPeerObservations(value, mutable.value.devices)
        publish(expected) { state ->
            val failure = peers.firstNotNullOfOrNull { it.error }
            val needsDisconnect = peers.any { it.phase in listOf("saved_operation", "cleanup_pending", "closed", "idle", "stopping", "platform_state_unavailable") }
            val allNegotiated = peers.all { it.phase == "negotiated_no_native" }
            val localFailure = state.localCleanupError ?: failure ?: if (needsDisconnect) "A device operation needs to disconnect before this selection can reconnect." else null
            if (localFailure != null) requestedStart = false
            val consent = if (allNegotiated && failure == null && requestedStart && state.consent == null && state.localCleanupError == null && !state.cleanupRequired)
                MeshConsent(UUID.randomUUID().toString(), meshDeviceIds(state.devices), expected, deviceNames = state.deviceNames) else state.consent
            val phase = when {
                state.localCleanupError != null || failure != null || needsDisconnect -> "cleanup_pending"
                allNegotiated -> "negotiated_no_native"
                else -> "waiting_session"
            }
            state.copy(phase = phase, observations = peers, consent = consent,
                cleanupRequired = localFailure != null, localCleanupError = localFailure,
                error = localFailure)
        }
    }
    fun refresh() {
        if (mutable.value.consent != null || mutable.value.review != null || mutable.value.subnet?.review != null) return
        execute { expected ->
        val owner = original()
        if (owner.closedConfirmed) { publish(expected) { it.copy(phase = "closed", disconnectRequested = false, observations = emptyList(), selectionLocked = false, cleanupRequired = false, error = null, localCleanupError = null) }; return@execute }
        if (owner.hasPending) {
            val result = owner.reconcile()
            if (result == null) return@execute
            if (result.optBoolean("closed") && result.optBoolean("cleanup_complete")) {
                requestedStart = false; pendingUi = null
                publish(expected) { it.copy(phase = "closed", disconnectRequested = false, observations = emptyList(), selectionLocked = false, cleanupRequired = false, error = null, localCleanupError = null) }
                return@execute
            }
            if (!owner.current() || owner.accountBinding != mutable.value.binding) {
                pendingUi = null
                publish(expected) { it.copy(review = null, consent = null, cleanupRequired = true) }
                return@execute
            }
            when (pendingUi) {
                in subnetCommands -> subnetResult(expected, checkNotNull(pendingUi), result)
                "review" -> {
                    val review = meshReview(result, pendingDevices, mutable.value.available)
                    reviewed(expected, review)
                }
                "confirm", "snapshot" -> snapshot(expected, result)
                "packet_open" -> publish(expected) { it.copy(phase = "starting") }
                "cancel" -> cancelledReview(expected)
                else -> publish(expected) { it.copy(cleanupRequired = true, error = "An earlier operation belongs to this owner. Stop and finish cleanup before connecting.") }
            }
            pendingUi = null
            return@execute
        }
        if (!owner.current()) {
            val receipt = owner.reconcile()
            publish(expected) { it.copy(phase = if (receipt?.optBoolean("closed") == true) "closed" else it.phase,
                selectionLocked = !owner.closedConfirmed,
                disconnectRequested = !owner.closedConfirmed && it.disconnectRequested,
                observations = if (owner.closedConfirmed) emptyList() else it.observations,
                localCleanupError = if (owner.closedConfirmed) null else it.localCleanupError,
                error = if (owner.closedConfirmed) null else it.error,
                cleanupRequired = !owner.closedConfirmed) }
            return@execute
        }
        if (mutable.value.subnet != null) {
            subnetCommand(expected, "subnet_status")
            return@execute
        }
        val devices = mutable.value.devices.takeIf { it.isNotEmpty() } ?: return@execute
        pendingUi = "snapshot"
        val result = owner.snapshots(devices)
        if (result != null) { pendingUi = null; snapshot(expected, result) }
        }
    }
    private val subnetCommands = setOf("subnet_status", "subnet_review_setup", "subnet_confirm_setup",
        "subnet_review_addresses", "subnet_confirm_addresses", "subnet_review_prefix", "subnet_confirm_prefix",
        "subnet_select", "subnet_review_connect", "subnet_confirm_connect", "subnet_packet_open", "subnet_cancel")

    fun openSubnet(device: String) = execute { expected ->
        val state = mutable.value
        check(!state.selectionLocked && !state.cleanupRequired && state.review == null && state.subnet?.review == null && state.consent == null)
        val selected = state.available.singleOrNull { it.id == device } ?: error("The selected device is no longer available")
        val binding = state.binding ?: error("The account is unavailable")
        val existing = control?.takeUnless { it.closedConfirmed }
        if (existing != null) check(existing.accountBinding == binding && !existing.hasPending) { "Finish the original device owner first" }
        val owner = existing ?: DeviceMeshControl.open(application, binding).also {
            control = it; retainUiOwner(MeshUiOwner(it.owner, it.closedConfirmed))
        }
        check(current(expected))
        requestedStart = false
        publish(expected) { it.copy(subnet = SubnetUiState(selected), owner = owner.owner, hasOriginalOwner = true,
            phase = "idle", selected = emptyList(), devices = emptyList(), observations = emptyList()) }
        subnetCommand(expected, "subnet_status")
    }

    private fun checkSubnetEditable(expected: Long): SubnetUiState {
        check(current(expected)) { "The original network owner changed" }
        check(!original().hasPending) { "Reconcile the original command before reviewing another change" }
        val state = mutable.value
        check(!state.selectionLocked && !state.cleanupRequired && state.review == null && state.consent == null)
        val subnet = checkNotNull(state.subnet)
        check(subnet.review == null && subnet.connection?.wholeJoined != false)
        check(state.available.any { it.id == subnet.device.id }) { "The selected device is no longer available" }
        return subnet
    }

    fun subnetReview(command: String, prefix: String? = null) = execute { expected ->
        val subnet = checkSubnetEditable(expected)
        require(command in setOf("subnet_review_setup", "subnet_review_addresses", "subnet_review_prefix"))
        if (command == "subnet_review_prefix") check(prefix != null && prefix in checkNotNull(subnet.status).prefixes)
        subnetCommand(expected, command, if (prefix != null) JSONObject().put("prefix", prefix) else JSONObject())
    }
    fun subnetSelect(revision: Long) = execute { expected ->
        val subnet = checkSubnetEditable(expected)
        val status = checkNotNull(subnet.status)
        check(status.grants.any { it.revision == revision && !it.revoked })
        pendingSubnetGrant = revision
        subnetCommand(expected, "subnet_select", JSONObject().put("grant_revision", revision)
            .put("checkpoint_revision", checkNotNull(status.checkpoint)))
    }
    fun subnetReviewConnect(revision: Long) = execute { expected ->
        val subnet = checkSubnetEditable(expected)
        check(subnet.selectedGrant == revision)
        check(CenteralVpnController.status.value.let { it is com.smallthingz.centeral.network.VpnStatus.Stopped || it is com.smallthingz.centeral.network.VpnStatus.Failed }) {
            "Stop the current VPN role and finish its cleanup before connecting"
        }
        subnetCommand(expected, "subnet_review_connect", JSONObject().put("grant_revision", revision))
    }
    fun cancelSubnetReview() {
        val review = mutable.value.subnet?.review ?: return
        execute { expected ->
            check(current(expected) && mutable.value.subnet?.review === review)
            check(!original().hasPending) { "Reconcile the original command before cancelling its review" }
            pendingUi = "subnet_cancel"
            val result = original().cancelSubnet(review)
            if (result != null) { subnetResult(expected, "subnet_cancel", result); pendingUi = null }
            else publish(expected) { it.copy(subnet = it.subnet?.copy(review = null), phase = "pending") }
        }
    }
    fun confirmSubnetReview() {
        val review = mutable.value.subnet?.review ?: return
        execute { expected ->
            check(current(expected) && mutable.value.subnet?.review === review && !mutable.value.cleanupRequired)
            check(!original().hasPending) { "Reconcile the original command before confirming its review" }
            val command = when (review.kind) {
                "subnet_setup" -> "subnet_confirm_setup"
                "subnet_addresses" -> "subnet_confirm_addresses"
                "subnet_prefix" -> "subnet_confirm_prefix"
                "subnet_connect" -> "subnet_confirm_connect"
                else -> error("Unknown network review")
            }
            if (command == "subnet_confirm_connect") {
                check(CenteralVpnController.status.value.let { it is com.smallthingz.centeral.network.VpnStatus.Stopped || it is com.smallthingz.centeral.network.VpnStatus.Failed })
                val expectation = review.expectation(original().owner.account)
                check(admitSubnetStart(expected, review, expectation)) { "The original network review changed" }
            }
            // Retain review/expectation until a matching terminal receipt; no approval chaining.
            pendingUi = command
            publish(expected) { it.copy(subnet = it.subnet?.copy(review = null), phase = "pending") }
            val result = original().command(JSONObject().put("command", command).put("review", review.token))
            if (result != null) { subnetResult(expected, command, result); pendingUi = null }
        }
    }
    @Synchronized internal fun admitSubnetStart(expected: Long, review: SubnetReviewUi,
        expectation: com.smallthingz.centeral.network.SubnetPacketExpectation): Boolean {
        val state = mutable.value
        val subnet = state.subnet ?: return false
        if (epoch != expected || stopping.get() || closed.get() || state.cleanupRequired ||
            subnet.review !== review || state.binding?.accountId?.equals(expectation.account, true) != true ||
            subnet.device.id != expectation.remoteDevice) return false
        requestedStart = true
        mutable.value = state.copy(selectionLocked = true, subnet = subnet.copy(expectation = expectation, connection = null))
        return true
    }
    private fun subnetCommand(expected: Long, command: String, extra: JSONObject = JSONObject()) {
        check(current(expected))
        val subnet = checkNotNull(mutable.value.subnet)
        check(command in subnetCommands)
        pendingUi = command
        val result = original().command(extra.put("command", command).put("device", subnet.device.id))
        if (result != null) { subnetResult(expected, command, result); pendingUi = null }
        else publish(expected) { it.copy(phase = "pending") }
    }
    internal fun subnetResult(expected: Long, command: String, value: JSONObject) {
        val subnet = checkNotNull(mutable.value.subnet)
        when {
            command.startsWith("subnet_review_") -> {
                val review = SubnetReviewUi.parse(value, subnet.device.id)
                check(review.kind == command.replace("subnet_review_", "subnet_"))
                publish(expected) { it.copy(subnet = it.subnet?.copy(review = review), phase = "review") }
            }
            command == "subnet_cancel" -> publish(expected) { it.copy(subnet = it.subnet?.copy(review = null), phase = "idle") }
            command == "subnet_select" -> {
                check(value.getBoolean("selected") && !value.getBoolean("native_ready"))
                val grant = checkNotNull(pendingSubnetGrant)
                publish(expected) { it.copy(subnet = it.subnet?.copy(selectedGrant = grant), phase = "idle") }
                pendingSubnetGrant = null
            }
            command == "subnet_packet_open" -> publish(expected) { it.copy(phase = "starting") }
            command == "subnet_status" || command == "subnet_confirm_connect" -> {
                val status = if (command == "subnet_status") SubnetStatusUi.parse(value, subnet.device.id) else null
                val connection = if (status != null) status.connection else SubnetConnectionUi.parse(value, subnet.device.id)
                val expectation = subnet.expectation
                subnet.connection?.takeUnless { it.wholeJoined }?.let { original ->
                    check(connection != null && original.id == connection.id) { "The original connection is unresolved; finish its cleanup" }
                }
                if (connection != null && expectation != null) {
                    check(connection.prefix == expectation.prefix && connection.device == expectation.remoteDevice &&
                        connection.grantRevision == expectation.grantRevision && connection.publicationRevision == expectation.publicationRevision &&
                        connection.expiresAtMillis == expectation.expiresAtMillis) { "The original reviewed network changed" }
                }
                val failed = connection?.let { !it.wholeJoined && (it.confirmationUncertain || it.error != null || it.phase in setOf("stopping", "cleanup_pending")) } == true
                if (failed || connection?.wholeJoined == true) requestedStart = false
                publish(expected) { state ->
                    val consent = if (!failed && requestedStart && expectation != null && connection?.phase == "awaiting_consent" &&
                        !connection.wholeJoined && state.consent == null && !state.cleanupRequired)
                        MeshConsent(UUID.randomUUID().toString(), listOf(subnet.device.id), expected, connection.id) else state.consent
                    state.copy(subnet = state.subnet?.copy(status = status ?: subnet.status, connection = connection),
                        phase = connection?.phase ?: "idle", consent = consent,
                        selectionLocked = connection?.wholeJoined == false,
                        cleanupRequired = state.cleanupRequired || failed,
                        error = connection?.error ?: status?.error ?: state.localCleanupError)
                }
            }
            else -> {
                check(!value.getBoolean("native_ready"))
                publish(expected) { it.copy(subnet = it.subnet?.copy(review = null, status = null, selectedGrant = null), phase = "idle") }
            }
        }
    }
    @Synchronized fun claimConsent(id: String): MeshConsent? {
        val consent = mutable.value.consent ?: return null
        if (consent.id != id || consent.epoch != epoch || claimedConsent != null || closed.get() || stopping.get()) return null
        claimedConsent = id; return consent
    }
    fun consentResult(id: String, allowed: Boolean) {
        val consent = synchronized(this) {
            val saved = mutable.value.consent ?: return
            if (saved.id != id || saved.epoch != epoch || claimedConsent != id) return
            claimedConsent = null; requestedStart = false
            mutable.value = mutable.value.copy(consent = null); saved
        }
        if (!allowed) { requestedStart = false; stop(); return }
        val admitted = execute { expected ->
            check(expected == consent.epoch && current(expected)) { "The connection request changed" }
            val owner = original()
            if (consent.subnetConnection != null) {
                val subnet = checkNotNull(mutable.value.subnet)
                val connection = checkNotNull(subnet.connection)
                check(connection.id == consent.subnetConnection && connection.device == subnet.device.id && !connection.wholeJoined)
                val enrollment = owner.subnetEnrollment(connection.id, checkNotNull(subnet.expectation))
                pendingUi = "subnet_packet_open"
                CenteralVpnController.startSubnetAfterConsent(application, enrollment) { !closed.get() && epoch == expected && !stopping.get() }
            } else {
                check(consent.devices == meshDeviceIds(mutable.value.devices)) { "The retained device selection changed" }
                check(consent.deviceNames == mutable.value.deviceNames) { "The reviewed device-name setting changed" }
                val enrollment = owner.enrollment(consent.devices)
                publish(expected) { it.copy(meshPresentationId = enrollment.presentationId) }
                pendingUi = "packet_open" // retained before the VpnRun reservation/Android dispatch
                CenteralVpnController.startMeshAfterConsent(application, enrollment, consent.deviceNames) { !closed.get() && epoch == expected && !stopping.get() }
            }
            requestedStart = false
            publish(expected) { it.copy(phase = "starting") }
        }
        if (!admitted) publish(consent.epoch) {
            val reason = "Authorization returned while another operation was finishing. Stop and finish cleanup before connecting again."
            it.copy(phase = "cleanup_pending", cleanupRequired = true, localCleanupError = reason, error = reason)
        }
    }
    fun consentLaunchFailed(id: String) {
        if (mutable.value.consent?.id != id) return
        requestedStart = false; stop()
    }
    fun stop() {
        if (closed.get() || !stopping.compareAndSet(false, true)) return
        val expected = synchronized(this) {
            epoch++; requestedStart = false; claimedConsent = null
            mutable.value = mutable.value.copy(review = null, consent = null, subnet = mutable.value.subnet?.copy(review = null),
                busy = true, selectionLocked = true, cleanupRequired = true, disconnectRequested = true, phase = "stopping")
            epoch
        }
        try { executor.execute {
            try {
                val owner = original()
                owner.requestStop()
                val unknown = CenteralVpnController.beginMeshTransition(application, owner.owner).use { transition ->
                    check(transition.stopAndAwait(60_000)) { "Original VPN writer cleanup is still pending" }
                    owner.cleanupAfterWriterJoined()
                }
                pendingUi = null; pendingDevices = emptyList()
                publish(expected) { it.copy(phase = "closed", disconnectRequested = false, observations = emptyList(), selectionLocked = false, cleanupRequired = false, localCleanupError = null,
                    subnet = it.subnet?.let { subnet -> subnet.copy(review = null, expectation = null, selectedGrant = null,
                        connection = subnet.connection?.copy(phase = "closed", wholeJoined = true)) },
                    error = if (unknown > 0) "$unknown packet write outcomes are unknown; the original writer closed" else null) }
            } catch (failure: Exception) {
                publish(expected) { it.copy(phase = "cleanup_pending", cleanupRequired = true, error = failure.message ?: "Original device cleanup remains pending") }
            } finally {
                stopping.set(false); publishOccupancy(expected)
            }
        } } catch (failure: Exception) {
            stopping.set(false); publish(expected) { it.copy(cleanupRequired = true, error = failure.message) }; publishOccupancy(expected)
        }
    }
    override fun onCleared() {
        closed.set(true); requestedStart = false
        synchronized(this) { claimedConsent = null; mutable.value = mutable.value.copy(consent = null) }
        executor.shutdown() // entered JNI work settles; no cancellation masquerading as cleanup
        super.onCleared()
    }
    class Factory(private val application: Application) : ViewModelProvider.Factory {
        override fun <T : ViewModel> create(modelClass: Class<T>): T {
            require(modelClass == DeviceMeshModel::class.java)
            @Suppress("UNCHECKED_CAST") return DeviceMeshModel(application) as T
        }
    }
}
