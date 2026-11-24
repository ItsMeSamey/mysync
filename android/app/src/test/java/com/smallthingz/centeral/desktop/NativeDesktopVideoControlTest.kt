package com.smallthingz.centeral.desktop

import android.graphics.SurfaceTexture
import android.os.Looper
import android.view.KeyEvent
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
@GraphicsMode(GraphicsMode.Mode.LEGACY)
@LooperMode(LooperMode.Mode.PAUSED)
class NativeDesktopVideoControlTest {
    @Test
    fun initialSurfacePauseRemainsPendingUntilNativeControllerAttaches() {
        val fixture = Fixture()
        try {
            fixture.transport.controllerAttached.set(false)
            fixture.startWithoutVideo()
            assertTrue("Initial Surface pause did not reach the unattached controller",
                fixture.transport.initialPauseAttempt.await(3, TimeUnit.SECONDS))
            fixture.transport.awaitNextPoll()
            assertNull(fixture.controller.state.value.error)
            assertEquals(0, fixture.transport.stopCalls.get())
            assertTrue(fixture.transport.history().none { it.kind == "control" })

            fixture.transport.controllerAttached.set(true)
            val release = fixture.transport.awaitCall { it.kind == "control" && it.active == false }
            fixture.transport.awaitNextPoll()
            assertEquals(1, fixture.transport.history().count { it.kind == "control" })
            assertTrue(fixture.transport.history().none { it.order > release.order && it.active == true })
            assertNull(fixture.controller.state.value.error)
        } finally {
            fixture.transport.controllerAttached.set(true)
            fixture.finish()
        }
    }

    @Test
    fun outputSubmissionRequiresAnActualRenderOrExplicitCurrentPictureConfirmation() {
        val fixture = Fixture()
        try {
            val decoder = fixture.startWithFreshOutput()
            fixture.idleUi()
            fixture.controller.input.setFocused(true)
            assertFalse(fixture.controller.input.resume(fixture.owner))
            assertTrue(fixture.transport.history().none { it.kind == "control" && it.active == true })

            val epoch = requireNotNull(fixture.controller.state.value.controlConfirmationEpoch)
            assertTrue(fixture.controller.confirmCurrentPicture(fixture.owner, epoch))
            assertTrue(fixture.controller.input.resume(fixture.owner))
            fixture.transport.awaitCall { it.kind == "control" && it.active == true }
            fixture.awaitHostControl()
            assertTrue(fixture.controller.input.key(KeyEvent.KEYCODE_A, down = true))
            fixture.transport.awaitCall { it.keyCode == 30 && it.pressed }

            assertEquals(0L, decoder.renderedEvents.get())
            assertNull(fixture.controller.state.value.controlConfirmationEpoch)
        } finally {
            fixture.finish()
        }
    }

    @Test
    fun staleFrameReleasesBeforeUiCallbacksAndCannotDrainMoreOrdinaryInput() {
        val fixture = Fixture()
        try {
            val oldDecoder = fixture.startWithFreshOutput()
            val oldConfirmation = requireNotNull(fixture.controller.state.value.controlConfirmationEpoch)
            oldDecoder.emit(DesktopDecoderEvent.FirstFrame(oldDecoder.recoveryEpoch()))
            fixture.idleUi()
            fixture.controller.input.setFocused(true)
            assertTrue(fixture.controller.input.resume(fixture.owner))
            fixture.transport.awaitCall { it.kind == "control" && it.active == true }
            fixture.awaitHostControl()
            assertTrue(fixture.controller.input.key(KeyEvent.KEYCODE_A, down = true))
            val pressed = fixture.transport.awaitCall { it.keyCode == 30 && it.pressed }

            fixture.transport.setControlReady(false)
            runBlocking {
                withTimeout(3_000) { fixture.controller.state.first { !it.controlGranted } }
            }
            assertTrue(fixture.controller.input.key(KeyEvent.KEYCODE_B, down = true))
            fixture.transport.awaitNextPoll() // The worker retains B while the channel is not ready.
            assertTrue(fixture.transport.history().none { it.keyCode == 48 && it.pressed })

            // Keep the main looper paused: worker admission must close before the
            // posted UI pause clears the old local keyboard state.
            fixture.transport.frames.add(framePacket(fixture.owner.streamGeneration, ageNanos = 80_000_001))
            val released = fixture.transport.awaitCall(after = pressed.order) {
                it.kind == "control" && it.active == false
            }
            assertFalse(fixture.controller.state.value.controlActive)

            fixture.transport.setControlReady(true)
            runBlocking {
                withTimeout(3_000) { fixture.controller.state.first { it.controlGranted } }
            }
            fixture.controller.input.key(KeyEvent.KEYCODE_C, down = true)
            fixture.transport.awaitNextPoll()
            assertTrue(fixture.transport.history().none {
                it.order > released.order && (it.kind == "input" || it.active == true)
            })

            val replacement = fixture.nextDecoder()
            assertNotSame(oldDecoder, replacement)
            oldDecoder.emit(DesktopDecoderEvent.FirstOutputSubmitted(oldDecoder.recoveryEpoch()))
            oldDecoder.emit(DesktopDecoderEvent.FirstFrame(oldDecoder.recoveryEpoch()))
            assertFalse(fixture.controller.confirmCurrentPicture(fixture.owner, oldConfirmation))
            assertNull(fixture.controller.state.value.controlConfirmationEpoch)
            fixture.idleUi()
            assertEquals("Control paused while the desktop video recovers", fixture.controller.state.value.controlStatus)
            fixture.transport.awaitNextPoll()
            fixture.idleUi()
            assertEquals("Control paused while the desktop video recovers", fixture.controller.state.value.controlStatus)
            fixture.controller.input.setFocused(true)
            assertFalse(fixture.controller.input.resume(fixture.owner))
            assertTrue(fixture.transport.history().none {
                it.order > released.order && (it.kind == "input" || it.active == true)
            })
        } finally {
            fixture.finish()
        }
    }

