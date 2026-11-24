package com.smallthingz.centeralssh

import android.annotation.SuppressLint
import android.app.Application
import android.content.MutableContextWrapper
import android.view.ViewGroup
import android.widget.FrameLayout
import android.os.Handler
import android.os.Looper
import android.util.Base64
import android.view.View
import android.webkit.ConsoleMessage
import android.webkit.JavascriptInterface
import android.webkit.RenderProcessGoneDetail
import android.webkit.WebChromeClient
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.luminance
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.TextUnitType
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import org.json.JSONObject
import java.util.UUID

@Composable
internal fun XtermTerminalPane(
    session: XtermSession,
    modifier: Modifier = Modifier,
    active: Boolean = true,
) {
    val colors = MaterialTheme.colorScheme
    val typography = MaterialTheme.typography.bodyMedium
    val localDensity = LocalDensity.current
    val fontSize = with(localDensity) {
        (if (typography.fontSize.type == TextUnitType.Sp) typography.fontSize else 15.sp).toPx() / density
    }
    val lineHeight = if (typography.lineHeight.type == TextUnitType.Sp) with(localDensity) {
        (typography.lineHeight.toPx() / density / fontSize).coerceAtLeast(1f)
    } else 1.18f
    val appearance = TerminalAppearance(
        background = colors.surface.toArgb(),
        foreground = colors.onSurface.toArgb(),
        accent = colors.primary.toArgb(),
        selection = colors.secondaryContainer.toArgb(),
        dark = colors.surface.luminance() < colors.onSurface.luminance(),
        fontSize = fontSize,
        lineHeight = lineHeight,
        fontWeight = typography.fontWeight?.weight ?: 400,
    )
    Box(modifier.background(colors.surface)) {
        AndroidView(
            modifier = Modifier.matchParentSize(),
            factory = { context -> FrameLayout(context) },
            update = { host ->
                session.setAppearance(appearance)
                session.attach(host, active)
            },
            onReset = null,
            onRelease = { host -> session.detach(host) },
        )
        val statusMessage = if (session.rendererLost) {
            "Terminal output is unavailable after the display stopped."
        } else when (session.status) {
            TerminalViewStatus.STARTING -> "Starting terminal…"
            TerminalViewStatus.WAITING_FOR_OUTPUT -> "Waiting for remote output…"
            TerminalViewStatus.ACTIVE, TerminalViewStatus.CLOSED -> null
        }
        statusMessage?.takeIf { active }?.let {
            Text(it, color = colors.onSurface, style = typography,
                modifier = Modifier.align(Alignment.Center).padding(16.dp))
        }
    }
}

