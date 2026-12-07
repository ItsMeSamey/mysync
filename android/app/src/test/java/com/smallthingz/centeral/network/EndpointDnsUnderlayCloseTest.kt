package com.smallthingz.centeral.network

import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.NetworkCapabilities
import java.net.InetAddress
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowNetworkCapabilities

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class EndpointDnsUnderlayCloseTest {
    private fun ordinaryNetwork(link: LinkProperties): ConnectivityManager {
        val connectivity = checkNotNull(RuntimeEnvironment.getApplication().getSystemService(ConnectivityManager::class.java))
        val network = checkNotNull(connectivity.activeNetwork)
        val capabilities = ShadowNetworkCapabilities.newInstance()
        shadowOf(capabilities).addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
        shadowOf(capabilities).addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
        shadowOf(connectivity).setNetworkCapabilities(network, capabilities)
        shadowOf(connectivity).setLinkProperties(network, link)
        return connectivity
    }

    private fun properties(provider: String?, active: Boolean): LinkProperties = LinkProperties().also { link ->
        // Test metadata only. Production reads public LinkProperties getters and
        // never changes the system Private DNS settings or resolver selection.
        LinkProperties::class.java.getDeclaredMethod("setPrivateDnsServerName", String::class.java).invoke(link, provider)
        LinkProperties::class.java.getDeclaredMethod("setUsePrivateDns", java.lang.Boolean.TYPE).invoke(link, active)
    }

    @Test fun ordinaryCleanupDoesNotReportAnUnexpectedNetworkChange() {
        val connectivity = checkNotNull(RuntimeEnvironment.getApplication().getSystemService(ConnectivityManager::class.java))
        var invalidations = 0
        val underlay = EndpointDnsUnderlay(connectivity) { invalidations++ }
        // Exercise the real retained registration's normal close path in Android's
        // test shadow, without requesting a network or inventing a DNS snapshot.
        val field = EndpointDnsUnderlay::class.java.getDeclaredField("registration").apply { isAccessible = true }
        val registration = field.get(underlay) as SubnetObservationRegistration
        registration.start()
        assertTrue(registration.isActive)
        underlay.close()
        assertTrue(registration.isClosed)
        assertTrue(underlay.isClosed())
        assertFalse(underlay.isOpen())
        assertEquals(0, invalidations)
        underlay.close()
        assertEquals(0, invalidations)
    }

    @Test fun namedPrivateDnsRejectsLocalNamesEvenBeforeProviderValidation() {
        for (active in listOf(false, true)) {
            val link = properties("resolver.example", active)
            val connectivity = ordinaryNetwork(link)
            val original = snapshotEndpointDnsLink(link)
            val originalCallbacks = shadowOf(connectivity).networkCallbacks.toSet()
            var invalidations = 0
            val underlay = EndpointDnsUnderlay(connectivity) { invalidations++ }
            try {
                try {
                    underlay.start("100.80.0.3")
                    fail("Named Private DNS must not advertise the local names endpoint")
                } catch (failure: IllegalStateException) {
                    assertEquals("Device names are unavailable with a named Private DNS provider. Connect using device addresses instead.", failure.message)
                    assertFalse(failure.message.orEmpty().contains("resolver.example"))
                }
                assertFalse(underlay.isOpen())
                assertEquals(original, link)
                assertEquals(0, invalidations)
                assertEquals(originalCallbacks.size + 1, shadowOf(connectivity).networkCallbacks.size)
            } finally { underlay.close() }
            assertTrue(underlay.isClosed())
            assertEquals(originalCallbacks, shadowOf(connectivity).networkCallbacks.toSet())
            assertEquals(0, invalidations)
        }
    }

    @Test fun unnamedOffAndOpportunisticModesKeepNormalResolverOwnership() {
        for (active in listOf(false, true)) {
            val link = properties(null, active)
            val connectivity = ordinaryNetwork(link)
            val original = snapshotEndpointDnsLink(link)
            val originalCallbacks = shadowOf(connectivity).networkCallbacks.toSet()
            var invalidations = 0
            val underlay = EndpointDnsUnderlay(connectivity) { invalidations++ }
            try {
                assertEquals(connectivity.activeNetwork, underlay.start("100.80.0.3"))
                underlay.requireCurrent()
                assertTrue(underlay.isOpen())
                assertEquals(original, link)
                assertEquals(0, invalidations)
            } finally { underlay.close() }
            assertTrue(underlay.isClosed())
            assertEquals(originalCallbacks, shadowOf(connectivity).networkCallbacks.toSet())
            assertEquals(0, invalidations)
        }
    }

    @Test fun laterNamedProviderCannotMutateTheCapturedBaseline() {
        val link = properties(null, false)
        val connectivity = ordinaryNetwork(link)
        val originalCallbacks = shadowOf(connectivity).networkCallbacks.toSet()
        var invalidations = 0
        val underlay = EndpointDnsUnderlay(connectivity) { invalidations++ }
        try {
            underlay.start("100.80.0.3")
            // Robolectric returns this same mutable object. The selected baseline
            // must remain its original copy, so this transition closes admission.
            LinkProperties::class.java.getDeclaredMethod("setPrivateDnsServerName", String::class.java).invoke(link, "resolver.example")
            try { underlay.requireCurrent(); fail("A later named provider must retire the original underlay") }
            catch (_: IllegalStateException) { }
            assertFalse(underlay.isOpen())
            assertEquals(1, invalidations)
        } finally { underlay.close() }
        assertTrue(underlay.isClosed())
        assertEquals(originalCallbacks, shadowOf(connectivity).networkCallbacks.toSet())
        assertEquals(1, invalidations)
    }

    @Test fun publicParcelSnapshotPreservesFullPropertiesWithoutAliasing() {
        val original = properties("resolver.example", true).apply {
            interfaceName = "owned-test-interface"
            domains = "owned.example"
            setDnsServers(listOf(InetAddress.getByAddress(byteArrayOf(192.toByte(), 0, 2, 53))))
        }
        val snapshot = snapshotEndpointDnsLink(original)
        assertNotSame(original, snapshot)
        assertEquals(original, snapshot)
        assertEquals("resolver.example", snapshot.privateDnsServerName)
        assertTrue(snapshot.isPrivateDnsActive)
        original.interfaceName = "changed-test-interface"
        original.setDnsServers(original.dnsServers + InetAddress.getByAddress(byteArrayOf(192.toByte(), 0, 2, 54)))
        assertNotEquals(original, snapshot)
        assertEquals("owned-test-interface", snapshot.interfaceName)
        assertEquals(1, snapshot.dnsServers.size)

        // Snapshot failure uses this atomic transition result. A late failure
        // cannot turn ordinary close into a network-change notification.
        val selection = EndpointDnsUnderlaySelection<String, LinkProperties>()
        selection.select("owned", snapshot)
        assertTrue(selection.stop())
        assertFalse(selection.stop())
        selection.close()
        assertFalse(selection.stop())
        val closed = EndpointDnsUnderlaySelection<String, LinkProperties>()
        closed.select("owned", snapshot)
        closed.close()
        assertFalse(closed.stop())
    }
}
