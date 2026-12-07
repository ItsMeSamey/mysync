package com.smallthingz.centeral.desktop

import java.nio.ByteBuffer
import java.nio.ByteOrder

internal class DesktopNativeFrame(
    val accessUnit: ByteArray,
    val presentationTimeUs: Long,
    val contiguous: Boolean,
    /** Native receive-to-poll duration only; never subtract it from a Java clock. */
    val nativeQueueAgeNanos: Long?,
)

/**
 * Atomic JNI frame packet: a fixed little-endian header and one complete Annex-B
 * access unit. The decoder, not the packet keyframe hint, checks the NAL types.
 */
internal fun parseDesktopNativeFramePacket(
    packet: ByteArray,
    expectedStreamGeneration: Long,
): DesktopNativeFrame {
    require(expectedStreamGeneration >= 0) { "Invalid desktop stream generation" }
    require(packet.size >= DESKTOP_FRAME_HEADER_BYTES) { "Truncated desktop frame header" }

    val header = ByteBuffer.wrap(packet).order(ByteOrder.LITTLE_ENDIAN)
    require(header.get(0) == 'C'.code.toByte() && header.get(1) == 'D'.code.toByte() &&
        header.get(2) == 'V'.code.toByte() && header.get(3) == 'F'.code.toByte()
    ) { "Unrecognized desktop frame packet" }
    val version = header.getShort(4).toInt() and 0xffff
    require(version == 1) { "Unsupported desktop frame packet version" }
    val flags = header.getShort(6).toInt() and 0xffff
    require(flags and DESKTOP_FRAME_KNOWN_FLAGS.inv() == 0) { "Unsupported desktop frame flags" }
    val streamGeneration = header.getLong(8)
    require(streamGeneration >= 0 && streamGeneration == expectedStreamGeneration) {
        "Desktop frame belongs to a different stream generation"
    }
    val presentationTicks = header.getLong(16)
    require(presentationTicks >= 0) { "Unsupported desktop frame timestamp" }
    val nativeQueueAge = header.getLong(24)
    val payloadLength = header.getInt(32).toLong() and 0xffff_ffffL
    require(header.getInt(36) == 0) { "Unsupported desktop frame header fields" }
    require(payloadLength in 1..DESKTOP_MAX_ACCESS_UNIT_BYTES.toLong()) {
        "Desktop frame payload is outside the supported size"
    }
    require(packet.size.toLong() == DESKTOP_FRAME_HEADER_BYTES.toLong() + payloadLength) {
        "Desktop frame payload length does not match the packet"
    }
    val presentationTimeUs = desktopPresentationTicksToMicros(presentationTicks)

    // All fixed fields and lengths are validated before making the payload copy.
    return DesktopNativeFrame(
        accessUnit = packet.copyOfRange(DESKTOP_FRAME_HEADER_BYTES, packet.size),
        presentationTimeUs = presentationTimeUs,
        contiguous = flags and DESKTOP_FRAME_RESET_FLAG == 0,
        nativeQueueAgeNanos = nativeQueueAge.takeIf { it >= 0 },
    )
}

internal fun desktopPresentationTicksToMicros(ticks90k: Long): Long {
    require(ticks90k >= 0) { "Unsupported desktop frame timestamp" }
    val seconds = ticks90k / 90_000L
    val fraction = (ticks90k % 90_000L) * 1_000_000L / 90_000L
    require(seconds <= Long.MAX_VALUE / 1_000_000L) {
        "Desktop frame timestamp exceeds the supported range"
    }
    val wholeMicros = seconds * 1_000_000L
    require(fraction <= Long.MAX_VALUE - wholeMicros) {
        "Desktop frame timestamp exceeds the supported range"
    }
    return wholeMicros + fraction
}

private const val DESKTOP_FRAME_HEADER_BYTES = 40
private const val DESKTOP_MAX_ACCESS_UNIT_BYTES = 4 * 1024 * 1024
private const val DESKTOP_FRAME_RESET_FLAG = 2
private const val DESKTOP_FRAME_KNOWN_FLAGS = 3