    @Test
    fun oldCallbackAndOldConfirmationCannotEnableANewerEpochOfTheSameDecoder() {
        val fixture = Fixture()
        try {
            val decoder = fixture.startWithFreshOutput()
            val oldCodecEpoch = decoder.recoveryEpoch()
            val oldConfirmation = requireNotNull(fixture.controller.state.value.controlConfirmationEpoch)
            val currentCodecEpoch = decoder.advanceRecovery()
            decoder.emit(DesktopDecoderEvent.Ready("fake-codec", false, currentCodecEpoch))
            decoder.emit(DesktopDecoderEvent.FirstOutputSubmitted(currentCodecEpoch))
            val currentConfirmation = requireNotNull(fixture.controller.state.value.controlConfirmationEpoch)
            assertNotEquals(oldConfirmation, currentConfirmation)

            decoder.emit(DesktopDecoderEvent.FirstFrame(oldCodecEpoch))
            fixture.idleUi()
            fixture.controller.input.setFocused(true)
            assertFalse(fixture.controller.input.resume(fixture.owner))
            assertFalse(fixture.controller.confirmCurrentPicture(fixture.owner, oldConfirmation))
            assertEquals(currentConfirmation, fixture.controller.state.value.controlConfirmationEpoch)

            assertTrue(fixture.controller.confirmCurrentPicture(fixture.owner, currentConfirmation))
            assertTrue(fixture.controller.input.resume(fixture.owner))
            fixture.transport.awaitCall { it.kind == "control" && it.active == true }
        } finally {
            fixture.finish()
        }
    }

