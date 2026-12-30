package com.smallthingz.centeral.network

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.VpnService
import android.os.Build
import android.os.Looper
import android.os.SystemClock
import android.os.ParcelFileDescriptor
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.MainActivity
import com.smallthingz.centeral.RustBridge
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

internal sealed interface VpnStatus {
    data object Stopped : VpnStatus
    data object Connecting : VpnStatus
    data class AwaitingDnsApproval(val token: String, val resolvers: List<String>, val exitDevice: String, val systemProxy: Boolean = false) : VpnStatus
    data class Connected(val exitDevice: String, val mtu: Int, val dualStack: Boolean = false) : VpnStatus
    data class MeshConnected(val presentationId: String, val peerAddresses: Map<String, String>, val mtu: Int, val deviceNames: Boolean = false) : VpnStatus
    data class SubnetConnected(val prefix: String, val mtu: Int) : VpnStatus
    data class Suspended(val reason: String, val exitDevice: String, val enabledIntent: Boolean = true, val allowRetry: Boolean = true) : VpnStatus
    data class CleanupPending(val reason: String) : VpnStatus
    data class Failed(val reason: String) : VpnStatus
}

internal object CenteralVpnController {
    val status: StateFlow<VpnStatus> get() = VpnRun.status
    val exitHostStatus: StateFlow<AndroidExitHostLifecycle.State?> get() = VpnRun.exitHostStatus
    fun startExitHost(context: Context, owner: VpnOwner, device: String, names: (String, String) -> String) {
        val app = context.applicationContext
        check(owner.current(app) && !VpnJournal(app).exists())
        val slot = VpnRun.reserveExitHost(app, owner, device, names)
        try {
            app.startForegroundService(Intent(app, AndroidExitHostService::class.java)
                .setAction(AndroidExitHostService.START).putExtra("slot", slot.token))
        } catch (failure: Exception) {
            VpnRun.exitHostUnstarted(slot)
            throw failure
        }
    }
    fun exitHostAccept(request: AndroidExitHostLifecycle.TransportRequest) { VpnRun.exitHostLifecycle()?.acceptTransport(request) }
    fun exitHostReview(offer: AndroidExitHostLifecycle.Offer) { VpnRun.exitHostLifecycle()?.review(offer) }
    fun exitHostConfirm(offer: AndroidExitHostLifecycle.Offer) { VpnRun.exitHostLifecycle()?.confirm(offer) }
    fun exitHostDismiss() { VpnRun.exitHostLifecycle()?.dismissReview() }
    fun stopExitHost() { VpnRun.stopExitHost() }
    fun retryExitHostCleanup() { VpnRun.retryExitHostCleanup() }
    fun prepare(context: Context): Intent? = VpnService.prepare(context)
    fun startAfterConsent(context: Context, owner: VpnOwner, exit: VpnExit, stillRequested: () -> Boolean = { true }) {
        val application = context.applicationContext
        check(VpnService.prepare(application) == null) { "Android VPN consent is required" }
        check(owner.current(application)) { "The selected account changed" }
        check(!VpnJournal(application).exists()) { "Previous VPN cleanup is pending" }
        // Reserve BEFORE Android dispatch; Stop or an account barrier invalidates this exact token.
        val slot = VpnRun.reserve(application, owner, exit, stillRequested)
        try { application.startForegroundService(Intent(application, CenteralVpnService::class.java)
            .setAction(CenteralVpnService.START).putExtra("slot", slot.token)) }
        catch (failure: Exception) { VpnRun.cancelUnstarted(slot, "Android did not start the VPN service"); throw failure }
    }
    fun startMeshAfterConsent(context: Context, enrollment: MeshVpnEnrollment, deviceNames: Boolean = false, stillRequested: () -> Boolean = { true }) {
        val application = context.applicationContext
        check(VpnService.prepare(application) == null) { "Android VPN consent is required" }
        check(enrollment.owner.current(application)) { "The selected account changed" }
        check(!VpnJournal(application).exists()) { "Previous Internet routing cleanup is pending" }
        check(!deviceNames || endpointDnsUpstreamAvailable()) { "Device names require Android 10 or later" }
        // Reserve the SAME role owner before invoking the retained PacketOpen command.
        val slot = VpnRun.reserveMesh(application, enrollment, deviceNames, stillRequested)
        try { application.startForegroundService(Intent(application, CenteralVpnService::class.java)
            .setAction(CenteralVpnService.START).putExtra("slot", slot.token)) }
        catch (failure: Exception) { VpnRun.cancelUnstarted(slot, "Android did not start device networking"); throw failure }
    }
    fun meshStatus(owner: VpnOwner): VpnStatus? = VpnRun.meshStatus(owner)
    fun startSubnetAfterConsent(context: Context, enrollment: SubnetVpnEnrollment, stillRequested: () -> Boolean) {
        val application = context.applicationContext
        check(VpnService.prepare(application) == null) { "Android VPN consent is required" }
        check(enrollment.owner.current(application)) { "The selected account changed" }
        check(!VpnJournal(application).exists()) { "Previous Internet routing cleanup is pending" }
        val slot = VpnRun.reserveSubnet(application, enrollment, stillRequested)
        try { application.startForegroundService(Intent(application, CenteralVpnService::class.java)
            .setAction(CenteralVpnService.START).putExtra("slot", slot.token)) }
        catch (failure: Exception) { VpnRun.cancelUnstarted(slot, "Android did not start network access"); throw failure }
    }
    fun meshOutcome(owner: VpnOwner): VpnStatus? = VpnRun.meshOutcome(owner)
    fun stop() = VpnRun.stopActive("Stopping VPN")
    fun reconnect() = VpnRun.reconnect()
    fun approveDns(token: String): Boolean = VpnRun.approveDns(token)
    fun hasPendingCleanup(context: Context): Boolean = VpnJournal(context).exists()
    fun retryCleanup(context: Context) { VpnRun.startCleanup(context.applicationContext, null, transition = false) }
    fun beginMeshTransition(context: Context, owner: VpnOwner): MeshTransitionLease = VpnRun.beginMeshTransition(context.applicationContext, owner)
    fun beginAccountTransition(context: Context): AccountTransitionLease = VpnRun.beginTransition(context.applicationContext)
    /** Convenience only. Account mutations must retain beginAccountTransition() THROUGH their future. */
    fun stopAndAwait(context: Context, timeoutMillis: Long): Boolean = beginAccountTransition(context).use { it.stopAndAwait(timeoutMillis) }
}

