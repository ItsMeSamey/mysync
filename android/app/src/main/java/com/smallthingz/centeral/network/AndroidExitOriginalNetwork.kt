package com.smallthingz.centeral.network

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import java.io.FileDescriptor
import java.net.Inet4Address
import java.net.InetAddress
import java.net.InetSocketAddress
import java.nio.ByteBuffer
import java.nio.channels.SocketChannel
import java.security.SecureRandom
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/** Exactly one reviewed, non-VPN, validated default Network. Never resolves names or falls back. */
internal class AndroidExitOriginalNetwork private constructor(
    private val manager: ConnectivityManager,
    private val network: Network,
    original: LinkProperties,
    val resolvers: List<String>,
    private val dnsSelection: AndroidExitDnsSelection?,
    val networkRevision: Long,
    private val client: String,
    private val currentOwner: () -> Boolean,
    private val onInvalidated: () -> Unit,
) {
    private data class Udp(val fd: FileDescriptor, val address: Inet4Address, val port: Int,
        val buffer: ByteArray = ByteArray(MAX_UDP + 1))
    private val gate = Any()
    private val stopped = AtomicBoolean(false)
    private val tcp = mutableMapOf<Long, SocketChannel>()
    private val udp = mutableMapOf<Long, Udp>()
    @Volatile private var registered = false
    private val linkInterface = original.interfaceName
    private val linkAddresses = original.linkAddresses.toSet()
    private val routes = original.routes.toSet()
    @Volatile private var protected: Set<Long>? = null
    private val resolverValues = resolvers.map(Ipv4::parse).toSet()
    val usesAndroidSystemDns: Boolean get() = dnsSelection != null
    private val dnsQueries: EndpointDnsQueries? = dnsSelection?.let {
        check(Build.VERSION.SDK_INT >= 29)
        EndpointDnsQueries(
            newCall = { newEndpointDnsCall(network) },
            requireCurrent = { check(isCurrent() && registered && protected != null) },
            isOpen = { !stopped.get() },
            correlate = EndpointDnsQuestion::checkedSystemProxyAnswer,
        )
    }

    private val observer = object : ConnectivityManager.NetworkCallback() {
        override fun onLost(n: Network) { if (n == network) invalidate() }
        override fun onAvailable(n: Network) { if (n != network) invalidate() }
        override fun onCapabilitiesChanged(n: Network, caps: NetworkCapabilities) {
            if (n == network && !usable(caps)) invalidate()
        }
        override fun onLinkPropertiesChanged(n: Network, links: LinkProperties) {
            if (n == network && !sameLinks(links)) invalidate()
        }
    }

    val networkHandle: Long get() = network.networkHandle

    fun clientAddress(): String = client

    fun fence() {
        stopped.set(true)
        dnsQueries?.requestStop()
    }

    private fun invalidate() {
        if (!stopped.compareAndSet(false, true)) return
        dnsQueries?.requestStop()
        try { onInvalidated() } finally { synchronized(gate) { drainSockets() } }
    }

    private fun sameLinks(links: LinkProperties?): Boolean = links != null &&
        links.interfaceName == linkInterface && links.linkAddresses.toSet() == linkAddresses &&
        links.routes.toSet() == routes && if (dnsSelection == null) ordinaryResolvers(links) == resolvers
        else dnsPolicy(links) == dnsSelection

    fun isCurrent(): Boolean {
        if (stopped.get()) return false
        val current = runCatching {
            currentOwner() && manager.activeNetwork == network && usable(manager.getNetworkCapabilities(network)) &&
                sameLinks(manager.getLinkProperties(network))
        }.getOrDefault(false)
        if (!current) invalidate()
        return current && !stopped.get()
    }

    /** Sealed by the authenticated Provider lane before it can admit the first socket. */
    fun bindProtectedIpv4(csv: String): Boolean = synchronized(gate) {
        if (!registered || !isCurrent() || protected != null || tcp.isNotEmpty() || udp.isNotEmpty() || csv.length > 8192) return false
        val fields = if (csv.isEmpty()) emptyList() else csv.split(',')
        val values = fields.map(Ipv4::parse).toSet()
        if (values.size != fields.size || values.any { it in resolverValues } || Ipv4.parse(client) in values) return false
        protected = values
        true
    }

    fun matchesDns(csv: String): Boolean = isCurrent() && csv == resolvers.joinToString(",")

    /** JNI passes only a request already admitted by the original packet lane. */
    fun beginSystemDns(requestId: Long, question: ByteArray): Boolean {
        val queries = dnsQueries ?: return false
        return try { queries.submit(question, requestId); true } catch (_: Exception) { false }
    }

    fun pollSystemDns(requestId: Long, answer: ByteArray): Int {
        val queries = dnsQueries ?: return -1
        if (answer.size !in 1..EndpointDnsQuestion.MAX_SYSTEM_PROXY_ANSWER || !queries.owns(requestId)) return -1
        val result = try { queries.poll(requestId) } catch (_: Exception) { return -1 }
        if (!isCurrent()) return -1
        return when (result) {
            null -> if (queries.owns(requestId)) 0 else -1
            is EndpointDnsResult.Failed -> -1
            is EndpointDnsResult.Answer -> {
                if (result.bytes.size > answer.size) -1 else {
                    result.bytes.copyInto(answer)
                    result.bytes.size
                }
            }
        }
    }

    fun cancelSystemDns(requestId: Long) { dnsQueries?.cancelOwned(requestId) }

    private fun destination(bytes: ByteArray, port: Int): Inet4Address {
        check(isCurrent())
        require(bytes.size == 4 && port in 1..65535)
        val value = Ipv4.at(bytes, 0)
        check(value !in checkNotNull(protected) && value != Ipv4.parse(client)) { "Protected exit destination" }
        val address = InetAddress.getByAddress(bytes) as Inet4Address
        check(linkAddresses.none { it.address == address })
        // A public address uses ordinary routing on the validated IPv4 default
        // Network. Private/on-link addresses get only the negotiated DNS exception.
        if (port == 53) {
            check(!usesAndroidSystemDns && value in resolverValues) { "DNS is outside the selected original resolver set" }
        } else {
            check(Ipv4.allowed(value, VpnAccess.INTERNET_ONLY)) { "Exit destination is outside Internet-only access" }
            check(routes.none { route -> route.destination.prefixLength > 0 && (route.gateway?.isAnyLocalAddress != false) &&
                route.destination.contains(address) }) { "An attached LAN host is not an Internet exit destination" }
        }
        return address
    }

    private fun newId(flowId: Long): Boolean = flowId > 0 && flowId !in tcp && flowId !in udp &&
        tcp.size + udp.size < MAX_FLOWS

    fun beginTcp(flowId: Long, bytes: ByteArray, port: Int): Boolean = synchronized(gate) {
        if (!newId(flowId)) return false
        val address = destination(bytes, port)
        val channel = SocketChannel.open()
        tcp[flowId] = channel
        try {
            channel.configureBlocking(false)
            network.bindSocket(channel.socket())
            check(isCurrent())
            channel.connect(InetSocketAddress(address, port))
            check(isCurrent() && (channel.isConnected || channel.isConnectionPending))
            true
        } catch (failure: Exception) {
            try { closeTcp(flowId) } catch (closing: Exception) { failure.addSuppressed(closing) }
            throw failure
        }
    }

    fun probeTcp(flowId: Long): Int = tcpCall(flowId) { if (it.isConnected || it.finishConnect()) 1 else 0 }
    fun readTcp(flowId: Long, bytes: ByteArray): Int {
        require(bytes.size in 1..MAX_TCP)
        return tcpCall(flowId) { it.read(ByteBuffer.wrap(bytes)) }
    }
    fun writeTcp(flowId: Long, bytes: ByteArray): Int {
        require(bytes.size in 1..MAX_TCP)
        return tcpCall(flowId) { it.write(ByteBuffer.wrap(bytes)) }
    }
    fun finishTcp(flowId: Long): Boolean = tcpCall(flowId) { it.shutdownOutput(); true }
    private inline fun <T> tcpCall(flowId: Long, operation: (SocketChannel) -> T): T = synchronized(gate) {
        check(isCurrent()); operation(checkNotNull(tcp[flowId]))
    }

    fun closeTcp(flowId: Long) = synchronized(gate) {
        val socket = tcp[flowId] ?: return@synchronized
        try { socket.close() } finally { if (!socket.isOpen) tcp.remove(flowId) }
    }

    fun beginUdp(flowId: Long, bytes: ByteArray, port: Int): Boolean = synchronized(gate) {
        if (!newId(flowId)) return false
        val address = destination(bytes, port)
        // Android documents O_NONBLOCK (API21) as the identical socket flag on older APIs.
        // Keep creation atomic: no blocking descriptor is published to this owner.
        val socket = Udp(Os.socket(OsConstants.AF_INET, OsConstants.SOCK_DGRAM or OsConstants.O_NONBLOCK,
            OsConstants.IPPROTO_UDP), address, port)
        udp[flowId] = socket
        try {
            network.bindSocket(socket.fd)
            check(isCurrent())
            Os.connect(socket.fd, address, port)
            check(isCurrent())
            true
        } catch (failure: Exception) {
            try { closeUdp(flowId) } catch (closing: Exception) { failure.addSuppressed(closing) }
            throw failure
        }
    }

    fun sendUdp(flowId: Long, bytes: ByteArray): Int = synchronized(gate) {
        require(bytes.size <= MAX_UDP)
        check(isCurrent())
        val socket = checkNotNull(udp[flowId])
        try {
            Os.sendto(socket.fd, bytes, 0, bytes.size, 0, socket.address, socket.port).also { check(it == bytes.size) }
        } catch (failure: ErrnoException) {
            if (failure.errno == OsConstants.EAGAIN) -1 else throw failure
        }
    }

    fun readUdp(flowId: Long, bytes: ByteArray): Int = synchronized(gate) {
        require(bytes.size in 1..MAX_UDP)
        check(isCurrent())
        val socket = checkNotNull(udp[flowId])
        try {
            val count = Os.recvfrom(socket.fd, socket.buffer, 0, bytes.size + 1, 0, null)
            if (count > bytes.size) -1 else count.also { socket.buffer.copyInto(bytes, endIndex = count) }
        } catch (failure: ErrnoException) {
            if (failure.errno == OsConstants.EAGAIN) -1 else throw failure
        }
    }

    fun closeUdp(flowId: Long) = synchronized(gate) {
        val socket = udp[flowId] ?: return@synchronized
        try { Os.close(socket.fd) } finally { if (!socket.fd.valid()) udp.remove(flowId) }
    }

    private fun drainSockets() {
        tcp.keys.toList().forEach { runCatching { closeTcp(it) } }
        udp.keys.toList().forEach { runCatching { closeUdp(it) } }
    }

    /** The slot retains this instance before registration, including rollback failures. */
    fun startWatching() = synchronized(gate) {
        check(!registered && isCurrent())
        manager.registerDefaultNetworkCallback(observer)
        registered = true
        check(isCurrent())
    }

    /** No Kotlin worker is detached. The monitor joins in-flight calls and keeps unresolved sockets. */
    fun shutdownOriginal(): Boolean {
        fence()
        val dnsSettled = dnsQueries?.finishStop() != false
        return synchronized(gate) {
            drainSockets()
            if (registered) {
                try { manager.unregisterNetworkCallback(observer); registered = false }
                catch (_: RuntimeException) { return@synchronized false }
            }
            dnsSettled && tcp.isEmpty() && udp.isEmpty()
        }
    }

    companion object {
        private fun dnsPolicy(links: LinkProperties): AndroidExitDnsSelection = AndroidExitDnsSelection(
            links.dnsServers.mapNotNull { it.hostAddress },
            Build.VERSION.SDK_INT >= 28 && links.isPrivateDnsActive,
            if (Build.VERSION.SDK_INT >= 28) links.privateDnsServerName else null,
        )

        private val revision = AtomicLong()
        private const val MAX_FLOWS = 32
        private const val MAX_TCP = 8192
        private const val MAX_UDP = 1252

        private fun usable(caps: NetworkCapabilities?): Boolean = caps != null &&
            caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN) &&
            caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
            caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) && !caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)

        private fun ordinaryResolvers(links: LinkProperties): List<String>? {
            if (Build.VERSION.SDK_INT >= 28 && (links.isPrivateDnsActive || links.privateDnsServerName != null)) return null
            if (links.routes.none { it.isDefaultRoute && it.destination.address is Inet4Address }) return null
            val addresses = links.dnsServers.filterIsInstance<Inet4Address>().mapNotNull { it.hostAddress }.distinct()
            return addresses.takeIf { it.size in 1..4 && it.all { address -> Ipv4.usable(Ipv4.parse(address)) } }
        }

        /** An explicitly reserved address set comes from the exact mesh authority, not DNS. */
        fun capture(context: Context, reservedClientAddresses: Set<String>, onInvalidated: () -> Unit,
            currentOwner: () -> Boolean): AndroidExitOriginalNetwork {
            val manager = checkNotNull(context.getSystemService(ConnectivityManager::class.java))
            val network = checkNotNull(manager.activeNetwork)
            check(network.networkHandle > 0 && usable(manager.getNetworkCapabilities(network))) {
                "A validated non-VPN default network is required"
            }
            val links = checkNotNull(manager.getLinkProperties(network))
            val policy = dnsPolicy(links)
            val direct = ordinaryResolvers(links)
            val system = if (policy.needsSystemResolver) policy.takeIf { it.canProxy(Build.VERSION.SDK_INT) } else null
            check((system != null && links.routes.any { it.isDefaultRoute && it.destination.address is Inet4Address }) || direct != null) {
                "A validated IPv4 default Network with supported Android DNS is required"
            }
            val blocked = reservedClientAddresses.map(Ipv4::parse).toSet() +
                links.dnsServers.filterIsInstance<Inet4Address>().mapNotNull { it.hostAddress }.map(Ipv4::parse)
            val random = SecureRandom()
            fun virtualAddress(excluded: Set<Long>): String = (0 until 64).firstNotNullOfOrNull {
                val value = 0x64400000L + random.nextInt(1 shl 22)
                val raw = ByteArray(4) { index -> (value ushr (24 - index * 8)).toByte() }
                val address = InetAddress.getByAddress(raw)
                address.hostAddress?.takeIf {
                    value !in excluded && links.linkAddresses.none { it.address == address } &&
                        links.routes.none { route -> route.destination.prefixLength > 0 && route.destination.contains(address) }
                }
            } ?: error("No unused virtual IPv4 address on the original Network")
            val client = virtualAddress(blocked)
            val resolvers = if (system != null) listOf(virtualAddress(blocked + Ipv4.parse(client))) else checkNotNull(direct)
            return AndroidExitOriginalNetwork(manager, network, links, resolvers, system,
                revision.incrementAndGet().also { check(it > 0) }, client, currentOwner, onInvalidated)
        }
    }
}
