package com.smallthingz.centeralssh

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import java.util.ArrayDeque
import java.util.UUID

internal sealed interface TerminalInputAction {
    data class Commit(val text: String) : TerminalInputAction {
        override fun toString() = "Commit(chars=${text.length})"
    }
    data class Paste(val text: String) : TerminalInputAction {
        override fun toString() = "Paste(chars=${text.length})"
    }
    data class Key(
        val key: String,
        val keyCode: Int,
        val shift: Boolean = false,
        val ctrl: Boolean = false,
        val alt: Boolean = false,
        val meta: Boolean = false,
        val repeat: Boolean = false,
    ) : TerminalInputAction
}

/** Reference identity is the native admission token; token is its JSON-safe page counterpart. */
internal class TerminalInputLease internal constructor(val token: String = UUID.randomUUID().toString())
internal enum class TerminalInputResult { Accepted, Rejected, Unknown }
internal enum class TerminalPendingStatus { Queued, Dispatched, Rejected, Unknown }
internal data class TerminalPendingInput(
    val id: Long,
    val action: TerminalInputAction,
    val status: TerminalPendingStatus,
    val canRetry: Boolean,
)
internal data class TerminalInputQueueState(
    val lease: TerminalInputLease? = null,
    val pending: Int = 0,
    val error: String? = null,
    val canAccept: Boolean = false,
    val canRetry: Boolean = false,
)

