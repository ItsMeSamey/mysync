package com.smallthingz.centeral.network

/** newCall allocates local cancellation state only; start is the one dispatch. */
internal interface EndpointDnsCall {
    fun start(question: ByteArray, complete: (EndpointDnsRawResult) -> Unit)
    fun cancel()
}
internal sealed interface EndpointDnsRawResult {
    data class Answer(val bytes: ByteArray, val rcode: Int) : EndpointDnsRawResult {
        override fun toString() = "EndpointDnsRawResult.Answer(bytes=${bytes.size}, rcode=$rcode)"
    }
    data object Failed : EndpointDnsRawResult
}
internal enum class EndpointDnsFailure { Resolver, InvalidResponse, TimedOut, Submission }
internal sealed interface EndpointDnsResult {
    val token: Long
    data class Answer(override val token: Long, val bytes: ByteArray) : EndpointDnsResult {
        override fun toString() = "EndpointDnsResult.Answer(token=$token, bytes=${bytes.size})"
    }
    data class Failed(override val token: Long, val reason: EndpointDnsFailure) : EndpointDnsResult
}

/** One original Endpoint's bounded mailbox. It never retains or writes a TUN.
 * The worker calls poll regularly for deadline cancellation, and retains this
 * owner until finishStop succeeds. A local cancel is not remote DNS completion. */
