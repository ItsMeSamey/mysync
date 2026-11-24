package com.smallthingz.centeral.desktop

import android.os.Handler
import android.os.Looper
import android.util.Log
import com.smallthingz.centeral.BuildConfig
import android.view.Surface
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import java.util.concurrent.locks.LockSupport
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import org.json.JSONObject

internal enum class DesktopRoute(val wireValue: String, val label: String) {
    Direct("direct", "Direct"),
    ProviderRelay("provider_relay", "Centeral relay");

    companion object {
        fun fromWire(value: String): DesktopRoute = entries.firstOrNull { it.wireValue == value }
            ?: error("Unknown desktop route")
    }
}

internal data class DesktopViewerRequest(
    val remoteAccount: String,
    val remoteDeviceId: String? = null,
    val wantControl: Boolean = true,
    val route: DesktopRoute = DesktopRoute.Direct,
) {
    init {
        require(remoteAccount.length == 64 && remoteAccount.all { it in "0123456789abcdefABCDEF" })
        require(remoteDeviceId == null ||
            (remoteDeviceId.length in 1..256 && remoteDeviceId.none(Char::isISOControl)))
    }

    fun encode(owner: DesktopStreamOwner): String {
        require(owner.streamId.length in 1..128 &&
            owner.streamId.all { it.isLetterOrDigit() && it.code < 128 || it == '_' || it == '-' })
        return JSONObject().put("remote_account", remoteAccount).put("attempt_id", owner.streamId)
            .put("want_control", wantControl).put("route", route.wireValue).apply {
            remoteDeviceId?.let { put("remote_device_id", it) }
        }.toString()
    }
}

internal data class DesktopViewerCloseResult(
    val nativeJoined: Boolean,
    val decoderJoined: Boolean,
    val failure: String?,
    val workerJoined: Boolean = true,
)

internal interface DesktopNativeTransport {
    fun status(handle: String): String
    fun pollFrame(handle: String): ByteArray?
    fun requestKeyframe(handle: String): String
    fun input(handle: String, payload: String): String
    fun control(handle: String, active: Boolean): String
    fun stop(handle: String): String
    fun acknowledgeStop(handle: String): String
}

internal object JniDesktopNativeTransport : DesktopNativeTransport {
    override fun status(handle: String) = NativeDesktopBridge.status(handle)
    override fun pollFrame(handle: String) = NativeDesktopBridge.pollFrame(handle)
    override fun requestKeyframe(handle: String) = NativeDesktopBridge.requestKeyframe(handle)
    override fun input(handle: String, payload: String) = NativeDesktopBridge.input(handle, payload)
    override fun control(handle: String, active: Boolean) = NativeDesktopBridge.control(handle, active)
    override fun stop(handle: String) = NativeDesktopBridge.stop(handle)
    override fun acknowledgeStop(handle: String) = NativeDesktopBridge.acknowledgeStop(handle)
}

internal interface DesktopDecoderHandle {
    fun submit(owner: DesktopStreamOwner, bytes: ByteArray, ptsUs: Long, contiguous: Boolean): FrameAdmission
    fun recoveryEpoch(): Long
    fun <T> withCurrentEpoch(expectedEpoch: Long, action: () -> T): T?
    fun snapshot(): DesktopDecoderStats
    fun stop()
    fun awaitStopped(timeoutMillis: Long): Boolean
    fun shutdownError(): String?
}

internal fun interface DesktopDecoderFactory {
    fun create(owner: DesktopStreamOwner, format: DesktopVideoFormat, surface: Surface,
        onEvent: (DesktopStreamOwner, DesktopDecoderEvent) -> Unit): DesktopDecoderHandle
}

internal object PlatformDesktopDecoderFactory : DesktopDecoderFactory {
    override fun create(owner: DesktopStreamOwner, format: DesktopVideoFormat, surface: Surface,
        onEvent: (DesktopStreamOwner, DesktopDecoderEvent) -> Unit): DesktopDecoderHandle {
        val decoder = H264SurfaceDecoder(owner, format, surface, onEvent)
        return object : DesktopDecoderHandle {
            override fun submit(owner: DesktopStreamOwner, bytes: ByteArray, ptsUs: Long, contiguous: Boolean) =
                decoder.submit(owner, bytes, ptsUs, contiguous)
            override fun recoveryEpoch() = decoder.recoveryEpoch()
            override fun <T> withCurrentEpoch(expectedEpoch: Long, action: () -> T): T? =
                decoder.withCurrentEpoch(expectedEpoch, action)
            override fun snapshot() = decoder.snapshot()
            override fun stop() = decoder.stop()
            override fun awaitStopped(timeoutMillis: Long) = decoder.awaitStopped(timeoutMillis)
            override fun shutdownError() = decoder.shutdownError()
        }
    }
}

