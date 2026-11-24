package com.smallthingz.centeralssh

internal enum class TerminalViewFailureReason { LOAD, SCRIPT, TIMEOUT, RENDERER }

internal enum class TerminalViewStatus { STARTING, WAITING_FOR_OUTPUT, ACTIVE, CLOSED }

internal data class TerminalViewFailure(
    val reason: TerminalViewFailureReason,
    val wasReady: Boolean,
) {
    val message: String
        get() = when {
            reason == TerminalViewFailureReason.RENDERER -> "The terminal display stopped. Tap Reconnect to try again."
            wasReady -> "The terminal stopped working. Tap Reconnect to try again."
            reason == TerminalViewFailureReason.LOAD -> "Terminal files could not be loaded. Tap Reconnect to try again."
            reason == TerminalViewFailureReason.TIMEOUT -> "The terminal did not become ready. Tap Reconnect to try again."
            else -> "The terminal could not initialize. Tap Reconnect to try again."
        }
}

/** One WebView's main-thread lifecycle; transport readiness is a separate concern. */
internal class TerminalViewLifecycle(
    private val cancelTimeout: () -> Unit,
    private val connect: () -> Unit,
    private val closeResources: () -> Unit,
    private val failed: (TerminalViewFailure) -> Unit,
    private val statusChanged: (TerminalViewStatus) -> Unit = {},
    private val firstOutput: () -> Unit = {},
) {
    private enum class Phase { LOADING, READY, ENDED, FAILED, DISPOSED }
    private var phase = Phase.LOADING
    private var timerPending = true
    private var resourcesClosed = false
    private var rendererLost = false
    private var transportEstablished = false
    var status = TerminalViewStatus.STARTING
        private set

    fun ready() {
        if (phase != Phase.LOADING) return
        phase = Phase.READY
        stopTimer()
        updateStatus(TerminalViewStatus.WAITING_FOR_OUTPUT)
        if (phase == Phase.READY) connect()
    }

    /** Accept one local socket connection after this WebView became ready. */
    fun transportConnected(socketOpen: Boolean): Boolean {
        if (!socketOpen || phase != Phase.READY || transportEstablished) return false
        transportEstablished = true
        return true
    }

    /** Remote bytes arrived; this does not claim JavaScript has rendered them. */
    fun outputReceived(byteCount: Int): Boolean {
        if (phase != Phase.READY || byteCount <= 0) return false
        val first = status == TerminalViewStatus.WAITING_FOR_OUTPUT
        updateStatus(TerminalViewStatus.ACTIVE)
        if (phase != Phase.READY) return false
        if (first) firstOutput()
        return phase == Phase.READY
    }

    fun timedOut() {
        if (phase == Phase.LOADING) fail(TerminalViewFailureReason.TIMEOUT)
    }

    fun loadFailed(url: String) {
        if (url == PAGE || url == SCRIPT || url == RESIZE_SCRIPT || url == INPUT_SCRIPT || url == STYLE) {
            fail(TerminalViewFailureReason.LOAD)
        }
    }

    fun scriptFailed(source: String?, isError: Boolean) {
        if (isError && (source == PAGE || source == SCRIPT || source == RESIZE_SCRIPT || source == INPUT_SCRIPT)) {
            fail(TerminalViewFailureReason.SCRIPT)
        }
    }

    fun ended(): Boolean {
        if (phase != Phase.LOADING && phase != Phase.READY) return false
        phase = Phase.ENDED
        stopTimer()
        closeOnce()
        updateStatus(TerminalViewStatus.CLOSED)
        return true
    }

    /** A closed transcript can also lose its renderer; report that without closing resources twice. */
    fun rendererGone() {
        if (phase == Phase.DISPOSED || rendererLost) return
        rendererLost = true
        val wasReady = phase != Phase.LOADING
        phase = Phase.FAILED
        stopTimer()
        closeOnce()
        updateStatus(TerminalViewStatus.CLOSED)
        failed(TerminalViewFailure(TerminalViewFailureReason.RENDERER, wasReady))
    }

    fun dispose() {
        if (phase == Phase.DISPOSED) return
        phase = Phase.DISPOSED
        // Disposal must not send another observer update into a removed pane.
        status = TerminalViewStatus.CLOSED
        stopTimer()
        closeOnce()
    }

    private fun fail(reason: TerminalViewFailureReason) {
        if (phase != Phase.LOADING && phase != Phase.READY) return
        val failure = TerminalViewFailure(reason, phase == Phase.READY)
        phase = Phase.FAILED
        stopTimer()
        closeOnce()
        updateStatus(TerminalViewStatus.CLOSED)
        failed(failure)
    }

    private fun updateStatus(next: TerminalViewStatus) {
        if (status == next) return
        status = next
        statusChanged(next)
    }

    private fun stopTimer() {
        if (!timerPending) return
        timerPending = false
        cancelTimeout()
    }

    private fun closeOnce() {
        if (resourcesClosed) return
        resourcesClosed = true
        closeResources()
    }

    companion object {
        const val PAGE = "file:///android_asset/xterm/index.html"
        const val SCRIPT = "file:///android_asset/xterm/xterm.js"
        const val RESIZE_SCRIPT = "file:///android_asset/xterm/resize-output.js"
        const val INPUT_SCRIPT = "file:///android_asset/xterm/terminal-key-encoder.js"
        const val STYLE = "file:///android_asset/xterm/xterm.css"
    }
}
