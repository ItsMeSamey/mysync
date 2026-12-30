package com.smallthingz.centeral

import org.junit.Assert.*
import org.junit.Test

class LocalNetworkConsentTest {
    @Test fun onlyApi37NeedsExplicitFirstLocalConsent() {
        for(api in listOf(28,33,35,36))for(granted in listOf(false,true))for(asked in listOf(false,true))
            assertEquals(LocalNetworkPairingDecision.Allowed,localNetworkPairingDecision(api,granted,asked))
        assertEquals(LocalNetworkPairingDecision.Request,localNetworkPairingDecision(37,false,false))
        assertEquals(LocalNetworkPairingDecision.InternetOnly,localNetworkPairingDecision(37,false,true))
        assertEquals(LocalNetworkPairingDecision.Allowed,localNetworkPairingDecision(37,true,true))
        // A previously granted permission revoked by the OS is not cached.
        assertEquals(LocalNetworkPairingDecision.InternetOnly,localNetworkPairingDecision(38,false,true))
    }

    @Test fun exactOriginalPermissionResultIsDeliveredOnce() {
        val gate=LocalNetworkConsentGate()
        val effects=mutableListOf<Boolean>()
        assertTrue(gate.begin({true},{ effects.add(it) }))
        assertFalse(gate.begin({true}) { fail("second action acquired original permission slot") })
        assertTrue(gate.waiting)
        gate.finish(true)
        gate.finish(false)
        assertFalse(gate.waiting)
        assertEquals(listOf(true),effects)
    }

    @Test fun denyKeepsInternetDecisionAndStaleOwnerNeverRuns() {
        val gate=LocalNetworkConsentGate()
        var current=true
        val effects=mutableListOf<Boolean>()
        assertTrue(gate.begin({current},{ effects.add(it) }))
        current=false
        gate.finish(true)
        assertTrue(effects.isEmpty())
        current=true
        assertTrue(gate.begin({current},{ effects.add(it) }))
        gate.finish(false)
        assertEquals(listOf(false),effects)
        assertEquals(LocalNetworkPairingDecision.InternetOnly,localNetworkPairingDecision(37,false,true))
    }

    @Test fun replacementAndRotationCannotReplayOriginalAction() {
        val old=LocalNetworkConsentGate()
        assertTrue(old.begin({true}){fail("retired action replayed")})
        old.close()
        old.finish(true)
        assertFalse(old.begin({true}){fail("closed owner reused")})
        val next=LocalNetworkConsentGate()
        var delivered=false
        next.finish(true) // ActivityResult delivery without this owner’s original action.
        assertTrue(next.begin({true}){delivered=it})
        next.finish(true)
        assertTrue(delivered)
    }
}
