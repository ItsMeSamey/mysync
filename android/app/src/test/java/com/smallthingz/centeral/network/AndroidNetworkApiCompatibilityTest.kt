package com.smallthingz.centeral.network

import android.app.Application
import android.net.NetworkCapabilities
import android.os.Build
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowNetwork
import org.robolectric.shadows.ShadowNetworkCapabilities
import org.robolectric.util.ReflectionHelpers
import org.robolectric.util.ReflectionHelpers.ClassParameter

/** Platform API boundaries only: no external DNS query, socket, or network is opened. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [26, 28, 29, 30], manifest = Config.NONE, application = Application::class)
class AndroidNetworkApiCompatibilityTest {
    @Test fun deferredDnsFactoryRejectsOldPlatformsBeforeLoadingTheApi29Adapter() {
        val network = ShadowNetwork.newInstance(91)
        val factory = { newEndpointDnsCall(network) }
        if (Build.VERSION.SDK_INT < 29) {
            assertFalse(endpointDnsUpstreamAvailable())
            val failure = assertThrows(IllegalStateException::class.java) { factory() }
            assertTrue(failure.message.orEmpty().contains("requires Android 10 or later"))
            assertTrue(failure.message.orEmpty().contains("device routing can still be used without it"))
        } else {
            assertTrue(endpointDnsUpstreamAvailable())
            // Creation is lazy: it must not issue a raw query before start().
            val call = factory()
            call.cancel()
            call.cancel()
        }
    }

    @Test fun subnetObservationIncludesRestrictedUntrustedVpnAndUnclassifiedNetworks() {
        val request = subnetObservationRequest()
        val required = ReflectionHelpers.getField<NetworkCapabilities>(request, "networkCapabilities")
        for (transport in listOf(null, NetworkCapabilities.TRANSPORT_WIFI,
            NetworkCapabilities.TRANSPORT_ETHERNET, NetworkCapabilities.TRANSPORT_CELLULAR,
            NetworkCapabilities.TRANSPORT_VPN)) {
            // These networks deliberately lack every default capability, INTERNET and
            // VALIDATED. They must still invalidate the later, stricter route review.
            val observed = ShadowNetworkCapabilities.newInstance()
            val observedShadow = shadowOf(observed)
            observedShadow.removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_RESTRICTED)
            observedShadow.removeCapability(NetworkCapabilities.NET_CAPABILITY_TRUSTED)
            observedShadow.removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            if (transport != null) observedShadow.addTransportType(transport)
            val matches = ReflectionHelpers.callInstanceMethod<Boolean>(required,
                "satisfiedByNetworkCapabilities", ClassParameter.from(NetworkCapabilities::class.java, observed))
            assertTrue("SDK ${Build.VERSION.SDK_INT} must observe transport=$transport without capability exclusions", matches)
        }
        // Test capability/transport matching rather than whole-object equality: API28/29
        // builders also carry the caller UID, which the platform enforces on app listeners.
    }
}
