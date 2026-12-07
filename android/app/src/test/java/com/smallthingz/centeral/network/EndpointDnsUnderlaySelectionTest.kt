package com.smallthingz.centeral.network

import org.junit.Assert.*
import org.junit.Test

/** Deterministic registration/snapshot interleavings; no real network operations. */
class EndpointDnsUnderlaySelectionTest {
    private fun rejected(block: () -> Unit) {
        try { block(); fail("expected original selection rejection") } catch (_: IllegalStateException) { }
    }
    @Test fun matchingInitialCallbacksBetweenSnapshotReadsAreNotReplacement() {
        val selection = EndpointDnsUnderlaySelection<String, String>()
        var registers = 0
        var unregisters = 0
        val registration = SubnetObservationRegistration(
            register = { registers++; assertFalse(selection.available("original")) },
            unregister = { unregisters++ },
        )
        registration.start()
        val networkSnapshot = "original"
        assertFalse(selection.capabilities(networkSnapshot, true))
        val propertySnapshot = "original DNS and routes"
        assertFalse(selection.properties(networkSnapshot, propertySnapshot))
        selection.select(networkSnapshot, propertySnapshot)
        assertTrue(selection.isOpen())
        assertTrue(selection.matches(networkSnapshot, propertySnapshot, true))
        assertEquals(1, registers)
        selection.close(); registration.close()
        assertEquals(1, unregisters)
        assertTrue(registration.isClosed)
    }
    @Test fun deferredMatchingInitialCallbacksKeepSelectedSnapshotOpen() {
        val selection = EndpointDnsUnderlaySelection<String, String>()
        selection.select("original", "properties")
        assertFalse(selection.available("original"))
        assertFalse(selection.capabilities("original", true))
        assertFalse(selection.properties("original", "properties"))
        assertTrue(selection.isOpen())
        assertTrue(selection.matches("original", "properties", true))
    }
    @Test fun replacementOrLossDuringInitializationStillRejects() {
        val replacement = EndpointDnsUnderlaySelection<String, String>()
        replacement.available("original")
        assertTrue(replacement.available("replacement"))
        rejected { replacement.select("replacement", "properties") }
        val loss = EndpointDnsUnderlaySelection<String, String>()
        loss.available("original")
        assertTrue(loss.lost("original"))
        rejected { loss.select("original", "properties") }
    }
    @Test fun mismatchedSnapshotDoesNotBecomeNewAuthority() {
        val selection = EndpointDnsUnderlaySelection<String, String>()
        selection.available("original")
        selection.capabilities("original", true)
        selection.properties("original", "changed DNS")
        rejected { selection.select("original", "older DNS") }
        assertFalse(selection.isOpen())
        val vpn = EndpointDnsUnderlaySelection<String, String>()
        vpn.available("original"); vpn.capabilities("original", false)
        rejected { vpn.select("original", "properties") }
    }
    @Test fun postSelectionPrivateDnsDriftAndClosureNeverRebind() {
        val selection = EndpointDnsUnderlaySelection<String, String>()
        selection.select("original", "private DNS policy1")
        assertTrue(selection.properties("original", "private DNS policy2"))
        assertFalse(selection.isOpen())
        assertFalse(selection.matches("original", "private DNS policy2", true))
        rejected { selection.select("original", "private DNS policy2") }
        selection.close()
        assertFalse(selection.available("replacement"))
        assertFalse(selection.capabilities("replacement", true))
        assertFalse(selection.properties("replacement", "new"))
        assertFalse(selection.isOpen())
        assertTrue(selection.isClosed())
    }
}