/** One session owns every action until a matching acknowledgement or explicit discard. */
internal class TerminalInputQueue(
    private val dispatch: (TerminalInputLease, Long, TerminalInputAction) -> Boolean,
    private val maxActions: Int = 64,
    private val maxBytes: Int = 1024 * 1024,
) {
    private enum class Status { Queued, Dispatched, Rejected, Unknown }
    private class Entry(val lease: TerminalInputLease, var id: Long,
        val action: TerminalInputAction, val bytes: Int, var status: Status = Status.Queued,
        var error: String? = null)
    private val lock = Any()
    private val entries = ArrayDeque<Entry>()
    private var host: Any? = null
    private var lease: TerminalInputLease? = null
    private var closed = false
    private var nextId = 0L
    private var heldBytes = 0
    var state by mutableStateOf(TerminalInputQueueState())
        private set

    init { require(maxActions > 0 && maxBytes > 0) }

    fun updateHost(hostIdentity: Any, enabled: Boolean): TerminalInputLease? = synchronized(lock) {
        if (closed) return@synchronized null
        if (host !== hostIdentity || !enabled) {
            retireLeaseLocked()
            host = hostIdentity
        }
        if (enabled && lease == null) lease = TerminalInputLease()
        publishLocked()
        lease
    }

    fun offer(expected: TerminalInputLease?, action: TerminalInputAction): Boolean = offerBatch(expected, listOf(action))

    /** Own the whole IME deletion request before dispatching any part of it. */
    fun offerBatch(expected: TerminalInputLease?, actions: List<TerminalInputAction>): Boolean {
        synchronized(lock) {
            if (closed || expected == null || lease !== expected || failedLocked()) return false
            if (actions.size > maxActions) return false
            val sized = actions.map { action -> action to when (action) {
                is TerminalInputAction.Commit -> action.text.toByteArray(Charsets.UTF_8).size
                is TerminalInputAction.Paste -> action.text.toByteArray(Charsets.UTF_8).size
                is TerminalInputAction.Key -> 128
            } }.filter { it.second > 0 }
            val bytes = sized.sumOf { it.second.toLong() }
            // Keep one xterm emission below the framed-input cap, including paste delimiters.
            if (sized.any { it.second > 65_504 } || sized.size > maxActions - entries.size ||
                bytes > maxBytes - heldBytes || nextId > Long.MAX_VALUE - sized.size) {
                return false
            }
            if (sized.isEmpty()) return true
            sized.forEach { (action, size) -> entries.add(Entry(expected, ++nextId, action, size)) }
            heldBytes += bytes.toInt()
            publishLocked()
        }
        pump()
        return true // The queue owns the payload; this is not remote execution acknowledgement.
    }

    fun acknowledge(expected: TerminalInputLease, id: Long, result: TerminalInputResult, message: String? = null) {
        synchronized(lock) {
            val entry = entries.firstOrNull { it.lease === expected && it.id == id } ?: return
            if (entry.status != Status.Dispatched && entry.status != Status.Unknown) return
            // A later "not sent" callback cannot make an uncertain action safe to repeat.
            if (entry.status == Status.Unknown && result != TerminalInputResult.Accepted) return
            when (result) {
                TerminalInputResult.Accepted -> { entries.remove(entry); heldBytes -= entry.bytes }
                TerminalInputResult.Rejected -> {
                    entry.status = Status.Rejected
                    entry.error = message ?: if (entry.lease === lease) {
                        "Input was not sent. Retry it or review and discard the queued input."
                    } else "Input was not sent. Review or discard the input from the previous session."
                }
                TerminalInputResult.Unknown -> {
                    entry.status = Status.Unknown
                    entry.error = message ?: "Input delivery is uncertain. It will not be retried."
                }
            }
            publishLocked()
        }
        pump()
    }

    fun retryRejected(): Boolean {
        synchronized(lock) {
            val first = entries.peekFirst() ?: return false
            if (closed || lease == null || first.lease !== lease || first.status != Status.Rejected) return false
            if (nextId == Long.MAX_VALUE) return false
            first.id = ++nextId // An old attempt's late callback cannot settle this explicit retry.
            first.status = Status.Queued
            first.error = null
            publishLocked()
        }
        pump()
        return true
    }

    /** Discard cannot undo input already accepted remotely. It revokes outstanding page callbacks. */
    fun discardPending() = synchronized(lock) {
        entries.clear()
        heldBytes = 0
        if (lease != null) lease = TerminalInputLease()
        publishLocked()
    }

    fun close() = synchronized(lock) {
        closed = true
        retireLeaseLocked()
        host = null
        publishLocked()
    }

    /** Explicit user review only; payloads are never logged or copied to the clipboard automatically. */
    fun pendingInput(): List<TerminalPendingInput> = synchronized(lock) {
        entries.map { TerminalPendingInput(it.id, it.action, TerminalPendingStatus.valueOf(it.status.name),
            !closed && lease != null && it === entries.peekFirst() && it.lease === lease && it.status == Status.Rejected) }
    }

    private fun retireLeaseLocked() {
        lease = null
        entries.forEach {
            if (it.status == Status.Queued) it.status = Status.Rejected
            else if (it.status == Status.Dispatched) it.status = Status.Unknown
            it.error = "Input paused while delivery was pending. Queued input will not resume automatically."
        }
    }

    private fun failedLocked() = entries.any { it.status == Status.Rejected || it.status == Status.Unknown }
    private fun publishLocked() {
        val first = entries.peekFirst()
        state = TerminalInputQueueState(lease, entries.size, entries.firstOrNull { it.error != null }?.error,
            !closed && lease != null && !failedLocked(),
            !closed && lease != null && first != null && first.lease === lease && first.status == Status.Rejected)
    }

    private fun pump() {
        val entry = synchronized(lock) {
            val first = entries.peekFirst()
            if (closed || lease == null || first == null || first.lease !== lease || first.status != Status.Queued) return
            first.status = Status.Dispatched
            publishLocked()
            Triple(first.lease, first.id, first.action)
        }
        // Never hold the model lock across host callbacks; a synchronous rejection may acknowledge here.
        val result = runCatching { dispatch(entry.first, entry.second, entry.third) }
        if (result.isFailure) acknowledge(entry.first, entry.second, TerminalInputResult.Unknown,
            "Input delivery is uncertain. Review or discard it; it will not be retried.")
        else if (result.getOrThrow() == false) acknowledge(entry.first, entry.second, TerminalInputResult.Rejected,
            "Input could not reach the terminal page. Review, retry or discard it.")
    }
}

internal class TerminalInteractiveInput(val queue: TerminalInputQueue) {
    var ctrl by mutableStateOf(false)
        private set
    var alt by mutableStateOf(false)
        private set
    var error by mutableStateOf<String?>(null)
        private set
    /** Completed text not admitted by the queue; never replay it into a replacement view or lease. */
    var retainedDraft by mutableStateOf<String?>(null)
        private set
    private var boundLease: TerminalInputLease? = null