internal class AccountTransitionLease internal constructor(private val application: Context, private val captured: VpnSlot?, private val exitHost: AndroidExitHostSlot?) : AutoCloseable {
    private val closed = AtomicBoolean(false)
    fun stopAndAwait(timeoutMillis: Long): Boolean {
        check(!closed.get()); check(Looper.myLooper() != Looper.getMainLooper()); require(timeoutMillis in 1..60_000)
        val start = SystemClock.elapsedRealtime()
        if (exitHost != null && !exitHost.closed.await(timeoutMillis, java.util.concurrent.TimeUnit.MILLISECONDS)) return false
        val remaining = (timeoutMillis - (SystemClock.elapsedRealtime() - start)).coerceAtLeast(1)
        return VpnRun.awaitDisabled(application, captured, remaining)
    }
    override fun close() { if (closed.compareAndSet(false, true)) VpnRun.endTransition() }
}

/** Held through the caller's actual native cleanup receipt, not just Thread.join. */
internal class MeshTransitionLease internal constructor(private val application: Context, private val captured: VpnSlot?) : AutoCloseable {
    private val closed = AtomicBoolean(false)
    fun stopAndAwait(timeoutMillis: Long): Boolean {
        check(!closed.get() && Looper.myLooper() != Looper.getMainLooper()); require(timeoutMillis in 1..60_000)
        if (captured == null) return true
        val slot = VpnRun.startCleanup(application, captured, transition = true)
        val worker = slot?.worker
        check(worker !== Thread.currentThread())
        worker?.join(timeoutMillis)
        return captured.cleanupComplete()
    }
    override fun close() { if (closed.compareAndSet(false,true)) VpnRun.endTransition() }
}

internal sealed interface VpnRole {
    data class Exit(val exit: VpnExit) : VpnRole
    data class Mesh(val enrollment: MeshVpnEnrollment, val deviceNames: Boolean = false) : VpnRole
    data class Subnet(val enrollment: SubnetVpnEnrollment) : VpnRole
}
internal class VpnSlot(val application: Context, val owner: VpnOwner, val role: VpnRole) {
    constructor(application: Context, owner: VpnOwner, exit: VpnExit) : this(application, owner, VpnRole.Exit(exit))
    val exit: VpnExit get() = (role as VpnRole.Exit).exit
    val mesh: MeshVpnEnrollment? get() = (role as? VpnRole.Mesh)?.enrollment
    val deviceNames: Boolean get() = (role as? VpnRole.Mesh)?.deviceNames == true
    val subnet: SubnetVpnEnrollment? get() = (role as? VpnRole.Subnet)?.enrollment
    val packetRole: Boolean get() = role is VpnRole.Mesh || role is VpnRole.Subnet
    @Volatile var meshLane: NativeMeshPacketLane? = null
    @Volatile var subnetLane: NativeSubnetPacketLane? = null
    @Volatile var underlayMonitor: SubnetUnderlayMonitor? = null
    @Volatile var endpointDns: EndpointDnsPump? = null
    @Volatile var meshWriter: Thread? = null
    @Volatile var meshCleanupAttempted = false
    val token = VpnWire.nonce()
    val disabled = AtomicBoolean(false)
    val invalid = AtomicReference<String?>(null)
    val wake = Object()
    val tun = AtomicReference<ParcelFileDescriptor?>(null)
    private val descriptors = mutableListOf<ParcelFileDescriptor>()
    @Volatile var service: CenteralVpnService? = null
    @Volatile var worker: Thread? = null
    @Volatile var lane: NativeVpnPacketLane? = null
    @Volatile var sessionClosed = false
    @Volatile var failure: String? = null
    @Volatile var reconnect = false
    @Volatile var dnsToken: String? = null
    @Volatile var dnsApproved = false
    @Volatile var approvedResolvers: List<String>? = null
    @Volatile var lastLaneFailure: String? = null
    @Synchronized fun installTun(descriptor: ParcelFileDescriptor) {
        descriptors.add(descriptor)
        if (disabled.get()) {
            descriptor.close(); descriptors.remove(descriptor)
            error("VPN was stopped while Android was establishing its interface")
        }
        // Mesh keeps one descriptor for its fixed peer route set. Replacement
        // requires the old writer's actual join and an explicit new reservation.
        if (packetRole && tun.get() != null) { descriptor.close(); descriptors.remove(descriptor); error("Original device interface still owned") }
        val old = tun.getAndSet(descriptor)
        if (old != null) { old.close(); descriptors.remove(old) }
    }
    @Synchronized fun closeTuns(): Boolean {
        val iterator = descriptors.iterator()
        while (iterator.hasNext()) { val fd = iterator.next()
            try { fd.close(); tun.compareAndSet(fd, null); iterator.remove() } catch (_: Exception) { /* retain exact descriptor */ }
        }
        return descriptors.isEmpty()
    }
    @Synchronized fun noDescriptors() = descriptors.isEmpty()
    @Synchronized fun closePacketResources(): Boolean {
        var complete = true
        fun pending(problem: String) {
            complete = false
            val previous = failure
            if (previous == null) failure = problem
            else if (!previous.contains(problem)) failure = "$previous; $problem"
        }
        // The caller has joined the original writer. Independent DNS cleanup
        // debt must not leave its now-unserviced TUN/DNS route installed.
        val dns = endpointDns
        if (dns != null) {
            try {
                if (dns.finishStop()) endpointDns = null
                else pending(dns.cleanupProblem() ?: "Original device-name DNS cleanup remains pending")
            } catch (_: Exception) {
                pending(dns.cleanupProblem() ?: "Original device-name DNS cleanup remains pending")
            }
        }
        if (!closeTuns()) pending("Original device interface closure remains pending")
        val monitor = underlayMonitor
        if (monitor != null) {
            try { monitor.close(); underlayMonitor = null }
            catch (_: Exception) { pending("Original network observation cleanup remains pending") }
        }
        return complete
    }
    fun wake() { synchronized(wake) { wake.notifyAll() } }
    fun cleanupComplete() = sessionClosed && noDescriptors() && underlayMonitor == null && endpointDns == null && lane == null && worker?.isAlive != true
}
/** Historical failure text survives cleanup; only the live Suspended state describes blocking. */
internal fun VpnSlot.recordExitConnectionFailure() {
    if (!disabled.get()) failure = if (tun.get() != null) "The exit connection was interrupted."
        else "MySync could not start Internet routing. Review the selected device and permissions, then request access again."
    if (!disabled.get() && tun.get() != null) VpnRun.update(this,
        VpnStatus.Suspended("The exit connection stopped; VPN routing remains selected", exit.device, allowRetry = exit.systemDns == null))
}

