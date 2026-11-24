package com.smallthingz.centeralssh

/**
 * Main-thread delivery boundary between the retained action queue, its page and its transport.
 * All methods and injected callbacks run on the creating thread. Accepted means that the local
 * transport owns the complete byte batch, not that the remote application executed it.
 */
internal class TerminalInputDelivery(
    private val evaluate: (String, (Boolean?) -> Unit) -> Boolean,
    private val scheduleTimeout: (() -> Unit) -> (() -> Unit),
    private val allowed: () -> Boolean,
    private val send: (ByteArray) -> Boolean,
    private val encodeAction: (TerminalInputAction) -> String,
) {
    private class Attempt(val lease: TerminalInputLease, val id: Long) {
        var cancelTimeout: (() -> Unit)? = null
    }

    private val ownerThread = Thread.currentThread()
    private var host: Any? = null
    private var requestedEnabled = false
    private var ready = false
    private var closed = false
    private var pending: Attempt? = null
    private var announcedLease: TerminalInputLease? = null
    private var announcement = 0L

    val queue = TerminalInputQueue(dispatch = ::dispatch)
    val input = TerminalInteractiveInput(queue)

    fun updateHost(identity: Any, enabled: Boolean): TerminalInputLease? {
        checkThread()
        if (closed) return null
        if (host !== identity || !enabled) forgetAttempt()
        host = identity
        requestedEnabled = enabled
        return refreshLease()
    }

    fun pageReady() {
        checkThread()
        if (closed || ready) return
        ready = true
        refreshLease()
    }

    /** Page loss/navigation requires a new pageReady; ordinary route pauses use updateHost(false). */
    fun invalidate() {
        checkThread()
        if (closed) return
        val hadPage = ready
        forgetAttempt()
        ready = false
        host?.let { queue.updateHost(it, false) }
        input.bindLease(null)
        announcedLease = null
        announcement++
        if (hadPage) revokePage()
    }

    fun close() {
        checkThread()
        if (closed) return
        val hadPage = ready
        forgetAttempt()
        closed = true
        ready = false
        requestedEnabled = false
        queue.close()
        input.bindLease(null)
        announcedLease = null
        announcement++
        if (hadPage) revokePage()
    }

    /** Explicit discard revokes outstanding page callbacks before admitting another action. */
    fun discardPending() {
        checkThread()
        forgetAttempt()
        queue.discardPending()
        input.bindLease(queue.state.lease)
        if (!closed) refreshLease()
    }

    /** Invoked on main after bounded Base64 decoding by the Android bridge. */
    fun commit(token: String, id: Long, bytes: ByteArray): Boolean {
        checkThread()
        val attempt = pending ?: return false
        if (attempt.id != id || attempt.lease.token != token) return false
        if (!eligible(attempt.lease)) {
            settle(attempt, TerminalInputResult.Rejected, "Terminal input paused before it could be sent.")
            return false
        }
        if (bytes.isEmpty() || bytes.size > MAX_BATCH_BYTES) {
            settle(attempt, TerminalInputResult.Rejected, "The terminal page returned an invalid input batch.")
            return false
        }
        // A duplicate or reentrant callback must never claim this batch a second time.
        forgetAttempt()
        if (!eligible(attempt.lease)) {
            queue.acknowledge(attempt.lease, attempt.id, TerminalInputResult.Rejected,
                "Terminal input paused before it could be sent.")
            return false
        }
        val result = runCatching { send(bytes.copyOf()) }
        val accepted = result.getOrNull() == true
        queue.acknowledge(attempt.lease, attempt.id, when {
            result.isFailure -> TerminalInputResult.Unknown
            accepted -> TerminalInputResult.Accepted
            else -> TerminalInputResult.Rejected
        }, when {
            result.isFailure -> "Input delivery is uncertain. Review or discard it; it will not be retried."
            !accepted -> "Input was not sent. Review, retry or discard it."
            else -> null
        })
        return accepted
    }

    private fun refreshLease(): TerminalInputLease? {
        val identity = host ?: return null
        val lease = queue.updateHost(identity, requestedEnabled && ready && !closed)
        input.bindLease(lease)
        if (ready && lease !== announcedLease) announce(lease)
        return queue.state.lease
    }

    private fun announce(lease: TerminalInputLease?) {
        announcedLease = lease
        val epoch = ++announcement
        val script = "window.centeralSetInputLease(" + (lease?.token?.let(::quote) ?: "null") + ")"
        val posted = runCatching {
            evaluate(script) { success ->
                checkThread()
                if (epoch == announcement && ready && !closed && queue.state.lease === lease && success != true) {
                    failPage()
                }
            }
        }
        if (epoch == announcement && ready && !closed && (posted.isFailure || posted.getOrNull() != true)) failPage()
    }

    private fun failPage() {
        invalidate()
        input.report("Terminal input is unavailable. Close this shell and connect again.")
    }

    private fun revokePage() {
        // Revocation is best-effort; the native lease was already retired before this call.
        runCatching { evaluate("window.centeralSetInputLease(null)") { } }
    }

    private fun eligible(lease: TerminalInputLease): Boolean {
        fun current() = !closed && ready && requestedEnabled && queue.state.lease === lease
        if (!current() || !runCatching(allowed).getOrDefault(false)) return false
        // Even an injected admission predicate may synchronously retire this host.
        return current()
    }

    private fun dispatch(lease: TerminalInputLease, id: Long, action: TerminalInputAction): Boolean {
        checkThread()
        if (pending != null || !eligible(lease)) return false
        val actionJson = runCatching { encodeAction(action) }.getOrNull() ?: return false
        // IDs stay decimal strings; JavaScript numbers cannot preserve every Kotlin Long.
        val script = "window.centeralInput(" + quote(lease.token) + "," + quote(id.toString()) + "," + actionJson + ")"
        val attempt = Attempt(lease, id)
        pending = attempt
        val scheduled = runCatching {
            scheduleTimeout {
                checkThread()
                settle(attempt, TerminalInputResult.Unknown,
                    "The terminal did not confirm this input. Review or discard it; it will not be retried.")
            }
        }
        if (scheduled.isFailure) {
            settle(attempt, TerminalInputResult.Rejected, "Input could not be scheduled and was not sent.")
            return true
        }
        val cancel = scheduled.getOrThrow()
        if (pending !== attempt) {
            runCatching(cancel)
            return true
        }
        attempt.cancelTimeout = cancel
        if (!eligible(lease)) {
            settle(attempt, TerminalInputResult.Rejected, "Terminal input paused before it could be sent.")
            return true
        }
        val posted = runCatching {
            evaluate(script) { result ->
                checkThread()
                when (result) {
                    false -> settle(attempt, TerminalInputResult.Rejected,
                        "The terminal could not encode this input. Review, retry or discard it.")
                    null -> settle(attempt, TerminalInputResult.Unknown,
                        "Input delivery is uncertain. Review or discard it; it will not be retried.")
                    true -> Unit // The native commit callback, not JS evaluation, transfers ownership.
                }
            }
        }
        if (posted.isFailure) {
            settle(attempt, TerminalInputResult.Unknown,
                "Input delivery is uncertain. Review or discard it; it will not be retried.")
        } else if (posted.getOrNull() != true) {
            settle(attempt, TerminalInputResult.Rejected, "Input could not reach the terminal page.")
        }
        return true
    }

    private fun settle(attempt: Attempt, result: TerminalInputResult, message: String) {
        if (pending !== attempt) return
        forgetAttempt()
        queue.acknowledge(attempt.lease, attempt.id, result, message)
    }

    private fun forgetAttempt() {
        val old = pending
        pending = null
        old?.cancelTimeout?.let { runCatching(it) }
        old?.cancelTimeout = null
    }

    private fun checkThread() = check(Thread.currentThread() === ownerThread) {
        "Terminal input delivery must remain on its owner thread"
    }

    private fun quote(text: String): String = buildString {
        append('"')
        text.forEach { value ->
            when (value) {
                '"' -> append("\\\"")
                '\\' -> append("\\\\")
                in '\u0000'..'\u001f', '\u2028', '\u2029' -> {
                    append("\\u")
                    append(value.code.toString(16).padStart(4, '0'))
                }
                else -> append(value)
            }
        }
        append('"')
    }

    companion object { const val MAX_BATCH_BYTES = 65_536 }
}
