package com.smallthingz.centeral

import android.app.Application
import android.os.Looper
import android.os.SystemClock
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import com.smallthingz.centeral.network.CenteralVpnController
import com.smallthingz.centeral.network.VpnAccess
import com.smallthingz.centeral.network.VpnExit
import com.smallthingz.centeral.network.VpnOwner
import com.smallthingz.centeral.network.VpnSystemDnsReview
import com.smallthingz.centeral.network.VpnWire
import java.util.UUID
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONObject

internal data class InternetDevice(val account: String, val device: String, val name: String, val accountName: String)
internal data class InternetChoices(val owner: VpnOwner, val devices: List<InternetDevice>, val localDevice: String? = null)
internal data class InternetStart(val id: String, val owner: VpnOwner, val device: InternetDevice, val access: VpnAccess, val uiGeneration: Long,
    val requireIpv6: Boolean = false, val systemDns: VpnSystemDnsReview? = null)
internal data class InternetRoutingState(
    val binding: BuiltInTunnelBinding? = null,
    val choices: InternetChoices? = null,
    val loading: Boolean = false,
    val error: String? = null,
    val consent: InternetStart? = null,
    val pendingCleanup: Boolean = false,
    val autoLoad: Boolean = true,
    val hostObservation: InternetHostObservation? = null,
    val deviceSweep: InternetDeviceSweepResult? = null,
    val checkingDevices: Boolean = false,
    val deviceSweepUnavailable: Boolean = false,
)

/** Control-plane reads only. Connected peers are candidates, never advertised exit nodes. */
internal interface InternetDeviceReader {
    fun load(binding: BuiltInTunnelBinding): InternetChoices
    fun revalidate(start: InternetStart)
    fun observeHost(choices: InternetChoices, device: InternetDevice): InternetHostObservation? = null
    fun captureDeviceSweep(choices: InternetChoices, current: () -> Boolean): InternetDeviceSweepScope? = null
    fun observeDeviceSweepHost(choices: InternetChoices, device: InternetDevice, current: () -> Boolean): InternetHostObservation? =
        if (current()) observeHost(choices, device) else null
}

internal class ProviderInternetDeviceReader(private val application: Application) : InternetDeviceReader {
    private fun accountCurrent(binding: BuiltInTunnelBinding, state: AccountOperationState<Identity>): Boolean =
        state.accountGeneration == binding.accountGeneration && state.operation == null &&
            state.dashboard.operation == null && state.identity?.let {
                it.authenticated && it.publicId.equals(binding.accountId, true)
            } == true

    private fun request(binding: BuiltInTunnelBinding, generation: String?, operation: String, result: String): JSONObject {
        val response = requestValue(binding, generation, JSONObject().put("operation", operation))
        check(response.optString("result") == result) { "The device list is unavailable. Refresh and try again." }
        return response
    }

    private fun requestValue(binding: BuiltInTunnelBinding, generation: String?, value: JSONObject): JSONObject {
        check(Looper.myLooper() != Looper.getMainLooper())
        val raw = ProcessAccountOperations.get(application).executeBuiltin(
            eligible = { accountCurrent(binding, it) },
            action = {
                val json = value.toString()
                if (generation == null) RustBridge.nativeRequestForAccount(VpnWire.APP_ID, json, binding.accountId)
                else RustBridge.nativeRequestForOwner(VpnWire.APP_ID, json, binding.accountId, generation)
            },
        )
        val response = JSONObject(raw)
        if (generation != null) check(response.optString("provider_generation") == generation) {
            "The connection service changed. Refresh before requesting a connection."
        }
        return response
    }

