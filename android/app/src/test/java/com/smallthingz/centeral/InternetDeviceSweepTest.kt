package com.smallthingz.centeral

import com.smallthingz.centeral.network.VpnOwner
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class InternetDeviceSweepTest {
    private val owner = VpnOwner("a".repeat(64), 1, "provider")
    private val local = "local"
    private val devices = (1..6).map { InternetDevice(owner.account, "device-$it", "Device $it", "Your account") }
    private val choices = InternetChoices(owner, devices, local)
    private val scope = InternetDeviceSweepScope(local, devices.mapIndexed { index, device -> InternetDeviceSweepRoute(device, "${index + 1}") })

    private fun observation(route: InternetDeviceSweepRoute, status: InternetHostAvailability, started: Long, expires: Long = started + 2_000) =
        InternetHostObservation(owner, route.device, route.generation, status, started, expires)

    @Test fun filtersRevokedForeignCurrentAndAmbiguousRoutesInPickerOrder() {
        val foreign = InternetDevice("b".repeat(64), "person", "Friend", "Friend account")
        val includesIneligible = choices.copy(devices = listOf(devices[5], foreign, devices[0].copy(device = local), devices[4]) + devices.take(4))
        val linked = listOf(InternetSweepLinkedDevice(local, true, false), InternetSweepLinkedDevice(foreign.device, false, false)) +
            devices.dropLast(1).mapIndexed { index, device -> InternetSweepLinkedDevice(device.device, false, index == 1) }
        val connections = scope.routes.map { InternetSweepConnection(owner.account, it.device.device, it.generation) } +
            InternetSweepConnection(owner.account.uppercase(), devices[2].device, "9") +
            InternetSweepConnection(foreign.account, foreign.device, "1")
        assertEquals(listOf(devices[4], devices[0], devices[3]),
            internetDeviceSweepScope(includesIneligible, linked, connections)?.routes?.map { it.device })
        assertNull(internetDeviceSweepScope(includesIneligible, linked + linked.first(), connections))
    }

    @Test fun readsAtMostFourThenChecksNextDevicesAndOnlyRetriesUnknown() {
        var clock = 0L
        val trace = mutableListOf<String>()
        fun check(checked: Int) = checkInternetDeviceSweepWave(choices, scope, checked, { clock }, { whenReady, _ -> clock = whenReady },
            { true }, { true }) { device ->
            trace.add(device.device)
            val route = scope.routes.single { it.device == device }
            val status = when {
                device == devices[0] && trace.count { it == device.device } == 1 -> InternetHostAvailability.Unknown
                device == devices[0] || device == devices[2] || device == devices[4] -> InternetHostAvailability.Accepting
                else -> InternetHostAvailability.NotAccepting
            }
            observation(route, status, clock)
        }
        val first = check(0)!!
        assertEquals(4, first.checked)
        assertEquals(6, first.total)
        assertEquals(devices[0], first.accepting?.device)
        assertEquals(listOf("device-1", "device-2", "device-3", "device-4", "device-1"), trace)
        val next = check(first.checked)!!
        assertEquals(6, next.checked)
        assertEquals(devices[4], next.accepting?.device)
        assertEquals(listOf("device-5", "device-6"), trace.takeLast(2))
    }

    @Test fun dropsExpiredAndReplacedReportsAndDoesNotReadAfterHide() {
        var clock = 0L
        var visible = true
        val trace = mutableListOf<InternetDevice>()
        fun check(read: (InternetDevice) -> InternetHostObservation?) = checkInternetDeviceSweepWave(choices, scope, 0,
            { clock }, { whenReady, _ -> clock = whenReady }, { visible }, { true }, read)
        val expired = check { device ->
            val route = scope.routes.single { it.device == device }
            observation(route, InternetHostAvailability.Accepting, clock, clock + 1).also { clock += 2 }
        }
        assertEquals(4, expired?.checked)
        assertNull(expired?.accepting)
        assertNull(check { device ->
            trace.add(device)
            observation(scope.routes.first(), InternetHostAvailability.Accepting, clock).copy(connectionGeneration = "9")
        })
        assertEquals(listOf(devices[0]), trace)
        trace.clear()
        assertNull(check { device ->
            trace.add(device)
            visible = false
            observation(scope.routes.first(), InternetHostAvailability.Accepting, clock)
        })
        assertEquals(listOf(devices[0]), trace)
    }

    @Test fun slowReadDrainsAndCannotStartSecondStatusQuery() {
        var clock = 0L
        val trace = mutableListOf<InternetDevice>()
        val result = checkInternetDeviceSweepWave(choices, scope, 0, { clock }, { _, _ -> error("No retry wait expected") },
            { true }, { true }) { device ->
            trace.add(device)
            val started = clock
            clock += 1_600
            observation(scope.routes.first(), InternetHostAvailability.Unknown, started)
        }
        assertEquals(1, result?.checked)
        assertEquals(listOf(devices[0]), trace)
    }
}
