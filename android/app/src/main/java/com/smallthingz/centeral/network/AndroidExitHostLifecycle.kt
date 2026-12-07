package com.smallthingz.centeral.network

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow

/** One foreground-service owner. Compose sends explicit intents and never owns sockets. */
internal class AndroidExitHostLifecycle(private val original: Original, private val elapsedMillis: () -> Long) {
    internal interface Original {
        fun current(): Boolean
        fun publish(accepting: Boolean, issuedAtMillis: Long)
        /** Null means the previously shown candidate retired before Review. */
        fun offers(): List<Offer>?
        fun incoming(): List<TransportRequest>
        fun acceptTransport(request: TransportRequest)
        fun retainReview(offer: Offer)
        fun confirm(offer: Offer)
        /** Runs the established packet owner on the separate original worker. */
        fun launch(offer: Offer): Boolean
        fun workerOutcome(): WorkerOutcome?
        fun reviewCurrent(offer: Offer): Boolean
        /** Fence the captured original platform object synchronously. No I/O or blocking join. */
        fun fence()
        /** Join only captured workers, close the original lane and acknowledge withdrawal. */
        fun finish(): Boolean
    }

    enum class WorkerOutcome { Finished, Failed }
    data class TransportRequest(val id: String, val peerName: String, val account: String, val device: String)
    data class Offer(val id: String, val peerName: String, val account: String, val device: String, val resolvers: List<String>,
        val usesAndroidSystemDns: Boolean = false)
    sealed interface State {
        data object Inactive : State
        data class Accepting(val incoming: List<TransportRequest>, val offers: List<Offer>) : State
        data class Review(val offer: Offer) : State
        data class Connecting(val offer: Offer) : State
        data class Serving(val offer: Offer) : State
        data object Stopping : State
        data object CleanupPending : State
        data object Stopped : State
        data class Unavailable(val reason: String) : State
    }

    private val lock = Any()
    private val mutable = MutableStateFlow<State>(State.Inactive)
    val state = mutable.asStateFlow()
    private var stopped = false
    private var failure: String? = null
    fun cleanupComplete(): Boolean = mutable.value.let { it == State.Stopped || it is State.Unavailable }
    private var withdrawn = false
    private var lastUpdate = -1L

    // This single pending intent is consumed only by the original service's control executor. Its entries are
    // immutable user intents, never implicit confirmations from refresh or re-composition.
    private sealed interface Intent {
        data class AcceptTransport(val request: TransportRequest) : Intent
        data class Review(val offer: Offer) : Intent
        data class Confirm(val offer: Offer) : Intent
        data object Dismiss : Intent
    }
    private var intent: Intent? = null

    fun acceptTransport(request: TransportRequest) = synchronized(lock) {
        if (!stopped && intent == null && (mutable.value as? State.Accepting)?.incoming?.contains(request) == true) {
            intent = Intent.AcceptTransport(request)
        }
    }

    fun review(offer: Offer) = synchronized(lock) {
        if (!stopped && intent == null && (mutable.value as? State.Accepting)?.offers?.contains(offer) == true) {
            intent = Intent.Review(offer)
        }
    }

    fun confirm(offer: Offer) = synchronized(lock) {
        if (!stopped && intent == null && mutable.value == State.Review(offer)) intent = Intent.Confirm(offer)
    }

    fun dismissReview() = synchronized(lock) {
        if (!stopped && intent == null && mutable.value is State.Review) intent = Intent.Dismiss
    }

    fun stop() = synchronized(lock) {
        if (stopped) return@synchronized
        stopped = true
        intent = null
        original.fence()
        mutable.value = State.Stopping
    }

    /** Invoked by the original foreground service on its existing single control executor. */
    fun step() {
        if (cleanupComplete()) return
        try {
            if (synchronized(lock) { stopped } || !original.current()) {
                stop()
                cleanup()
                return
            }
            val phase = mutable.value
            if (phase is State.Serving) {
                val outcome = original.workerOutcome()
                if (outcome != null) {
                    if (outcome == WorkerOutcome.Failed) recordFailure()
                    stop()
                    cleanup()
                    return
                }
            }
            if (phase is State.Review && !original.reviewCurrent(phase.offer)) {
                stop()
                cleanup()
                return
            }
            refresh()
            val selected = synchronized(lock) { intent.also { intent = null } }
            when (selected) {
                is Intent.AcceptTransport -> original.acceptTransport(selected.request)
                is Intent.Review -> {
                    original.retainReview(selected.offer)
                    publishState(State.Review(selected.offer))
                }
                is Intent.Confirm -> {
                    // This executor serializes grant admission and later retirement. Stop fences
                    // the original native scope independently before this call can acquire it.
                    synchronized(lock) {
                        if (stopped || mutable.value != State.Review(selected.offer)) return
                        mutable.value = State.Connecting(selected.offer)
                    }
                    original.confirm(selected.offer)
                }
                Intent.Dismiss -> {
                    // Discard the original review through its exact cleanup path before allowing
                    // another offer. Disabling the offer also avoids implicit re-approval.
                    stop()
                    cleanup()
                }
                null -> {
                    val pending = mutable.value as? State.Connecting ?: return
                    if (original.launch(pending.offer)) publishState(State.Serving(pending.offer))
                }
            }
        } catch (_: Exception) {
            recordFailure()
            stop()
            cleanup()
        }
    }

    private fun recordFailure() = synchronized(lock) {
        if (!stopped) failure = "Internet sharing was interrupted. Start accepting requests again to retry."
    }

    private fun publishState(state: State) = synchronized(lock) {
        if (!stopped) mutable.value = state
    }

    private fun refresh() {
        val now = elapsedMillis()
        if (lastUpdate >= 0 && now - lastUpdate < 1000) return
        val state = mutable.value
        val accepting = state == State.Inactive || state is State.Accepting || state is State.Review
        if (accepting && (synchronized(lock) { stopped } || !original.current())) return
        original.publish(accepting, System.currentTimeMillis())
        lastUpdate = now
        if (state == State.Inactive || state is State.Accepting) {
            val incoming = original.incoming()
            val offers = original.offers()
            if (offers == null) {
                stop()
                cleanup()
                return
            }
            publishState(State.Accepting(incoming, offers))
        }
    }

    private fun cleanup() {
        if (cleanupComplete()) return
        // Publication is ephemeral. A failed receipt cannot assert withdrawal. Socket/lane
        // retirement still proceeds even if the original Provider cannot acknowledge publication.
        if (!withdrawn) {
            withdrawn = runCatching { original.publish(false, System.currentTimeMillis()) }.isSuccess
        }
        val finished = runCatching { original.finish() }.getOrDefault(false)
        synchronized(lock) {
            mutable.value = if (finished && withdrawn) failure?.let { State.Unavailable(it) } ?: State.Stopped
            else State.CleanupPending
        }
    }
}