private fun VpnOwner.current(context: Context): Boolean {
    val state = ProcessAccountOperations.get(context).snapshot()
    return state.accountGeneration == accountGeneration && state.identity?.let { it.authenticated && it.publicId.equals(account, true) } == true
}

internal object VpnRun {
    private var active: VpnSlot? = null
    private var host: AndroidExitHostSlot? = null
    private val hostState = MutableStateFlow<AndroidExitHostLifecycle.State?>(null)
    val exitHostStatus = hostState.asStateFlow()

    @Synchronized fun reserveExitHost(application: Context, owner: VpnOwner, device: String, names: (String, String) -> String): AndroidExitHostSlot {
        check(transitions == 0 && active == null && host == null && owner.current(application))
        return AndroidExitHostSlot(application, owner, device, names).also {
            host = it
            hostState.value = AndroidExitHostLifecycle.State.Inactive
        }
    }
    @Synchronized fun attachExitHost(token: String?, service: AndroidExitHostService): AndroidExitHostSlot? {
        val slot = host ?: return null
        if (slot.token != token || slot.stopped.get() || slot.service != null || transitions != 0) return null
        slot.service = service
        return slot
    }
    @Synchronized fun hasAttachedExitHost(service: AndroidExitHostService): Boolean = host?.service === service
    @Synchronized fun stopOwnedExitHost(service: AndroidExitHostService, token: String? = null) {
        val slot = host ?: return
        if (token == null) {
            // Only onDestroy supplies no generation. Notification deliveries require one.
            if (slot.service === service) stopExitHost()
        } else if (ExitHostStopIdentity.notification(slot.service, service, slot.token, token)) {
            stopExitHost()
        }
    }
    @Synchronized fun exitHostLifecycle(): AndroidExitHostLifecycle? = host?.lifecycle
    @Synchronized fun retryExitHostCleanup() {
        val slot = host ?: return
        if (hostState.value != AndroidExitHostLifecycle.State.CleanupPending) return
        val original = slot.worker ?: return
        if (original.isAlive) { slot.retry.wake(); return }
        original.join()
        slot.stop()
        val cleanup = Thread({ settleExitHost(slot) }, "Centeral IPv4 exit original cleanup")
        slot.worker = cleanup
        try { cleanup.start(); observeExitHost(slot, cleanup) }
        catch (_: Exception) { slot.worker = original }
    }
    @Synchronized fun exitHostUnstarted(slot: AndroidExitHostSlot, problem: String? = null) {
        if (host !== slot || slot.worker != null) return
        slot.stopped.set(true)
        hostState.value = problem?.let { AndroidExitHostLifecycle.State.Unavailable(it) }
            ?: AndroidExitHostLifecycle.State.Stopped
        host = null
        slot.closed.countDown()
    }
    @Synchronized fun stopExitHost() {
        val slot = host ?: return
        slot.stop()
        if (slot.worker == null) exitHostUnstarted(slot)
    }
    @Synchronized fun launchExitHost(slot: AndroidExitHostSlot): Boolean {
        if (host !== slot || slot.stopped.get() || slot.worker != null || transitions != 0) return false
        val worker = Thread({ runExitHost(slot) }, "Centeral IPv4 exit control")
        slot.worker = worker
        try {
            worker.start()
        } catch (failure: Exception) {
            slot.worker = null
            exitHostUnstarted(slot)
            throw failure
        }
        observeExitHost(slot, worker)
        return true
    }
    private fun observeExitHost(slot: AndroidExitHostSlot, worker: Thread) {
        val handler = android.os.Handler(Looper.getMainLooper())
        handler.post(object : Runnable {
            override fun run() {
                if (worker.isAlive) handler.postDelayed(this, 50)
                else { worker.join(); exitHostJoined(slot, worker) }
            }
        })
    }
    private fun runExitHost(slot: AndroidExitHostSlot) {
        var startupProblem = "Internet sharing could not verify the current account."
        try {
            check(!slot.stopped.get() && slot.owner.current(slot.application))
            startupProblem = "Internet sharing could not prepare the device connection."
            val protected = slot.openScope()
            startupProblem = "Internet sharing could not prepare IPv4 and DNS on the current Android connection."
            val platform = AndroidExitOriginalNetwork.capture(slot.application, protected, slot::invalidate) {
                !slot.stopped.get() && slot.owner.current(slot.application)
            }
            slot.capture(platform)
            startupProblem = "Internet sharing could not monitor the current Android connection."
            platform.startWatching()
            startupProblem = "Internet sharing could not prepare this device."
            val original = AndroidExitHostOriginal(slot, platform, protected)
            val lifecycle = AndroidExitHostLifecycle(original, SystemClock::elapsedRealtime)
            slot.install(lifecycle)
            startupProblem = "Internet sharing could not start on the current account."
            if (!slot.stopped.get()) original.register()
        } catch (_: Exception) {
            if (!slot.controlStopRequested.get()) slot.startupProblem = startupProblem
            slot.stop()
        }
        settleExitHost(slot)
    }
    private fun settleExitHost(slot: AndroidExitHostSlot) {
        val lifecycle = slot.lifecycle
        if (lifecycle == null) {
            val orphan = slot.originalPlatform
            while (!runCatching { (orphan == null || orphan.shutdownOriginal()) && slot.closePartialScope() }.getOrDefault(false)) {
                hostState.value = AndroidExitHostLifecycle.State.CleanupPending
                slot.retry.await(1_000)
            }
            slot.originalPlatformClosed = true
            return
        }
        try {
            slot.controlTick(hostState)
        } catch (_: InterruptedException) {
            // The exact control owner stops on interruption and settles the same resources.
            lifecycle.stop()
            slot.controlTick(hostState)
        }
    }
    @Synchronized private fun exitHostJoined(slot: AndroidExitHostSlot, worker: Thread) {
        if (host !== slot || slot.worker !== worker) return
        val state = slot.lifecycle?.state?.value
        if ((state != null && slot.lifecycle?.cleanupComplete() != true) ||
            (state == null && slot.needsPartialSettlement() && !slot.originalPlatformClosed)) {
            hostState.value = AndroidExitHostLifecycle.State.CleanupPending
            return
        }
        hostState.value = slot.startupProblem?.let { AndroidExitHostLifecycle.State.Unavailable(it) }
            ?: (state as? AndroidExitHostLifecycle.State.Unavailable) ?: AndroidExitHostLifecycle.State.Stopped
        host = null
        slot.closed.countDown()
        slot.service?.finishOwned()
    }
    private var lastMeshOutcome: Pair<VpnOwner, VpnStatus>? = null
    private var transitions = 0
    private val mutable = MutableStateFlow<VpnStatus>(VpnStatus.Stopped)
    val status = mutable.asStateFlow()
    @Synchronized fun meshStatus(owner: VpnOwner): VpnStatus? = active?.takeIf { it.packetRole && it.owner == owner }?.let { mutable.value }
    /** Presentation only: a terminal receipt is not a live role or new admission. */
    @Synchronized fun meshOutcome(owner: VpnOwner): VpnStatus? = meshStatus(owner)
        ?: lastMeshOutcome?.takeIf { it.first == owner }?.second
    @Synchronized fun reserve(application: Context, owner: VpnOwner, exit: VpnExit, stillRequested: () -> Boolean): VpnSlot {
        check(transitions == 0 && active == null && host == null) { "VPN shutdown or account transition is still running" }
        check(stillRequested()) { "The VPN start request was cancelled" } // lock-free caller revision guard
        return VpnSlot(application, owner, exit).also { active = it; mutable.value = VpnStatus.Connecting }
    }
    @Synchronized fun reserveMesh(application: Context, enrollment: MeshVpnEnrollment, deviceNames: Boolean = false, stillRequested: () -> Boolean): VpnSlot {
        check(transitions == 0 && active == null && host == null) { "Stop the original VPN role and finish its cleanup first" }
        check(stillRequested()) { "Device networking start was cancelled" }
        check(!deviceNames || endpointDnsUpstreamAvailable()) { "Device names require Android 10 or later" }
        return VpnSlot(application, enrollment.owner, VpnRole.Mesh(enrollment, deviceNames)).also { active = it; mutable.value = VpnStatus.Connecting }
    }
    @Synchronized fun reserveSubnet(application: Context, enrollment: SubnetVpnEnrollment, stillRequested: () -> Boolean): VpnSlot {
        check(transitions == 0 && active == null && host == null) { "Stop the original VPN role and finish its cleanup first" }
        check(stillRequested()) { "Network access was cancelled" }
        return VpnSlot(application, enrollment.owner, VpnRole.Subnet(enrollment)).also { active = it; mutable.value = VpnStatus.Connecting }
    }
    @Synchronized fun attach(token: String?, service: CenteralVpnService): VpnSlot? {
        val slot = active ?: return null
        if (transitions != 0 || slot.disabled.get() || slot.token != token || slot.service != null || slot.worker != null) return null
        slot.service = service; return slot
    }
    @Synchronized fun hasAttachedOwner(service: CenteralVpnService): Boolean = active?.service === service
    @Synchronized fun launch(slot: VpnSlot, worker: Thread): Boolean {
        if (active !== slot || transitions != 0 || slot.disabled.get() || slot.worker != null) return false
        slot.worker = worker
        if (slot.packetRole) slot.meshWriter = worker
        try { worker.start(); observe(slot, worker) }
        catch (failure: Exception) { slot.failure = "The VPN worker could not start"; slot.disabled.set(true); joined(slot, worker); throw failure }
        return true
    }
    @Synchronized fun update(slot: VpnSlot, value: VpnStatus) {
        if (active !== slot || (slot.disabled.get() && (value is VpnStatus.Connected || value is VpnStatus.MeshConnected || value is VpnStatus.SubnetConnected || value is VpnStatus.Suspended || value is VpnStatus.AwaitingDnsApproval))) return
        mutable.value = value; slot.service?.updateNotification(value)
    }
    @Synchronized fun hideMeshRoutes(slot: VpnSlot) {
        if (active === slot && mutable.value is VpnStatus.MeshConnected) update(slot, VpnStatus.Connecting)
    }
    @Synchronized fun cancelUnstarted(slot: VpnSlot, reason: String) {
        if (active !== slot || slot.worker != null) return
        slot.disabled.set(true); slot.failure = reason
        if (slot.packetRole) { startCleanup(slot.application, slot, transition = true); return }
        active = null; mutable.value = VpnStatus.Failed(reason)
    }
    @Synchronized fun stopActive(reason: String) { active?.let { disable(it, reason) } }
    @Synchronized fun stopOwned(service: CenteralVpnService, reason: String) {
        active?.takeIf { it.service === service }?.let { it.failure = reason; disable(it, reason) }
    }
    private fun disable(slot: VpnSlot, reason: String) {
        slot.disabled.set(true); slot.dnsToken = null
        slot.endpointDns?.requestStop()
        if (!slot.packetRole) slot.closeTuns()
        // Mesh nonblocking I/O stops in its original worker; never close/reuse its
        // descriptor concurrently with a write. The cleanup worker closes after join.
        slot.wake()
        if (active === slot) {
            mutable.value = VpnStatus.CleanupPending(reason); slot.service?.updateNotification(mutable.value)
            if (slot.worker == null) {
                if (slot.packetRole) startCleanup(slot.application, slot, transition = true)
                else { active = null; mutable.value = slot.failure?.let(VpnStatus::Failed) ?: VpnStatus.Stopped; slot.service?.finishOwned() }
            }
        }
    }
    @Synchronized fun reconnect() {
        check(transitions == 0); val slot = checkNotNull(active)
        check(!slot.packetRole && !slot.disabled.get() && slot.tun.get() != null && mutable.value is VpnStatus.Suspended)
        check(slot.exit.systemDns == null) { "Stop and review a fresh Android system DNS connection" }
        check(slot.worker?.isAlive == true) { "Stop and finish retained cleanup before starting again" }
        check(slot.owner.current(slot.application)) { "Original VPN account is unavailable; Stop before choosing another account" }
        slot.reconnect = true; slot.wake()
    }
    @Synchronized fun approveDns(token: String): Boolean {
        val slot = active ?: return false
        if (transitions != 0 || slot.disabled.get() || slot.dnsToken != token || !slot.owner.current(slot.application)) return false
        slot.dnsApproved = true; slot.wake(); return true
    }
    @Synchronized fun beginMeshTransition(application: Context, owner: VpnOwner): MeshTransitionLease {
        val current = active
        check(current?.packetRole != true || current.owner == owner) { "Another original device-networking owner still needs cleanup" }
        val captured = current?.takeIf { it.packetRole && it.owner == owner }
        val lease = MeshTransitionLease(application, captured)
        transitions += 1
        if (captured != null) disable(captured, "Stopping all device connections")
        return lease // An existing Internet role is not disabled or cleaned by this action.
    }
    @Synchronized fun beginTransition(application: Context): AccountTransitionLease {
        val slot = active
        val lease = AccountTransitionLease(application, slot, host) // construct before changing admission
        transitions += 1
        stopExitHost()
        if (slot != null) disable(slot, "Closing VPN before changing account")
        return lease
    }
    @Synchronized fun endTransition() { check(transitions > 0); transitions -= 1 }
    fun awaitDisabled(application: Context, captured: VpnSlot?, timeoutMillis: Long): Boolean {
        synchronized(this) { if (captured != null) disable(captured, "Waiting for VPN cleanup") }
        val slot = startCleanup(application, captured, transition = true)
        val worker = slot?.worker
        if (worker != null && worker !== Thread.currentThread()) worker.join(timeoutMillis)
        return (slot == null || slot.cleanupComplete()) && !VpnJournal(application).exists()
    }
    /** One retained cleanup thread. No VPN consent or foreground-service eligibility is required. */
    @Synchronized fun startCleanup(application: Context, captured: VpnSlot?, transition: Boolean): VpnSlot? {
        check(transition || transitions == 0) { "An account transition owns VPN cleanup" }
        var slot = captured ?: active
        if (slot?.worker?.isAlive == true) return slot
        if (slot != null && !slot.disabled.get() && slot.tun.get() != null) return slot
        if (slot == null) {
            val pending = VpnJournal(application).load() ?: return null
            slot = VpnSlot(application, pending.owner, pending.exit); slot.disabled.set(true); active = slot
        }
        val owned = slot
        if (owned.packetRole) owned.meshCleanupAttempted = true
        val worker = Thread({
            try {
                if (owned.packetRole) {
                    retireMeshWriter(owned.meshWriter, owned::closePacketResources) {
                        val unknown = owned.subnet?.cleanupAfterWriterJoined() ?: checkNotNull(owned.mesh).cleanupAfterWriterJoined()
                        if (unknown > 0) owned.failure = "$unknown packet write outcomes are unknown; the original writer has closed"
                    }
                    owned.meshLane = null; owned.subnetLane = null; owned.sessionClosed = true
                } else { finishLane(owned); owned.closeTuns(); owned.sessionClosed = ProviderVpnSession.cleanup(application) }
            }
            catch (_: Exception) { owned.failure = "VPN cleanup still needs confirmation" }
        }, "CenteralVpnCleanup")
        owned.worker = worker; mutable.value = VpnStatus.CleanupPending("Closing the original VPN operation")
        try { worker.start(); observe(owned, worker) } catch (_: Exception) { joined(owned, worker) }
        return owned
    }
    @Synchronized fun joined(slot: VpnSlot, observed: Thread) {
        // A posted completion belongs to its exact thread. A cleanup retry may
        // already have installed another worker after the observed writer ended.
        if (active !== slot || slot.worker !== observed) return
        check(!observed.isAlive)
        if (slot.packetRole && !slot.sessionClosed) {
            slot.disabled.set(true)
            if (!slot.meshCleanupAttempted) { startCleanup(slot.application, slot, transition = true); return }
            mutable.value = VpnStatus.CleanupPending(slot.failure ?: "Original device networking cleanup still needs confirmation")
            slot.service?.updateNotification(mutable.value); return
        }
        if (!slot.noDescriptors() || slot.lane != null) {
            mutable.value = if (!slot.disabled.get() && slot.tun.get() != null) VpnStatus.Suspended("VPN packet processing stopped; traffic remains blocked",
                slot.exit.device, allowRetry = slot.exit.systemDns == null)
                else VpnStatus.CleanupPending("Owned VPN resources still need cleanup")
            slot.service?.updateNotification(mutable.value); return
        }
        active = null
        mutable.value = if (!slot.sessionClosed) VpnStatus.CleanupPending("The original peer operation still needs cleanup")
            else slot.failure?.let(VpnStatus::Failed) ?: VpnStatus.Stopped
        if (slot.packetRole) lastMeshOutcome = slot.owner to mutable.value
        slot.service?.updateNotification(mutable.value); slot.service?.finishOwned()
    }
    fun observe(slot: VpnSlot, worker: Thread) {
        val handler = android.os.Handler(Looper.getMainLooper())
        handler.post(object : Runnable { override fun run() {
            if (worker.isAlive) handler.postDelayed(this, 50)
            else { worker.join(); joined(slot, worker) }
        } })
    }
}