    @Test
    fun delayedHostAcknowledgmentKeepsControlPendingAndHostPauseReleasesImmediately() {
        val fixture = Fixture()
        fixture.transport.autoAcknowledgeControl.set(false)
        try {
            val decoder = fixture.startWithFreshOutput()
            decoder.emit(DesktopDecoderEvent.FirstFrame(decoder.recoveryEpoch()))
            fixture.idleUi()
            fixture.controller.input.setFocused(true)
            assertTrue(fixture.controller.input.resume(fixture.owner))
            val requested = fixture.transport.awaitCall { it.kind == "control" && it.active == true }
            assertFalse(fixture.controller.state.value.controlActive)
            assertTrue(fixture.controller.state.value.controlPending)

            assertFalse(fixture.controller.input.key(KeyEvent.KEYCODE_A, down = true))
            fixture.transport.awaitNextPoll()
            assertTrue("No key may reach native input before host acknowledgment",
                fixture.transport.history().none { it.kind == "input" && it.order > requested.order })

            fixture.transport.setControlActive(true)
            fixture.awaitHostControl()
            assertFalse(fixture.controller.state.value.controlPending)
            assertTrue(fixture.controller.input.key(KeyEvent.KEYCODE_A, down = true, repeatCount = 1))
            assertTrue(fixture.controller.input.key(KeyEvent.KEYCODE_A, down = false))
            fixture.transport.awaitNextPoll()
            assertTrue("Rejected pre-ACK input must not create a held key or an unmatched repeat/release",
                fixture.transport.history().none { it.keyCode == 30 })
            assertTrue(fixture.controller.input.key(KeyEvent.KEYCODE_A, down = true))
            fixture.transport.awaitCall { it.keyCode == 30 && it.pressed }
            assertTrue(fixture.controller.input.key(KeyEvent.KEYCODE_A, down = false))
            fixture.transport.awaitCall { it.keyCode == 30 && !it.pressed }
            assertTrue(fixture.controller.input.key(KeyEvent.KEYCODE_B, down = true))
            val pressed = fixture.transport.awaitCall { it.keyCode == 48 && it.pressed }

            // Keep the main looper paused. Native admission must close when the
            // host pauses even before the posted local input-state cleanup runs.
            fixture.transport.setControlActive(false)
            runBlocking {
                withTimeout(3_000) {
                    fixture.controller.state.first { !it.controlActive && !it.controlPending }
                }
            }
            val released = fixture.transport.awaitCall(after = pressed.order) {
                it.kind == "control" && it.active == false
            }
            fixture.controller.input.key(KeyEvent.KEYCODE_C, down = true)
            fixture.transport.awaitNextPoll()
            assertTrue(fixture.transport.history().none {
                it.order > released.order && (it.kind == "input" || it.active == true)
            })
            fixture.idleUi()
            assertFalse(fixture.controller.state.value.controlActive)
            assertFalse(fixture.controller.state.value.controlPending)
        } finally {
            fixture.finish()
        }
    }

    @Test
    fun rapidPauseResumeRejectsCachedAcknowledgmentUntilTheNewResumeIsConfirmed() {
        val fixture = Fixture()
        var heldStatus: HeldStatus? = null
        try {
            val decoder = fixture.startWithFreshOutput()
            decoder.emit(DesktopDecoderEvent.FirstFrame(decoder.recoveryEpoch()))
            fixture.idleUi()
            fixture.controller.input.setFocused(true)
            assertTrue(fixture.controller.input.resume(fixture.owner))
            val firstResume = fixture.transport.awaitCall { it.kind == "control" && it.active == true }
            fixture.awaitHostControl()

            // This status read began with the old request's active=true snapshot.
            // Hold it across Pause/Resume so it cannot stand in for the new ACK.
            fixture.transport.autoAcknowledgeControl.set(false)
            heldStatus = fixture.transport.holdNextStatus()
            assertTrue("The worker never entered the owned status gate",
                heldStatus.entered.await(3, TimeUnit.SECONDS))
            fixture.controller.input.pause("Fixture pause")
            assertTrue(fixture.controller.input.resume(fixture.owner))
            assertFalse(fixture.controller.state.value.controlActive)
            assertTrue(fixture.controller.state.value.controlPending)
            assertFalse(fixture.controller.input.key(KeyEvent.KEYCODE_A, down = true))

            heldStatus.release.countDown()
            val secondResume = fixture.transport.awaitCall(after = firstResume.order) {
                it.kind == "control" && it.active == true
            }
            fixture.transport.awaitNextPoll()
            fixture.idleUi()
            assertFalse(fixture.controller.state.value.controlActive)
            assertTrue(fixture.controller.state.value.controlPending)
            assertFalse(fixture.controller.input.isActive())
            assertTrue(fixture.transport.history().none {
                // The first active interval can legitimately send heartbeats.
                // The rejected key must never reach either control request.
                it.keyCode != null && it.order > firstResume.order
            })

            fixture.transport.setControlActive(true)
            fixture.awaitHostControl()
            assertTrue(fixture.controller.input.key(KeyEvent.KEYCODE_B, down = true))
            fixture.transport.awaitCall(after = secondResume.order) { it.keyCode == 48 && it.pressed }
        } finally {
            heldStatus?.release?.countDown()
            fixture.finish()
        }
    }

