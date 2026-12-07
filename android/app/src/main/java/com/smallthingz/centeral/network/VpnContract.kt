package com.smallthingz.centeral.network

import com.smallthingz.centeral.BuildConfig
import org.json.JSONArray
import org.json.JSONObject
import java.security.SecureRandom

internal enum class VpnAccess(val wire: String) {
    INTERNET_ONLY("internet_only"), INTERNET_AND_PRIVATE_NETWORKS("internet_and_private_networks")
}
internal data class VpnOwner(val account: String, val accountGeneration: Long, val providerGeneration: String) {
    init { require(account.matches(Regex("[0-9a-fA-F]{64}")) && accountGeneration >= 0 && providerGeneration.isNotBlank()) }
}
internal data class VpnExit(val account: String, val device: String, val access: VpnAccess, val requireIpv6: Boolean = false,
    val systemDns: VpnSystemDnsReview? = null) {
    init {
        require(account.matches(Regex("[0-9a-fA-F]{64}")) && device.isNotBlank() && device.length <= 256)
        require(systemDns == null || (access == VpnAccess.INTERNET_ONLY && !requireIpv6))
    }

    fun metadata(nonce: String) = JSONObject().put("vpn_nonce", nonce).apply {
        systemDns?.offer?.let {
            put("vpn_dns_mode", VPN_SYSTEM_DNS_MODE)
            put("vpn_dns_endpoint", it.endpoint)
            put("vpn_dns_revision", it.revision.toString())
        }
    }

    fun hello(nonce: String) = VpnWire.control(if (systemDns == null) "hello" else "hello_system_dns", nonce, access)
}

internal const val VPN_SYSTEM_DNS_MODE = "android_system_proxy"

internal data class VpnSystemDnsOffer(val endpoint: String, val revision: Long) {
    init { require(isSystemDnsEndpoint(endpoint) && revision in 1..9_007_199_254_740_991L) }

    fun json() = JSONObject().put("endpoint", endpoint).put("revision", revision)

    companion object {
        fun parse(value: JSONObject): VpnSystemDnsOffer {
            require(value.keys().asSequence().toSet() == setOf("endpoint", "revision") && value.get("endpoint") is String)
            val revision = value.get("revision")
            require(revision is Int || revision is Long)
            return VpnSystemDnsOffer(value.getString("endpoint"), (revision as Number).toLong())
        }
    }
}

internal data class VpnSystemDnsReview(val localDevice: String, val connectionGeneration: String, val offer: VpnSystemDnsOffer) {
    init {
        require(localDevice.isNotBlank() && localDevice.length <= 256)
        require(connectionGeneration.toULongOrNull()?.toString() == connectionGeneration && connectionGeneration != "0")
    }

    fun json() = JSONObject().put("local_device", localDevice).put("connection_generation", connectionGeneration).put("offer", offer.json())

    companion object {
        fun parse(value: JSONObject): VpnSystemDnsReview {
            require(value.keys().asSequence().toSet() == setOf("local_device", "connection_generation", "offer"))
            require(value.get("local_device") is String && value.get("connection_generation") is String)
            return VpnSystemDnsReview(value.getString("local_device"), value.getString("connection_generation"),
                VpnSystemDnsOffer.parse(value.getJSONObject("offer")))
        }
    }
}