/** Join the exact native actor before session retirement. Lost remote Close ACK remains a failure,
 * not a fictitious local worker: its original socket is closed and queues are joined by the actor. */
private fun finishLane(slot: VpnSlot) {
    val lane = slot.lane ?: return
    while (true) {
        val result = lane.stopAndAwait(1_000)
        result.failure?.let { slot.lastLaneFailure = it; slot.failure = slot.failure ?: it }
        if (result.joined && result.queuesClosed) {
            if (!result.providerLaneClosed) {
                slot.lastLaneFailure = "The prior packet connection ended without its final acknowledgment"
                slot.failure = slot.failure ?: slot.lastLaneFailure
            }
            lane.release(); slot.lane = null; return
        }
        Thread.sleep(10)
    }
}

/** Only a currently consented VPN can enter its foreground type. Recheck
 * after promotion so revocation in between cannot launch the original worker. */
internal fun startConsentBoundVpnForeground(authorized: () -> Boolean, promote: () -> Unit) {
    check(authorized()) { "Android revoked VPN consent" }
    promote()
    check(authorized()) { "Android revoked VPN consent" }
}

class CenteralVpnService : VpnService() {
    companion object {
        internal const val START = "com.smallthingz.centeral.network.START"
        internal const val OPEN = "com.smallthingz.centeral.network.OPEN"
        private const val STOP = "com.smallthingz.centeral.network.STOP"
        private const val CHANNEL = "centeral_network_vpn"
        private const val NOTIFICATION = 43017
    }
    override fun onCreate() {
        super.onCreate(); RustBridge.initialize(applicationContext)
        getSystemService(NotificationManager::class.java).createNotificationChannel(NotificationChannel(CHANNEL, "Internet routing", NotificationManager.IMPORTANCE_LOW))
    }
    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == STOP) { CenteralVpnController.stop(); return START_NOT_STICKY }
        if (intent?.action != START) { if (!VpnRun.hasAttachedOwner(this)) stopSelf(startId); return START_NOT_STICKY }
        val slot = VpnRun.attach(intent.getStringExtra("slot"), this) ?: run {
            // A delayed token from a cancelled start must not stop a newer slot using this service.
            if (!VpnRun.hasAttachedOwner(this)) stopSelf(startId)
            return START_NOT_STICKY
        }
        try {
            startConsentBoundVpnForeground(authorized = { prepare(this) == null }) {
                if (Build.VERSION.SDK_INT >= 34)
                    startForeground(NOTIFICATION, notification(VpnStatus.Connecting), ServiceInfo.FOREGROUND_SERVICE_TYPE_SYSTEM_EXEMPTED)
                else startForeground(NOTIFICATION, notification(VpnStatus.Connecting))
            }
            val worker = Thread({
                try { if (slot.subnet != null) runSubnet(slot) else if (slot.mesh != null) runMesh(slot) else runOwned(slot) }
                catch (_: Throwable) { slot.failure = "VPN processing failed; owned resources remain available for cleanup" }
                finally { if (slot.disabled.get() && !slot.packetRole) slot.closeTuns() }
            }, "CenteralVpnPackets")
            if (!VpnRun.launch(slot, worker)) finishOwned()
        } catch (_: Exception) { VpnRun.cancelUnstarted(slot, "Android did not allow VPN startup"); finishOwned() }
        return START_NOT_STICKY
    }
    private fun awaitMeshBinding(slot: VpnSlot, lane: NativeMeshPacketLane, connected: VpnStatus.MeshConnected? = null) {
        var paused = false
        val deadline = System.nanoTime() + 15_000_000_000L
        while (true) {
            check(!slot.disabled.get() && slot.owner.current(applicationContext) && prepare(this) == null)
            val status = lane.state(); check(!status.stopping && !status.writerJoined)
            if (status.currentBinding) {
                if (paused && connected != null) VpnRun.update(slot, connected)
                return
            }
            if (!paused && connected != null) {
                VpnRun.hideMeshRoutes(slot)
                paused = true
            }
            check(System.nanoTime() < deadline) { "Current device route binding is still unavailable" }
            Thread.sleep(2)
        }
    }
    private fun runMesh(slot: VpnSlot) {
        val enrollment = checkNotNull(slot.mesh)
        try {
            check(!slot.disabled.get() && slot.owner.current(applicationContext) && prepare(this) == null)
            val lane = enrollment.open(); slot.meshLane = lane
            awaitMeshBinding(slot, lane)
            val dnsAddress = if (slot.deviceNames) {
                val frontend = NativeEndpointDnsFrontend(lane)
                val upstream = AndroidEndpointDnsUpstream.create(slot, lane) {
                    slot.disabled.set(true)
                    slot.endpointDns?.requestStop()
                    slot.failure = "The network changed. Device-name DNS stopped; disconnect before connecting again."
                    slot.wake()
                }
                slot.endpointDns = EndpointDnsPump(frontend, upstream, lane::answerName,
                    requireCurrent = {
                        check(!slot.disabled.get() && slot.owner.current(applicationContext) && prepare(this) == null)
                        val state = lane.state()
                        check(state.currentBinding && !state.stopping && !state.writerJoined)
                    }, isOpen = { !slot.disabled.get() && slot.invalid.get() == null && slot.meshLane === lane })
                upstream.start(frontend.address)
                frontend.address
            } else null
            val builder = Builder().setSession("MySync device connections").setMtu(lane.mtu)
                .addDisallowedApplication(packageName).addAddress(lane.localAddress, 32).setBlocking(false)
                .allowFamily(OsConstants.AF_INET6).setConfigureIntent(openInternet())
            lane.peerAddresses.values.forEach { builder.addRoute(it, 32) }
            if (dnsAddress != null) builder.addRoute(dnsAddress, 32).addDnsServer(dnsAddress)
            // Exact peer routes and optional locally terminated DNS /32 only.
            val tun = checkNotNull(builder.establish()) { "Android VPN consent was revoked" }
            slot.installTun(tun)
            awaitMeshBinding(slot, lane)
            val connected = VpnStatus.MeshConnected(enrollment.presentationId, lane.peerAddresses, lane.mtu, dnsAddress != null)
            VpnRun.update(slot, connected)
            val incoming = MeshWritePump(lane)
            val bytes = ByteArray(lane.mtu + 1)
            var outgoing: ByteArray? = null
            while (!slot.disabled.get()) {
                awaitMeshBinding(slot, lane, connected)
                var progressed = false
                if (outgoing == null) {
                    val count = try { Os.read(tun.fileDescriptor, bytes, 0, bytes.size) }
                        catch (failure: ErrnoException) { if (failure.errno == OsConstants.EAGAIN) 0 else throw failure }
                    check(count in 0..lane.mtu)
                    if (count > 0) outgoing = bytes.copyOf(count)
                }
                val packet = outgoing
                if (packet != null) {
                    when (slot.endpointDns?.ingest(packet) ?: EndpointDnsIngress.NotDns) {
                        EndpointDnsIngress.Consumed -> { outgoing = null; progressed = true }
                        EndpointDnsIngress.Backpressure -> Unit
                        EndpointDnsIngress.NotDns -> if (lane.send(packet)) { outgoing = null; progressed = true }
                    }
                }
                val dnsWrote = slot.endpointDns?.step { value ->
                    if (slot.disabled.get()) false else try {
                        check(Os.write(tun.fileDescriptor, value, 0, value.size) == value.size); true
                    } catch (failure: ErrnoException) { if (failure.errno == OsConstants.EAGAIN) false else throw failure }
                } ?: false
                val wrote = incoming.step { value ->
                    if (slot.disabled.get()) false
                    else try { check(Os.write(tun.fileDescriptor, value, 0, value.size) == value.size); true }
                    catch (failure: ErrnoException) { if (failure.errno == OsConstants.EAGAIN) false else throw failure }
                }
                if (!progressed && !wrote && !dnsWrote) Thread.sleep(2)
            }
        } catch (_: Exception) {
            slot.failure = "Device networking stopped; the original interface and packet work still need cleanup"
        } finally {
            slot.disabled.set(true)
            VpnRun.hideMeshRoutes(slot)
            slot.endpointDns?.requestStop()
            runCatching { enrollment.requestStop() }.onFailure { slot.failure = "Device networking admission closure is unconfirmed" }
            // VpnRun observes and joins this thread before closing its descriptor
            // and acknowledging unknown writes to the retained Rust owner.
        }
    }
    private fun runSubnet(slot: VpnSlot) {
        val enrollment = checkNotNull(slot.subnet)
        try {
            check(!slot.disabled.get() && slot.owner.current(applicationContext) && prepare(this) == null)
            val lane = enrollment.open(); slot.subnetLane = lane
            val monitor = SubnetUnderlayMonitor.create(applicationContext, lane.prefix)
            slot.underlayMonitor = monitor // retain before entering registration or OS descriptor creation
            monitor.start()
            fun validate() {
                check(!slot.disabled.get() && slot.owner.current(applicationContext) && prepare(this) == null) { "Network access was stopped or its account changed" }
                monitor.validateCurrent()
                val state = lane.state()
                check(state.currentBinding && !state.stopping && !state.writerJoined) { "The original approved network is no longer available" }
            }
            validate()
            val destination = lane.prefix.toString().substringBefore('/')
            val tun = checkNotNull(Builder().setSession("MySync approved network").setMtu(lane.mtu)
                .addDisallowedApplication(packageName).addAddress(lane.localAddress, 32)
                .addRoute(destination, lane.prefix.bits).allowFamily(OsConstants.AF_INET6)
                .setBlocking(false).setConfigureIntent(openInternet()).establish()) { "Android VPN consent was revoked" }
            slot.installTun(tun)
            validate()
            VpnRun.update(slot, VpnStatus.SubnetConnected(lane.prefix.toString(), lane.mtu))
            val incoming = MeshWritePump(lane)
            val bytes = ByteArray(lane.mtu + 1)
            var outgoing: ByteArray? = null
            while (!slot.disabled.get()) {
                validate()
                var progressed = false
                if (outgoing == null) {
                    val count = try { Os.read(tun.fileDescriptor, bytes, 0, bytes.size) }
                        catch (failure: ErrnoException) { if (failure.errno == OsConstants.EAGAIN) 0 else throw failure }
                    check(count in 0..lane.mtu)
                    if (count > 0) outgoing = bytes.copyOf(count)
                }
                val packet = outgoing
                if (packet != null && lane.send(packet)) { outgoing = null; progressed = true }
                val wrote = incoming.step { value ->
                    if (slot.disabled.get()) false else {
                        validate()
                        try { check(Os.write(tun.fileDescriptor, value, 0, value.size) == value.size); true }
                        catch (failure: ErrnoException) { if (failure.errno == OsConstants.EAGAIN) false else throw failure }
                    }
                }
                if (!progressed && !wrote) Thread.sleep(2)
            }
        } catch (failure: Exception) {
            slot.failure = failure.message ?: "Network access stopped; original resources still need cleanup"
        } finally {
            slot.disabled.set(true)
            runCatching { enrollment.requestStop() }.onFailure { slot.failure = "Network admission closure is unconfirmed" }
            // The observer joins this writer before descriptor/monitor closure and Rust settlement.
        }
    }
    private fun runOwned(slot: VpnSlot) {
        val subscription = ProcessAccountOperations.get(applicationContext).subscribe {
            if (!slot.owner.current(applicationContext)) { slot.invalid.set("The original account changed"); slot.wake() }
        }
        try {
            while (!slot.disabled.get()) {
                slot.invalid.set(null)
                var session: ProviderVpnSession? = null
                try {
                    check(ProviderVpnSession.cleanup(applicationContext)) { "The earlier peer operation remains unresolved" }
                    check(slot.owner.current(applicationContext)); check(prepare(this) == null)
                    VpnRun.update(slot, VpnStatus.Connecting)
                    session = ProviderVpnSession(applicationContext, slot.owner, slot.exit, slot.disabled)
                    session.open(); val network = session.awaitNetwork()
                    awaitDns(slot, network); check(!slot.disabled.get()); session.verifyPeer()
                    val builder = Builder().setSession("MySync Internet").setMtu(network.mtu)
                        .addDisallowedApplication(packageName).setBlocking(false)
                        .setConfigureIntent(openInternet())
                    network.addresses.forEach { (ip, prefix) -> builder.addAddress(ip, prefix) }
                    network.defaultRoutes.forEach { (ip, prefix) -> builder.addRoute(ip, prefix) }
                    network.dns.forEach(builder::addDnsServer)
                    // The whole Centeral package is intentionally excluded BEFORE default routing exists.
                    val tun = checkNotNull(builder.establish()) { "Android VPN consent was revoked" }
                    slot.installTun(tun)
                    check(!slot.disabled.get()); session.awaitEstablished(); session.transferEventReader()
                    val lane = try { NativeVpnPacketLane.attach(VpnPacketBinding(slot.owner, session.operation, checkNotNull(session.sessionId),
                        slot.exit, network, session.nonce, session.afterEventSequence)) }
                    catch (failure: VpnPacketAttachFailure) { slot.lane = failure.lane; throw failure }
                    slot.lane = lane
                    check(!slot.disabled.get() && slot.owner.current(applicationContext))
                    VpnRun.update(slot, VpnStatus.Connected(slot.exit.device, network.mtu, network.ipv6 != null))
                    pump(slot, tun, lane, network)
                } catch (failure: Exception) {
                    slot.recordExitConnectionFailure()
                    if (!slot.disabled.get() && failure is VpnLeaseFailure) slot.failure = failure.message
                    if (prepare(this) != null) { slot.failure = "Android revoked VPN permission"; slot.disabled.set(true); slot.closeTuns() }
                } finally {
                    finishLane(slot)
                    slot.sessionClosed = session?.close() ?: ProviderVpnSession.cleanup(applicationContext)
                }
                if (slot.disabled.get()) break
                if (slot.tun.get() == null) break // no established route ever existed; failed startup
                VpnRun.update(slot, VpnStatus.Suspended(slot.failure ?: "VPN traffic is paused", slot.exit.device,
                    allowRetry = slot.exit.systemDns == null))
                synchronized(slot.wake) {
                    while (!slot.disabled.get() && !slot.reconnect) slot.wake.wait(1_000)
                    slot.reconnect = false
                }
            }
        } finally {
            subscription.close()
            if (slot.disabled.get() || slot.tun.get() == null) {
                finishLane(slot); slot.closeTuns(); slot.sessionClosed = ProviderVpnSession.cleanup(applicationContext)
            }
        }
    }
    private fun awaitDns(slot: VpnSlot, network: VpnNetwork) {
        val service = network.dnsService ?: return
        if (!service.systemProxy && slot.approvedResolvers == service.resolvers) return
        val token = VpnWire.nonce(); slot.dnsToken = token; slot.dnsApproved = false
        VpnRun.update(slot, VpnStatus.AwaitingDnsApproval(token, service.resolvers.toList(), slot.exit.device, service.systemProxy))
        val deadline = System.nanoTime() + 120_000_000_000L
        try {
            synchronized(slot.wake) {
                while (!slot.disabled.get() && !slot.dnsApproved && slot.owner.current(applicationContext) && System.nanoTime() < deadline) slot.wake.wait(250)
            }
            check(!slot.disabled.get() && slot.dnsApproved && slot.owner.current(applicationContext)) { "DNS access was not approved" }
            if (!service.systemProxy) slot.approvedResolvers = service.resolvers.toList()
        } finally { slot.dnsToken = null; slot.dnsApproved = false }
    }
    private fun pump(slot: VpnSlot, tun: ParcelFileDescriptor, lane: NativeVpnPacketLane, network: VpnNetwork) {
        val buffer = ByteArray(network.mtu + 1); val batch = VpnPacketPumpBatch(); val outgoing = batch.outgoing
        while (!slot.disabled.get()) {
            check(slot.invalid.get() == null && slot.owner.current(applicationContext))
            val status = lane.status(); check(!status.stopping && !status.joined && status.failure == null)
            if (outgoing.isEmpty()) repeat(16) {
                if (slot.disabled.get()) return@repeat
                val count = try { Os.read(tun.fileDescriptor, buffer, 0, buffer.size) }
                    catch (failure: ErrnoException) { if (failure.errno == OsConstants.EAGAIN) return@repeat else throw failure }
                check(count > 0 && count <= network.mtu)
                try { outgoing.add(VpnWire.frame(buffer.copyOf(count), network, slot.exit.access)) } catch (_: VpnPolicyDrop) { /* expected drop */ }
            }
            for (frame in batch.exchange(lane::send, lane::poll)) {
                if (slot.disabled.get()) break
                val packet = try { VpnWire.packet(frame, network, slot.exit.access, false) } catch (_: VpnPolicyDrop) { continue }
                try { check(Os.write(tun.fileDescriptor, packet, 0, packet.size) == packet.size) }
                catch (failure: ErrnoException) { if (failure.errno != OsConstants.EAGAIN) throw failure }
            }
            if (outgoing.isNotEmpty()) Thread.sleep(5)
        }
    }
    internal fun updateNotification(status: VpnStatus) { runCatching { getSystemService(NotificationManager::class.java).notify(NOTIFICATION, notification(status)) } }
    private fun openInternet(): PendingIntent = PendingIntent.getActivity(this, 0,
        Intent(this, MainActivity::class.java).setAction(OPEN).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP),
        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
    private fun notification(status: VpnStatus): Notification {
        val text = when (status) {
            VpnStatus.Stopped -> "Disconnected"
            VpnStatus.Connecting -> "Connecting to the selected device"
            is VpnStatus.AwaitingDnsApproval -> "Review the exit device's DNS access in MySync"
            is VpnStatus.Connected -> "Internet routing active; MySync itself uses the local connection"
            is VpnStatus.MeshConnected -> "Device connections active; Internet routing is unchanged"
            is VpnStatus.SubnetConnected -> "Approved network ${status.prefix}; Internet routing and DNS are unchanged"
            is VpnStatus.Suspended -> "Traffic blocked while the exit connection is unavailable"
            is VpnStatus.CleanupPending -> status.reason
            is VpnStatus.Failed -> status.reason
        }
        val stop = PendingIntent.getService(this, 0, Intent(this, CenteralVpnService::class.java).setAction(STOP), PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        return Notification.Builder(this, CHANNEL).setSmallIcon(android.R.drawable.stat_notify_sync_noanim).setContentTitle(if (status is VpnStatus.MeshConnected) "MySync device connections" else "MySync networking")
            .setContentText(text).setContentIntent(openInternet()).setOngoing(status !is VpnStatus.Stopped && status !is VpnStatus.Failed)
            .addAction(Notification.Action.Builder(null, "Stop", stop).build()).build()
    }
    internal fun finishOwned() { stopForeground(STOP_FOREGROUND_REMOVE); stopSelf() }
    override fun onRevoke() { VpnRun.stopOwned(this, "Android revoked VPN permission") }
    override fun onDestroy() { VpnRun.stopOwned(this, "Android stopped the VPN service"); super.onDestroy() }
}