    override fun load(binding: BuiltInTunnelBinding): InternetChoices {
        val identity = request(binding, null, "get_identity", "identity")
        check(identity.getJSONObject("data").getString("public_key").equals(binding.accountId, true))
        val generation = identity.getString("provider_generation").also { require(it.isNotBlank() && it.length <= 256) }
        val owner = VpnOwner(binding.accountId, binding.accountGeneration, generation)
        val metrics = request(binding, generation, "get_connection_metrics", "connection_metrics").getJSONArray("data")
        val people = request(binding, generation, "list_people", "people").getJSONArray("data")
        val devices = request(binding, generation, "list_devices", "devices").getJSONArray("data")
        require(metrics.length() <= 4096 && people.length() <= 4096 && devices.length() <= 4096)
        val names = (0 until people.length()).associate { index ->
            val value = people.getJSONObject(index)
            value.getString("public_key") to value.optString("display_name").takeUnless { it.isBlank() || it == "null" }
        }
        val ownNames = (0 until devices.length()).associate { index ->
            val value = devices.getJSONObject(index)
            value.getString("id") to value.optString("name").takeUnless(String::isBlank)
        }
        val pairs = mutableSetOf<Pair<String, String>>()
        val choices = (0 until metrics.length()).map { index ->
            val value = metrics.getJSONObject(index)
            val account = value.getString("account_public_key").also { require(Regex("[0-9a-fA-F]{64}").matches(it)) }
            val device = value.getString("device_id").also { require(it.isNotBlank() && it.length <= 256) }
            check(pairs.add(account to device)) { "The device list is ambiguous. Refresh before continuing." }
            InternetDevice(account, device,
                if (account.equals(owner.account, true)) ownNames[device] ?: "Your connected device" else "Connected device",
                if (account.equals(owner.account, true)) "Your account" else names[account] ?: "Connected account")
        }.sortedWith(compareBy<InternetDevice> { it.accountName }.thenBy { it.name }.thenBy { it.device })
        return InternetChoices(owner, choices, InternetHostAvailabilityWire.localDevice(devices))
    }

    override fun captureDeviceSweep(choices: InternetChoices, current: () -> Boolean): InternetDeviceSweepScope? {
        if (choices.localDevice == null || !current()) return null
        val binding = BuiltInTunnelBinding(choices.owner.account, choices.owner.accountGeneration)
        val generation = choices.owner.providerGeneration
        val devices = request(binding, generation, "list_devices", "devices").getJSONArray("data")
        if (!current()) return null
        val metrics = request(binding, generation, "get_connection_metrics", "connection_metrics").getJSONArray("data")
        return InternetHostAvailabilityWire.sweepScope(choices, devices, metrics)
    }

    override fun observeHost(choices: InternetChoices, device: InternetDevice): InternetHostObservation? =
        observeDeviceSweepHost(choices, device) { true }

    override fun observeDeviceSweepHost(choices: InternetChoices, device: InternetDevice, current: () -> Boolean): InternetHostObservation? {
        val value = InternetHostAvailabilityWire.request(choices, device) ?: return null
        if (!current()) return null
        val binding = BuiltInTunnelBinding(choices.owner.account, choices.owner.accountGeneration)
        val started = SystemClock.elapsedRealtime()
        val response = requestValue(binding, choices.owner.providerGeneration, value)
        // Older Providers and peers retain the existing manual request path.
        if (!current() || response.optString("result") != "vpn_host_availability" || response.isNull("data")) return null
        val metrics = request(binding, choices.owner.providerGeneration, "get_connection_metrics", "connection_metrics")
            .getJSONArray("data")
        return InternetHostAvailabilityWire.decode(response, metrics, choices, device, started, SystemClock.elapsedRealtime())
    }

    override fun revalidate(start: InternetStart) {
        val binding = BuiltInTunnelBinding(start.owner.account, start.owner.accountGeneration)
        val metrics = request(binding, start.owner.providerGeneration, "get_connection_metrics", "connection_metrics")
            .getJSONArray("data")
        require(metrics.length() <= 4096)
        check((0 until metrics.length()).count { index -> metrics.getJSONObject(index).let {
            it.getString("account_public_key") == start.device.account && it.getString("device_id") == start.device.device
        } } == 1) { "That device is no longer connected. Refresh and choose a connected device." }
    }
}

