package com.smallthingz.centeral.desktop

import java.nio.ByteBuffer
import java.nio.ByteOrder
import org.junit.Assert.*
import org.junit.Test

class DesktopNativeFramePacketTest {
    private val generation = 7L
    private val accessUnit = byteArrayOf(0, 0, 0, 1, 0x65, 1, 2, 3)

    private fun packet(
        payload: ByteArray = accessUnit,
        flags: Int = 1,
        ticks: Long = 90_001L,
        generation: Long = this.generation,
        ageNanos: Long = 125_000L,
    ): ByteArray = ByteBuffer.allocate(40 + payload.size).order(ByteOrder.LITTLE_ENDIAN).apply {
        put(byteArrayOf('C'.code.toByte(), 'D'.code.toByte(), 'V'.code.toByte(), 'F'.code.toByte()))
        putShort(1)
        putShort(flags.toShort())
        putLong(generation)
        putLong(ticks)
        putLong(ageNanos)
        putInt(payload.size)
        putInt(0)
        put(payload)
    }.array()

    private fun reject(bytes: ByteArray, expected: Long = generation) {
        try {
            parseDesktopNativeFramePacket(bytes, expected)
            fail("Malformed frame packet was accepted")
        } catch (_: IllegalArgumentException) {
            // The parser intentionally reports only structural errors.
        }
    }

    @Test fun parsesCompleteAccessUnitAndKeepsClockDomainsSeparate() {
        val frame = parseDesktopNativeFramePacket(packet(), generation)
        assertArrayEquals(accessUnit, frame.accessUnit)
        assertEquals(1_000_011L, frame.presentationTimeUs)
        assertTrue(frame.contiguous)
        assertEquals(125_000L, frame.nativeQueueAgeNanos)
    }

    @Test fun payloadCopyIsIndependentOfTheJniPacket() {
        val bytes = packet()
        val frame = parseDesktopNativeFramePacket(bytes, generation)
        bytes.fill(0)
        assertArrayEquals(accessUnit, frame.accessUnit)
    }

    @Test fun resetFlagMarksDiscontinuityWithoutTrustingTheKeyframeHint() {
        assertFalse(parseDesktopNativeFramePacket(packet(flags = 2), generation).contiguous)
        assertFalse(parseDesktopNativeFramePacket(packet(flags = 3), generation).contiguous)
        assertTrue(parseDesktopNativeFramePacket(packet(flags = 0), generation).contiguous)
        // Header keyframe is only a hint. NAL validation belongs to the decoder.
        val delta = byteArrayOf(0, 0, 1, 0x41, 8)
        assertArrayEquals(delta, parseDesktopNativeFramePacket(packet(delta, flags = 1), generation).accessUnit)
    }

    @Test fun truncatedHeaderAndPayloadAreRejected() {
        for (length in 0 until 40) reject(ByteArray(length))
        reject(packet().copyOf(47))
    }

    @Test fun trailingBytesAndUnsignedOversizedLengthAreRejected() {
        reject(packet().copyOf(49))
        reject(packet().also { ByteBuffer.wrap(it).order(ByteOrder.LITTLE_ENDIAN).putInt(32, -1) })
        reject(packet().also {
            ByteBuffer.wrap(it).order(ByteOrder.LITTLE_ENDIAN).putInt(32, 4 * 1024 * 1024 + 1)
        })
        reject(packet(ByteArray(0)))
    }

    @Test fun magicVersionFlagsAndReservedFieldsAreChecked() {
        reject(packet().also { it[0] = 'X'.code.toByte() })
        reject(packet().also { ByteBuffer.wrap(it).order(ByteOrder.LITTLE_ENDIAN).putShort(4, 2) })
        reject(packet(flags = 4))
        reject(packet(flags = 0x8000))
        reject(packet().also { ByteBuffer.wrap(it).order(ByteOrder.LITTLE_ENDIAN).putInt(36, 1) })
    }

    @Test fun staleAndUnsignedOutOfRangeGenerationsAreRejected() {
        reject(packet(generation = generation + 1))
        reject(packet(generation = -1))
        reject(packet(), expected = -1)
    }

    @Test fun unsignedTimestampAndConversionOverflowAreRejected() {
        reject(packet(ticks = -1))
        reject(packet(ticks = Long.MAX_VALUE))
        val firstUnrepresentableSecond = Long.MAX_VALUE / 1_000_000L + 1
        reject(packet(ticks = firstUnrepresentableSecond * 90_000L))
        val lastWholeSecond = Long.MAX_VALUE / 1_000_000L
        reject(packet(ticks = lastWholeSecond * 90_000L + 89_999L))
    }

    @Test fun timestampConversionPreservesRemainderWithoutMultiplicationOverflow() {
        assertEquals(0L, desktopPresentationTicksToMicros(0))
        assertEquals(11L, desktopPresentationTicksToMicros(1))
        assertEquals(999_988L, desktopPresentationTicksToMicros(89_999))
        assertEquals(1_000_000L, desktopPresentationTicksToMicros(90_000))
        val largeWholeSeconds = Long.MAX_VALUE / 1_000_000L
        assertEquals(
            largeWholeSeconds * 1_000_000L,
            desktopPresentationTicksToMicros(largeWholeSeconds * 90_000L),
        )
    }

    @Test fun unsignedNativeAgeOutsideLongRangeIsUnavailableRatherThanNegativeLatency() {
        val frame = parseDesktopNativeFramePacket(packet(ageNanos = -1), generation)
        assertNull(frame.nativeQueueAgeNanos)
        assertEquals(1_000_011L, frame.presentationTimeUs)
    }

    @Test fun exactMaximumPayloadLengthIsAccepted() {
        val frame = parseDesktopNativeFramePacket(packet(ByteArray(4 * 1024 * 1024)), generation)
        assertEquals(4 * 1024 * 1024, frame.accessUnit.size)
    }
}