    @Test
    fun decoderJoinRetryPreservesConsumedNativeReleaseFailureWithoutStoppingNativeTwice() {
        val fixture = Fixture()
        var decoder: FakeDecoder? = null
        fixture.transport.stopResult.set(JSONObject().put("joined", true)
            .put("error", "A held input release failed")
            .put("input_release", JSONObject().put("unreleased_keys", 1)
                .put("unreleased_buttons", 2).put("unreleased_transient", 3)).toString())
        try {
            decoder = fixture.startWithFreshOutput()
            decoder.allowJoin.set(false)
            fixture.transport.failSession()
            runBlocking {
                withTimeout(3_000) {
                    fixture.controller.state.first { it.error?.contains(TERMINAL_FAILURE) == true }
                }
            }
            val pending = runBlocking { fixture.controller.awaitStopped(3_000) }
            assertTrue(pending.nativeJoined)
            assertFalse(pending.decoderJoined)
            assertTrue(pending.workerJoined)
            val firstWarning = requireNotNull(pending.failure)
            assertTrue(firstWarning.contains("1 keys"))
            assertTrue(firstWarning.contains("2 buttons"))
            assertTrue(firstWarning.contains("3 text events"))
            assertTrue(firstWarning.contains(TERMINAL_FAILURE))
            assertEquals(1, fixture.transport.stopCalls.get())
            assertEquals(1, fixture.transport.acknowledgeCalls.get())

            decoder.allowJoin.set(true)
            val closed = runBlocking { fixture.controller.awaitStopped(3_000) }
            assertTrue(closed.nativeJoined)
            assertTrue(closed.decoderJoined)
            assertTrue(closed.workerJoined)
            val finalWarning = requireNotNull(closed.failure)
            assertTrue(finalWarning.contains("1 keys"))
            assertTrue(finalWarning.contains("2 buttons"))
            assertTrue(finalWarning.contains("3 text events"))
            assertTrue(finalWarning.contains(TERMINAL_FAILURE))
            assertEquals(closed.failure, fixture.controller.state.value.error)
            assertEquals(1, fixture.transport.stopCalls.get())
            assertEquals(1, fixture.transport.acknowledgeCalls.get())
        } finally {
            decoder?.allowJoin?.set(true)
            fixture.finish(requireClean = false)
        }
    }

    private class Fixture {
        val owner = DesktopStreamOwner("ab".repeat(32), 7, "video-attempt", 12)
        private val texture = SurfaceTexture(0)
        private val surface = Surface(texture)
        val transport = FakeTransport()
        private val decoders = ArrayBlockingQueue<FakeDecoder>(4)
        val controller = NativeDesktopViewerController(
            owner = owner,
            remoteName = "Owned video fixture",
            request = DesktopViewerRequest("cd".repeat(32)),
            openSession = { expected, _ ->
                check(expected == owner)
                JSONObject().put("handle", HANDLE).put("owner", ownerJson()).toString()
            },
            transport = transport,
            decoderFactory = DesktopDecoderFactory { expected, _, _, callback ->
                FakeDecoder(expected, callback).also { check(decoders.offer(it)) }
            },
        )

        init {
            transport.statusValue.set(JSONObject()
                .put("owner", ownerJson())
                .put("state", "connected")
                .put("error", JSONObject.NULL)
                .put("requested_route", "direct")
                .put("active_route", "direct")
                .put("control_permitted", true)
                .put("control_ready", true)
                .put("control_active", false)
                .put("committed_text", true)
                .put("key_repeat", true)
                .put("video", JSONObject().put("width", 640).put("height", 480).put("fps", 30)
                    .put("sps_annex_b", JSONArray(listOf(0, 0, 0, 1, 0x67, 0x42, 0, 0x1f)))
                    .put("pps_annex_b", JSONArray(listOf(0, 0, 0, 1, 0x68, 1, 2))))
                .toString())
        }

        private fun ownerJson() = JSONObject()
            .put("account_id", owner.accountId)
            .put("account_generation", owner.accountGeneration)
            .put("stream_id", owner.streamId)
            .put("stream_generation", owner.streamGeneration)
            .put("provider_generation", "owned-provider:non-numeric")

        fun startWithoutVideo() {
            val negotiating = JSONObject(transport.statusValue.get())
                .put("state", "negotiating").put("active_route", JSONObject.NULL)
                .put("control_permitted", false).put("control_ready", false)
                .put("video", JSONObject.NULL)
            transport.statusValue.set(negotiating.toString())
            assertTrue(surface.isValid)
            controller.updateContext(owner, visible = true, controlGranted = true)
            controller.attachSurface(owner, surface) // Production sequence queues ReleaseAll.
            controller.start(owner) // Start returns while fake native attach remains pending.
        }

