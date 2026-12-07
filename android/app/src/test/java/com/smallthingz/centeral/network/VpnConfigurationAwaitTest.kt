package com.smallthingz.centeral.network

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class VpnConfigurationAwaitTest {
    @Test fun preHelloWindowWillNotStartOrRenewAtItsBoundary() {
        val clock = VpnSystemDnsConfigurationWindow(100L)
        assertFalse(clock.expired(20_000_000_099L))
        assertTrue(clock.expired(20_000_000_100L))
        assertFalse(clock.beforeHello(20_000_000_100L))
        assertFalse(clock.helloDispatched)
        assertFalse(clock.beforeHello(21_000_000_100L))
    }

    @Test fun firstFencedHelloSetsTheWholeApprovalWindowWithoutReplayRenewal() {
        val clock = VpnSystemDnsConfigurationWindow(0L)
        val first = 19_000_000_000L
        assertTrue(clock.beforeHello(first))
        assertTrue(clock.helloDispatched)
        assertFalse(clock.expired(20_000_000_000L))
        assertTrue(clock.beforeHello(first + 119_000_000_000L))
        assertFalse(clock.expired(first + 119_999_999_999L))
        assertTrue(clock.expired(first + 120_000_000_000L))
        assertFalse(clock.beforeHello(first + 120_000_000_000L))
        assertTrue(clock.expired(first + 121_000_000_000L))
    }

    @Test fun terminalEventForExactSessionIsImmediateAndForeignEventsAreIgnored() {
        val clock = VpnSystemDnsConfigurationWindow(0L)
        assertTrue(clock.beforeHello(1L))
        assertFalse(clock.expired(25_000_000_000L))
        assertFalse(observesVpnSessionOpen("owned-session", "different-session") { error("foreign status read") })
        assertFalse(observesVpnSessionOpen(null, "owned-session") { error("unbound status read") })
        assertFalse(observesVpnSessionOpen("owned-session", "owned-session") { "requested" })
        assertTrue(observesVpnSessionOpen("owned-session", "owned-session") { "open" })
        for (status in listOf("closed", "rejected")) {
            val failure = assertThrows(IllegalStateException::class.java) {
                observesVpnSessionOpen("owned-session", "owned-session") { status }
            }
            assertEquals("Exit closed the VPN session", failure.message)
        }
    }

    @Test fun actualWaitReachesConfigurationAt25SecondsOnlyForSelectedSystemDns() {
        fun fixture(reviewed: Boolean): String {
            var now = 0L
            var hellos = 0
            return awaitVpnConfiguration(
                reviewedSystemDns = reviewed, stopped = { false }, nowNanos = { now },
                pause = { now += 1_000_000_000L }, sessionOpen = { now >= 1_000_000_000L },
                verifyPeer = {}, sendHello = { before -> before(); hellos++ },
                pollConfiguration = { sent ->
                    if (now >= 25_000_000_000L) {
                        assertTrue(sent && hellos > 1)
                        "configured"
                    } else null
                },
            )
        }
        assertEquals("configured", fixture(true))
        assertEquals("VPN configuration was not completed", assertThrows(IllegalStateException::class.java) {
            fixture(false)
        }.message)
    }

    @Test fun actualWaitDoesNotDispatchFirstHelloIfThePeerFenceUsesUpThePreHelloBudget() {
        var now = 19_000_000_000L
        var sent = false
        val failure = assertThrows(IllegalStateException::class.java) {
            awaitVpnConfiguration<String>(
                reviewedSystemDns = true, stopped = { false }, nowNanos = { now }, startedAtNanos = 0L,
                pause = { error("spent pre-Hello budget cannot poll again") }, sessionOpen = { true },
                verifyPeer = { now = 20_000_000_000L }, sendHello = { before -> before(); sent = true },
                pollConfiguration = { dispatched -> assertFalse(dispatched); null },
            )
        }
        assertEquals("VPN configuration was not completed", failure.message)
        assertFalse(sent)
    }

    @Test fun actualWaitChecksTheDeadlineAgainInsideTheFinalIpcDispatchFence() {
        var now = 19_000_000_000L
        var dispatched = false
        val failure = assertThrows(IllegalStateException::class.java) {
            awaitVpnConfiguration<String>(
                reviewedSystemDns = true, stopped = { false }, nowNanos = { now }, startedAtNanos = 0L,
                pause = { error("no wait after expired dispatch") }, sessionOpen = { true }, verifyPeer = {},
                sendHello = { before ->
                    now = 20_000_000_000L
                    before()
                    dispatched = true
                },
                pollConfiguration = { null },
            )
        }
        assertEquals("VPN configuration was not completed", failure.message)
        assertFalse(dispatched)
    }

    @Test fun actualWaitDoesNotRestartAtRetryOrAcceptAReplyReturningAfterItsDeadline() {
        var now = 0L
        val hellos = mutableListOf<Long>()
        val error = assertThrows(IllegalStateException::class.java) {
            awaitVpnConfiguration<String>(
                reviewedSystemDns = true, stopped = { false }, nowNanos = { now },
                pause = { now += 1_000_000_000L }, sessionOpen = { now >= 19_000_000_000L },
                verifyPeer = {}, sendHello = { before -> before(); hellos.add(now) },
                pollConfiguration = { dispatched ->
                    if (now == 138_000_000_000L) {
                        assertTrue(dispatched)
                        now = 139_000_000_000L
                        "late configured"
                    } else null
                },
            )
        }
        assertEquals("VPN configuration was not completed", error.message)
        assertEquals(19_000_000_000L, hellos.first())
        assertEquals(137_000_000_000L, hellos.last())
        assertEquals(139_000_000_000L, now)
    }

    @Test fun actualWaitStopsOnMatchingSessionChangedInsteadOfWaitingForApprovalDeadline() {
        var now = 0L
        var sent = 0
        val failure = assertThrows(IllegalStateException::class.java) {
            awaitVpnConfiguration<String>(
                reviewedSystemDns = true, stopped = { false }, nowNanos = { now },
                pause = { now += 1_000_000_000L }, sessionOpen = { true },
                verifyPeer = {}, sendHello = { before -> before(); sent++ },
                pollConfiguration = { dispatched ->
                    if (now == 24_000_000_000L) {
                        assertTrue(dispatched)
                        assertFalse(observesVpnSessionOpen("owned", "foreign") { error("stale status read") })
                    }
                    if (now == 25_000_000_000L) {
                        assertTrue(dispatched)
                        observesVpnSessionOpen("owned", "owned") { "closed" }
                    }
                    null
                },
            )
        }
        assertEquals("Exit closed the VPN session", failure.message)
        assertEquals(25_000_000_000L, now)
        assertEquals(25, sent)
    }
}
