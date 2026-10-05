package com.smallthingz.centeralssh

import android.annotation.SuppressLint
import android.util.Base64
import android.view.MotionEvent
import android.webkit.JavascriptInterface
import android.webkit.WebResourceRequest
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.ui.Modifier
import androidx.compose.ui.viewinterop.AndroidView

@SuppressLint("SetJavaScriptEnabled")
@Composable
fun XtermTerminalPane(
    host: String,
    port: Int,
    modifier: Modifier = Modifier,
    onClosed: (String?) -> Unit = {},
) {
    val completed = rememberUpdatedState(onClosed)
    val handle = remember(host, port) { XtermHandle() }
    DisposableEffect(handle) { onDispose { handle.close() } }
    AndroidView(
        modifier = modifier,
        factory = { context ->
            WebView(context).apply {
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
                setBackgroundColor(android.graphics.Color.rgb(0x11, 0x12, 0x14))
                webViewClient = object : WebViewClient() {
                    override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest) = true
                }
                setOnTouchListener { webView, event ->
                    if (event.action == MotionEvent.ACTION_DOWN) {
                        webView.requestFocus()
                        evaluateJavascript("terminal.focus()", null)
                    }
                    if (event.action == MotionEvent.ACTION_UP) webView.performClick()
                    false
                }
                val bridge = XtermBridge(host, port, this) { completed.value(it) }
                addJavascriptInterface(bridge, "CenteralTerminal")
                handle.webView = this
                handle.bridge = bridge
                loadUrl("file:///android_asset/xterm/index.html")
            }
        },
    )
}

private class XtermHandle {
    var webView: WebView? = null
    var bridge: XtermBridge? = null

    fun close() {
        bridge?.close()
        webView?.apply {
            removeJavascriptInterface("CenteralTerminal")
            destroy()
        }
        bridge = null
        webView = null
    }
}

private class XtermBridge(
    host: String,
    port: Int,
    private val view: WebView,
    private val onClosed: (String?) -> Unit,
) {
    @Volatile private var disposed = false
    private val output = TerminalOutputGate()
    private val transport = TerminalTransport(host, port, ::receive) { error ->
        view.post {
            if (!disposed) {
                view.evaluateJavascript("terminal.options.disableStdin = true; terminal.options.cursorBlink = false", null)
                onClosed(error?.message)
            }
        }
    }

    @JavascriptInterface
    fun connect() { transport.connect() }

    @JavascriptInterface
    fun send(payload: String) {
        try {
            require(payload.length <= 1_398_104) { "Terminal input is too large" }
            transport.send(Base64.decode(payload, Base64.DEFAULT))
        } catch (error: IllegalArgumentException) {
            view.post { if (!disposed) onClosed(error.message) }
            transport.close()
        }
    }

    @JavascriptInterface
    fun consumed(sequence: Long) {
        output.consumed(sequence)
    }

    private fun receive(bytes: ByteArray) {
        output.deliver(bytes) { chunk, sequence ->
            val payload = Base64.encodeToString(chunk, Base64.NO_WRAP)
            check(view.post {
                if (!disposed) view.evaluateJavascript("window.centeralReceive('$payload', $sequence)", null)
            }) { "The terminal view is unavailable" }
        }
    }

    fun close() {
        disposed = true
        output.close()
        transport.close()
    }
}