/** Retained across Activity recreation; no Activity, consent Intent, or credential is retained. */
internal class InternetRoutingModel(
    application: Application,
    private val reader: InternetDeviceReader = ProviderInternetDeviceReader(application),
    private val start: (InternetStart, () -> Boolean) -> Unit = { request, stillRequested ->
        CenteralVpnController.startAfterConsent(application, request.owner,
            VpnExit(request.device.account, request.device.device, request.access, request.requireIpv6, request.systemDns), stillRequested)
    },
    private val pendingCleanup: () -> Boolean = { CenteralVpnController.hasPendingCleanup(application) },
    private val stopRequest: () -> Unit = { CenteralVpnController.stop() },
) : AndroidViewModel(application) {
    private val controlThread = AtomicReference<Thread?>()
    private val worker = Executors.newSingleThreadExecutor { action ->
        Thread(action, "CenteralInternetControl").also(controlThread::set)
    }
    private val closed = AtomicBoolean(false)
    private val busy = AtomicBoolean(false)
    private val observingHost = AtomicBoolean(false)
    private val mutable = MutableStateFlow(InternetRoutingState())
    val state = mutable.asStateFlow()
    private val initialNavigationClaimed = AtomicBoolean(false)
    fun claimInitialNavigation(): Boolean = initialNavigationClaimed.compareAndSet(false, true)
    private val selectedInternet = MutableStateFlow(false)
    val internetSelected = selectedInternet.asStateFlow()
    @Synchronized fun selectInternet(selected: Boolean) {
        if (!selected) setDeviceSweepVisible(false)
        selectedInternet.value = selected
    }
    private var claimedConsent: String? = null
    @Volatile private var revision = 0L
    private var observedDevice: InternetDevice? = null
    private var observationRevision = 0L
    private var deviceSweepVisible = false
    private var deviceSweepRevision = 0L
    private var deviceSweepScope: InternetDeviceSweepScope? = null

    /** Visible picker only. Retiring the result never interrupts an admitted owner-bound request. */
    @Synchronized fun setDeviceSweepVisible(visible: Boolean) {
        if (deviceSweepVisible == visible) return
        deviceSweepVisible = visible
        if (!visible) retireDeviceSweep()
    }

    private fun retireDeviceSweep() {
        deviceSweepRevision++
        deviceSweepScope = null
        mutable.value = mutable.value.copy(deviceSweep = null, checkingDevices = false, deviceSweepUnavailable = false)
    }

    fun checkMyDevices() {
        val wave = synchronized(this) {
            val state = mutable.value
            val choices = state.choices ?: return
            val binding = state.binding ?: return
            if (!deviceSweepVisible || closed.get() || busy.get() || state.loading || state.checkingDevices ||
                state.deviceSweepUnavailable || state.consent != null || state.pendingCleanup || choices.localDevice == null) return
            val continuing = state.deviceSweep?.takeIf { it.checked > 0 && it.checked < it.total }
            mutable.value = state.copy(checkingDevices = true, deviceSweepUnavailable = false)
            SweepRead(binding, revision, deviceSweepRevision, choices, deviceSweepScope.takeIf { continuing != null }, continuing?.checked ?: 0)
        }
        try {
            worker.execute { runDeviceSweep(wave) }
        } catch (_: java.util.concurrent.RejectedExecutionException) {
            completeDeviceSweep(wave, null, null)
        }
    }

    private data class SweepRead(
        val binding: BuiltInTunnelBinding,
        val epoch: Long,
        val visibilityEpoch: Long,
        val choices: InternetChoices,
        val previous: InternetDeviceSweepScope?,
        val checked: Int,
    )

    @Synchronized private fun sweepCurrent(wave: SweepRead): Boolean {
        val state = mutable.value
        return current(wave.binding, wave.epoch) && deviceSweepVisible && deviceSweepRevision == wave.visibilityEpoch &&
            state.checkingDevices && state.choices == wave.choices && !busy.get() && !state.loading &&
            state.consent == null && !state.pendingCleanup
    }

    private fun runDeviceSweep(wave: SweepRead) {
        val current = { sweepCurrent(wave) }
        if (!current()) return
        val scope = runCatching { reader.captureDeviceSweep(wave.choices, current) }.getOrNull()
        val result = if (scope != null && (wave.previous == null || wave.previous == scope)) {
            runCatching {
                checkInternetDeviceSweepWave(wave.choices, scope, wave.checked,
                    now = SystemClock::elapsedRealtime,
                    waitUntil = { earliest, current ->
                        while (current()) {
                            val remaining = earliest - SystemClock.elapsedRealtime()
                            if (remaining <= 0) break
                            Thread.sleep(remaining.coerceAtMost(40L))
                        }
                    },
                    current = current,
                    routesCurrent = { reader.captureDeviceSweep(wave.choices, current) == scope },
                    read = { device -> runCatching { reader.observeDeviceSweepHost(wave.choices, device, current) }.getOrNull() },
                )
            }.getOrNull()
        } else null
        completeDeviceSweep(wave, scope, result)
    }

    @Synchronized private fun completeDeviceSweep(wave: SweepRead, scope: InternetDeviceSweepScope?, result: InternetDeviceSweepResult?) {
        if (!sweepCurrent(wave)) return
        deviceSweepScope = scope.takeIf { result != null }
        mutable.value = mutable.value.copy(checkingDevices = false, deviceSweep = result, deviceSweepUnavailable = result == null)
    }

    /** One selected peer, using the existing serial worker; no request/consent state is created. */
    @Synchronized fun selectHostObservation(device: InternetDevice?) {
        if (observedDevice == device) return
        observedDevice = device
        observationRevision++
        mutable.value = mutable.value.copy(hostObservation = null)
    }

    fun refreshHostObservation(): Boolean {
        val snapshot = synchronized(this) {
            val state = mutable.value
            val choices = state.choices ?: return false
            val device = observedDevice?.takeIf { it in choices.devices } ?: return false
            val binding = state.binding ?: return false
            if (busy.get() || state.checkingDevices || state.consent != null || state.pendingCleanup || closed.get()) return false
            if (!observingHost.compareAndSet(false, true)) return false
            HostRead(binding, revision, observationRevision, choices, device)
        }
        try {
            worker.execute {
                try {
                    val admitted = synchronized(this) { hostReadCurrent(snapshot) }
                    if (!admitted) return@execute
                    val report = runCatching { reader.observeHost(snapshot.choices, snapshot.device) }.getOrNull()
                    synchronized(this) {
                        if (hostReadCurrent(snapshot)) mutable.value = mutable.value.copy(hostObservation =
                            report?.takeIf { it.owner == snapshot.choices.owner && it.device == snapshot.device })
                    }
                } finally { observingHost.set(false) }
            }
        } catch (_: Exception) { observingHost.set(false); return false }
        return true
    }

    private data class HostRead(val binding: BuiltInTunnelBinding, val epoch: Long, val observationEpoch: Long,
        val choices: InternetChoices, val device: InternetDevice)
    private fun hostReadCurrent(read: HostRead): Boolean = current(read.binding, read.epoch) &&
        observationRevision == read.observationEpoch && observedDevice == read.device &&
        mutable.value.choices == read.choices && !mutable.value.checkingDevices && mutable.value.consent == null && !mutable.value.pendingCleanup

    @Synchronized fun bind(binding: BuiltInTunnelBinding?) {
        if (mutable.value.binding == binding) return
        revision++
        observationRevision++
        observedDevice = null
        claimedConsent = null
        retireDeviceSweep()
        mutable.value = InternetRoutingState(binding = binding, loading = busy.get())
    }
    fun refresh() {
        if (busy.get() || mutable.value.consent != null) return
        val binding = mutable.value.binding ?: return
        val epoch = revision
        synchronized(this) { if (current(binding, epoch)) {
            observationRevision++
            mutable.value = mutable.value.copy(autoLoad = false, hostObservation = null)
        } }
        execute(binding, epoch) {
            val choices = reader.load(binding)
            val cleanup = pendingCleanup()
            synchronized(this) {
                if (current(binding, epoch)) mutable.value = mutable.value.copy(choices = choices, pendingCleanup = cleanup, error = null)
            }
        }
    }
    fun request(device: InternetDevice, privateNetwork: Boolean, requireIpv6: Boolean = false,
        systemDns: VpnSystemDnsReview? = null, reviewedOwner: VpnOwner? = null) {
        val state = mutable.value
        val choices = state.choices ?: return
        val binding = state.binding ?: return
        val epoch = revision
        if (state.consent != null || state.pendingCleanup || device !in choices.devices) return
        if (reviewedOwner != null && reviewedOwner != choices.owner) {
            report("The connection service changed. Review the selected device again.")
            return
        }
        if (systemDns != null && (reviewedOwner == null || privateNetwork || requireIpv6 || systemDns.localDevice != choices.localDevice)) {
            report("Review the selected device and its IPv4 internet-only DNS offer again.")
            return
        }
        val request = InternetStart(UUID.randomUUID().toString(), choices.owner, device,
            if (privateNetwork) VpnAccess.INTERNET_AND_PRIVATE_NETWORKS else VpnAccess.INTERNET_ONLY, epoch, requireIpv6, systemDns)
        execute(binding, epoch) {
            reader.revalidate(request)
            synchronized(this) {
                if (current(binding, epoch)) { claimedConsent = null; mutable.value = mutable.value.copy(consent = request) }
            }
        }
    }
    /** Claim before launching Android consent; a recreated composition cannot launch it twice. */
    @Synchronized fun claimConsent(id: String): InternetStart? {
        val request = mutable.value.consent?.takeIf { it.id == id } ?: return null
        if (busy.get() || claimedConsent != null || !current(BuiltInTunnelBinding(request.owner.account, request.owner.accountGeneration), request.uiGeneration)) return null
        claimedConsent = id
        return request
    }
    fun consentResult(id: String, allowed: Boolean) {
        val request = synchronized(this) {
            val pending = mutable.value.consent?.takeIf { it.id == id && claimedConsent == id } ?: return
            claimedConsent = null
            mutable.value = mutable.value.copy(consent = null,
                error = if (allowed) null else "VPN permission was not granted. No connection was started.")
            pending
        }
        if (!allowed) return
        val binding = BuiltInTunnelBinding(request.owner.account, request.owner.accountGeneration)
        execute(binding, request.uiGeneration) {
            reader.revalidate(request)
            check(current(binding, request.uiGeneration)) { "The account changed. No VPN connection was started." }
            // The service checks this lock-free predicate inside its atomic start reservation.
            // Never hold the UI model monitor across Android's service-start Binder call.
            start(request) { current(binding, request.uiGeneration) }
        }
    }
    @Synchronized fun consentLaunchFailed(id: String) {
        if (mutable.value.consent?.id != id) return
        claimedConsent = null
        mutable.value = mutable.value.copy(consent = null, error = "Android VPN permission could not be opened. Try again.")
    }
    fun stop() {
        synchronized(this) {
            revision++
            observationRevision++
            observedDevice = null
            claimedConsent = null
            retireDeviceSweep()
            mutable.value = mutable.value.copy(consent = null, loading = busy.get(), autoLoad = false, hostObservation = null)
        }
        stopRequest()
    }
    fun reconnect() {
        runCatching { CenteralVpnController.reconnect() }
            .onFailure { report("This connection cannot retry yet. Check its status or stop it first.") }
    }
    fun retryCleanup() {
        runCatching { CenteralVpnController.retryCleanup(getApplication<Application>()) }
            .onFailure { report("VPN cleanup has not finished. Try cleanup again.") }
    }
    fun approveDns(token: String) {
        runCatching { check(CenteralVpnController.approveDns(token)) }
            .onFailure { report("The DNS request changed. Review the current connection request.") }
    }
    @Synchronized fun dismissError() { mutable.value = mutable.value.copy(error = null) }
    @Synchronized private fun report(message: String) { mutable.value = mutable.value.copy(error = message) }
    private fun current(binding: BuiltInTunnelBinding, epoch: Long): Boolean = !closed.get() && revision == epoch && mutable.value.binding == binding
    private fun execute(binding: BuiltInTunnelBinding, epoch: Long, action: () -> Unit) {
        if (!current(binding, epoch)) return
        if (!busy.compareAndSet(false, true)) { report("Network controls are still finishing an earlier request. Try again when it finishes."); return }
        synchronized(this) { if (current(binding, epoch)) {
            retireDeviceSweep()
            mutable.value = mutable.value.copy(loading = true, error = null)
        } }
        try {
            worker.execute {
                try { check(current(binding, epoch)); action() }
                catch (_: Exception) { synchronized(this) {
                    if (current(binding, epoch)) mutable.value = mutable.value.copy(error = "The request could not finish. Check the connection status before trying again.")
                } }
                finally {
                    synchronized(this) {
                        busy.set(false)
                        mutable.value = mutable.value.copy(loading = false)
                    }
                }
            }
        } catch (_: Exception) {
            synchronized(this) {
                busy.set(false)
                if (mutable.value.binding == binding) mutable.value = mutable.value.copy(loading = false, error = "The network controls are closing.")
                else mutable.value = mutable.value.copy(loading = false)
            }
        }
    }
    override fun onCleared() {
        closed.set(true)
        synchronized(this) {
            observationRevision++; observedDevice = null; claimedConsent = null
            retireDeviceSweep()
            mutable.value = mutable.value.copy(consent = null, hostObservation = null)
        }
        worker.shutdown() // Entered owner-bound reads complete; closed guard prevents later Start.
        super.onCleared()
    }
    /** Bounded observation after ViewModel clearing; completion means the actual owned thread joined. */
    internal fun awaitControlClosure(timeoutMillis: Long): Boolean {
        require(timeoutMillis in 1..30_000)
        if (!closed.get()) return false
        val thread = controlThread.get()
        check(thread !== Thread.currentThread())
        thread?.join(timeoutMillis)
        return thread?.isAlive != true && worker.isTerminated
    }
    class Factory(private val application: Application) : ViewModelProvider.Factory {
        override fun <T : ViewModel> create(modelClass: Class<T>): T {
            require(modelClass == InternetRoutingModel::class.java)
            @Suppress("UNCHECKED_CAST") return InternetRoutingModel(application) as T
        }
    }
}
