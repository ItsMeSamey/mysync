package com.smallthingz.centeral.network

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Build
import java.net.Inet4Address
import java.util.concurrent.atomic.AtomicLong

/** Comparison only. A parsed prefix never grants native packet authority. */
internal data class SubnetRoutePrefix private constructor(val address: Long, val bits: Int) {
    private fun mask(width: Int): Long = if (width == 0) 0L else (0xffffffffL shl (32 - width)) and 0xffffffffL
    fun overlaps(other: SubnetRoutePrefix): Boolean {
        val common = mask(minOf(bits, other.bits))
        return (address and common) == (other.address and common)
    }
    override fun toString(): String = (3 downTo 0).joinToString(".") { ((address ushr (it * 8)) and 255).toString() } + "/$bits"
    companion object {
        fun parse(value: String): SubnetRoutePrefix {
            val parts = value.split('/')
            require(parts.size == 2 && parts[1].matches(Regex("0|[1-9][0-9]?"))) { "An exact IPv4 network prefix is required" }
            val bits = parts[1].toInt()
            require(bits in 0..32)
            val address = Ipv4.parse(parts[0])
            val mask = if (bits == 0) 0L else (0xffffffffL shl (32 - bits)) and 0xffffffffL
            require((address and mask) == address) { "The prefix must use its network address" }
            return SubnetRoutePrefix(address, bits)
        }
    }
}

internal fun observedSubnetRoutes(properties: LinkProperties): List<SubnetRoutePrefix> = buildList {
    for (address in properties.linkAddresses) {
        if (address.address is Inet4Address) add(SubnetRoutePrefix.parse("${address.address.hostAddress}/32"))
    }
    for (route in properties.routes) {
        val gateway = route.gateway
        // Excluding /0 must not discard its concrete observed underlay next hop.
        if (gateway is Inet4Address && !gateway.isAnyLocalAddress) add(SubnetRoutePrefix.parse("${gateway.hostAddress}/32"))
        val destination = route.destination
        if (destination.address is Inet4Address && destination.prefixLength > 0)
            add(SubnetRoutePrefix.parse("${destination.address.hostAddress}/${destination.prefixLength}"))
    }
}

internal fun validateObservedSubnetRoutes(selected: SubnetRoutePrefix, routes: List<SubnetRoutePrefix>?, observedNetworks: Int) {
    require(selected.bits > 0) { "A default route is not a subnet selection" }
    check(routes != null && observedNetworks > 0) { "Current network routes are unavailable. Reconnect your network and review access again." }
    val overlap = routes.firstOrNull { it.bits > 0 && it.overlaps(selected) }
    check(overlap == null) { "This network overlaps a current local route ($overlap). Disconnect that network or choose a different approved prefix." }
}

/** Retain this owner before entering registration. An exception does not prove no callback exists. */
internal class SubnetObservationRegistration(private val register: () -> Unit, private val unregister: () -> Unit) : AutoCloseable {
    private enum class Stage { New, Entered, Active, Closed }
    private var stage = Stage.New
    val isActive: Boolean get() = synchronized(this) { stage == Stage.Active }
    val isClosed: Boolean get() = synchronized(this) { stage == Stage.Closed }
    @Synchronized fun start() {
        check(stage == Stage.New) { "The original network observation cannot be registered again" }
        stage = Stage.Entered
        register()
        stage = Stage.Active
    }
    @Synchronized override fun close() {
        if (stage == Stage.Closed) return
        if (stage != Stage.New) unregister() // failure retains Entered/Active for original cleanup retry
        stage = Stage.Closed
    }
}

internal fun subnetObservationRequest(): NetworkRequest {
    val builder = NetworkRequest.Builder()
    if (Build.VERSION.SDK_INT >= 30) {
        builder.clearCapabilities()
    } else {
        // API26-29 builders start with exactly these three capabilities. Remove all
        // of them so restricted, untrusted and unclassified/VPN networks also invalidate
        // the inventory checked by validateCurrent(). This is observation, not admission.
        builder.removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_RESTRICTED)
            .removeCapability(NetworkCapabilities.NET_CAPABILITY_TRUSTED)
            .removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
    }
    return builder.build()
}

/** Ordinary OS observations, not a route/permission grant or proof of physical egress.
 * The original VPN worker owns this registration and must close it on every exit. */
internal class SubnetUnderlayMonitor private constructor(
    private val connectivity: ConnectivityManager,
    private val selected: SubnetRoutePrefix,
) : AutoCloseable {
    private val revision = AtomicLong(0)
    private var validatedRevision = -1L // accessed by the one original VPN writer
    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) { revision.incrementAndGet() }
        override fun onLost(network: Network) { revision.incrementAndGet() }
        override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) { revision.incrementAndGet() }
        override fun onLinkPropertiesChanged(network: Network, properties: LinkProperties) { revision.incrementAndGet() }
    }
    private val registration = SubnetObservationRegistration(register = {
        // Observe a superset of the inventory below. A newly unclassified network
        // must invalidate cached checks too; this does not request a network.
        connectivity.registerNetworkCallback(subnetObservationRequest(), callback)
    }, unregister = { connectivity.unregisterNetworkCallback(callback) })
    companion object {
        fun create(context: Context, selected: SubnetRoutePrefix): SubnetUnderlayMonitor {
            require(selected.bits > 0) { "A default route is not a subnet selection" }
            val connectivity = checkNotNull(context.getSystemService(ConnectivityManager::class.java)) { "Android network observation is unavailable" }
            return SubnetUnderlayMonitor(connectivity, selected)
        }
    }
    // Called only after the original slot stores this owner. Existing ACCESS_NETWORK_STATE only.
    fun start() = registration.start()
    fun validateCurrent() {
        check(registration.isActive) { "The original network observation is not active" }
        val before = revision.get()
        if (validatedRevision == before) return
        val routes = mutableListOf<SubnetRoutePrefix>()
        var observed = 0
        @Suppress("DEPRECATION") // Enumerate current non-VPN networks, including local-only links.
        val networks = connectivity.allNetworks
        for (network in networks) {
            val capabilities = checkNotNull(connectivity.getNetworkCapabilities(network)) { "Network observation changed. Review network access again." }
            if (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) continue
            check(capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)) {
                "A current network cannot be classified safely. Review network access after it settles."
            }
            val properties = checkNotNull(connectivity.getLinkProperties(network)) { "Current network routes are unavailable. Review network access again." }
            observed++
            routes.addAll(observedSubnetRoutes(properties))
        }
        validateObservedSubnetRoutes(selected, routes, observed)
        check(registration.isActive && before == revision.get()) { "Network routes changed during review. Try network access again." }
        validatedRevision = before
    }
    override fun close() = registration.close()
}
