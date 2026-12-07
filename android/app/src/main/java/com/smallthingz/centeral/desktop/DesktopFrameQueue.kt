package com.smallthingz.centeral.desktop

import java.util.ArrayDeque

/** Immutable owner of one viewing attempt; never resolve an account from the current route. */
internal data class DesktopStreamOwner(
    val accountId: String,
    val accountGeneration: Long,
    val streamId: String,
    val streamGeneration: Long,
) {
    init {
        require(accountId.isNotBlank() && streamId.isNotBlank())
        require(accountGeneration >= 0 && streamGeneration >= 0)
    }
}

internal data class DecoderQueueSnapshot(
    val queuedFrames: Int,
    val queuedBytes: Int,
    val droppedFrames: Long,
    val awaitingKeyframe: Boolean,
)

internal data class EncodedDesktopFrame(
    val bytes: ByteArray,
    val presentationTimeUs: Long,
    val receivedAtNanos: Long,
    val keyframe: Boolean,
    val decoderEpoch: Long,
)

internal enum class FrameAdmission { Accepted, Dropped, Closed, Invalid, WrongOwner }

/**
 * Complete Annex-B access units only. The transport must depacketize H.264 before
 * this boundary. A lost reference invalidates the chain until a fresh IDR arrives.
 */
internal class DesktopFrameQueue(
    val owner: DesktopStreamOwner,
    private val maxFrameBytes: Int = 4 * 1024 * 1024,
    private val maxQueuedBytes: Int = 8 * 1024 * 1024,
    private val maxQueuedFrames: Int = 3,
    private val maxQueueAgeNanos: Long = 80_000_000,
) {
    private val frames = ArrayDeque<EncodedDesktopFrame>()
    private var bytes = 0
    private var closed = false
    private var waitingForKeyframe = true
    private var requestPending = true
    private var decoderEpoch = 0L
    private var dropped = 0L
    private var newestPts = -1L

    init {
        require(maxFrameBytes > 0 && maxQueuedBytes >= maxFrameBytes)
        require(maxQueuedFrames > 0 && maxQueueAgeNanos > 0)
    }

    @Synchronized
    fun offer(
        expectedOwner: DesktopStreamOwner,
        accessUnit: ByteArray,
        presentationTimeUs: Long,
        contiguous: Boolean,
        nowNanos: Long,
    ): FrameAdmission {
        if (expectedOwner != owner) return FrameAdmission.WrongOwner
        if (closed) return FrameAdmission.Closed
        if (accessUnit.isEmpty() || accessUnit.size > maxFrameBytes || presentationTimeUs < 0 ||
            !annexBContains(accessUnit, null)
        ) {
            loseReference()
            return FrameAdmission.Invalid
        }
        // The negotiated stream has no B frames. A late sample cannot rewind it.
        if (presentationTimeUs <= newestPts) {
            dropped++
            return FrameAdmission.Dropped
        }
        newestPts = presentationTimeUs
        val keyframe = annexBContains(accessUnit, 5)
        if (!contiguous || frames.firstOrNull()?.let {
                nowNanos - it.receivedAtNanos > maxQueueAgeNanos
            } == true
        ) {
            loseReference()
        }
        if (frames.size >= maxQueuedFrames || accessUnit.size > maxQueuedBytes - bytes) {
            loseReference()
        }
        if (waitingForKeyframe && !keyframe) {
            dropped++
            return FrameAdmission.Dropped
        }
        if (keyframe && waitingForKeyframe) {
            waitingForKeyframe = false
            requestPending = false
        }
        // Copy only after admission; queued bytes never live in Handler messages.
        frames.addLast(
            EncodedDesktopFrame(accessUnit.copyOf(), presentationTimeUs, nowNanos, keyframe, decoderEpoch),
        )
        bytes += accessUnit.size
        return FrameAdmission.Accepted
    }

    @Synchronized
    fun poll(nowNanos: Long, expectedEpoch: Long? = null): EncodedDesktopFrame? {
        if (closed) return null
        // A producer may have installed a new recovery IDR after the decoder read
        // the epoch. Keep that IDR queued until the matching decoder is ready.
        if (expectedEpoch != null && expectedEpoch != decoderEpoch) return null
        val first = frames.firstOrNull() ?: return null
        if (nowNanos - first.receivedAtNanos > maxQueueAgeNanos) {
            loseReference()
            return null
        }
        return frames.removeFirst().also { bytes -= it.bytes.size }
    }

    @Synchronized
    fun takeKeyframeRequestEpoch(): Long? {
        if (closed || !requestPending) return null
        requestPending = false
        return decoderEpoch
    }

    fun takeKeyframeRequest(): Boolean = takeKeyframeRequestEpoch() != null

    @Synchronized
    fun snapshot() = DecoderQueueSnapshot(frames.size, bytes, dropped, waitingForKeyframe)

    @Synchronized
    fun epoch(): Long = decoderEpoch

    /** The short admission action must not call decoder observers or perform blocking work. */
    @Synchronized
    fun <T> withCurrentEpoch(expectedEpoch: Long, action: () -> T): T? {
        if (closed || expectedEpoch != decoderEpoch) return null
        return action()
    }

    @Synchronized
    fun close() {
        closed = true
        frames.clear()
        bytes = 0
        requestPending = false
    }

    private fun loseReference() {
        dropped += frames.size
        frames.clear()
        bytes = 0
        if (!waitingForKeyframe) {
            check(decoderEpoch < Long.MAX_VALUE)
            decoderEpoch++
            requestPending = true
        }
        waitingForKeyframe = true
    }
}