/** The actual WebView, transcript and transport outlive their temporary Activity host. */
@SuppressLint("SetJavaScriptEnabled")
internal class XtermSession(
    private val application: Application,
    forward: LocalForward,
    callbacks: TerminalPaneCallbacks,
) : TerminalPaneResource {
    private val terminalProtocol = TerminalProtocol.fromAdvertisement(forward.terminalProtocol)
    val isPty: Boolean get() = terminalProtocol == TerminalProtocol.PTY_V1
    private val context = MutableContextWrapper(application)
    private var webView: WebView? = WebView(context)
    private var bridge: XtermBridge? = null
    private var closed = false
    private var started = false
    private var activeHost = false
    private var interactiveHost: Any = this
    private var interactiveEnabled = false
    private var interactiveAllowed: () -> Boolean = { false }
    val commandInput = TerminalCommandInput(
        sendBytes = { bytes -> bridge?.sendCommand(bytes) == true },
        endStream = {
            if (isPty) bridge?.sendCommand(byteArrayOf(4)) == true else bridge?.endInput() == true
        },
        closesInput = !isPty,
    )
    override val unsentCommand: String get() = commandInput.draft.text
    override val pendingSnapshot: TerminalPendingSnapshot?
        get() = if (!isPty) null else TerminalPendingSnapshot(
            interactiveInput.queue.pendingInput(), interactiveInput.retainedDraft).takeUnless { it.isEmpty }
    var rendererLost by mutableStateOf(false)
        private set
    var status by mutableStateOf(TerminalViewStatus.STARTING)
        private set
    private val readerHandler = Handler(Looper.getMainLooper())
    val outputReader = TerminalOutputReader(
        evaluate = ::readOutput,
        scheduleTimeout = { action ->
            val timeout = Runnable { action() }
            check(readerHandler.postDelayed(timeout, 5_000))
            val cancel: () -> Unit = { readerHandler.removeCallbacks(timeout) }
            cancel
        },
    )

    private val interactiveDelivery = TerminalInputDelivery(
        evaluate = ::evaluateInput,
        scheduleTimeout = { action ->
            val timeout = Runnable { action() }
            check(readerHandler.postDelayed(timeout, 5_000))
            val cancel: () -> Unit = { readerHandler.removeCallbacks(timeout) }
            cancel
        },
        allowed = { interactiveAvailable() },
        send = { bytes -> bridge?.sendCommand(bytes) == true },
        encodeAction = ::terminalInputJson,
    )
    val interactiveInput: TerminalInteractiveInput get() = interactiveDelivery.input

    /** The supplied guard is read again at transport admission, not only during composition. */
    fun updateInteractiveHost(host: Any, enabled: Boolean, allowed: () -> Boolean) {
        interactiveHost = host
        interactiveEnabled = enabled
        interactiveAllowed = allowed
        updateInteractiveAvailability()
    }

    fun releaseInteractiveHost(host: Any) {
        if (interactiveHost !== host) return
        interactiveEnabled = false
        interactiveAllowed = { false }
        interactiveDelivery.updateHost(host, false)
    }

    fun discardInteractiveInput() {
        interactiveDelivery.discardPending()
        interactiveInput.discardRetainedDraft()
    }

    fun scrollOutput(up: Boolean): Boolean {
        val view = webView ?: return false
        if (closed || rendererLost || !activeHost || !interactiveAllowed()) return false
        return try {
            val pages = if (up) -1 else 1
            view.evaluateJavascript("terminal.scrollPages($pages)", null)
            true
        } catch (_: RuntimeException) {
            false
        }
    }

    private fun interactiveAvailable(): Boolean = isPty && !closed && !rendererLost && activeHost &&
        interactiveEnabled && interactiveAllowed() && bridge?.acceptsInput() == true

    private fun updateInteractiveAvailability() {
        interactiveDelivery.updateHost(interactiveHost, interactiveAvailable())
    }

    private fun evaluateInput(script: String, completed: (Boolean?) -> Unit): Boolean {
        val view = webView ?: return false
        if (closed || rendererLost) return false
        view.evaluateJavascript(script) { value ->
            completed(if (!closed && webView === view) when (value) {
                "true" -> true
                "false" -> false
                else -> null
            } else null)
        }
        return true
    }

    init {
        val webView = checkNotNull(this.webView)
        try {
            webView.apply {
            settings.javaScriptEnabled = true
            settings.domStorageEnabled = false
            settings.allowFileAccess = true
            settings.allowContentAccess = false
            settings.blockNetworkLoads = true
            WebView.setWebContentsDebuggingEnabled(
                context.applicationInfo.flags and
                    android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE != 0,
            )
            isFocusable = true
            isFocusableInTouchMode = true
            setBackgroundColor(android.graphics.Color.TRANSPARENT)
            val bridge = XtermBridge(
                forward.host, forward.port, this, terminalProtocol,
                onStatusChanged = { status = it; updateCommandAvailability() },
                onEstablished = { updateCommandAvailability(); callbacks.established() },
                onFirstOutput = callbacks.firstOutput,
                onViewFailed = callbacks.failed,
                onClosed = callbacks.ended,
                onPageReady = interactiveDelivery::pageReady,
                onInput = { token, id, bytes -> interactiveDelivery.commit(token, id, bytes) },
            )
            this@XtermSession.bridge = bridge
            webViewClient = object : WebViewClient() {
                override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest) = true

                override fun onReceivedError(view: WebView, request: WebResourceRequest, error: WebResourceError) {
                    bridge.loadFailed(request.url.toString())
                }

                override fun onRenderProcessGone(view: WebView, detail: RenderProcessGoneDetail): Boolean {
                    this@XtermSession.rendererGone(view)
                    return true
                }
            }
            webChromeClient = object : WebChromeClient() {
                override fun onConsoleMessage(message: ConsoleMessage): Boolean {
                    // Never retain console text: it can contain terminal output or credentials.
                    bridge.scriptFailed(message.sourceId(), message.messageLevel() == ConsoleMessage.MessageLevel.ERROR)
                    return true
                }
            }
            addJavascriptInterface(bridge, "CenteralTerminal")
            }
        } catch (failure: Exception) {
            bridge?.close()
            bridge = null
            releaseView()
            throw failure
        }
    }

    override fun start() {
        if (closed || started) return
        started = true
        bridge?.load()
    }

    /** Raw PTY input still requires the current host/account UI admission at its caller. */
    fun sendPtyInput(bytes: ByteArray): Boolean = isPty && bridge?.sendCommand(bytes) == true

    fun setAppearance(appearance: TerminalAppearance) {
        if (closed) return
        webView?.setBackgroundColor(appearance.background)
        bridge?.setAppearance(appearance)
    }

    fun attach(host: FrameLayout, active: Boolean) {
        if (closed) return
        outputReader.setActive(active)
        val webView = webView ?: return
        if (webView.parent !== host) {
            (webView.parent as? ViewGroup)?.removeView(webView)
            context.baseContext = host.context
            host.addView(webView, FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        }
        setActive(active)
    }

    fun detach(host: FrameLayout) {
        // An old AndroidView may release after the new Activity has already attached.
        val webView = webView ?: return
        if (closed || webView.parent !== host) return
        activeHost = false
        commandInput.updateAvailability(false)
        updateInteractiveAvailability()
        bridge?.setActive(false)
        webView.clearFocus()
        host.removeView(webView)
        context.baseContext = application
    }

    private fun updateCommandAvailability() {
        commandInput.updateAvailability(activeHost && !closed &&
            status != TerminalViewStatus.STARTING && status != TerminalViewStatus.CLOSED &&
            bridge?.acceptsInput() == true)
        updateInteractiveAvailability()
    }

    private fun setActive(active: Boolean) {
        activeHost = active
        val bridge = bridge ?: return
        val webView = webView ?: return
        bridge.setActive(active)
        updateCommandAvailability()
        webView.apply {
            visibility = if (active) View.VISIBLE else View.INVISIBLE
            isEnabled = active
            val canFocus = bridge.canReadOutput()
            isFocusable = canFocus
            isFocusableInTouchMode = canFocus
            importantForAccessibility = if (active) View.IMPORTANT_FOR_ACCESSIBILITY_AUTO
                else View.IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
            if (!canFocus) clearFocus()
        }
    }

    private fun rendererGone(view: WebView) {
        if (webView !== view) return
        // Clear retained references before failure callbacks can remove/rebind this pane.
        val ownedBridge = bridge
        bridge = null
        webView = null
        rendererLost = true
        commandInput.close()
        interactiveDelivery.close()
        outputReader.rendererGone()
        try {
            ownedBridge?.rendererGone()
        } finally {
            destroyView(view)
        }
    }

    private fun readOutput(completed: (String?) -> Unit): Boolean {
        val view = webView ?: return false
        val bridge = bridge ?: return false
        if (closed || !bridge.canReadOutput()) return false
        return try {
            view.evaluateJavascript(
                "(function(){try{return JSON.stringify(window.centeralReadOutput(terminal));}catch(_){return null;}})()",
            ) { raw ->
                completed(if (!closed && webView === view) raw else null)
            }
            true
        } catch (_: RuntimeException) {
            false
        }
    }

    private fun destroyView(view: WebView) {
        (view.parent as? ViewGroup)?.removeView(view)
        context.baseContext = application
        if (!rendererLost) view.removeJavascriptInterface("CenteralTerminal")
        view.destroy()
    }

    private fun releaseView() {
        val view = webView ?: return
        webView = null
        destroyView(view)
    }

    override fun close() {
        if (closed) return
        closed = true
        commandInput.close()
        interactiveDelivery.close()
        outputReader.close()
        bridge?.close()
        bridge = null
        releaseView()
    }
}

