package com.smallthingz.centeral.network

import android.net.ConnectivityManager
import android.net.DnsResolver
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.os.CancellationSignal
import android.os.Looper
import android.os.Parcel
import androidx.annotation.RequiresApi
import com.smallthingz.centeral.ProcessAccountOperations
import java.util.concurrent.Executor
import java.util.concurrent.atomic.AtomicBoolean
import java.net.InetAddress

internal fun endpointDnsUpstreamAvailable(sdk: Int = Build.VERSION.SDK_INT) = sdk >= 29

/** Keep the SDK boundary at invocation, including calls made by a deferred query factory. */
internal fun newEndpointDnsCall(network: Network): EndpointDnsCall {
    if (Build.VERSION.SDK_INT >= 29) {
        return EndpointDnsApi29.newCall(network)
    }
    throw IllegalStateException("Device-name DNS requires Android 10 or later; device routing can still be used without it")
}

internal fun snapshotEndpointDnsLink(source: LinkProperties): LinkProperties {
    val parcel = Parcel.obtain()
    try {
        source.writeToParcel(parcel, 0)
        parcel.setDataPosition(0)
        return checkNotNull(LinkProperties.CREATOR.createFromParcel(parcel)).also {
            // Permission-sensitive fields may not survive public parceling.
            // Reject a lossy snapshot instead of weakening network comparison.
            check(it == source) { "Android could not retain the complete network snapshot" }
        }
    } finally { parcel.recycle() }
}

/** Ordinary upstream; the original slot retains this through actual cleanup. */
internal class AndroidEndpointDnsUpstream private constructor(
    private val slot: VpnSlot,
    private val lane: NativeMeshPacketLane,
    connectivity: ConnectivityManager,
    onInvalidated: () -> Unit,
) : EndpointDnsUpstream {
    companion object {
        fun create(slot: VpnSlot, lane: NativeMeshPacketLane, onInvalidated: () -> Unit): AndroidEndpointDnsUpstream {
            check(endpointDnsUpstreamAvailable()) { "Device-name DNS requires Android 10 or later; device routing can still be used without it" }
            check(slot.role is VpnRole.Mesh && slot.owner == lane.owner)
            val connectivity = checkNotNull(slot.application.getSystemService(ConnectivityManager::class.java)) {
                "Android network observation is unavailable"
            }
            return AndroidEndpointDnsUpstream(slot, lane, connectivity, onInvalidated)
        }
    }
    private val started = AtomicBoolean(false)
    private val stopped = AtomicBoolean(false)
    @Volatile private var queries: EndpointDnsQueries? = null
    private val underlay = EndpointDnsUnderlay(connectivity) { requestStop(); onInvalidated() }
    private fun worker() {
        check(Looper.myLooper() != Looper.getMainLooper() && slot.worker === Thread.currentThread()) {
            "DNS ownership work must run on the retained VPN worker"
        }
    }
    private fun ownerOpen() = !stopped.get() && !slot.disabled.get() && slot.invalid.get() == null && slot.meshLane === lane
    private fun requireOwner() {
        check(ownerOpen()) { "The original Endpoint DNS owner is no longer active" }
        val account = ProcessAccountOperations.get(slot.application).snapshot()
        check(account.accountGeneration == slot.owner.accountGeneration && account.identity?.let {
            it.authenticated && it.publicId.equals(slot.owner.account, true)
        } == true) { "The selected account changed" }
        val state = lane.state()
        check(state.currentBinding && !state.stopping && !state.writerJoined && ownerOpen()) {
            "The original Endpoint lease is no longer active"
        }
    }
    fun start(dnsAddress: String) {
        worker()
        check(started.compareAndSet(false, true)) { "The original DNS owner cannot be started again" }
        try {
            requireOwner()
            val network = underlay.start(dnsAddress)
            check(ownerOpen())
            check(Build.VERSION.SDK_INT >= 29)
            queries = EndpointDnsQueries(
                newCall = { newEndpointDnsCall(network) },
                requireCurrent = { requireOwner(); underlay.requireCurrent() },
                isOpen = { ownerOpen() && underlay.isOpen() },
            )
            requireOwner(); underlay.requireCurrent()
        } catch (failure: Exception) { requestStop(); throw failure }
    }
    override fun submit(question: ByteArray): Long {
        worker()
        return checkNotNull(queries) { "Endpoint DNS has not started" }.submit(question)
    }
    /** A returned response remains a snapshot. The original writer must fence
     * its later TUN delivery against Stop; callbacks never own a descriptor. */
    override fun poll(): EndpointDnsResult? {
        worker()
        return checkNotNull(queries) { "Endpoint DNS has not started" }.poll()
    }
    override fun requestStop() {
        stopped.set(true)
        queries?.requestStop()
        slot.wake()
    }
    override fun finishStop(): Boolean {
        worker(); requestStop()
        val settled = queries?.finishStop() ?: true
        val unregistered = try { underlay.close(); true } catch (_: Exception) { false }
        return settled && unregistered
    }
    fun cleanupProblem(): String? = when {
        queries?.cancellationFailed() == true -> "The original DNS cancellation could not be confirmed"
        queries?.cleanupPending() == true -> "The original DNS invocation is still closing"
        !underlay.isClosed() -> "The original network observation is still closing"
        else -> null
    }
}