    fun retainDraft(text: String) {
        if (text.isEmpty()) return
        // A retiring old view can report after the replacement view. Preserve both fragments;
        // recovery is explicit copy/discard only, never automatic remote replay.
        retainedDraft = (retainedDraft ?: "") + text
        error = "Unsent terminal text has been kept. Review or discard it before entering more text."
    }
    fun discardRetainedDraft() { retainedDraft = null; error = null }

    fun bindLease(value: TerminalInputLease?) {
        if (boundLease !== value) { ctrl = false; alt = false; boundLease = value }
    }
    fun toggleCtrl() { if (queue.state.canAccept) ctrl = !ctrl }
    fun toggleAlt() { if (queue.state.canAccept) alt = !alt }
    fun report(message: String?) { error = message }
    fun cancelComposition(hadText: Boolean) {
        ctrl = false
        alt = false
        if (hadText) error = "Uncommitted text was canceled when terminal input paused."
    }

    fun commit(expected: TerminalInputLease?, text: String): Boolean {
        val normalized = text.replace("\r\n", "\r").replace('\n', '\r')
        val action = if (ctrl || alt) {
            if (normalized.length != 1 || normalized[0].code !in 32..126) {
                error = "Clear Ctrl or Alt before committing composed text."
                return false
            }
            val physical = asciiKey(normalized[0])
            TerminalInputAction.Key(normalized, physical.first, shift = physical.second, ctrl = ctrl, alt = alt)
        } else TerminalInputAction.Commit(normalized)
        return offer(expected, action)
    }
    fun paste(expected: TerminalInputLease?, text: String) = offer(expected, TerminalInputAction.Paste(text))
    fun key(expected: TerminalInputLease?, key: TerminalInputAction.Key) =
        offer(expected, key.copy(ctrl = key.ctrl || ctrl, alt = key.alt || alt))

    fun delete(expected: TerminalInputLease?, before: Int, after: Int): Boolean {
        if (before < 0 || after < 0 || before > 32 || after > 32 || before + after > 32) return false
        if (retainedDraft != null) return false
        if (before == 0 && after == 0) return queue.offerBatch(expected, emptyList())
        val plain = List(before) { TerminalInputAction.Key("Backspace", 8) } +
            List(after) { TerminalInputAction.Key("Delete", 46) }
        val actions = plain.mapIndexed { index, action ->
            if (index == 0) action.copy(ctrl = ctrl, alt = alt) else action
        }
        if (!queue.offerBatch(expected, actions)) {
            error = "The deletion could not be queued. No part of this deletion was accepted."
            return false
        }
        ctrl = false
        alt = false
        error = null
        return true
    }

    private fun offer(expected: TerminalInputLease?, action: TerminalInputAction): Boolean {
        if (retainedDraft != null) {
            error = "Review or discard the retained unsent text before entering more text."
            return false
        }
        if (!queue.offer(expected, action)) {
            error = "Input could not be queued. Uncommitted text has been kept."
            return false
        }
        ctrl = false
        alt = false
        error = null
        return true
    }

    private fun asciiKey(value: Char): Pair<Int, Boolean> {
        val shiftedDigits = "!@#$%^&*()"
        val digit = shiftedDigits.indexOf(value)
        if (digit >= 0) return "1234567890"[digit].code to true
        val code = when (value) {
        in 'a'..'z', in 'A'..'Z' -> value.uppercaseChar().code
        ' ' -> 32
        in '0'..'9' -> value.code
        '[' , '{' -> 219
        ']' , '}' -> 221
        '\\', '|' -> 220
        ';', ':' -> 186
        '\'', '"' -> 222
        ',', '<' -> 188
        '.', '>' -> 190
        '/', '?' -> 191
        '-', '_' -> 189
        '=', '+' -> 187
        '`', '~' -> 192
        else -> value.code
        }
        return code to (value in 'A'..'Z' || value in "{}|:\"<>?_+~")
    }
}