/**
 * One immutable attempt. All native calls run on one retained worker; Stop never
 * recreates a session. The account owner supplies the serialized start operation.
 */
internal class NativeDesktopViewerController(
    override val owner: DesktopStreamOwner,
    remoteName: String,
    private val request: DesktopViewerRequest,
    private val openSession: suspend (DesktopStreamOwner, String) -> String,
    private val transport: DesktopNativeTransport = JniDesktopNativeTransport,
    private val decoderFactory: DesktopDecoderFactory = PlatformDesktopDecoderFactory,
) : DesktopViewerController {
    private data class Context(val currentOwner: DesktopStreamOwner?, val visible: Boolean, val grant: Boolean)
    private data class Capabilities(val permitted: Boolean = false, val ready: Boolean = false,
        val text: Boolean = false, val repeat: Boolean = false, val active: Boolean = false)
    private class Video(val width: Int, val height: Int, val fps: Int, val sps: ByteArray, val pps: ByteArray) {
        fun matches(other: Video) = width == other.width && height == other.height && fps == other.fps &&
            sps.contentEquals(other.sps) && pps.contentEquals(other.pps)
        fun decoderFormat() = DesktopVideoFormat(width, height, fps, sps, pps)
    }

    private val ui = Handler(Looper.getMainLooper())
    private val mutableState = MutableStateFlow(
        DesktopViewerState(owner, remoteName.take(256), DesktopViewerPhase.Idle, requestedRoute = request.route),
    )
    override val state: StateFlow<DesktopViewerState> = mutableState.asStateFlow()
    private val context = AtomicReference(Context(owner, false, false))
    private val capabilities = AtomicReference(Capabilities())
    private val surface = AtomicReference<Surface?>(null)
    private val surfaceRevision = AtomicLong(0)
    private val stopping = AtomicBoolean(false)
    private val controlActive = AtomicBoolean(false)
    private val controlIntent = AtomicBoolean(false)
    private val controlRequestEpoch = AtomicLong(0)
    private val resumeDispatchedEpoch = AtomicLong(-1)
    private val keyframeRequested = AtomicBoolean(false)
    private val inputRefreshQueued = AtomicBoolean(false)
    private val videoPauseQueued = AtomicBoolean(false)
    private val decoderGeneration = AtomicLong(0)
    private val inputQueue = DesktopInputQueue(owner)
    private val pictureLock = Any()
    private val videoControlGate = DesktopVideoControlGate()
    private var pictureDecoderEpoch = -1L
    private val workerLock = Any()
    private var started = false
    @Volatile private var worker: Thread? = null
    @Volatile private var handle: String? = null
    private var providerGeneration: String? = null
    @Volatile private var decoder: DesktopDecoderHandle? = null
    @Volatile private var decoderSurface: Surface? = null
    private var decoderSurfaceRevision = -1L
    private var decoderVideo: Video? = null
    private var video: Video? = null
    private var pendingInput: DesktopQueuedInput? = null
    private var mediaGap = true
    private val terminalFailure = AtomicReference<String?>(null)
    private val videoPauseReason = AtomicReference("Control paused while waiting for a current desktop picture")
    private val pauseDiagnostics = DesktopPauseDiagnostics(BuildConfig.BUILD_TYPE == "qa") {
        Log.i("CenteralDesktop", "pause_reason=${it.name}")
    }
    private val closeResult = AtomicReference(DesktopViewerCloseResult(true, true, null))

    override val input: DesktopRemoteInput = DesktopRemoteInput(
        owner,
        object : DesktopInputSink {
            override fun trySend(owner: DesktopStreamOwner, event: DesktopInputEvent) =
                trySendBatch(owner, listOf(event))

            override fun trySendBatch(owner: DesktopStreamOwner, events: List<DesktopInputEvent>): Boolean {
                if (stopping.get()) return false
                val accepted = synchronized(pictureLock) {
                    if (events.none { it == DesktopInputEvent.ReleaseAll } &&
                        !videoControlGate.snapshot().controlAllowed) return@synchronized true
                    if (!controlActive.get() && events.any {
                        it != DesktopInputEvent.ReleaseAll && it != DesktopInputEvent.Resume
                    }) return@synchronized true
                    inputQueue.offer(owner, events).also { accepted ->
                        if (accepted && events.any { it == DesktopInputEvent.Resume || it == DesktopInputEvent.ReleaseAll }) {
                            invalidateControlAcknowledgement()
                        }
                    }
                }
                if (accepted) wake()
                return accepted
            }
        },
        onStatus = {
            synchronized(pictureLock) {
                val pictureCurrent = videoControlGate.snapshot().controlAllowed && !stopping.get()
                val intent = it.requested && pictureCurrent
                controlIntent.set(intent)
                val active = intent && capabilities.get().active
                controlActive.set(active)
                mutableState.update { state -> state.copy(controlActive = active,
                    controlPending = intent && !active,
                    controlStatus = when {
                        stopping.get() -> "Desktop stopped"
                        intent && !active -> "Requesting keyboard and mouse control..."
                        it.requested && !pictureCurrent -> "Control paused while waiting for a current desktop picture"
                        else -> it.reason
                    }) }
            }
        },
        onTransportFailure = { if (!stopping.get()) requestStop("Desktop control delivery stopped.") },
        requireRemoteAcknowledgement = true,
    )

    override fun start(expectedOwner: DesktopStreamOwner) {
        requireUiThread()
        if (expectedOwner != owner || context.get().currentOwner != owner || stopping.get()) return
        synchronized(workerLock) {
            if (started) return
            started = true
            closeResult.set(DesktopViewerCloseResult(false, true, null, workerJoined = false))
            mutableState.update { it.copy(phase = DesktopViewerPhase.Connecting, error = null) }
            worker = Thread({ runSession() }, "Centeral-desktop-view").also { it.start() }
        }
    }

    override fun attachSurface(expectedOwner: DesktopStreamOwner, surface: Surface) {
        requireUiThread()
        if (expectedOwner != owner || stopping.get() || !surface.isValid) return
        if (this.surface.getAndSet(surface) !== surface) {
            surfaceRevision.incrementAndGet()
            pauseForVideo("Control paused while the desktop view changes", DesktopPauseCause.SURFACE_CHANGED)
        }
        wake()
    }

    override fun detachSurface(expectedOwner: DesktopStreamOwner, surface: Surface) {
        requireUiThread()
        if (expectedOwner != owner || !this.surface.compareAndSet(surface, null)) return
        surfaceRevision.incrementAndGet()
        pauseForVideo("Control paused while the desktop view changes", DesktopPauseCause.SURFACE_CHANGED)
        decoder?.stop()
        wake()
    }

    override fun updateContext(currentOwner: DesktopStreamOwner?, visible: Boolean, controlGranted: Boolean) {
        requireUiThread()
        val previous = context.getAndSet(Context(currentOwner, visible, controlGranted))
        if (currentOwner != owner) {
            input.close("Account or desktop session changed")
            requestStop(null)
            return
        }
        refreshInputContext()
        if (!visible && previous.visible) {
            surfaceRevision.incrementAndGet()
            pauseForVideo("Control paused while the desktop is hidden", DesktopPauseCause.HIDDEN)
            decoder?.stop()
        }
        wake()
    }

    override fun stop(expectedOwner: DesktopStreamOwner) {
        if (expectedOwner == owner) requestStop(null)
    }

    override fun confirmCurrentPicture(expectedOwner: DesktopStreamOwner, recoveryEpoch: Long): Boolean {
        requireUiThread()
        val accepted = synchronized(pictureLock) {
            val current = context.get()
            val caps = capabilities.get()
            val actualSurface = surface.get()
            if (expectedOwner != owner || current.currentOwner != owner || !current.visible ||
                !current.grant || !caps.permitted || !caps.ready || stopping.get() ||
                actualSurface?.isValid != true || decoderSurface !== actualSurface ||
                decoderSurfaceRevision != surfaceRevision.get()) return@synchronized false
            decoder?.withCurrentEpoch(pictureDecoderEpoch) {
                videoControlGate.confirmPicture(recoveryEpoch)
            } == true
        }
        if (accepted) {
            mutableState.update { it.copy(controlConfirmationEpoch = null) }
            refreshInputContext()
        }
        return accepted
    }

    override suspend fun awaitStopped(timeoutMillis: Long): DesktopViewerCloseResult {
        require(timeoutMillis > 0)
        requestStop(null)
        return withContext(Dispatchers.IO) {
            val current = synchronized(workerLock) {
                val prior = worker
                if (prior?.isAlive != true && (handle != null || decoder != null)) {
                    worker = Thread({ closeOwnedResources() }, "Centeral-desktop-close").also { it.start() }
                }
                worker
            }
            current?.join(timeoutMillis)
            if (current?.isAlive == true) {
                closeResult.get().copy(workerJoined = false, failure = "Desktop shutdown is still running.")
            } else closeResult.get().copy(workerJoined = true)
        }
    }

    private fun requestStop(error: String?) {
        error?.let { terminalFailure.compareAndSet(null, it) }
        if (stopping.compareAndSet(false, true)) {
            synchronized(pictureLock) { videoControlGate.invalidate() }
            mutableState.update { it.copy(phase = DesktopViewerPhase.Stopping, error = terminalFailure.get(),
                controlActive = false, controlPending = false, controlConfirmationEpoch = null) }
            ui.post { input.close("Desktop stopped") }
            synchronized(workerLock) {
                if (!started && worker == null) {
                    inputQueue.closeWithoutTransport()
                    mutableState.update { it.copy(phase = DesktopViewerPhase.Stopped) }
                }
            }
        }
        wake()
    }

    private fun runSession() {
        try {
            // The injected operation owns serialization against account restore/logout.
            // Do not cancel a delivered start before its returned handle is retained.
            val started = json(runBlocking { openSession(owner, request.encode(owner)) })
            val returnedHandle = started.getString("handle")
            check(returnedHandle.length in 1..256)
            handle = returnedHandle
            val actualOwner = started.getJSONObject("owner")
            check(actualOwner.getString("account_id") == owner.accountId &&
                actualOwner.getLong("account_generation") == owner.accountGeneration &&
                actualOwner.getString("stream_id") == owner.streamId &&
                actualOwner.getLong("stream_generation") == owner.streamGeneration) { "Desktop owner changed during start" }
            providerGeneration = actualOwner.getString("provider_generation").also {
                check(it.isNotEmpty() && it.length <= 256) { "Desktop provider generation is missing" }
            }
            var lastStatus = Long.MIN_VALUE
            var lastHeartbeat = System.nanoTime()
            var lastKeyframe = Long.MIN_VALUE
            while (!stopping.get()) {
                val now = System.nanoTime()
                if (lastStatus == Long.MIN_VALUE || now - lastStatus >= 500_000_000) {
                    readStatus(returnedHandle)
                    lastStatus = now
                }
                reconcileSurface()
                if (stopping.get()) break
                if (controlActive.get() && now - lastHeartbeat >= 400_000_000 &&
                    inputQueue.offer(owner, listOf(DesktopInputEvent.Heartbeat))
                ) lastHeartbeat = now
                drainInput(returnedHandle)
                if (keyframeRequested.get() &&
                    (lastKeyframe == Long.MIN_VALUE || now - lastKeyframe >= 250_000_000)
                ) {
                    if (queued(transport.requestKeyframe(returnedHandle))) {
                        keyframeRequested.set(false)
                    }
                    lastKeyframe = now
                }
                var received = false
                repeat(3) {
                    if (!stopping.get()) {
                        transport.pollFrame(returnedHandle)?.let { bytes ->
                            received = true
                            val frame = parseDesktopNativeFramePacket(bytes, owner.streamGeneration)
                            val current = decoder
                            val visible = context.get().visible
                            if (current == null || !visible ||
                                frame.nativeQueueAgeNanos == null || frame.nativeQueueAgeNanos > 80_000_000
                            ) {
                                val cause = when {
                                    current == null -> DesktopPauseCause.DECODER_UNAVAILABLE
                                    !visible -> DesktopPauseCause.HIDDEN
                                    frame.nativeQueueAgeNanos == null -> DesktopPauseCause.NATIVE_TIME_UNKNOWN
                                    else -> DesktopPauseCause.NATIVE_QUEUE_STALE
                                }
                                recoverVideoGap(cause = cause)
                            } else {
                                val admitted = synchronized(pictureLock) {
                                    if (!frame.contiguous && !mediaGap) {
                                        pauseForVideo("Control paused while the desktop video recovers", DesktopPauseCause.NONCONTIGUOUS_FRAME)
                                    }
                                    current.submit(owner, frame.accessUnit, frame.presentationTimeUs,
                                        frame.contiguous && !mediaGap).also {
                                        if (it == FrameAdmission.Dropped || it == FrameAdmission.Closed) {
                                            recoverVideoGap(forceDecoderRestart = true, cause = DesktopPauseCause.DECODER_REJECTED_FRAME)
                                        } else if (current.recoveryEpoch() != pictureDecoderEpoch) {
                                            pauseForVideo("Control paused while the desktop video recovers", DesktopPauseCause.DECODER_EPOCH_CHANGED)
                                        }
                                    }
                                }
                                mediaGap = admitted != FrameAdmission.Accepted
                                if (mediaGap) keyframeRequested.set(true)
                                if (admitted == FrameAdmission.Invalid || admitted == FrameAdmission.WrongOwner) {
                                    error("Invalid desktop media")
                                }
                            }
                        }
                    }
                }
                if (!received) LockSupport.parkNanos(8_000_000)
            }
        } catch (_: Exception) {
            terminalFailure.compareAndSet(null, "The desktop connection stopped. Reconnect to try again.")
            requestStop(terminalFailure.get())
        } finally {
            stopping.set(true)
            closeOwnedResources()
        }
    }

    private fun readStatus(nativeHandle: String) {
        val sampledControlEpoch = synchronized(pictureLock) {
            controlRequestEpoch.get().takeIf { resumeDispatchedEpoch.get() == it }
        }
        val status = json(transport.status(nativeHandle))
        val actualOwner = status.getJSONObject("owner")
        check(actualOwner.getString("account_id") == owner.accountId &&
            actualOwner.getLong("account_generation") == owner.accountGeneration &&
            actualOwner.getString("stream_id") == owner.streamId &&
            actualOwner.getLong("stream_generation") == owner.streamGeneration &&
            actualOwner.getString("provider_generation") == providerGeneration) { "Desktop owner changed" }
        if (!status.isNull("error")) {
            requestStop("The remote desktop session stopped. Reconnect to try again.")
            return
        }
        check(DesktopRoute.fromWire(status.getString("requested_route")) == request.route) {
            "Desktop route changed during the session"
        }
        val activeRoute = if (status.isNull("active_route")) null
            else DesktopRoute.fromWire(status.getString("active_route")).also {
                check(it == request.route) { "Desktop route changed without a new request" }
            }
        when (status.getString("state")) {
            "negotiating", "connected" -> Unit
            "closed" -> { requestStop(null); return }
            "failed" -> error("Native desktop session failed")
            else -> error("Unknown native desktop session state")
        }
        val nextCapabilities = Capabilities(
            status.getBoolean("control_permitted"), status.getBoolean("control_ready"),
            status.optBoolean("committed_text", false), status.optBoolean("key_repeat", false),
            status.getBoolean("control_active"),
        )
        if (!status.isNull("video") && status.has("video")) {
            val raw = status.getJSONObject("video")
            val nextVideo = Video(raw.getInt("width"), raw.getInt("height"), raw.getInt("fps"),
                byteArray(raw, "sps_annex_b"), byteArray(raw, "pps_annex_b"))
            nextVideo.decoderFormat() // Validate negotiated bounds before making any decoder.
            if (video?.matches(nextVideo) != true) {
                surfaceRevision.incrementAndGet()
                pauseForVideo("Control paused while the desktop size changes", DesktopPauseCause.FORMAT_CHANGED)
                video = nextVideo
                ui.post {
                    if (!stopping.get()) {
                        mutableState.update { it.copy(width = nextVideo.width, height = nextVideo.height) }
                    }
                }
            }
        }
        var activateInputEpoch: Long? = null
        val remotePaused = synchronized(pictureLock) {
            // A status read started before this local Resume cannot acknowledge it.
            val currentCapabilities = nextCapabilities.copy(active = nextCapabilities.active &&
                sampledControlEpoch != null && sampledControlEpoch == controlRequestEpoch.get() &&
                resumeDispatchedEpoch.get() == sampledControlEpoch)
            val previousCapabilities = capabilities.getAndSet(currentCapabilities)
            val paused = previousCapabilities.active && !currentCapabilities.active && controlIntent.get()
            if (paused) {
                controlIntent.set(false)
                invalidateControlAcknowledgement()
                inputQueue.offer(owner, listOf(DesktopInputEvent.ReleaseAll))
            }
            val pictureCurrent = videoControlGate.snapshot().controlAllowed && !stopping.get()
            val active = controlIntent.get() && currentCapabilities.active && pictureCurrent
            val pending = controlIntent.get() && !active && pictureCurrent &&
                currentCapabilities.permitted && currentCapabilities.ready
            // The worker may observe ACK before the UI's Resume callback records
            // intent. Reattempt the idempotent facade activation on current ACK;
            // published UI state alone is not proof that the facade consumed it.
            if (active) activateInputEpoch = controlRequestEpoch.get()
            controlActive.set(active)
            mutableState.update {
                it.copy(
                    phase = if (status.getString("state") == "connected" &&
                        it.phase == DesktopViewerPhase.Connecting) DesktopViewerPhase.WaitingForFrame else it.phase,
                    controlGranted = currentCapabilities.permitted && currentCapabilities.ready,
                    controlActive = active, controlPending = pending,
                    controlStatus = when {
                        paused -> "Remote control paused; resume to continue"
                        active -> "Keyboard and mouse active; Ctrl+Alt+Esc pauses control"
                        pending -> "Requesting keyboard and mouse control..."
                        else -> it.controlStatus
                    },
                    activeRoute = activeRoute,
                    receiveToRenderMs = decoder?.snapshot()?.lastReceiveToRenderNanos?.div(1_000_000.0),
                )
            }
            paused
        }
        if (remotePaused) {
            pauseDiagnostics.note(DesktopPauseCause.REMOTE_PAUSE)
            ui.post {
                input.pause("Remote control paused; resume to continue")
                refreshInputContext()
            }
        }
        activateInputEpoch?.let { acknowledgedEpoch -> ui.post {
            synchronized(pictureLock) {
                if (controlRequestEpoch.get() == acknowledgedEpoch && controlIntent.get() &&
                    capabilities.get().active && videoControlGate.snapshot().controlAllowed && !stopping.get()) {
                    input.acknowledgeResume(owner)
                }
            }
        } }
        scheduleInputRefresh()
    }

    private fun reconcileSurface() {
        val desiredSurface = surface.get().takeIf { context.get().visible && it?.isValid == true }
        val desiredVideo = video
        val desiredRevision = surfaceRevision.get()
        val old = decoder
        if (old != null && (desiredRevision != decoderSurfaceRevision || desiredSurface !== decoderSurface ||
                desiredVideo == null || decoderVideo?.matches(desiredVideo) != true)) {
            val pauseReason = if (desiredSurface === decoderSurface && desiredVideo != null &&
                decoderVideo?.matches(desiredVideo) == true) videoPauseReason.get()
                else "Control paused while the desktop view changes"
            pauseForVideo(pauseReason, DesktopPauseCause.SURFACE_CHANGED)
            decoderGeneration.incrementAndGet()
            old.stop()
            check(old.awaitStopped(2_000)) { "The prior decoder is still closing" }
            check(old.shutdownError() == null) { "The prior decoder did not close cleanly" }
            decoder = null
            decoderSurface = null
            decoderSurfaceRevision = -1
            decoderVideo = null
            mediaGap = true
            mutableState.update { if (!stopping.get()) it.copy(phase = DesktopViewerPhase.WaitingForFrame) else it }
        }
        if (decoder == null && desiredSurface != null && desiredVideo != null && !stopping.get()) {
            val generation = decoderGeneration.incrementAndGet()
            decoderSurface = desiredSurface
            decoderSurfaceRevision = desiredRevision
            decoderVideo = desiredVideo
            synchronized(pictureLock) { pictureDecoderEpoch = -1L }
            mediaGap = true
            closeResult.set(closeResult.get().copy(decoderJoined = false))
            decoder = decoderFactory.create(owner, desiredVideo.decoderFormat(), desiredSurface) { expected, event ->
                synchronized(pictureLock) {
                    if (expected == owner && !stopping.get() && decoderGeneration.get() == generation &&
                        surfaceRevision.get() == desiredRevision && surface.get() === desiredSurface &&
                        decoderSurface === desiredSurface) {
                        when (event) {
                            is DesktopDecoderEvent.Ready -> {
                                if (event.recoveryEpoch >= pictureDecoderEpoch &&
                                    decoder?.recoveryEpoch()?.let { it == event.recoveryEpoch } != false) {
                                    pictureDecoderEpoch = event.recoveryEpoch
                                    pauseForVideo("Control paused while waiting for a fresh desktop frame", DesktopPauseCause.DECODER_READY)
                                    mutableState.update { it.copy(codecLabel = event.codecName) }
                                }
                            }
                            is DesktopDecoderEvent.FirstOutputSubmitted -> {
                                if (event.recoveryEpoch == pictureDecoderEpoch &&
                                    decoder?.withCurrentEpoch(event.recoveryEpoch) {
                                        videoControlGate.noteOutput(videoControlGate.snapshot().epoch)
                                    } == true) {
                                    val picture = videoControlGate.snapshot()
                                    mutableState.update { it.copy(phase = DesktopViewerPhase.Playing,
                                        controlConfirmationEpoch = picture.manualConfirmationEpoch) }
                                }
                            }
                            is DesktopDecoderEvent.FirstFrame -> {
                                if (event.recoveryEpoch == pictureDecoderEpoch &&
                                    decoder?.withCurrentEpoch(event.recoveryEpoch) {
                                        videoControlGate.confirmRendered(videoControlGate.snapshot().epoch)
                                    } == true) {
                                    mutableState.update { it.copy(controlConfirmationEpoch = null) }
                                    scheduleInputRefresh()
                                }
                            }
                            is DesktopDecoderEvent.KeyframeRequired -> {
                                if (event.recoveryEpoch >= pictureDecoderEpoch &&
                                    decoder?.recoveryEpoch()?.let { it == event.recoveryEpoch } != false) {
                                    pictureDecoderEpoch = event.recoveryEpoch
                                    pauseForVideo("Control paused while waiting for a fresh desktop frame", DesktopPauseCause.KEYFRAME_REQUIRED)
                                    keyframeRequested.set(true)
                                    wake()
                                }
                            }
                            is DesktopDecoderEvent.Failed -> requestStop(event.message)
                        }
                    }
                }
            }
        }
    }

    private fun drainInput(nativeHandle: String) {
        repeat(16) {
            if (stopping.get()) return
            if (pendingInput?.epoch != inputQueue.epoch()) pendingInput = null
            val packet = pendingInput ?: inputQueue.poll()?.also { pendingInput = it } ?: return
            if (packet.epoch != inputQueue.epoch()) { pendingInput = null; return }
            val type = json(packet.payload).getString("type")
            val response = if (type == "release_all") transport.control(nativeHandle, false) else {
                if (!capabilities.get().ready) return
                synchronized(pictureLock) {
                    videoControlGate.withCurrentPicture {
                        decoder?.withCurrentEpoch(pictureDecoderEpoch) {
                            if (packet.epoch != inputQueue.epoch() ||
                                (type != "resume" && !controlActive.get())) null
                            else if (type == "resume") transport.control(nativeHandle, true).also {
                                if (queued(it)) resumeDispatchedEpoch.set(controlRequestEpoch.get())
                            }
                            else transport.input(nativeHandle, packet.payload)
                        }
                    }
                } ?: run {
                    // No native sequence was assigned. Never retain an old local
                    // key/pointer packet for a later recovered picture.
                    pendingInput = null
                    return
                }
            }
            if (!queued(response)) return
            pendingInput = null
        }
    }

    private fun pauseForVideo(reason: String, cause: DesktopPauseCause) {
        synchronized(pictureLock) {
            videoPauseReason.set(reason)
            if (controlIntent.get() || controlActive.get()) pauseDiagnostics.note(cause)
            videoControlGate.invalidate()
            controlActive.set(false)
            controlIntent.set(false)
            invalidateControlAcknowledgement()
            inputQueue.offer(owner, listOf(DesktopInputEvent.ReleaseAll))
            mutableState.update {
                if (stopping.get()) it else it.copy(phase = DesktopViewerPhase.WaitingForFrame,
                    controlActive = false, controlPending = false, controlStatus = reason, controlConfirmationEpoch = null)
            }
        }
        if (videoPauseQueued.compareAndSet(false, true)) ui.post {
            videoPauseQueued.set(false)
            if (stopping.get()) input.close("Desktop stopped") else input.pause(reason)
            refreshInputContext()
        }
        wake()
    }

    /** Called under pictureLock, alongside the exact local control-queue mutation. */
    private fun invalidateControlAcknowledgement() {
        controlRequestEpoch.incrementAndGet()
        resumeDispatchedEpoch.set(-1)
        capabilities.updateAndGet { it.copy(active = false) }
        controlActive.set(false)
    }

    /** Drop the old decoder owner on a native gap before any stale callback can admit input. */
    private fun recoverVideoGap(forceDecoderRestart: Boolean = false, cause: DesktopPauseCause) {
        synchronized(pictureLock) {
            if (!mediaGap || forceDecoderRestart) {
                decoderGeneration.incrementAndGet()
                surfaceRevision.incrementAndGet()
                pauseForVideo("Control paused while the desktop video recovers", cause)
                decoder?.stop()
            }
            mediaGap = true
            keyframeRequested.set(true)
        }
    }

    private fun closeOwnedResources() {
        var nativeJoined = handle == null
        var decoderJoined = decoder == null
        // A later successful decoder join must not erase a native release or
        // receipt diagnostic already consumed from the retired native handle.
        var failure = closeResult.get().failure
        fun retainFailure(message: String) {
            if (failure?.contains(message) != true) {
                failure = listOfNotNull(failure, message).joinToString(" ")
            }
        }
        terminalFailure.get()?.let(::retainFailure)
        try {
            handle?.let { nativeHandle ->
                // Never replay an uncertain input call; close the route after one final release.
                pendingInput = null
                inputQueue.closePacket()?.let {
                    runCatching { transport.control(nativeHandle, false) }
                }
                val stopped = json(transport.stop(nativeHandle))
                nativeJoined = stopped.getBoolean("joined")
                val release = stopped.optJSONObject("input_release")
                val keys = release?.optInt("unreleased_keys", 0) ?: 0
                val buttons = release?.optInt("unreleased_buttons", 0) ?: 0
                val text = release?.optInt("unreleased_transient", 0) ?: 0
                if (keys != 0 || buttons != 0 || text != 0) {
                    retainFailure("Input release could not be confirmed: $keys keys, $buttons buttons, $text text events.")
                } else if (!stopped.isNull("error")) {
                    retainFailure("The native desktop session did not close cleanly.")
                }
                if (nativeJoined) {
                    // Account/provider retirement may have completed this exact
                    // handle first. Retire our native owner only after reading its
                    // retained receipt, including release failures, then acknowledge.
                    handle = null
                    val acknowledged = runCatching {
                        json(transport.acknowledgeStop(nativeHandle)).getBoolean("acknowledged")
                    }.getOrDefault(false)
                    if (!acknowledged) {
                        retainFailure("The desktop stopped, but its completion receipt could not be acknowledged.")
                    }
                }
            }
        } catch (_: Exception) {
            nativeJoined = false
            retainFailure("The native desktop session still needs shutdown.")
        }
        decoder?.let { old ->
            decoderGeneration.incrementAndGet()
            old.stop()
            decoderJoined = old.awaitStopped(2_000)
            if (decoderJoined) decoder = null
            if (!decoderJoined || old.shutdownError() != null) retainFailure("The desktop decoder still needs shutdown.")
        }
        closeResult.set(DesktopViewerCloseResult(nativeJoined, decoderJoined, failure, workerJoined = false))
        mutableState.update {
            it.copy(
                phase = if (failure != null || !nativeJoined || !decoderJoined) DesktopViewerPhase.Failed else DesktopViewerPhase.Stopped,
                controlGranted = false, controlActive = false, controlPending = false,
                controlStatus = "Desktop stopped", error = failure,
                activeRoute = null, controlConfirmationEpoch = null,
            )
        }
        controlActive.set(false)
        controlIntent.set(false)
        ui.post { input.close("Desktop stopped") }
    }

    private fun scheduleInputRefresh() {
        if (!inputRefreshQueued.compareAndSet(false, true)) return
        ui.post { inputRefreshQueued.set(false); refreshInputContext() }
    }

    private fun refreshInputContext() {
        val current = context.get()
        val caps = capabilities.get()
        input.updateCapabilities(caps.text, caps.repeat)
        if (current.currentOwner != owner || stopping.get()) input.close("Desktop stopped")
        else {
            val pictureCurrent = videoControlGate.snapshot().controlAllowed
            input.updateContext(owner, current.visible, current.grant && caps.permitted && caps.ready &&
                pictureCurrent, unavailableReason = desktopControlUnavailableReason(
                    current.grant, caps.permitted, caps.ready, pictureCurrent, videoPauseReason.get(),
                ))
        }
    }

    private fun wake() { worker?.let { LockSupport.unpark(it) } }

    private fun requireUiThread() {
        check(Looper.myLooper() === Looper.getMainLooper()) { "Desktop view changes belong to the UI thread" }
    }

    private fun json(value: String): JSONObject {
        require(value.length <= 1024 * 1024)
        return JSONObject(value)
    }

    private fun queued(value: String): Boolean {
        val result = json(value)
        check(result.isNull("error")) { "Native desktop input was not accepted" }
        return result.getBoolean("queued")
    }

    private fun byteArray(value: JSONObject, key: String): ByteArray {
        val bytes = value.getJSONArray(key)
        require(bytes.length() in 5..65_536)
        return ByteArray(bytes.length()) { index ->
            val byte = bytes.getInt(index)
            require(byte in 0..255)
            byte.toByte()
        }
    }
}