/** Only identifies Annex-B start codes/NAL types; this is not a codec or RTP parser. */
internal fun annexBContains(bytes: ByteArray, wantedType: Int?): Boolean {
    if (bytes.size < 4) return false
    fun startLength(index: Int): Int = when {
        index + 3 < bytes.size && bytes[index] == 0.toByte() && bytes[index + 1] == 0.toByte() &&
            bytes[index + 2] == 0.toByte() && bytes[index + 3] == 1.toByte() -> 4
        index + 2 < bytes.size && bytes[index] == 0.toByte() && bytes[index + 1] == 0.toByte() &&
            bytes[index + 2] == 1.toByte() -> 3
        else -> 0
    }
    if (startLength(0) == 0) return false
    var found = false
    var index = 0
    while (index < bytes.size) {
        val prefix = startLength(index)
        if (prefix == 0) {
            index++
            continue
        }
        val header = index + prefix
        if (header >= bytes.size || bytes[header].toInt() and 0x80 != 0) return false
        val type = bytes[header].toInt() and 0x1f
        if (type == 0 || type >= 24) return false
        if (wantedType == null || type == wantedType) found = true
        index = header + 1
    }
    return found
}

/** MediaCodec CSD uses one parameter NAL with a four-byte Annex-B start code. */
internal fun canonicalH264Parameter(bytes: ByteArray, type: Int): ByteArray {
    require(type == 7 || type == 8)
    require(bytes.size in 5..65_536)
    val prefix = when {
        bytes[0] == 0.toByte() && bytes[1] == 0.toByte() &&
            bytes[2] == 0.toByte() && bytes[3] == 1.toByte() -> 4
        bytes[0] == 0.toByte() && bytes[1] == 0.toByte() && bytes[2] == 1.toByte() -> 3
        else -> error("H.264 parameter set must use Annex-B framing")
    }
    require(bytes.size > prefix + 1 && bytes.size <= 65_536 - (4 - prefix))
    require((bytes[prefix].toInt() and 0x80) == 0 && (bytes[prefix].toInt() and 0x1f) == type)
    for (index in prefix + 1 until bytes.size - 2) {
        require(!(bytes[index] == 0.toByte() && bytes[index + 1] == 0.toByte() &&
            bytes[index + 2] == 1.toByte())) { "Expected one H.264 parameter set" }
    }
    return if (prefix == 4) bytes.copyOf() else byteArrayOf(0) + bytes
}

internal fun desktopVideoDimensionsSupported(width: Int, height: Int): Boolean =
    width >= 16 && height >= 16 && width % 2 == 0 && height % 2 == 0 &&
        maxOf(width, height) <= 3840 && minOf(width, height) <= 2160

internal fun desktopVisiblePicture(
    codedWidth: Int,
    codedHeight: Int,
    left: Int = 0,
    top: Int = 0,
    right: Int = codedWidth - 1,
    bottom: Int = codedHeight - 1,
): Pair<Int, Int> {
    require(codedWidth in 1..16_384 && codedHeight in 1..16_384)
    require(left >= 0 && top >= 0 && right in left until codedWidth && bottom in top until codedHeight)
    return right - left + 1 to bottom - top + 1
}