        fun startWithFreshOutput(): FakeDecoder {
            check(Looper.myLooper() === Looper.getMainLooper())
            assertTrue(surface.isValid)
            controller.updateContext(owner, visible = true, controlGranted = true)
            controller.attachSurface(owner, surface)
            controller.start(owner)
            val decoder = nextDecoder()
            transport.awaitNextPoll() // The factory result has been assigned to the controller.
            decoder.emit(DesktopDecoderEvent.Ready("fake-codec", false, decoder.recoveryEpoch()))
            idleUi()
            transport.frames.add(framePacket(owner.streamGeneration))
            assertTrue("A fresh picture never reached the injected decoder", decoder.submitted.await(3, TimeUnit.SECONDS))
            transport.awaitNextPoll() // Submit has returned and cleared the media-gap flag.
            decoder.emit(DesktopDecoderEvent.FirstOutputSubmitted(decoder.recoveryEpoch()))
            assertNotNull(controller.state.value.controlConfirmationEpoch)
            return decoder
        }

        fun nextDecoder(): FakeDecoder = requireNotNull(decoders.poll(3, TimeUnit.SECONDS)) {
            "The expected owned decoder was not created"
        }

        fun idleUi() = shadowOf(Looper.getMainLooper()).idle()

        fun awaitHostControl() {
            runBlocking {
                withTimeout(3_000) { controller.state.first { it.controlActive && !it.controlPending } }
            }
            // UI intent can observe a cached ACK before its facade callback is
            // posted. A subsequent status sample must retry that callback; await
            // that real sample and its completed worker iteration before idling.
            val nextStatus = transport.holdNextStatus()
            nextStatus.release.countDown()
            assertTrue("The worker never rechecked the current host acknowledgment",
                nextStatus.entered.await(3, TimeUnit.SECONDS))
            transport.awaitNextPoll()
            idleUi()
            assertTrue("The input facade did not consume the current host acknowledgment", controller.input.isActive())
        }

        fun finish(requireClean: Boolean = true) {
            controller.stop(owner)
            try {
                val result = runBlocking { controller.awaitStopped(3_000) }
                assertTrue("Native work remains owned: $result", result.nativeJoined)
                assertTrue("Decoder work remains owned: $result", result.decoderJoined)
                assertTrue("Controller worker remains owned: $result", result.workerJoined)
                if (requireClean) assertNull(result.failure)
                idleUi()
            } finally {
                surface.release()
                texture.release()
            }
        }
    }

    private class FakeDecoder(
        private val owner: DesktopStreamOwner,
        private val callback: (DesktopStreamOwner, DesktopDecoderEvent) -> Unit,
    ) : DesktopDecoderHandle {
        private var epoch = 0L
        private var stopped = false
        val submitted = CountDownLatch(1)
        val renderedEvents = AtomicLong()
        val allowJoin = AtomicBoolean(true)

        @Synchronized
        override fun submit(owner: DesktopStreamOwner, bytes: ByteArray, ptsUs: Long, contiguous: Boolean): FrameAdmission {
            if (stopped) return FrameAdmission.Closed
            if (owner != this.owner) return FrameAdmission.WrongOwner
            submitted.countDown()
            return FrameAdmission.Accepted
        }

        @Synchronized
        override fun recoveryEpoch(): Long = epoch

        @Synchronized
        override fun <T> withCurrentEpoch(expectedEpoch: Long, action: () -> T): T? =
            if (!stopped && expectedEpoch == epoch) action() else null

        @Synchronized
        fun advanceRecovery(): Long = ++epoch

        fun emit(event: DesktopDecoderEvent) {
            if (event is DesktopDecoderEvent.FirstFrame) renderedEvents.incrementAndGet()
            callback(owner, event)
        }

        override fun snapshot() = DesktopDecoderStats()
        @Synchronized override fun stop() { stopped = true }
        @Synchronized override fun awaitStopped(timeoutMillis: Long): Boolean = stopped && allowJoin.get()
        override fun shutdownError(): String? = null
    }

    private data class NativeCall(
        val order: Long,
        val kind: String,
        val active: Boolean? = null,
        val keyCode: Int? = null,
        val pressed: Boolean = false,
    )

    private class HeldStatus {
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
    }

    private class FakeTransport : DesktopNativeTransport {
        val statusValue = AtomicReference<String>()
        val frames = ArrayBlockingQueue<ByteArray>(4)
        val stopResult = AtomicReference(JSONObject().put("joined", true).put("error", JSONObject.NULL).toString())
        val stopCalls = AtomicInteger()
        val acknowledgeCalls = AtomicInteger()
        val autoAcknowledgeControl = AtomicBoolean(true)
        val controllerAttached = AtomicBoolean(true)
        val initialPauseAttempt = CountDownLatch(1)
        private val calls = ArrayBlockingQueue<NativeCall>(128)
        private val recorded = mutableListOf<NativeCall>()
        private val order = AtomicLong()
        private val pollGate = AtomicReference<CountDownLatch?>(null)
        private val statusGate = AtomicReference<HeldStatus?>(null)

