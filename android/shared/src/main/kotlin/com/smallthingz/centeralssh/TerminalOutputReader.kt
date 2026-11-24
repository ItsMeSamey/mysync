package com.smallthingz.centeralssh

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import org.json.JSONObject
import org.json.JSONTokener

internal data class TerminalOutputSnapshot(
    val text: String,
    val truncated: Boolean,
) {
    companion object {
        const val MAX_TEXT_UNITS = 16_384
        const val MAX_CALLBACK_UNITS = 256 * 1024

        fun decode(raw: String?): TerminalOutputSnapshot {
            require(raw != null && raw.length <= MAX_CALLBACK_UNITS)
            val outer = JSONTokener(raw)
            val json = outer.nextValue() as? String ?: error("Unavailable output")
            require(outer.nextClean() == '\u0000' && json.length <= MAX_CALLBACK_UNITS)
            val value = JSONObject(json)
            val text = value.getString("text")
            require(text.length <= MAX_TEXT_UNITS)
            require(value.getString("bufferType") in setOf("normal", "alternate"))
            val rows = value.getInt("rowsRead")
            require(rows in 0..200 && value.getInt("rowsAvailable") >= rows)
            val truncated = value.getBoolean("truncated")
            val partial = value.getBoolean("startsWrapped") || value.getBoolean("columnsTruncated")
            require(!partial || truncated)
            return TerminalOutputSnapshot(text, truncated)
        }
    }
}

/** One live renderer request; dialog dismissal/timeout never pretends evaluateJavascript was cancelled. */
internal class TerminalOutputReader(
    private val evaluate: ((String?) -> Unit) -> Boolean,
    private val scheduleTimeout: (() -> Unit) -> (() -> Unit),
) {
    var showing by mutableStateOf(false)
        private set
    var snapshot by mutableStateOf<TerminalOutputSnapshot?>(null)
        private set
    var error by mutableStateOf<String?>(null)
        private set
    var waiting by mutableStateOf(false)
        private set
    var occupied by mutableStateOf(false)
        private set
    private var active = false
    private var available = true
    private var closed = false
    private var generation = 0L
    private class Request(val generation: Long) {
        var expired = false
        var cancelTimeout: (() -> Unit)? = null
    }
    private var pending: Request? = null

    fun setActive(value: Boolean) {
        active = value
        if (!value) dismiss()
    }

    fun open() {
        if (closed || !active) return
        showing = true
        if (snapshot == null) refresh()
    }

    fun refresh() {
        if (closed || !active || !showing) return
        if (!available) {
            error = "Output is unavailable because the terminal display stopped."
            return
        }
        if (pending != null) {
            error = "The terminal is still responding. Try again when it finishes."
            return
        }
        val request = Request(++generation)
        pending = request
        occupied = true
        waiting = true
        error = null
        try {
            request.cancelTimeout = scheduleTimeout {
                if (pending === request) {
                    request.expired = true
                    if (isCurrent(request)) {
                        waiting = false
                        error = "Reading output took too long. You can close this window."
                    }
                }
            }
            if (!evaluate { raw -> completed(request, raw) }) completed(request, null)
        } catch (_: Exception) {
            completed(request, null)
        }
    }

    private fun isCurrent(request: Request): Boolean =
        !closed && active && showing && request.generation == generation

    private fun completed(request: Request, raw: String?) {
        if (pending !== request) return
        pending = null
        occupied = false
        request.cancelTimeout?.invoke()
        request.cancelTimeout = null
        if (!isCurrent(request)) {
            // A reopened dialog must never receive an old result, but its real slot is now free.
            if (!closed && active && showing) error = "Refresh to read output."
            return
        }
        waiting = false
        if (request.expired) {
            error = "That request expired. Refresh to read output again."
            return
        }
        snapshot = try {
            TerminalOutputSnapshot.decode(raw)
        } catch (_: Exception) {
            error = "Output could not be read. Refresh to try again."
            return
        }
        error = null
    }

    fun dismiss() {
        generation++
        showing = false
        snapshot = null
        error = null
        waiting = false
        pending?.cancelTimeout?.invoke()
        pending?.cancelTimeout = null
        // Keep the actual pending renderer slot until callback or renderer teardown.
    }

    fun rendererGone() {
        available = false
        generation++
        pending?.cancelTimeout?.invoke()
        pending = null
        occupied = false
        waiting = false
        snapshot = null
        if (showing) error = "Output is unavailable because the terminal display stopped."
    }

    fun close() {
        if (closed) return
        closed = true
        dismiss()
        pending = null
        occupied = false
    }
}
