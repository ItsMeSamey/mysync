package com.smallthingz.centeral.desktop

import java.util.concurrent.atomic.AtomicInteger

/** Describes the existing gate; this function does not admit input. */
internal fun desktopControlUnavailableReason(
    callerGranted: Boolean,
    remotePermitted: Boolean,
    controlReady: Boolean,
    pictureCurrent: Boolean,
    videoPauseReason: String,
): String = when {
    !remotePermitted -> "Control permission unavailable"
    !controlReady -> "Waiting for the control connection"
    !pictureCurrent -> videoPauseReason
    !callerGranted -> "Waiting for control availability"
    else -> "Control permission unavailable" // Unused while the unchanged gate is open.
}

/** Static QA diagnostics only: no identity, input, message or credential fields. */
internal enum class DesktopPauseCause {
    SURFACE_CHANGED,
    HIDDEN,
    DECODER_UNAVAILABLE,
    NATIVE_TIME_UNKNOWN,
    NATIVE_QUEUE_STALE,
    NONCONTIGUOUS_FRAME,
    DECODER_REJECTED_FRAME,
    DECODER_EPOCH_CHANGED,
    FORMAT_CHANGED,
    DECODER_READY,
    KEYFRAME_REQUIRED,
    REMOTE_PAUSE,
}

internal class DesktopPauseDiagnostics(
    private val enabled: Boolean,
    private val emit: (DesktopPauseCause) -> Unit,
) {
    private val remaining = AtomicInteger(32)

    fun note(cause: DesktopPauseCause) {
        if (!enabled || remaining.getAndUpdate { (it - 1).coerceAtLeast(0) } <= 0) return
        // Diagnostics must never interrupt the normal pause/release operation.
        runCatching { emit(cause) }
    }
}
