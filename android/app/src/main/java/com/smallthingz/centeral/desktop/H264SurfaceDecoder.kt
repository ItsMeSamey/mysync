package com.smallthingz.centeral.desktop

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import android.view.Surface
import java.nio.ByteBuffer
import java.util.ArrayDeque
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

internal class DesktopVideoFormat(
    val width: Int,
    val height: Int,
    val framesPerSecond: Int,
    sps: ByteArray,
    pps: ByteArray,
) {
    private val spsData: ByteArray = canonicalH264Parameter(sps, 7)
    private val ppsData: ByteArray = canonicalH264Parameter(pps, 8)

    init {
        require(desktopVideoDimensionsSupported(width, height))
        require(framesPerSecond in 1..120)
    }

    fun mediaFormat(): MediaFormat =
        MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
            setInteger(MediaFormat.KEY_FRAME_RATE, framesPerSecond)
            setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, MAX_ACCESS_UNIT_BYTES)
            setInteger(MediaFormat.KEY_PROFILE, MediaCodecInfo.CodecProfileLevel.AVCProfileBaseline)
            setByteBuffer("csd-0", ByteBuffer.wrap(spsData.copyOf()))
            setByteBuffer("csd-1", ByteBuffer.wrap(ppsData.copyOf()))
        }

    companion object {
        const val MAX_ACCESS_UNIT_BYTES = 4 * 1024 * 1024
    }
}

internal data class DesktopDecoderStats(
    val renderedFrames: Long = 0,
    val droppedFrames: Long = 0,
    val queuedFrames: Int = 0,
    val queuedBytes: Int = 0,
    // Local receipt -> Surface rendered callback. Not network or glass-to-glass latency.
    val lastReceiveToRenderNanos: Long? = null,
)

internal sealed interface DesktopDecoderEvent {
    data class Ready(val codecName: String, val lowLatencyRequested: Boolean, val recoveryEpoch: Long) : DesktopDecoderEvent
    data class FirstOutputSubmitted(val recoveryEpoch: Long) : DesktopDecoderEvent
    data class FirstFrame(val recoveryEpoch: Long) : DesktopDecoderEvent
    data class KeyframeRequired(val recoveryEpoch: Long) : DesktopDecoderEvent
    data class Failed(val message: String) : DesktopDecoderEvent
}

private class DesktopDecoderUnavailable(message: String) : IllegalStateException(message)

/**
 * Single-use decoder for one account-bound stream attempt. The caller owns Surface.
 * Stop immediately closes admission; awaitStopped must be joined off the UI thread.
 * Complete baseline/no-B-frame Annex-B access units come from the media transport.
 */
