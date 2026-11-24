package com.smallthingz.centeral.desktop

import android.os.Looper
import java.util.concurrent.CountDownLatch
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
@LooperMode(LooperMode.Mode.PAUSED)
class NativeDesktopViewerControllerTest {
    @Test
    fun opaqueProviderGenerationStartsAndWaitsForVideoWithoutLoadingNativeCodec() {
        val fixture = Fixture()
        try {
            fixture.start()
            fixture.transport.framePollEntered.await("The viewer never reached frame polling")

            assertEquals(DesktopViewerPhase.WaitingForFrame, fixture.controller.state.value.phase)
            assertNull(fixture.controller.state.value.error)
            assertEquals(0, fixture.decoderCreations.get())
            assertEquals(1, fixture.starts.get())
            val request = JSONObject(requireNotNull(fixture.request.get()))
            assertEquals(REMOTE_ACCOUNT, request.getString("remote_account"))
            assertEquals(fixture.owner.streamId, request.getString("attempt_id"))
            assertEquals("direct", request.getString("route"))

            val closed = fixture.close()
            assertAllJoined(closed)
            assertNull(closed.failure)
            assertEquals(DesktopViewerPhase.Stopped, fixture.controller.state.value.phase)
            assertEquals(1, fixture.transport.stopCalls.get())
            assertEquals(listOf("stop", "acknowledge"), fixture.transport.stopEvents.toList())
        } finally {
            fixture.finish()
        }
    }

    @Test
    fun remoteRejectionBeforeAnyFrameClosesInsteadOfRemainingConnecting() {
        val fixture = Fixture()
        fixture.transport.statusValue.set(
            fixture.status(state = "negotiating", error = "The host declined this request"),
        )
        try {
            fixture.start()
            fixture.transport.stopEntered.await("A remote rejection did not initiate shutdown")
            val closed = fixture.close()

            assertAllJoined(closed)
            assertNotNull(closed.failure)
            assertEquals(DesktopViewerPhase.Failed, fixture.controller.state.value.phase)
            assertNotNull(fixture.controller.state.value.error)
            assertEquals(0, fixture.transport.framePollCalls.get())
            assertEquals(0, fixture.decoderCreations.get())
            assertEquals(1, fixture.transport.stopCalls.get())
        } finally {
            fixture.finish()
        }
    }

    @Test
    fun joinedNativeCleanupErrorRemainsVisibleWithoutReopeningOrRepeatingShutdown() {
        val fixture = Fixture()
        fixture.transport.stopResult.set(
            JSONObject().put("joined", true).put("error", "A held input release failed")
                .put("input_release", JSONObject().put("unreleased_keys", 1)
                    .put("unreleased_buttons", 2).put("unreleased_transient", 3)).toString(),
        )
        try {
            fixture.start()
            fixture.transport.framePollEntered.await("The viewer never started")
            val closed = fixture.close()

            assertAllJoined(closed)
            assertNotNull(closed.failure)
            assertEquals(DesktopViewerPhase.Failed, fixture.controller.state.value.phase)
            assertEquals(closed.failure, fixture.controller.state.value.error)
            assertEquals(1, fixture.transport.stopCalls.get())
            assertEquals(listOf("stop", "acknowledge"), fixture.transport.stopEvents.toList())
            val warning = requireNotNull(closed.failure)
            assertTrue(warning.contains("1 keys"))
            assertTrue(warning.contains("2 buttons"))
            assertTrue(warning.contains("3 text events"))

            // Joined resources are not reopened merely to report the retained failure.
            val repeated = fixture.close()
            assertAllJoined(repeated)
            assertEquals(closed.failure, repeated.failure)
            assertEquals(1, fixture.starts.get())
            assertEquals(1, fixture.transport.stopCalls.get())
            assertEquals(1, fixture.transport.acknowledgeCalls.get())
        } finally {
            fixture.finish()
        }
    }

    @Test
    fun acknowledgmentFailureKeepsJoinedResultAndDoesNotRetainAPhantomNativeHandle() {
        for (throws in listOf(false, true)) {
            val fixture = Fixture()
            fixture.transport.acknowledgeResult.set(
                JSONObject().put("acknowledged", false).put("error", "Receipt acknowledgment failed").toString(),
            )
            if (throws) fixture.transport.acknowledgeFailure.set(IllegalStateException("Receipt reply unavailable"))
            try {
                fixture.start()
                fixture.transport.framePollEntered.await("The viewer never started")
                val closed = fixture.close()

                assertAllJoined(closed)
                assertNotNull("A failed acknowledgment needs a visible warning", closed.failure)
                assertEquals(DesktopViewerPhase.Failed, fixture.controller.state.value.phase)
                assertEquals(closed.failure, fixture.controller.state.value.error)
                assertEquals(listOf("stop", "acknowledge"), fixture.transport.stopEvents.toList())

                val repeated = fixture.close()
                assertAllJoined(repeated)
                assertEquals(closed.failure, repeated.failure)
                assertEquals(1, fixture.starts.get())
                assertEquals(1, fixture.transport.stopCalls.get())
                assertEquals(1, fixture.transport.acknowledgeCalls.get())
            } finally {
                fixture.finish()
            }
        }
    }

