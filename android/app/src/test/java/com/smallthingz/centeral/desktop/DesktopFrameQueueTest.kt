package com.smallthingz.centeral.desktop

import org.junit.Assert.*
import org.junit.Test
import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

class DesktopFrameQueueTest {
    private val owner = DesktopStreamOwner("local-account", 1, "view-attempt", 2)
    private fun idr() = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)
    private fun delta() = byteArrayOf(0, 0, 1, 0x41, 4, 5)
    private fun queue() = DesktopFrameQueue(owner, 16, 32, 2, 100)

    @Test fun initialDeltaCannotBeDecodedWithoutAnIdr() {
        val queue = queue()
        assertTrue(queue.takeKeyframeRequest())
        assertFalse(queue.takeKeyframeRequest())
        assertEquals(FrameAdmission.Dropped, queue.offer(owner, delta(), 0, true, 0))
        assertNull(queue.poll(1))
        assertTrue(queue.snapshot().awaitingKeyframe)
    }

    @Test fun admittedPayloadIsFrozenAndNeverStoredInHandlerMessages() {
        val queue = queue()
        val bytes = idr()
        assertEquals(FrameAdmission.Accepted, queue.offer(owner, bytes, 0, true, 0))
        bytes.fill(9)
        assertArrayEquals(idr(), queue.poll(1)!!.bytes)
        assertEquals(0, queue.snapshot().queuedBytes)
    }

    @Test fun overflowDiscardsDependentFramesAndRequestsOneFreshKeyframe() {
        val queue = queue()
        queue.offer(owner, idr(), 0, true, 0)
        queue.offer(owner, delta(), 1, true, 1)
        assertEquals(FrameAdmission.Dropped, queue.offer(owner, delta(), 2, true, 2))
        assertEquals(0, queue.snapshot().queuedBytes)
        assertEquals(0, queue.snapshot().queuedFrames)
        assertTrue(queue.takeKeyframeRequest())
        assertFalse(queue.takeKeyframeRequest())
        assertEquals(FrameAdmission.Dropped, queue.offer(owner, delta(), 3, true, 3))
        assertFalse(queue.takeKeyframeRequest())
        assertEquals(FrameAdmission.Accepted, queue.offer(owner, idr(), 4, true, 4))
        val recovered = queue.poll(5)!!
        assertTrue(recovered.keyframe)
        assertEquals(1L, recovered.decoderEpoch)
    }

    @Test fun knownMediaGapInvalidatesReferencesEvenWithoutQueueOverflow() {
        val queue = queue()
        queue.offer(owner, idr(), 0, true, 0)
        queue.poll(1)
        assertEquals(FrameAdmission.Dropped, queue.offer(owner, delta(), 1, false, 2))
        assertTrue(queue.takeKeyframeRequest())
        assertTrue(queue.snapshot().awaitingKeyframe)
    }

    @Test fun freshIdrCanRecoverAtTheSameDiscontinuity() {
        val queue = queue()
        queue.offer(owner, idr(), 0, true, 0)
        queue.poll(1)
        assertEquals(FrameAdmission.Accepted, queue.offer(owner, idr(), 1, false, 2))
        assertEquals(1L, queue.poll(3)!!.decoderEpoch)
        assertFalse(queue.takeKeyframeRequest())
    }

    @Test fun expiredInputIsNotSubmittedAsFreshVideo() {
        val queue = queue()
        queue.offer(owner, idr(), 0, true, 0)
        assertNull(queue.poll(101))
        assertTrue(queue.takeKeyframeRequest())
        assertEquals(0, queue.snapshot().queuedBytes)
    }

    @Test fun oldDecoderCannotConsumeTheNewRecoveryIdr() {
        val queue = queue()
        queue.offer(owner, idr(), 0, true, 0)
        queue.poll(1, 0)
        queue.offer(owner, idr(), 1, false, 2)
        assertNull(queue.poll(3, 0))
        assertEquals(1, queue.snapshot().queuedFrames)
        val recovery = queue.poll(3, 1)!!
        assertTrue(recovery.keyframe)
        assertEquals(1L, recovery.presentationTimeUs)
    }

    @Test fun oldOwnerAndStoppedProducerCannotRefillTheQueue() {
        val queue = queue()
        assertEquals(FrameAdmission.WrongOwner, queue.offer(owner.copy(streamGeneration = 3), idr(), 0, true, 0))
        queue.offer(owner, idr(), 0, true, 0)
        queue.close()
        assertEquals(FrameAdmission.Closed, queue.offer(owner, idr(), 1, true, 1))
        assertNull(queue.poll(1))
        assertEquals(0, queue.snapshot().queuedFrames)
        assertFalse(queue.takeKeyframeRequest())
    }

    @Test fun expiredPictureInvalidatesOldControlAdmissionAndClosedQueueRejectsAllEpochs() {
        val queue = queue()
        queue.offer(owner, idr(), 0, true, 0)
        assertEquals("admitted", queue.withCurrentEpoch(0) { "admitted" })
        assertNull(queue.poll(101))
        var oldEpochInvoked = false
        assertNull(queue.withCurrentEpoch(0) { oldEpochInvoked = true })
        assertFalse(oldEpochInvoked)
        assertEquals(1L, queue.epoch())
        assertEquals("current", queue.withCurrentEpoch(1) { "current" })
        queue.close()
        assertNull(queue.withCurrentEpoch(1) { fail("Closed decoder admitted input") })
    }

    @Test fun keyframeRequestCarriesTheEpochThatLostItsReference() {
        val queue = queue()
        assertEquals(0L, queue.takeKeyframeRequestEpoch())
        assertNull(queue.takeKeyframeRequestEpoch())
        queue.offer(owner, idr(), 0, true, 0)
        queue.poll(1)
        queue.offer(owner, delta(), 1, false, 2)
        assertEquals(1L, queue.takeKeyframeRequestEpoch())
        assertNull(queue.takeKeyframeRequestEpoch())
        queue.close()
        assertNull(queue.takeKeyframeRequestEpoch())
    }

    @Test fun controlAdmissionAndConcurrentReferenceLossHaveOneOrder() {
        val queue = queue()
        queue.offer(owner, idr(), 0, true, 0)
        queue.poll(1)
        val inside = CountDownLatch(1)
        val release = CountDownLatch(1)
        val lossStarted = CountDownLatch(1)
        val lossDone = CountDownLatch(1)
        val failure = AtomicReference<Throwable?>(null)
        val order = Collections.synchronizedList(mutableListOf<String>())
        val admitted = Thread {
            try {
                queue.withCurrentEpoch(0) {
                    inside.countDown()
                    check(release.await(3, TimeUnit.SECONDS))
                    order.add("input")
                }
            } catch (error: Throwable) { failure.compareAndSet(null, error) }
        }
        val producer = Thread {
            try {
                check(inside.await(3, TimeUnit.SECONDS))
                lossStarted.countDown()
                queue.offer(owner, delta(), 1, false, 2)
                order.add("loss")
            } catch (error: Throwable) { failure.compareAndSet(null, error) }
            finally { lossDone.countDown() }
        }
        try {
            admitted.start()
            producer.start()
            assertTrue(inside.await(3, TimeUnit.SECONDS))
            assertTrue(lossStarted.await(3, TimeUnit.SECONDS))
            assertFalse(lossDone.await(25, TimeUnit.MILLISECONDS))
        } finally {
            release.countDown()
            admitted.join(3_000)
            producer.join(3_000)
        }
        assertFalse(admitted.isAlive)
        assertFalse(producer.isAlive)
        failure.get()?.let { throw it }
        assertEquals(listOf("input", "loss"), order)
        assertNull(queue.withCurrentEpoch(0) { fail("Old picture admitted input after loss") })
    }

    @Test fun outOfOrderPtsDoesNotRewindAHealthyDecoder() {
        val queue = queue()
        queue.offer(owner, idr(), 10, true, 0)
        queue.poll(1)
        assertEquals(FrameAdmission.Dropped, queue.offer(owner, delta(), 9, true, 2))
        assertEquals(FrameAdmission.Accepted, queue.offer(owner, delta(), 11, true, 3))
        assertFalse(queue.snapshot().awaitingKeyframe)
    }

    @Test fun oversizedOrNonAnnexBInputsAreRejectedBeforeCopy() {
        val queue = queue()
        assertEquals(FrameAdmission.Invalid, queue.offer(owner, ByteArray(17), 0, true, 0))
        assertEquals(FrameAdmission.Invalid, queue.offer(owner, byteArrayOf(0, 1, 2, 3), 1, true, 1))
        assertEquals(FrameAdmission.Invalid, queue.offer(owner, byteArrayOf(0, 0, 0, 1), 2, true, 2))
        assertEquals(0, queue.snapshot().queuedBytes)
    }

    @Test fun bothAnnexBStartCodeLengthsIdentifyNalTypes() {
        assertTrue(annexBContains(idr(), 5))
        assertTrue(annexBContains(delta(), 1))
        assertFalse(annexBContains(delta(), 5))
        assertFalse(annexBContains(byteArrayOf(0, 0, 1, 0x80.toByte()), null))
        assertFalse(annexBContains(byteArrayOf(0, 0, 1, 24), null))
    }

    @Test fun parameterSetsHaveCanonicalFrozenFourByteStartCodes() {
        val short = byteArrayOf(0, 0, 1, 0x67, 0x42, 0, 0x1f)
        val canonical = canonicalH264Parameter(short, 7)
        assertArrayEquals(byteArrayOf(0, 0, 0, 1, 0x67, 0x42, 0, 0x1f), canonical)
        short.fill(1)
        assertEquals(0, canonical[0].toInt())
        assertThrows(IllegalArgumentException::class.java) { canonicalH264Parameter(idr(), 7) }
        assertThrows(IllegalArgumentException::class.java) {
            canonicalH264Parameter(canonical + byteArrayOf(0, 0, 1, 0x68, 1), 7)
        }
    }

    @Test fun rotatedDesktopUsesTheSameVideoSizeBudget() {
        assertTrue(desktopVideoDimensionsSupported(3840, 2160))
        assertTrue(desktopVideoDimensionsSupported(2160, 3840))
        assertTrue(desktopVideoDimensionsSupported(1080, 1920))
        assertFalse(desktopVideoDimensionsSupported(2160, 3842))
        assertFalse(desktopVideoDimensionsSupported(3840, 3840))
        assertFalse(desktopVideoDimensionsSupported(1081, 1920))
        assertFalse(desktopVideoDimensionsSupported(0, 1920))
    }

    @Test fun padded1080pDecoderOutputUsesItsVisibleCrop() {
        assertEquals(1920 to 1080, desktopVisiblePicture(1920, 1088, bottom = 1079))
        assertEquals(1280 to 720, desktopVisiblePicture(1280, 720))
        assertThrows(IllegalArgumentException::class.java) {
            desktopVisiblePicture(1920, 1088, bottom = 1088)
        }
        assertThrows(IllegalArgumentException::class.java) {
            desktopVisiblePicture(1920, 1088, left = 100, right = 99)
        }
    }
}