internal class H264SurfaceDecoder(
    val owner: DesktopStreamOwner,
    private val format: DesktopVideoFormat,
    private val surface: Surface,
    private val onEvent: (DesktopStreamOwner, DesktopDecoderEvent) -> Unit,
) {
    private val closed = AtomicBoolean(false)
    private val lifecycleLock = Any()
    private val wakeQueued = AtomicBoolean(false)
    private val queue = DesktopFrameQueue(owner)
    private val stats = AtomicReference(DesktopDecoderStats())
    private val shutdownFailure = AtomicReference<String?>(null)
    private val thread = HandlerThread("Centeral-desktop-decoder").apply { start() }
    private val handler = Handler(thread.looper)

    // Codec state and callbacks are confined to this HandlerThread.
    private var codec: MediaCodec? = null
    private var pendingRelease: MediaCodec? = null
    private var codecEpoch = -1L
    private var codecStarted = false
    private var firstFrame = false
    private var firstOutput = false
    private val inputBuffers = ArrayDeque<Int>()
    private val receiveTimes = LinkedHashMap<Long, Long>()

    init {
        handler.post {
            if (closed.get()) finish() else pump()
        }
    }

    fun submit(
        expectedOwner: DesktopStreamOwner,
        accessUnit: ByteArray,
        presentationTimeUs: Long,
        contiguous: Boolean,
    ): FrameAdmission {
        val result = queue.offer(
            expectedOwner, accessUnit, presentationTimeUs, contiguous, System.nanoTime(),
        )
        if (result != FrameAdmission.WrongOwner && result != FrameAdmission.Closed) wake()
        return result
    }

    fun snapshot(): DesktopDecoderStats {
        val pending = queue.snapshot()
        return stats.get().copy(
            droppedFrames = pending.droppedFrames,
            queuedFrames = pending.queuedFrames,
            queuedBytes = pending.queuedBytes,
        )
    }

    fun shutdownError(): String? = shutdownFailure.get()

    fun recoveryEpoch(): Long = queue.epoch()

    fun <T> withCurrentEpoch(expectedEpoch: Long, action: () -> T): T? =
        queue.withCurrentEpoch(expectedEpoch, action)

    fun stop() {
        synchronized(lifecycleLock) {
            if (closed.compareAndSet(false, true)) queue.close()
        }
        // A failed platform release retains its owner and thread for this retry.
        handler.post { finish() }
    }

    /** false means the actual worker is still alive; the owner must retain the obligation. */
    fun awaitStopped(timeoutMillis: Long): Boolean {
        require(timeoutMillis > 0)
        check(Thread.currentThread() !== thread && Looper.myLooper() !== Looper.getMainLooper()) {
            "Join the desktop decoder from a background owner"
        }
        stop()
        thread.join(timeoutMillis)
        return !thread.isAlive
    }

    private fun wake() {
        if (closed.get() || !wakeQueued.compareAndSet(false, true)) return
        if (!handler.post {
                wakeQueued.set(false)
                pump()
            }
        ) {
            wakeQueued.set(false)
        }
    }

    private fun pump() {
        if (closed.get()) return
        try {
            val epoch = queue.epoch()
            if (codec != null && codecEpoch != epoch) releaseCodec()
            // Prepare the decoder before asking for a fresh IDR: native setup may
            // take longer than the steady-state frame freshness budget.
            if (codec == null) openCodec(epoch)
            queue.takeKeyframeRequestEpoch()?.let { notify(DesktopDecoderEvent.KeyframeRequired(it)) }
            if (queue.snapshot().awaitingKeyframe) return
            val current = codec ?: return
            while (inputBuffers.isNotEmpty() && !closed.get()) {
                val frame = queue.poll(System.nanoTime(), codecEpoch) ?: break
                // Overflow/loss may have invalidated the decoder while an input was waiting.
                if (frame.decoderEpoch != codecEpoch || queue.epoch() != codecEpoch) {
                    releaseCodec()
                    wake()
                    return
                }
                val index = inputBuffers.removeFirst()
                val input = current.getInputBuffer(index)
                    ?: error("Decoder did not provide an input buffer")
                if (input.capacity() < frame.bytes.size) {
                    throw DesktopDecoderUnavailable("This device cannot accept the encoded desktop frame size.")
                }
                input.clear()
                input.put(frame.bytes)
                // Bound timing metadata independently of vendor callback delivery.
                while (receiveTimes.size >= 32) receiveTimes.remove(receiveTimes.keys.first())
                receiveTimes[frame.presentationTimeUs] = frame.receivedAtNanos
                current.queueInputBuffer(
                    index, 0, frame.bytes.size, frame.presentationTimeUs,
                    if (frame.keyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0,
                )
            }
            if (queue.epoch() != codecEpoch) {
                releaseCodec()
                wake()
                return
            }
            queue.takeKeyframeRequestEpoch()?.let { requestEpoch ->
                releaseCodec()
                openCodec(queue.epoch())
                notify(DesktopDecoderEvent.KeyframeRequired(requestEpoch))
            }
        } catch (error: Exception) {
            fail(if (error is DesktopDecoderUnavailable) error.message!!
                else "The desktop video decoder stopped. Reconnect to try again.")
        }
    }

    private fun openCodec(epoch: Long) {
        if (shutdownFailure.get() != null) {
            throw DesktopDecoderUnavailable("The previous video decoder did not close cleanly.")
        }
        if (closed.get()) return
        if (!surface.isValid) throw DesktopDecoderUnavailable("The desktop view is no longer available.")
        val mediaFormat = format.mediaFormat()
        val candidate = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            .asSequence()
            .filter { !it.isEncoder }
            .mapNotNull { info ->
                runCatching {
                    val caps = info.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC)
                    if (!caps.isFormatSupported(mediaFormat)) null else {
                        val lowLatency = Build.VERSION.SDK_INT >= Build.VERSION_CODES.R &&
                            caps.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)
                        Triple(info.name, lowLatency, Build.VERSION.SDK_INT >= 29 && info.isHardwareAccelerated)
                    }
                }.getOrNull()
            }
            .sortedWith(compareByDescending<Triple<String, Boolean, Boolean>> { it.second }
                .thenByDescending { it.third }.thenBy { it.first })
            .firstOrNull() ?: throw DesktopDecoderUnavailable(
                "H.264 at ${format.width} x ${format.height} and ${format.framesPerSecond} fps is unavailable on this device.",
            )
        if (candidate.second && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            mediaFormat.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
        }
        val created = MediaCodec.createByCodecName(candidate.first)
        codec = created
        codecEpoch = epoch
        firstOutput = false
        firstFrame = false
        created.setCallback(object : MediaCodec.Callback() {
            override fun onInputBufferAvailable(callbackCodec: MediaCodec, index: Int) {
                if (!owns(callbackCodec)) return
                inputBuffers.addLast(index)
                pump()
            }

            override fun onOutputBufferAvailable(
                callbackCodec: MediaCodec, index: Int, info: MediaCodec.BufferInfo,
            ) {
                if (!owns(callbackCodec)) return
                try {
                    val render = info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0 &&
                        info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM == 0
                    if (render) {
                        // RTP/source PTS is not the local Surface clock.
                        callbackCodec.releaseOutputBuffer(index, System.nanoTime())
                        if (!firstOutput) {
                            firstOutput = true
                            notify(DesktopDecoderEvent.FirstOutputSubmitted(epoch))
                        }
                    } else {
                        callbackCodec.releaseOutputBuffer(index, false)
                    }
                    if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) {
                        fail("The desktop video stream ended.")
                    }
                } catch (_: Exception) {
                    fail("The desktop video surface is no longer available.")
                }
            }

            override fun onOutputFormatChanged(callbackCodec: MediaCodec, output: MediaFormat) {
                if (!owns(callbackCodec)) return
                try {
                    val codedWidth = output.getInteger(MediaFormat.KEY_WIDTH)
                    val codedHeight = output.getInteger(MediaFormat.KEY_HEIGHT)
                    fun crop(key: String, fallback: Int) =
                        if (output.containsKey(key)) output.getInteger(key) else fallback
                    val left = crop("crop-left", 0)
                    val top = crop("crop-top", 0)
                    val right = crop("crop-right", codedWidth - 1)
                    val bottom = crop("crop-bottom", codedHeight - 1)
                    val visible = desktopVisiblePicture(codedWidth, codedHeight, left, top, right, bottom)
                    if (visible != (format.width to format.height)) {
                        fail("The desktop size changed. Reconnect with the updated display size.")
                    }
                } catch (_: Exception) {
                    fail("The desktop decoder returned an unsupported picture size.")
                }
            }

            override fun onError(callbackCodec: MediaCodec, error: MediaCodec.CodecException) {
                if (owns(callbackCodec)) fail("This device could not decode the desktop video.")
            }
        }, handler)
        created.setOnFrameRenderedListener({ callbackCodec, pts, renderedAt ->
            if (owns(callbackCodec)) {
                val received = receiveTimes.remove(pts)
                val delay = received?.let { (renderedAt - it).takeIf { elapsed -> elapsed >= 0 } }
                stats.updateAndGet {
                    it.copy(renderedFrames = it.renderedFrames + 1, lastReceiveToRenderNanos = delay)
                }
                if (!firstFrame) {
                    firstFrame = true
                    notify(DesktopDecoderEvent.FirstFrame(epoch))
                }
            }
        }, handler)
        created.configure(mediaFormat, surface, null, 0)
        created.setVideoScalingMode(MediaCodec.VIDEO_SCALING_MODE_SCALE_TO_FIT)
        created.start()
        codecStarted = true
        notify(DesktopDecoderEvent.Ready(candidate.first, candidate.second, epoch))
    }

    private fun owns(candidate: MediaCodec): Boolean =
        !closed.get() && codec === candidate && codecEpoch == queue.epoch()

    private fun releaseCodec() {
        val old = codec ?: pendingRelease
        codec = null
        inputBuffers.clear()
        receiveTimes.clear()
        val wasStarted = codecStarted
        codecStarted = false
        if (old != null) {
            var failed = false
            try {
                if (wasStarted) old.stop()
            } catch (_: Exception) {
                failed = true
            }
            try {
                old.release()
                pendingRelease = null
            } catch (_: Exception) {
                pendingRelease = old
                failed = true
            }
            if (failed) {
                shutdownFailure.compareAndSet(null, "The platform video decoder did not close cleanly.")
            }
        }
    }

    private fun fail(message: String) {
        synchronized(lifecycleLock) {
            if (!closed.compareAndSet(false, true)) return
            queue.close()
        }
        notify(DesktopDecoderEvent.Failed(message))
        finish()
    }

    private fun finish() {
        releaseCodec()
        // Thread completion is a cleanup result, not merely a request to stop.
        // Keep the failed native owner reachable until a later stop/join retries it.
        if (pendingRelease == null) thread.quitSafely()
    }

    private fun notify(event: DesktopDecoderEvent) {
        // A UI observer failure must not abandon the owned codec thread.
        val admitted = synchronized(lifecycleLock) {
            !closed.get() || event is DesktopDecoderEvent.Failed
        }
        // Observers take controller locks; never invoke them under a decoder lock.
        if (admitted) runCatching { onEvent(owner, event) }
    }
}