internal class EndpointDnsQueries(
    private val newCall: () -> EndpointDnsCall,
    private val requireCurrent: () -> Unit,
    private val isOpen: () -> Boolean,
    private val nanoTime: () -> Long = System::nanoTime,
    private val correlate: (EndpointDnsQuestion, ByteArray, Int) -> ByteArray = EndpointDnsQuestion::checkedAnswer,
) {
    companion object {
        const val MAX_PENDING = 16
        const val DEADLINE_NANOS = 2_000_000_000L
    }
    private class Entry(val token: Long, val question: EndpointDnsQuestion, val call: EndpointDnsCall, val began: Long) {
        var registrationFinished = false
        var callbackSettled = false
        var callbacksInFlight = 0
        var cancelEntered = false
        var cancelSucceeded = false
        var cancellationFailed = false
        var output: EndpointDnsResult? = null
        var outputTaken = false
        fun settled() = registrationFinished && callbacksInFlight == 0 && (callbackSettled || cancelSucceeded)
    }
    private val lock = Any()
    private val entries = linkedMapOf<Long, Entry>()
    private var sequence = 0L
    private var stopped = false

    fun submit(bytes: ByteArray, callerToken: Long? = null): Long {
        current()
        val question = EndpointDnsQuestion.ordinary(bytes)
        val call = newCall()
        val entry = synchronized(lock) {
            check(!stopped && isOpen()) { "The original Endpoint DNS owner is stopping" }
            check(entries.size < MAX_PENDING) { "Endpoint DNS is busy" }
            check(sequence < Long.MAX_VALUE) { "Endpoint DNS query sequence exhausted" }
            val token = callerToken ?: (sequence + 1)
            require(token > sequence) { "Endpoint DNS token must advance" }
            sequence = token
            Entry(token, question, call, nanoTime()).also { entries[it.token] = it }
        }
        var failed = false
        try {
            // Entry and cancellation state exist before an inline callback or Stop.
            // Foreign packet ownership may have been fenced after reservation.
            if (callerToken != null) {
                current()
                check(synchronized(lock) { !stopped && isOpen() && !entry.outputTaken })
            }
            call.start(question.bytes()) { result -> complete(entry, result) }
        } catch (_: Exception) {
            failed = true
            synchronized(lock) {
                if (entry.output == null && !stopped && isOpen()) {
                    entry.output = EndpointDnsResult.Failed(entry.token, EndpointDnsFailure.Submission)
                }
            }
        } finally {
            synchronized(lock) { entry.registrationFinished = true; reap() }
        }
        if (failed) cancel(entry)
        synchronized(lock) { reap() }
        // Never invite a replay of possibly-entered dispatch after an exception.
        return entry.token
    }

    fun poll(callerToken: Long? = null): EndpointDnsResult? {
        current()
        val expired = synchronized(lock) {
            val now = nanoTime()
            entries.values.filter { entry ->
                if (!entry.outputTaken && entry.output == null && !entry.callbackSettled && now - entry.began >= DEADLINE_NANOS) {
                    entry.output = EndpointDnsResult.Failed(entry.token, EndpointDnsFailure.TimedOut)
                    true
                } else false
            }
        }
        expired.forEach(::cancel)
        current() // Cancellation can execute platform code before a queued answer is returned.
        return synchronized(lock) {
            if (stopped || !isOpen()) {
                stopLocked()
                null
            } else {
                val entry = entries.values.firstOrNull { (callerToken == null || it.token == callerToken) &&
                    it.registrationFinished && !it.outputTaken && it.output != null }
                val result = entry?.output
                if (entry != null) { entry.outputTaken = true; entry.output = null }
                reap()
                result
            }
        }
    }

    fun owns(token: Long): Boolean = synchronized(lock) { entries[token]?.outputTaken == false }

    /** Retires one original flow's pending call, including cancellation without a callback. */
    fun cancelOwned(token: Long) {
        val original = synchronized(lock) {
            entries[token]?.also { it.output = null; it.outputTaken = true }
        } ?: return
        cancel(original)
        synchronized(lock) { reap() }
    }

    /** Nonblocking admission/publication fence; safe from a network callback. */
    fun requestStop() = synchronized(lock) { stopLocked() }

    /** Worker-side local cleanup. False retains this same owner for later observation.
     * No wait for a cancellation callback: Android may intentionally send none. */
    fun finishStop(): Boolean {
        requestStop()
        val pending = synchronized(lock) { entries.values.toList() }
        pending.forEach(::cancel)
        return synchronized(lock) { reap(); entries.isEmpty() }
    }
    fun cleanupPending(): Boolean = synchronized(lock) { entries.isNotEmpty() }
    fun cancellationFailed(): Boolean = synchronized(lock) { entries.values.any { it.cancellationFailed && !it.callbackSettled } }

    private fun current() {
        try { requireCurrent() } catch (failure: Exception) { requestStop(); throw failure }
    }
    private fun stopLocked() {
        stopped = true
        entries.values.forEach { it.output = null; it.outputTaken = true }
        reap()
    }
    private fun reap() {
        entries.entries.removeAll { (_, entry) -> entry.settled() && (stopped || entry.outputTaken) }
    }
    private fun complete(entry: Entry, result: EndpointDnsRawResult) {
        val admitted = synchronized(lock) {
            if (entries[entry.token] !== entry || entry.callbackSettled || entry.callbacksInFlight != 0) false
            else { entry.callbacksInFlight++; true }
        }
        if (!admitted) return
        try {
        val output = when (result) {
            is EndpointDnsRawResult.Answer -> try {
                EndpointDnsResult.Answer(entry.token, correlate(entry.question, result.bytes, result.rcode))
            } catch (_: IllegalArgumentException) {
                EndpointDnsResult.Failed(entry.token, EndpointDnsFailure.InvalidResponse)
            } catch (_: IllegalStateException) {
                EndpointDnsResult.Failed(entry.token, EndpointDnsFailure.InvalidResponse)
            }
            EndpointDnsRawResult.Failed -> EndpointDnsResult.Failed(entry.token, EndpointDnsFailure.Resolver)
        }
        synchronized(lock) {
            if (entries[entry.token] !== entry || entry.callbackSettled) return
            entry.callbackSettled = true
            if (!stopped && isOpen() && !entry.outputTaken && entry.output == null) {
                entry.output = if (nanoTime() - entry.began < DEADLINE_NANOS) output
                    else EndpointDnsResult.Failed(entry.token, EndpointDnsFailure.TimedOut)
            }
            reap()
        }
        } finally {
            synchronized(lock) { entry.callbacksInFlight--; reap() }
        }
    }
    private fun cancel(entry: Entry) {
        val entered = synchronized(lock) {
            if (entries[entry.token] !== entry || entry.callbackSettled || entry.cancelEntered) false
            else { entry.cancelEntered = true; true }
        }
        if (!entered) return
        var success = false
        try { entry.call.cancel(); success = true } catch (_: Exception) {
            // CancellationSignal may latch cancelled before its listener throws.
            // A second no-op cancel cannot prove that original cleanup succeeded.
        }
        synchronized(lock) {
            entry.cancelSucceeded = success
            entry.cancellationFailed = !success
            reap()
        }
    }
}