private fun isSystemDnsEndpoint(address: String): Boolean {
    val value = Ipv4.parse(address)
    return value ushr 24 == 10L || value ushr 20 == 0xac1L || value ushr 16 == 0xc0a8L || value ushr 22 == 0x191L
}
internal data class VpnOperation(val namespace: String, val sequence: Long) {
    init { require(namespace.matches(Regex("[0-9a-f]{32}")) && sequence > 0) }
    fun json() = JSONObject().put("namespace", namespace).put("sequence", sequence)
}
internal data class VpnDnsService(val resolvers: List<String>, val systemProxy: Boolean = false) {
    init {
        require(resolvers.size in 1..4 && resolvers.distinct().size == resolvers.size && resolvers.all { VpnAddress.canonical(it) == it })
        require(!systemProxy || (resolvers.size == 1 && isSystemDnsEndpoint(resolvers.single())))
    }
    fun permits(packet: ByteArray, fromClient: Boolean): Boolean {
        val address = Ipv4.at(packet, if (fromClient) 16 else 12)
        if (resolvers.none { ':' !in it && Ipv4.parse(it) == address } || (VpnWire.u16(packet, 6) and 0xbfff) != 0) return false
        val offset = (packet[0].toInt() and 15) * 4
        val protocol = packet[9].toInt() and 255
        val size = packet.size - offset
        if (size < when (protocol) { 6 -> 20; 17 -> 8; else -> return false }) return false
        val source = VpnWire.u16(packet, offset); val destination = VpnWire.u16(packet, offset + 2)
        if (source == 0 || destination == 0 || (if (fromClient) destination else source) != 53) return false
        return if (protocol == 17) VpnWire.u16(packet, offset + 4) == size
        else ((packet[offset + 12].toInt() and 255) ushr 4) * 4 in 20..size
    }
}
internal data class VpnNetwork(val mtu: Int, val ipv4: String, val dns: List<String>, val dnsService: VpnDnsService?, val ipv6: String? = null) {
    private val ipv6Bytes = ipv6?.let { VpnAddress.ipv6(it).address }
    fun ownsIpv6(packet: ByteArray, offset: Int) = ipv6Bytes?.let { address -> address.indices.all { packet[offset + it] == address[it] } } == true
    val addresses get() = listOfNotNull(ipv4 to 32, ipv6?.let { it to 128 })
    val defaultRoutes get() = listOfNotNull("0.0.0.0" to 0, ipv6?.let { "::" to 0 })
    fun json(): JSONObject = JSONObject().put("mtu", mtu).put("ipv4", ipv4).put("ipv6", ipv6 ?: JSONObject.NULL)
        .put("dns", JSONArray(dns)).also { value -> dnsService?.let { service ->
            val scope = JSONObject()
            if (service.systemProxy) scope.put("mode", VPN_SYSTEM_DNS_MODE)
            value.put("dns_service", scope.put("resolver_addresses", JSONArray(service.resolvers)))
        } }
    companion object {
        fun parse(value: JSONObject, access: VpnAccess, requireIpv6: Boolean = false, systemDns: VpnSystemDnsOffer? = null): VpnNetwork {
            val fields = value.keys().asSequence().toSet()
            require(fields == setOf("mtu", "ipv4", "ipv6", "dns") || fields == setOf("mtu", "ipv4", "ipv6", "dns", "dns_service"))
            if (requireIpv6 == value.isNull("ipv6")) throw VpnFamilyMismatch(requireIpv6)
            val ipv6 = if (!requireIpv6) null else checkNotNull(VpnAddress.ipv6(value.getString("ipv6")).hostAddress)
            require(value.get("mtu") is Int)
            val mtu = value.getInt("mtu"); require(mtu in 1280..9000)
            val address = value.getString("ipv4"); require(Ipv4.usable(Ipv4.parse(address)))
            val values = value.getJSONArray("dns"); require(values.length() in 1..4)
            val dns = List(values.length()) { VpnAddress.canonical(values.getString(it)) }
            require(dns.distinct().size == dns.size && dns.all { requireIpv6 || ':' !in it })
            val service = if (!value.has("dns_service") || value.isNull("dns_service")) null else {
                val scope = value.getJSONObject("dns_service")
                val scopeKeys = scope.keys().asSequence().toSet()
                val systemProxy = scopeKeys == setOf("mode", "resolver_addresses") && scope.opt("mode") == VPN_SYSTEM_DNS_MODE
                require(systemProxy || scopeKeys == setOf("resolver_addresses"))
                val addresses = scope.getJSONArray("resolver_addresses")
                require(addresses.length() in 1..4)
                VpnDnsService(List(addresses.length()) { VpnAddress.canonical(addresses.getString(it)) }, systemProxy)
                    .also { require(it.resolvers == dns) }
            }
            if (systemDns == null) require(service?.systemProxy != true)
            else if (service?.systemProxy != true || service.resolvers.single() != systemDns.endpoint || address == systemDns.endpoint ||
                access != VpnAccess.INTERNET_ONLY || requireIpv6) throw VpnDnsReviewChanged()
            require(dns.all { VpnAddress.allowed(it, access) || service?.resolvers?.contains(it) == true })
            return VpnNetwork(mtu, address, dns, service, ipv6)
        }
    }
}
internal open class VpnLeaseFailure(message: String) : IllegalArgumentException(message)
internal class VpnDnsReviewChanged : VpnLeaseFailure("The exit device's DNS offer changed. Review the connection again.")
internal class VpnFamilyMismatch(required: Boolean) : VpnLeaseFailure(
    if (required) "This connection requires IPv6, but the exit offered only IPv4. Review the device or change the requirement."
    else "The exit offered IPv6, but you selected IPv4 only. Review the device and request again."
)