        override fun status(handle: String): String {
            val snapshot = statusValue.get()
            statusGate.getAndSet(null)?.let { gate ->
                gate.entered.countDown()
                check(gate.release.await(5, TimeUnit.SECONDS)) { "The test did not release its owned status gate" }
            }
            return snapshot
        }
        override fun pollFrame(handle: String): ByteArray? {
            pollGate.get()?.let { gate ->
                gate.countDown()
                if (gate.count == 0L) pollGate.compareAndSet(gate, null)
            }
            return frames.poll()
        }
        override fun requestKeyframe(handle: String): String = accepted()
        override fun input(handle: String, payload: String): String {
            val value = JSONObject(payload)
            record(NativeCall(order.incrementAndGet(), "input",
                keyCode = value.optInt("code", -1).takeIf { it >= 0 },
                pressed = value.optString("state") == "pressed"))
            return accepted()
        }
        override fun control(handle: String, active: Boolean): String {
            if (!controllerAttached.get()) {
                if (!active) initialPauseAttempt.countDown()
                // Matches native control_entry's proven pre-attach non-admission.
                return JSONObject().put("queued", false).put("error", JSONObject.NULL).toString()
            }
            if (!active || autoAcknowledgeControl.get()) setControlActive(active)
            record(NativeCall(order.incrementAndGet(), "control", active))
            return accepted()
        }
        override fun stop(handle: String): String {
            check(handle == HANDLE)
            stopCalls.incrementAndGet()
            return stopResult.get()
        }
        override fun acknowledgeStop(handle: String): String {
            check(handle == HANDLE)
            acknowledgeCalls.incrementAndGet()
            return JSONObject().put("acknowledged", true).put("error", JSONObject.NULL).toString()
        }

        private fun record(call: NativeCall) {
            synchronized(recorded) {
                check(recorded.size < 256)
                recorded.add(call)
            }
            check(calls.offer(call))
        }

        fun history(): List<NativeCall> = synchronized(recorded) { recorded.toList() }

        fun setControlReady(ready: Boolean) {
            statusValue.updateAndGet { JSONObject(it).put("control_ready", ready).toString() }
        }

        fun setControlActive(active: Boolean) {
            statusValue.updateAndGet { JSONObject(it).put("control_active", active).toString() }
        }

        fun failSession() {
            statusValue.updateAndGet {
                JSONObject(it).put("state", "failed").put("error", "Owned fixture transport stopped").toString()
            }
        }

        fun holdNextStatus(): HeldStatus = HeldStatus().also { check(statusGate.compareAndSet(null, it)) }

        fun awaitCall(after: Long = 0, predicate: (NativeCall) -> Boolean): NativeCall {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
            while (true) {
                val remaining = deadline - System.nanoTime()
                check(remaining > 0) { "The expected native call was not dispatched" }
                val call = requireNotNull(calls.poll(remaining, TimeUnit.NANOSECONDS)) {
                    "The expected native call was not dispatched"
                }
                if (call.order > after && predicate(call)) return call
            }
        }

        fun awaitNextPoll() {
            // Three polls can occur in one iteration. Four crosses an input-drain
            // boundary after the caller has queued work, without timing sleeps.
            val gate = CountDownLatch(4)
            check(pollGate.compareAndSet(null, gate))
            assertTrue("The owned viewer worker stopped polling", gate.await(3, TimeUnit.SECONDS))
            pollGate.compareAndSet(gate, null)
        }

        private fun accepted() = JSONObject().put("queued", true).put("error", JSONObject.NULL).toString()
    }

    companion object {
        private const val HANDLE = "owned-video-handle"
        private const val TERMINAL_FAILURE = "The remote desktop session stopped. Reconnect to try again."

        private fun framePacket(generation: Long, ageNanos: Long = 0): ByteArray {
            val accessUnit = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
            return ByteBuffer.allocate(40 + accessUnit.size).order(ByteOrder.LITTLE_ENDIAN).apply {
                put(byteArrayOf('C'.code.toByte(), 'D'.code.toByte(), 'V'.code.toByte(), 'F'.code.toByte()))
                putShort(1)
                putShort(1)
                putLong(generation)
                putLong(90_000)
                putLong(ageNanos)
                putInt(accessUnit.size)
                putInt(0)
                put(accessUnit)
            }.array()
        }
    }
}
