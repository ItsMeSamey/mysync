package com.smallthingz.centeral.network

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class VpnContractTest {
    @Test fun foregroundPromotionRequiresCurrentVpnConsentBeforeAndAfter() {
        val events = mutableListOf<String>()
        var allowed = false
        fun consent(): Boolean { events += "consent"; return allowed }
        assertThrows(IllegalStateException::class.java) {
            startConsentBoundVpnForeground(::consent) { events += "promote" }
        }
        assertEquals(listOf("consent"), events)
        events.clear()
        allowed = true
        startConsentBoundVpnForeground(::consent) { events += "promote" }
        assertEquals(listOf("consent", "promote", "consent"), events)
        events.clear()
        assertThrows(IllegalStateException::class.java) {
            startConsentBoundVpnForeground(::consent) { events += "promote"; allowed = false }
        }
        assertEquals(listOf("consent", "promote", "consent"), events)
    }

    private val network = VpnNetwork(1280, "100.90.0.2", listOf("192.168.1.1"), VpnDnsService(listOf("192.168.1.1")))
    private val access = VpnAccess.INTERNET_ONLY
    private fun put16(packet: ByteArray, at: Int, value: Int) { packet[at] = (value ushr 8).toByte(); packet[at + 1] = value.toByte() }
    private fun packet(protocol: Int = 17, reply: Boolean = false): ByteArray {
        val bytes = ByteArray(if (protocol == 6) 40 else 28); bytes[0] = 0x45; put16(bytes, 2, bytes.size); bytes[9] = protocol.toByte()
        val client = byteArrayOf(100, 90, 0, 2); val dns = byteArrayOf(192.toByte(), 168.toByte(), 1, 1)
        (if (reply) dns else client).copyInto(bytes, 12); (if (reply) client else dns).copyInto(bytes, 16)
        put16(bytes, 20, if (reply) 53 else 30001); put16(bytes, 22, if (reply) 30001 else 53)
        if (protocol == 6) bytes[32] = 0x50 else put16(bytes, 24, 8)
        return bytes
    }
    private fun frame(packet: ByteArray) = byteArrayOf(67,86,80,78,1,0,(packet.size ushr 8).toByte(),packet.size.toByte()) + packet
    private fun denied(action: () -> Unit) { try { action(); fail("Expected rejection") } catch (_: IllegalArgumentException) { } }
    @Test fun explicitFamilyControlsLeaseAndBothDefaults() {
        val single = network.json()
        denied { VpnNetwork.parse(single, access, true) }
        assertEquals(listOf("0.0.0.0" to 0), VpnNetwork.parse(single, access).defaultRoutes)
        val dual = network.json().put("ipv6", "fd90::2")
        denied { VpnNetwork.parse(dual, access) }
        val agreed = VpnNetwork.parse(dual, access, true)
        assertEquals(listOf("0.0.0.0" to 0, "::" to 0), agreed.defaultRoutes)
        assertEquals(listOf(32, 128), agreed.addresses.map { it.second })
        assertEquals(agreed, VpnNetwork.parse(agreed.json(), access, true))
        for (bad in listOf("::", "::1", "ff02::1", "fe80::1%2", "::ffff:127.0.0.1", "host.example")) {
            denied { VpnNetwork.parse(network.json().put("ipv6", bad), access, true) }
        }
        val wrong = ByteArray(48).apply { this[0] = 0x60; this[5] = 8 }
        denied { VpnWire.frame(wrong, agreed, access) }
    }
    @Test fun ipv6ResolversRequireTheSelectedFamilyAndExactPrivateDnsApproval() {
        fun offer(dual: Boolean, dns: List<String>, authorized: List<String>? = null): JSONObject = network.json().apply {
            put("ipv6", if (dual) "fd90::2" else JSONObject.NULL)
            put("dns", org.json.JSONArray(dns))
            remove("dns_service")
            authorized?.let { put("dns_service", JSONObject().put("resolver_addresses", org.json.JSONArray(it))) }
        }
        val privateDns = listOf("fd90::53")
        val expanded = listOf("fd90:0:0:0:0:0:0:53")
        denied { VpnNetwork.parse(offer(false, listOf("2606:4700:4700::1111")), access) }
        denied { VpnNetwork.parse(offer(true, privateDns), access, true) }
        denied { VpnNetwork.parse(offer(true, privateDns, listOf("fd90::54")), access, true) }
        denied { VpnNetwork.parse(offer(true, privateDns, privateDns + expanded), access, true) }
        denied { VpnNetwork.parse(offer(true, privateDns + expanded, privateDns + expanded), access, true) }
        val agreed = VpnNetwork.parse(offer(true, privateDns, expanded), access, true)
        assertEquals(agreed.dns, agreed.dnsService?.resolvers)
        assertEquals(agreed, VpnNetwork.parse(offer(true, expanded, privateDns), access, true))
        assertEquals(agreed, VpnNetwork.parse(agreed.json(), access, true))
    }
    @Test fun exactDnsTcpAndUdpWorkInBothDirectionsWithoutPrivateNetworkAccess() {
        for (protocol in listOf(6,17)) {
            VpnWire.frame(packet(protocol), network, access)
            assertArrayEquals(packet(protocol,true), VpnWire.packet(frame(packet(protocol,true)),network,access,false))
        }
        assertFalse(Ipv4.allowed(Ipv4.parse("192.168.1.1"), access))
    }
    @Test fun dnsCapabilityDoesNotPermitOtherPortsOrPrivateResolvers() {
        val wrongPort = packet(); put16(wrongPort,22,443); denied { VpnWire.frame(wrongPort,network,access) }
        val wrongReply = packet(reply=true); put16(wrongReply,20,443); denied { VpnWire.packet(frame(wrongReply),network,access,false) }
        val wrongResolver = packet(); wrongResolver[19]=2; denied { VpnWire.frame(wrongResolver,network,access) }
    }
    @Test fun fragmentedDnsIsNotAnExceptionButDontFragmentIsAllowed() {
        for (flags in listOf(0x2000,1,0x8000)) { val p=packet();put16(p,6,flags);denied { VpnWire.frame(p,network,access) } }
        val p=packet();put16(p,6,0x4000);VpnWire.frame(p,network,access)
    }
    @Test fun malformedTransportHeadersCannotObtainDnsPermission() {
        val udp=packet();put16(udp,24,9);denied { VpnWire.frame(udp,network,access) }
        val tcp=packet(6);tcp[32]=0x40;denied { VpnWire.frame(tcp,network,access) }
        val zero=packet();put16(zero,20,0);denied { VpnWire.frame(zero,network,access) }
    }
    @Test fun privateRouterIcmpControlStillReachesExactClient() {
        val p=packet(1,true);p[15]=254.toByte();p[20]=3;p[21]=4
        assertArrayEquals(p,VpnWire.packet(frame(p),network,access,false))
    }
    @Test fun exactClientAndSourceRoutingRemainEnforced() {
        val wrong=packet();wrong[15]=3;denied { VpnWire.frame(wrong,network,access) }
        val p=packet();val routed=p.copyOfRange(0,20)+byteArrayOf(131.toByte(),3,4,0)+p.copyOfRange(20,p.size)
        routed[0]=0x46;put16(routed,2,routed.size);denied { VpnWire.frame(routed,network,access) }
        // Subnet route observation is independent of the Internet/DNS policy.
        val selected = SubnetRoutePrefix.parse("10.22.0.0/24")
        validateObservedSubnetRoutes(selected, listOf(SubnetRoutePrefix.parse("0.0.0.0/0"),
            SubnetRoutePrefix.parse("192.168.1.0/24"), SubnetRoutePrefix.parse("10.22.1.0/24")), 1)
        for (conflict in listOf("10.22.0.0/24", "10.0.0.0/8", "10.22.0.42/32")) {
            try { validateObservedSubnetRoutes(selected, listOf(SubnetRoutePrefix.parse(conflict)), 1)
                fail("Overlapping current route was admitted: $conflict") }
            catch (_: IllegalStateException) { }
        }
        for ((routes, count) in listOf(null to 1, emptyList<SubnetRoutePrefix>() to 0)) {
            try { validateObservedSubnetRoutes(selected, routes, count); fail("Unavailable routes were treated as safe") }
            catch (_: IllegalStateException) { }
        }
        denied { validateObservedSubnetRoutes(SubnetRoutePrefix.parse("0.0.0.0/0"), emptyList(), 1) }
        denied { SubnetRoutePrefix.parse("10.22.0.1/24") }
        denied { SubnetRoutePrefix.parse("fd00::/64") }
        denied { SubnetRoutePrefix.parse("10.022.0.0/24") }
        val local = android.net.LinkProperties().apply {
            interfaceName = "fixture0"
            // The SDK exposes setLinkAddresses(Collection), not a writable List property.
            // LinkAddress construction is runtime-only, like RouteInfo below.
            setLinkAddresses(listOf(org.robolectric.util.ReflectionHelpers.callConstructor(android.net.LinkAddress::class.java,
                org.robolectric.util.ReflectionHelpers.ClassParameter.from(java.net.InetAddress::class.java,
                    java.net.InetAddress.getByAddress(byteArrayOf(192.toByte(), 168.toByte(), 1, 4))),
                org.robolectric.util.ReflectionHelpers.ClassParameter.from(Int::class.javaPrimitiveType!!, 24))))
            // RouteInfo exposes observation getters but no public SDK constructor.
            // Build only a Robolectric data fixture; production never uses reflection.
            addRoute(org.robolectric.util.ReflectionHelpers.callConstructor(android.net.RouteInfo::class.java,
                org.robolectric.util.ReflectionHelpers.ClassParameter.from(android.net.IpPrefix::class.java,
                    android.net.IpPrefix(java.net.InetAddress.getByAddress(byteArrayOf(0, 0, 0, 0)), 0)),
                org.robolectric.util.ReflectionHelpers.ClassParameter.from(java.net.InetAddress::class.java,
                    java.net.InetAddress.getByAddress(byteArrayOf(10, 22, 0, 1))),
                org.robolectric.util.ReflectionHelpers.ClassParameter.from(String::class.java, "fixture0")))
        }
        val observed = observedSubnetRoutes(local)
        assertTrue(observed.contains(SubnetRoutePrefix.parse("10.22.0.1/32")))
        assertTrue(observed.contains(SubnetRoutePrefix.parse("192.168.1.4/32")))
        assertFalse(observed.any { it.bits == 0 })
        try { validateObservedSubnetRoutes(selected, observed, 1); fail("Excluding /0 must not hide an overlapping gateway") }
        catch (_: IllegalStateException) { }
    }
    @Test fun dnsConfigurationRequiresExactScopedResolverList() {
        assertEquals(network,VpnNetwork.parse(network.json(),access))
        val changed=network.json().put("dns_service",JSONObject().put("resolver_addresses",org.json.JSONArray().put("192.168.1.2")))
        denied { VpnNetwork.parse(changed,access) }
        denied { VpnNetwork.parse(network.json().apply { remove("dns_service") },access) }
    }
    @Test fun systemDnsSelectionBindsHelloConfigurationAndOriginalJournal() {
        val owner = VpnOwner("a".repeat(64), 11, "original-provider")
        val legacy = VpnExit("b".repeat(64), "peer-device", access)
        val nonce = "c".repeat(32)
        val operation = VpnOperation("de".repeat(16), 7)
        val original = VpnPending(owner, legacy, nonce, operation, "original-session", true)
        assertFalse(original.json().has("system_dns_review"))
        assertEquals(original, VpnPending.parse(original.json()))
        assertArrayEquals(byteArrayOf(67, 86, 80, 67, 1) +
            "{\"kind\":\"hello\",\"nonce\":\"$nonce\",\"access\":\"internet_only\"}".toByteArray(), legacy.hello(nonce))
        val offer = VpnSystemDnsOffer("100.103.0.53", 17)
        val review = VpnSystemDnsReview("local-device", "23", offer)
        val selected = legacy.copy(systemDns = review)
        val pending = original.copy(exit = selected)
        val restored = VpnPending.parse(JSONObject(pending.json().toString()))
        assertEquals(pending, restored)
        assertEquals("hello_system_dns", VpnWire.parseControl(restored.exit.hello(nonce))?.getString("kind"))
        assertEquals(nonce, restored.exit.metadata(nonce).getString("vpn_nonce"))
        assertEquals("17", restored.exit.metadata(nonce).getString("vpn_dns_revision"))
        val configured = network.copy(dns = listOf(offer.endpoint), dnsService = VpnDnsService(listOf(offer.endpoint), systemProxy = true))
        denied { VpnNetwork.parse(configured.json(), access) }
        denied { VpnNetwork.parse(network.json(), access, systemDns = offer) }
        denied { VpnNetwork.parse(configured.json(), access, systemDns = offer.copy(endpoint = "100.103.0.54")) }
        denied { VpnNetwork.parse(configured.json().put("ipv4", offer.endpoint), access, systemDns = offer) }
        assertEquals(configured, VpnNetwork.parse(configured.json(), access, systemDns = offer))
    }
    @Test fun reservedPolicyMatchesCurrentSdkAnycastExceptions() {
        for (ip in listOf("192.0.0.9","192.0.0.10")) assertTrue(Ipv4.allowed(Ipv4.parse(ip),access))
        for (ip in listOf("192.0.0.8","0.1.2.3","240.1.2.3","127.0.0.1")) assertFalse(Ipv4.allowed(Ipv4.parse(ip),access))
    }
    @Test fun unsupportedIpv6AndCoercedMtuAreRejectedBeforeTunCreation() {
        denied { VpnNetwork.parse(network.json().put("ipv6","fd00::2"),access) }
        denied { VpnNetwork.parse(network.json().put("mtu","1280"),access) }
        val owner = VpnOwner("a".repeat(64), 1, "original-provider")
        val binding = JSONObject().put("account", owner.account).put("provider_generation", owner.providerGeneration).put("owner", "b".repeat(32))
        val expected = SubnetPacketExpectation(owner.account, "c".repeat(64), "d".repeat(64), "instance", "10.22.0.0/24", 2, 3, 10000)
        val connection = "e".repeat(32)
        val receipt = JSONObject().put("kind", "subnet").put("lease", "f".repeat(32)).put("connection", connection)
            .put("account", expected.account).put("local_device", expected.localDevice).put("remote_device", expected.remoteDevice)
            .put("provider_instance", expected.providerInstance).put("prefix", expected.prefix).put("grant_revision", 2L)
            .put("publication_revision", 3L).put("expires_at_ms", 10000L).put("generation", 1L).put("session", "original-session")
            .put("local_address", "100.90.0.2").put("consumer_address", "100.90.0.2").put("mtu", 1280).put("native_ready", false)
        // Receipt parsing compares the original plan only; no native lease is minted or called.
        assertEquals(expected.prefix, NativeSubnetPacketLane.fromReceipt(owner, binding, connection, expected, receipt).prefix.toString())
        val uppercaseOwner = owner.copy(account = owner.account.uppercase())
        assertEquals(expected.prefix, NativeSubnetPacketLane.fromReceipt(uppercaseOwner, binding, connection, expected, receipt).prefix.toString())
        // Construct only the retained request; it must not invoke JNI or create an operation here.
        assertEquals(connection, SubnetVpnEnrollment(uppercaseOwner, binding, 1, connection, expected).connection)
        for ((key, changed) in listOf("kind" to "endpoint", "connection" to "1".repeat(32),
            "remote_device" to "2".repeat(64), "provider_instance" to "replacement", "prefix" to "10.23.0.0/24",
            "consumer_address" to "100.90.0.3", "grant_revision" to 4L, "publication_revision" to 4L, "expires_at_ms" to 20000L)) {
            denied { NativeSubnetPacketLane.fromReceipt(owner, binding, connection, expected, JSONObject(receipt.toString()).put(key, changed)) }
        }
        denied { NativeMeshPacketLane.fromReceipt(owner, binding, receipt, setOf(expected.remoteDevice)) }
    }
    @Test fun endpointReceiptMatchesSelectedDeviceIdsIndependentlyOfOrder() {
        val owner = VpnOwner("a".repeat(64), 1, "original-provider")
        val binding = JSONObject().put("account", owner.account).put("provider_generation", owner.providerGeneration).put("owner", "b".repeat(32))
        val first = "c".repeat(64)
        val second = "d".repeat(64)
        val rows = org.json.JSONArray().put(JSONObject().put("device", second).put("address", "100.90.0.3"))
            .put(JSONObject().put("device", first).put("address", "100.90.0.2"))
        val receipt = JSONObject().put("lease", "e".repeat(32)).put("local_address", "100.90.0.1").put("peers", rows)
            .put("mtu", 1280).put("native_ready", false)
        fun parse() = NativeMeshPacketLane.fromReceipt(owner, binding, receipt, setOf(first, second)).peerAddresses
        assertEquals(mapOf(first to "100.90.0.2", second to "100.90.0.3"), parse())
        rows.getJSONObject(0).put("device", "f".repeat(64))
        denied { parse() }
        rows.getJSONObject(0).put("device", first)
        denied { parse() }
    }
    @Test fun semanticJsonComparisonPreservesTypesAndRejectsExtraFields() {
        assertTrue(JSONObject("{\"a\":1,\"b\":[true]}").sameJson(JSONObject("{\"b\":[true],\"a\":1}")))
        assertFalse(JSONObject("{\"a\":1}").sameJson(JSONObject("{\"a\":\"1\"}")))
        assertFalse(JSONObject("{\"a\":1}").sameJson(JSONObject("{\"a\":1,\"b\":null}")))
    }
}