internal object VpnAddress {
    fun ipv6(text: String): java.net.Inet6Address {
        require(text.length in 2..39 && ':' in text && text.all { it == ':' || it in "0123456789abcdefABCDEF" })
        val address = try { java.net.InetAddress.getByName(text) } catch (_: java.net.UnknownHostException) { null } as? java.net.Inet6Address
            ?: throw IllegalArgumentException("Expected an IPv6 literal")
        require(!address.isAnyLocalAddress && !address.isLoopbackAddress && !address.isMulticastAddress && !address.isLinkLocalAddress)
        return address
    }
    fun canonical(text: String): String = if (':' in text) checkNotNull(ipv6(text).hostAddress)
        else text.also { require(Ipv4.usable(Ipv4.parse(it))) }
    fun allowed(text: String, access: VpnAccess): Boolean {
        if (':' !in text) return Ipv4.allowed(Ipv4.parse(text), access)
        val bytes = ipv6(text).address
        return access == VpnAccess.INTERNET_AND_PRIVATE_NETWORKS ||
            (bytes[0].toInt() and 0xe0 == 0x20 && !(bytes[0] == 0x20.toByte() && bytes[1] == 1.toByte() && bytes[2] == 13.toByte() && bytes[3] == 0xb8.toByte()))
    }
}
internal object Ipv4 {
    fun parse(value: String): Long {
        val parts = value.split('.')
        require(parts.size == 4 && parts.all { it.isNotEmpty() && it.length <= 3 && it.all { c -> c in '0'..'9' } &&
            (it == "0" || !it.startsWith('0')) && (it.toIntOrNull() ?: -1) in 0..255 })
        return parts.fold(0L) { result, part -> (result shl 8) or part.toLong() }
    }
    private fun within(value: Long, base: Long, bits: Int) = value ushr (32 - bits) == base ushr (32 - bits)
    fun usable(value: Long) = !(within(value, 0, 8) || within(value, 0x7f000000, 8) || within(value, 0xa9fe0000, 16) || within(value, 0xe0000000, 4) || within(value, 0xf0000000, 4))
    fun allowed(value: Long, access: VpnAccess): Boolean {
        if (!usable(value)) return false
        if (access == VpnAccess.INTERNET_AND_PRIVATE_NETWORKS) return true
        if (within(value, 0xc0000000, 24)) return value == 0xc0000009 || value == 0xc000000a
        return !(within(value, 0x0a000000, 8) || within(value, 0xac100000, 12) || within(value, 0xc0a80000, 16) ||
            within(value, 0x64400000, 10) || within(value, 0xc0000200, 24) || within(value, 0xc6120000, 15) ||
            within(value, 0xc6336400, 24) || within(value, 0xcb007100, 24))
    }
    fun at(bytes: ByteArray, offset: Int): Long = (0..3).fold(0L) { value, i -> (value shl 8) or (bytes[offset + i].toLong() and 255) }
}
internal class VpnPolicyDrop : IllegalArgumentException("Packet is outside the selected VPN permission")
internal object VpnWire {
    val APP_ID: String = BuildConfig.BUILTIN_TUNNELS_APP_ID.replace(".tunnels", ".network")
    const val PROTOCOL = "centeral.vpn.ip.v1"
    const val MAX_CONTROL = 2048
    private val controlMagic = byteArrayOf(67, 86, 80, 67, 1)
    private val packetMagic = byteArrayOf(67, 86, 80, 78, 1, 0)
    fun nonce(): String = ByteArray(16).also { SecureRandom().nextBytes(it) }.joinToString("") { "%02x".format(it.toInt() and 255) }
    fun u16(bytes: ByteArray, offset: Int) = ((bytes[offset].toInt() and 255) shl 8) or (bytes[offset + 1].toInt() and 255)
    fun control(kind: String, nonce: String, access: VpnAccess? = null): ByteArray {
        require(nonce.matches(Regex("[0-9a-f]{32}")))
        val value = JSONObject().put("kind", kind).put("nonce", nonce); access?.let { value.put("access", it.wire) }
        return (controlMagic + value.toString().toByteArray(Charsets.UTF_8)).also { require(it.size <= MAX_CONTROL) }
    }
    fun parseControl(bytes: ByteArray): JSONObject? {
        if (bytes.size < 5 || !bytes.copyOfRange(0, 5).contentEquals(controlMagic)) return null
        require(bytes.size <= MAX_CONTROL)
        val payload = bytes.copyOfRange(5, bytes.size); val text = payload.toString(Charsets.UTF_8)
        require(text.toByteArray(Charsets.UTF_8).contentEquals(payload)); return JSONObject(text)
    }
    fun packet(frame: ByteArray, network: VpnNetwork, access: VpnAccess, fromClient: Boolean): ByteArray {
        require(frame.size >= 8 && frame.copyOfRange(0, 6).contentEquals(packetMagic) && u16(frame, 6) == frame.size - 8)
        return frame.copyOfRange(8, frame.size).also { validatePacket(it, network, access, fromClient) }
    }
    fun frame(packet: ByteArray, network: VpnNetwork, access: VpnAccess): ByteArray {
        validatePacket(packet, network, access, true)
        return packetMagic + byteArrayOf((packet.size ushr 8).toByte(), packet.size.toByte()) + packet
    }
    private fun validatePacket(packet: ByteArray, network: VpnNetwork, access: VpnAccess, fromClient: Boolean) {
        if (packet.isNotEmpty() && (packet[0].toInt() and 0xf0) == 0x60) {
            // The native lane checks SDK PacketPolicy, including transport and DNS scope, in both directions.
            val offset = if (fromClient) 8 else 24
            if (packet.size !in 40..network.mtu || u16(packet, 4) != packet.size - 40 ||
                !network.ownsIpv6(packet, offset)) throw VpnPolicyDrop()
            return
        }
        require(packet.size in 20..network.mtu && (packet[0].toInt() ushr 4 and 15) == 4)
        val header = (packet[0].toInt() and 15) * 4
        require(header in 20..packet.size && u16(packet, 2) == packet.size)
        // RFC791: source routing can replace the destination; reject before evaluating DNS scope.
        var at = 20
        while (at < header) {
            when (val kind = packet[at].toInt() and 255) {
                0 -> break
                1 -> at++
                else -> { require(at + 1 < header); val size = packet[at + 1].toInt() and 255
                    require(size >= 2 && at + size <= header)
                    if (kind == 131 || kind == 137) throw VpnPolicyDrop(); at += size }
            }
        }
        require(Ipv4.at(packet, if (fromClient) 12 else 16) == Ipv4.parse(network.ipv4))
        val remote = Ipv4.at(packet, if (fromClient) 16 else 12)
        if (fromClient && !Ipv4.allowed(remote, access) && network.dnsService?.permits(packet, true) != true) throw VpnPolicyDrop()
        if (!fromClient && !Ipv4.allowed(remote, access) && network.dnsService?.resolvers?.any { ':' !in it && Ipv4.parse(it) == remote } == true &&
            (packet[9].toInt() and 255) != 1 && !network.dnsService.permits(packet, false)) throw VpnPolicyDrop()
    }
}