private class XtermBridge(
    host: String,
    port: Int,
    private val view: WebView,
    private val terminalProtocol: TerminalProtocol,
    private val onStatusChanged: (TerminalViewStatus) -> Unit,
    private val onEstablished: () -> Unit,
    private val onFirstOutput: () -> Unit,
    private val onViewFailed: (TerminalViewFailure) -> Unit,
    private val onClosed: (String?) -> Unit,
    private val onPageReady: () -> Unit,
    private val onInput: (String, Long, ByteArray) -> Unit,
) {
    @Volatile private var disposed = false
    @Volatile private var dispatchFailed = false
    @Volatile private var active = false
    @Volatile private var resourcesClosed = false
    private var inputEnded = false
    private var pageReady = false
    private val replyToken = UUID.randomUUID().toString()
    private var initialSize = TerminalSize(80, 24)
    private val output = TerminalOutputGate()
    private val mainHandler = Handler(Looper.getMainLooper())
    private val transport = TerminalTransport(
        host, port,
        received = ::receive,
        ended = { error -> transportEnded(error?.message) },
        connected = { transportEstablished() },
        protocol = terminalProtocol,
    )
    private val geometry = TerminalGeometryState(transport::resize)
    private val startupTimeout: Runnable = Runnable {
        if (!disposed && !dispatchFailed) lifecycle.timedOut()
    }
    private val lifecycle: TerminalViewLifecycle = TerminalViewLifecycle(
        cancelTimeout = { mainHandler.removeCallbacks(startupTimeout) },
        connect = { transport.connect(initialSize) },
        closeResources = { resourcesClosed = true; geometry.close(); output.close(); transport.close() },
        failed = onViewFailed,
        statusChanged = onStatusChanged,
        firstOutput = { if (!disposed && !dispatchFailed) onFirstOutput() },
    )

    private val appearance = TerminalAppearanceDelivery { value ->
        try {
            view.evaluateJavascript("window.centeralSetAppearance(" + value.json() + ")", null)
        } catch (_: RuntimeException) {
            lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
        }
    }

    fun setAppearance(value: TerminalAppearance) {
        if (!disposed && !dispatchFailed) appearance.update(value)
    }

    fun setActive(value: Boolean) {
        active = value
        geometry.setActive(value)
    }

    fun acceptsInput(): Boolean = active && !disposed && !dispatchFailed && !resourcesClosed && !inputEnded &&
        transport.isConnected()

    // EOF disables input but a healthy retained display remains readable.
    fun canReadOutput(): Boolean = active && !disposed && !dispatchFailed

    /** Called on the main thread after the bridge and error listeners are installed. */
    fun load() {
        if (!mainHandler.postDelayed(startupTimeout, 15_000)) {
            lifecycle.timedOut()
            return
        }
        try {
            view.loadUrl(TerminalViewLifecycle.PAGE)
        } catch (_: RuntimeException) {
            lifecycle.loadFailed(TerminalViewLifecycle.PAGE)
        }
    }

    fun loadFailed(url: String) {
        if (!disposed && !dispatchFailed) lifecycle.loadFailed(url)
    }

    fun scriptFailed(source: String?, isError: Boolean) {
        if (!disposed && !dispatchFailed) lifecycle.scriptFailed(source, isError)
    }

    private fun dispatch(action: () -> Unit) {
        if (disposed || dispatchFailed) return
        if (!mainHandler.post { if (!disposed && !dispatchFailed) action() }) {
            dispatchFailed = true
            // A rejected post may originate on a worker. retained WebView disposal stays on main.
            output.close()
            transport.close()
        }
    }

    @JavascriptInterface
    fun protocol(): String = if (terminalProtocol == TerminalProtocol.PTY_V1)
        TerminalStreamCodec.PROTOCOL else "legacy"

    @JavascriptInterface
    fun ready(columns: Int, rows: Int) { dispatch {
        if (pageReady) return@dispatch
        val size = runCatching { TerminalSize(columns, rows) }.getOrElse {
            lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
            return@dispatch
        }
        initialSize = size
        pageReady = true
        geometry.started(size)
        appearance.pageReady()
        // Protocol query replies belong to this exact live session, even before input gains focus.
        if (terminalProtocol == TerminalProtocol.PTY_V1) {
            try {
                view.evaluateJavascript("window.centeralSetReplyLease(" + JSONObject.quote(replyToken) + ")") { result ->
                    if (!disposed && !dispatchFailed && !resourcesClosed) {
                        if (result == "true") { onPageReady(); lifecycle.ready() }
                        else lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
                    }
                }
            } catch (_: RuntimeException) {
                lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
                return@dispatch
            }
        } else {
            onPageReady()
            lifecycle.ready()
        }
    } }

    @JavascriptInterface
    fun resize(columns: Int, rows: Int) { dispatch {
        if (!pageReady || resourcesClosed || terminalProtocol != TerminalProtocol.PTY_V1)
            return@dispatch
        val size = runCatching { TerminalSize(columns, rows) }.getOrElse {
            lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
            return@dispatch
        }
        geometry.update(size)
    } }

    /** Input reaches here only after native command or session-bound interactive admission. */
    fun sendCommand(bytes: ByteArray): Boolean = acceptsInput() && transport.send(bytes)

    @JavascriptInterface
    fun commitInput(token: String, id: String, payload: String) { dispatch {
        val sequence = id.toLongOrNull()?.takeIf { it > 0 && it.toString() == id } ?: return@dispatch
        val bytes = decodeInput(payload) ?: return@dispatch
        if (terminalProtocol == TerminalProtocol.PTY_V1) onInput(token, sequence, bytes)
    } }

    @JavascriptInterface
    fun replyInput(token: String, payload: String) { dispatch {
        val bytes = decodeInput(payload) ?: return@dispatch
        if (terminalProtocol == TerminalProtocol.PTY_V1 && token == replyToken &&
            !resourcesClosed && !disposed && !dispatchFailed && transport.isConnected() && !transport.send(bytes)) {
            transport.close()
            transportEnded("The terminal could not send a protocol response. Reconnect to continue.")
        }
    } }

    private fun decodeInput(payload: String): ByteArray? {
        if (payload.isEmpty() || payload.length > 87_384) return null
        return runCatching { Base64.decode(payload, Base64.NO_WRAP) }.getOrNull()
            ?.takeIf { it.isNotEmpty() && it.size <= 65_536 }
    }

    fun endInput(): Boolean {
        if (!acceptsInput() || !transport.endInput()) return false
        if (terminalProtocol == TerminalProtocol.LEGACY) inputEnded = true
        return true
    }

    @JavascriptInterface
    fun consumed(sequence: Long) {
        output.consumed(sequence)
    }

    private fun transportEstablished() {
        dispatch { if (lifecycle.transportConnected(transport.isConnected())) onEstablished() }
    }

    private fun transportEnded(error: String?) {
        dispatch {
            if (lifecycle.ended()) {
                try {
                    view.evaluateJavascript("if (typeof window.centeralSetReplyLease === 'function') window.centeralSetReplyLease(null); if (typeof terminal !== 'undefined') { terminal.options.disableStdin = true; terminal.options.cursorBlink = false; }", null)
                } catch (_: RuntimeException) {
                    // Native closure controls must remain available if JavaScript is unavailable.
                }
                onClosed(error)
            }
        }
    }

    private fun receive(bytes: ByteArray) {
        if (bytes.isEmpty()) return
        output.deliver(bytes) { chunk, sequence ->
            val payload = Base64.encodeToString(chunk, Base64.NO_WRAP)
            check(mainHandler.post {
                if (!disposed && !dispatchFailed && lifecycle.outputReceived(chunk.size)) {
                    try {
                        view.evaluateJavascript("window.centeralReceive('$payload', $sequence)", null)
                    } catch (_: RuntimeException) {
                        lifecycle.scriptFailed(TerminalViewLifecycle.PAGE, true)
                    }
                }
            }) { "The terminal view is unavailable" }
        }
    }

    /** Renderer loss is terminal even for an EOF transcript; queued work must not touch its view. */
    fun rendererGone() {
        if (disposed) return
        disposed = true
        appearance.close()
        lifecycle.rendererGone()
    }

    /** Main-thread retained-owner disposal owns the WebView; worker fallback only closes transport/gate. */
    fun close() {
        disposed = true
        appearance.close()
        lifecycle.dispose()
    }
}

private fun terminalInputJson(action: TerminalInputAction): String = JSONObject().apply {
    when (action) {
        is TerminalInputAction.Commit -> { put("type", "commit"); put("text", action.text) }
        is TerminalInputAction.Paste -> { put("type", "paste"); put("text", action.text) }
        is TerminalInputAction.Key -> {
            put("type", "key"); put("key", action.key); put("keyCode", action.keyCode)
            put("shift", action.shift); put("ctrl", action.ctrl); put("alt", action.alt)
            put("meta", action.meta); put("repeat", action.repeat)
        }
    }
}.toString()
