package com.smallthingz.centeralssh

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.text.input.TextFieldValue

/** Native command draft owned by one forward, never shared with a replacement session. */
internal class TerminalCommandInput(
    private val sendBytes: (ByteArray) -> Boolean,
    private val endStream: () -> Boolean,
    // PTY Ctrl-D is a key event; it must not turn the retained editor into a half-closed stream.
    val closesInput: Boolean = true,
) {
    var draft by mutableStateOf(TextFieldValue())
        private set
    var available by mutableStateOf(false)
        private set
    var inputEnded by mutableStateOf(false)
        private set
    var error by mutableStateOf<String?>(null)
        private set
    private var closed = false

    val canSend: Boolean get() = available && !closed && !inputEnded && draft.text.isNotEmpty()
    val canEndInput: Boolean get() = available && !closed && !inputEnded && draft.text.isEmpty()
    val canSendBlankLine: Boolean get() = canEndInput

    fun updateAvailability(value: Boolean) { available = value && !closed }

    fun edit(value: TextFieldValue): Boolean {
        if (!available || closed || inputEnded) return false
        if (value.text.encodeToByteArray().size >= MAX_INPUT_BYTES) {
            error = "The command is too large. Shorten it before sending."
            return false
        }
        draft = value
        error = null
        return true
    }

    /** Admission means queued locally, not executed remotely. Empty duplicate IME actions do nothing. */
    fun send(): Boolean {
        if (!canSend) return false
        // Text entry defines line endings here; the raw socket/CLI paths remain byte-preserving.
        val text = draft.text.replace("\r\n", "\n").replace('\r', '\n')
        val bytes = (if (text.endsWith('\n')) text else text + "\n").encodeToByteArray()
        if (!sendBytes(bytes)) {
            error = "The command could not be queued. Your draft has been kept."
            return false
        }
        draft = TextFieldValue()
        error = null
        return true
    }

    /** A separate explicit action can answer an empty prompt; an empty IME Send still does nothing. */
    fun sendBlankLine(): Boolean {
        if (!canSendBlankLine) return false
        if (!sendBytes(byteArrayOf(10))) {
            error = "The blank line could not be queued. Try again if the connection is still open."
            return false
        }
        error = null
        return true
    }

    /** End input never sends an unsent draft. The transport keeps receiving the remote tail. */
    fun endInput(): Boolean {
        if (!available || closed || inputEnded) return false
        if (draft.text.isNotEmpty()) {
            error = if (closesInput) "Send or clear the command before ending input."
                else "Send or clear the command before sending Ctrl-D."
            return false
        }
        if (!endStream()) {
            error = if (closesInput) "Input could not be ended. Try again if the connection is still open."
                else "Ctrl-D could not be queued. Try again if the connection is still open."
            return false
        }
        if (closesInput) inputEnded = true
        error = null
        return true
    }

    fun close() {
        closed = true
        available = false
    }

    private companion object { const val MAX_INPUT_BYTES = 1024 * 1024 }
}