    @Test
    fun timedOutStopRetainsWorkerOwnershipUntilActualThreadJoin() {
        val releaseStop = CountDownLatch(1)
        val fixture = Fixture(releaseStop)
        try {
            fixture.start()
            fixture.transport.framePollEntered.await("The viewer never started")
            fixture.controller.stop(fixture.owner)
            fixture.transport.stopEntered.await("The owned worker did not enter native shutdown")

            val pending = runBlocking { fixture.controller.awaitStopped(timeoutMillis = 25) }
            assertFalse("A blocked worker cannot be reported joined", pending.workerJoined)
            assertFalse("The blocked native shutdown has not returned", pending.nativeJoined)
            assertNotNull(pending.failure)
            assertEquals(1, fixture.transport.stopCalls.get())
            assertEquals("A completion receipt cannot be acknowledged while stop is blocked", 0,
                fixture.transport.acknowledgeCalls.get())

            releaseStop.countDown()
            val closed = fixture.close()
            assertAllJoined(closed)
            assertNull(closed.failure)
            assertEquals(1, fixture.transport.stopCalls.get())
            assertEquals(1, fixture.transport.acknowledgeCalls.get())
            assertEquals(listOf("stop", "acknowledge"), fixture.transport.stopEvents.toList())
            assertEquals(DesktopViewerPhase.Stopped, fixture.controller.state.value.phase)
        } finally {
            releaseStop.countDown()
            fixture.finish()
        }
    }

    @Test
    fun requestedRelayIsNotActiveUntilNativeStatusConfirmsRelay() {
        val fixture = Fixture(route = DesktopRoute.ProviderRelay)
        fixture.transport.statusValue.set(fixture.status(state = "negotiating", activeRoute = null))
        try {
            assertEquals(DesktopRoute.ProviderRelay, fixture.controller.state.value.requestedRoute)
            assertNull(fixture.controller.state.value.activeRoute)
            fixture.start()
            fixture.transport.framePollEntered.await("The viewer never processed the pending relay status")

            assertEquals(DesktopViewerPhase.Connecting, fixture.controller.state.value.phase)
            assertNull("Requesting relay does not establish it", fixture.controller.state.value.activeRoute)
            assertEquals("provider_relay", JSONObject(requireNotNull(fixture.request.get())).getString("route"))

            fixture.transport.statusValue.set(fixture.status(activeRoute = DesktopRoute.ProviderRelay))
            val established = runBlocking {
                withTimeout(JOIN_TIMEOUT_MILLIS) {
                    fixture.controller.state.first { it.activeRoute == DesktopRoute.ProviderRelay }
                }
            }
            assertEquals(DesktopRoute.ProviderRelay, established.requestedRoute)
            assertEquals(DesktopViewerPhase.WaitingForFrame, established.phase)
            assertNull(established.error)
            assertEquals(0, fixture.transport.stopCalls.get())

            val closed = fixture.close()
            assertAllJoined(closed)
            assertNull(closed.failure)
            assertNull(fixture.controller.state.value.activeRoute)
        } finally {
            fixture.finish()
        }
    }

    @Test
    fun unexpectedActualRouteClosesWithoutSilentlyFallingBack() {
        val fixture = Fixture(route = DesktopRoute.ProviderRelay)
        try {
            fixture.start()
            runBlocking {
                withTimeout(JOIN_TIMEOUT_MILLIS) {
                    fixture.controller.state.first { it.activeRoute == DesktopRoute.ProviderRelay }
                }
            }
            fixture.transport.statusValue.set(fixture.status(activeRoute = DesktopRoute.Direct))
            fixture.transport.stopEntered.await("An unexpected direct route did not close the relay request")
            val closed = fixture.close()

            assertAllJoined(closed)
            assertNotNull(closed.failure)
            assertEquals(DesktopViewerPhase.Failed, fixture.controller.state.value.phase)
            assertEquals(DesktopRoute.ProviderRelay, fixture.controller.state.value.requestedRoute)
            assertNull(fixture.controller.state.value.activeRoute)
            assertEquals(1, fixture.starts.get())
            assertEquals(1, fixture.transport.stopCalls.get())
        } finally {
            fixture.finish()
        }
    }