/** This registration observes the excluded app's actual default network. It
 * never requests a replacement Network, bypasses Private DNS or sets globals. */
internal class EndpointDnsUnderlay(
    private val connectivity: ConnectivityManager,
    private val invalidated: () -> Unit,
) : AutoCloseable {
    private val selection = EndpointDnsUnderlaySelection<Network, LinkProperties>()
    @Volatile private var active = false
    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = observed(selection.available(network))
        override fun onLost(network: Network) = observed(selection.lost(network))
        override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) =
            observed(selection.capabilities(network, ordinary(capabilities)))
        override fun onLinkPropertiesChanged(network: Network, link: LinkProperties) {
            val snapshot = try { snapshotEndpointDnsLink(link) }
            catch (_: Exception) { observed(selection.stop()); return }
            observed(selection.properties(network, snapshot))
        }
    }
    private val registration = SubnetObservationRegistration(
        register = { connectivity.registerDefaultNetworkCallback(callback) },
        unregister = { connectivity.unregisterNetworkCallback(callback) },
    )
    private fun ordinary(capabilities: NetworkCapabilities) =
        capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN) &&
            !capabilities.hasTransport(NetworkCapabilities.TRANSPORT_VPN)
    private fun observed(changed: Boolean) { if (changed) invalidated() }
    fun start(dnsAddress: String): Network {
        if (Build.VERSION.SDK_INT < 29) throw IllegalStateException("Device-name DNS requires Android 10 or later; device routing can still be used without it")
        registration.start() // Matching initial callbacks are baseline, not a transition.
        active = true
        val network = checkNotNull(connectivity.activeNetwork) { "No ordinary default network is available" }
        val capabilities = checkNotNull(connectivity.getNetworkCapabilities(network))
        check(ordinary(capabilities)) { "The app's default network is not an ordinary non-VPN network" }
        val link = snapshotEndpointDnsLink(checkNotNull(connectivity.getLinkProperties(network)))
        // A named Private DNS provider takes OS DNS traffic away from the local
        // port-53 endpoint. Reject only this optional mode, before TUN creation;
        // never alter Android's resolver policy or fall back around it.
        check(link.privateDnsServerName == null) {
            "Device names are unavailable with a named Private DNS provider. Connect using device addresses instead."
        }
        val octets = dnsAddress.split('.').also { require(it.size == 4) }
            .map { it.toInt().also { value -> require(value in 0..255) }.toByte() }.toByteArray()
        val address = InetAddress.getByAddress(octets) // Numeric conversion only; no resolution.
        check(link.linkAddresses.none { it.address == address } && link.dnsServers.none { it == address } &&
            link.routes.none { it.destination.prefixLength > 0 && it.destination.contains(address) }) {
            "The device-name DNS address overlaps the current local network"
        }
        selection.select(network, link)
        requireCurrent()
        return network
    }
    fun isOpen() = active && selection.isOpen()
    fun isClosed() = selection.isClosed() && registration.isClosed
    fun requireCurrent() {
        try {
            check(isOpen()) { "The original DNS underlay is unavailable" }
            val network = selection.network()
            check(connectivity.activeNetwork == network)
            val ordinary = connectivity.getNetworkCapabilities(network)?.let(::ordinary) == true
            val link = checkNotNull(connectivity.getLinkProperties(network))
            check(selection.matches(network, link, ordinary))
        } catch (failure: Exception) {
            selection.stop(); invalidated()
            throw IllegalStateException("The default network changed; stop device-name DNS and review it again", failure)
        }
    }
    override fun close() {
        active = false; selection.close() // Ordinary close is not a network-change event.
        registration.close() // An exception retains the same registration for cleanup.
    }
}

@RequiresApi(29)
internal object EndpointDnsApi29 {
    // Never shut down an executor while Android may dispatch a late result.
    // Publication is bounded; no callback touches Binder, a TUN or the main UI.
    private val direct = Executor { runnable -> runnable.run() }
    fun newCall(network: Network): EndpointDnsCall {
        val cancellation = CancellationSignal()
        return object : EndpointDnsCall {
            @Suppress("DEPRECATION") // Public API29 singleton; the constructor requires API37.
            override fun start(question: ByteArray, complete: (EndpointDnsRawResult) -> Unit) {
                DnsResolver.getInstance().rawQuery(network, question, DnsResolver.FLAG_EMPTY, direct, cancellation,
                    object : DnsResolver.Callback<ByteArray> {
                        override fun onAnswer(answer: ByteArray, rcode: Int) = complete(EndpointDnsRawResult.Answer(answer, rcode))
                        override fun onError(error: DnsResolver.DnsException) = complete(EndpointDnsRawResult.Failed)
                    })
            }
            override fun cancel() = cancellation.cancel()
        }
    }
}