    private class Fixture(
        stopRelease: CountDownLatch? = null,
        private val route: DesktopRoute = DesktopRoute.Direct,
    ) {
        val owner = DesktopStreamOwner(LOCAL_ACCOUNT, 7, "attempt-local-4", 12)
        val starts = AtomicInteger()
        val decoderCreations = AtomicInteger()
        val request = AtomicReference<String?>(null)
        val transport = FakeTransport(stopRelease)
        val controller = NativeDesktopViewerController(
            owner = owner,
            remoteName = "Owned test desktop",
            request = DesktopViewerRequest(REMOTE_ACCOUNT, route = route),
            openSession = { actualOwner, payload ->
                check(actualOwner == owner)
                starts.incrementAndGet()
                request.set(payload)
                JSONObject().put("handle", HANDLE).put("owner", ownerJson()).toString()
            },
            transport = transport,
            decoderFactory = DesktopDecoderFactory { _, _, _, _ ->
                decoderCreations.incrementAndGet()
                error("These lifecycle tests must not create a codec")
            },
        )

        init {
            transport.statusValue.set(status())
        }

        fun start() {
            check(Looper.myLooper() === Looper.getMainLooper())
            controller.updateContext(owner, visible = true, controlGranted = false)
            controller.start(owner)
        }

        fun ownerJson(): JSONObject = JSONObject()
            .put("account_id", owner.accountId)
            .put("account_generation", owner.accountGeneration)
            .put("stream_id", owner.streamId)
            .put("stream_generation", owner.streamGeneration)
            .put("provider_generation", PROVIDER_GENERATION)

        fun status(
            state: String = "connected",
            error: String? = null,
            activeRoute: DesktopRoute? = route,
        ): String = JSONObject()
            .put("owner", ownerJson())
            .put("state", state)
            .put("error", error ?: JSONObject.NULL)
            .put("requested_route", route.wireValue)
            .put("active_route", activeRoute?.wireValue ?: JSONObject.NULL)
            .put("control_permitted", false)
            .put("control_ready", false)
            .put("control_active", false)
            .put("committed_text", false)
            .put("key_repeat", false)
            .put("video", JSONObject.NULL)
            .toString()

        fun close(): DesktopViewerCloseResult =
            runBlocking { controller.awaitStopped(timeoutMillis = JOIN_TIMEOUT_MILLIS) }

        fun finish() {
            transport.stopRelease?.countDown()
            controller.stop(owner)
            val result = close()
            assertAllJoined(result)
            // Flush only this test's remaining UI cleanup after all owned work joined.
            shadowOf(Looper.getMainLooper()).idle()
        }
    }

    private class FakeTransport(val stopRelease: CountDownLatch?) : DesktopNativeTransport {
        val statusValue = AtomicReference<String>()
        val stopResult = AtomicReference(
            JSONObject().put("joined", true).put("error", JSONObject.NULL).toString(),
        )
        val acknowledgeResult = AtomicReference(
            JSONObject().put("acknowledged", true).put("error", JSONObject.NULL).toString(),
        )
        val acknowledgeFailure = AtomicReference<RuntimeException?>(null)
        val stopEvents = CopyOnWriteArrayList<String>()
        val framePollEntered = CountDownLatch(1)
        val stopEntered = CountDownLatch(1)
        val framePollCalls = AtomicInteger()
        val stopCalls = AtomicInteger()
        val acknowledgeCalls = AtomicInteger()

        override fun status(handle: String): String {
            check(handle == HANDLE)
            return statusValue.get()
        }

        override fun pollFrame(handle: String): ByteArray? {
            check(handle == HANDLE)
            framePollCalls.incrementAndGet()
            framePollEntered.countDown()
            return null
        }

        override fun requestKeyframe(handle: String): String = accepted(handle)
        override fun input(handle: String, payload: String): String = accepted(handle)
        override fun control(handle: String, active: Boolean): String = accepted(handle)

        override fun stop(handle: String): String {
            check(handle == HANDLE)
            stopCalls.incrementAndGet()
            stopEvents.add("stop")
            stopEntered.countDown()
            check(stopRelease?.await(5, TimeUnit.SECONDS) != false) {
                "The test did not release its owned shutdown gate"
            }
            return stopResult.get()
        }

        override fun acknowledgeStop(handle: String): String {
            check(handle == HANDLE)
            check(stopCalls.get() > 0)
            acknowledgeCalls.incrementAndGet()
            stopEvents.add("acknowledge")
            acknowledgeFailure.get()?.let { throw it }
            return acknowledgeResult.get()
        }

        private fun accepted(handle: String): String {
            check(handle == HANDLE)
            return JSONObject().put("queued", true).put("error", JSONObject.NULL).toString()
        }
    }

    companion object {
        private val LOCAL_ACCOUNT = "ab".repeat(32)
        private val REMOTE_ACCOUNT = "cd".repeat(32)
        private const val HANDLE = "owned-desktop-handle"
        private const val PROVIDER_GENERATION = "provider-epoch:6f7a-not-a-number"
        private const val JOIN_TIMEOUT_MILLIS = 3_000L

        private fun CountDownLatch.await(message: String) {
            assertTrue(message, await(3, TimeUnit.SECONDS))
        }

        private fun assertAllJoined(result: DesktopViewerCloseResult) {
            assertTrue("Native work remains owned: $result", result.nativeJoined)
            assertTrue("Decoder work remains owned: $result", result.decoderJoined)
            assertTrue("Controller worker remains owned: $result", result.workerJoined)
        }
    }
}
