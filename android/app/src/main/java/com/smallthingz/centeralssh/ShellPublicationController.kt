package com.smallthingz.centeralssh

import java.util.UUID
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit

internal data class ShellOwnershipConfirmation(val expected: SavedShell, val owner: ShellOwner)
internal data class PublicationState(
    val service: SavedShell? = null,
    val ready: Boolean = false,
    val busy: Boolean = false,
    val error: String? = null,
    val version: Long = 0,
    val needsOwnerConfirmation: Boolean = false,
    val ownerConfirmation: ShellOwnershipConfirmation? = null,
)

internal fun shellExposureNameError(name: String): String? =
    if (name.isBlank() || name.encodeToByteArray().size > 256) "Use a shell name of at most 256 bytes" else null

/** Serialized durable intent and foreground-owned runtime. Screens only observe. */
internal class ShellPublicationController(
    private val read: () -> SavedShell?,
    private val save: (SavedShell?) -> Unit,
    private val publish: (SavedShell, Long) -> Unit,
    private val stop: (SavedShell, Long?) -> Unit,
    private val dispatch: (() -> Unit) -> Unit,
    private val captureOwner: () -> ShellOwner,
    private val resolveLegacyOwner: (SavedShell) -> ShellOwner?,
    private val validateOwner: (ShellOwner) -> Unit,
    private val acquireHost: () -> Unit = {},
    private val releaseHost: () -> Unit = {},
    private val retryDelaysMillis: List<Long> = listOf(1_000, 3_000, 10_000),
    private val reconcile: ((SavedShell, Long, () -> Boolean) -> Unit)? = null,
    private val reconciliationIntervalMillis: Long = 8_000,
) : AutoCloseable {
    private val lock = Any()
    private val worker = Executors.newSingleThreadScheduledExecutor()
    private val listeners = LinkedHashMap<Any, (PublicationState) -> Unit>()
    private var state = PublicationState()
    private var initialized = false
    private var closed = false
    private var generation = 0L
    private var runtime: Long? = null
    private var retries = 0
    private var retry: ScheduledFuture<*>? = null
    private var reconciliation: ScheduledFuture<*>? = null

    init { require(reconciliationIntervalMillis > 0) }

    fun observe(listener: (PublicationState) -> Unit): () -> Unit {
        val token = Any()
        synchronized(lock) { check(!closed); listeners[token] = listener }
        deliver(token, snapshot())
        return { synchronized(lock) { listeners.remove(token) }; Unit }
    }

    fun snapshot(): PublicationState = synchronized(lock) { state }

    fun restore(providerAccessGranted: Boolean, fromHost: Boolean = false): Boolean = synchronized(lock) {
        if (!providerAccessGranted || closed || state.busy) return@synchronized false
        if (initialized && (!fromHost || state.ready || (runtime != null && reconcile != null))) return@synchronized false
        initialized = true
        begin(resetRetries = true) { ticket ->
            val service = read()
            when {
                service == null -> finish(ticket, PublicationState(), release = true)
                service.enabled -> resolveForPublication(service, ticket)?.let { start(it, ticket) }
                else -> finishDisabled(service, ticket)
            }
        }
    }

    fun expose(name: String): Boolean = synchronized(lock) {
        if (closed || state.busy) return@synchronized false
        shellExposureNameError(name)?.let { validationError ->
            update(state.copy(error = validationError))
            return@synchronized false
        }
        begin(resetRetries = true) { ticket ->
            val saved = read()
            val prior = if (saved == null) null else resolveForPublication(saved, ticket) ?: return@begin
            if (!isCurrent(ticket)) return@begin
            val owner = prior?.owner ?: captureOwner()
            validateOwner(owner)
            if (!isCurrent(ticket)) return@begin
            check(read() == prior) { "The saved shell changed. Review it before exposing again." }
            val service = SavedShell(prior?.id ?: UUID.randomUUID().toString().replace("-", ""), name, owner = owner)
            save(service)
            start(service, ticket)
        }
    }

    /** Stop can supersede startup/backoff; its durable disabled intent precedes cleanup. */
    fun stopExposing(): Boolean = synchronized(lock) {
        if (closed) return@synchronized false
        begin(resetRetries = false) { ticket ->
            val service = read()
            if (service != null) {
                val pending = service.copy(enabled = false)
                save(pending)
                finishDisabled(pending, ticket)
            } else {
                synchronized(lock) { if (current(ticket)) runtime = null }
                finish(ticket, PublicationState(), release = true)
            }
        }
    }

    fun requestOwnerConfirmation(): Boolean = synchronized(lock) {
        if (closed || state.busy) return@synchronized false
        begin(resetRetries = false) { ticket ->
            val expected = read() ?: error("The saved shell was removed")
            check(expected.owner == null) { "This shell already has an owner. Return to its account before retrying." }
            val owner = captureOwner()
            validateOwner(owner)
            if (!isCurrent(ticket)) return@begin
            check(read() == expected) { "The saved shell changed. Review its account again." }
            finish(ticket, PublicationState(expected, needsOwnerConfirmation = true,
                ownerConfirmation = ShellOwnershipConfirmation(expected, owner)), release = true)
        }
    }

    fun dismissOwnerConfirmation(): Boolean = synchronized(lock) {
        if (closed || state.busy) return@synchronized false
        update(state.copy(ownerConfirmation = null))
        true
    }

    fun confirmOwner(confirmation: ShellOwnershipConfirmation): Boolean = synchronized(lock) {
        if (closed || state.busy || state.ownerConfirmation != confirmation) return@synchronized false
        begin(resetRetries = true) { ticket ->
            val expected = confirmation.expected
            check(expected.owner == null && read() == expected) {
                "The saved shell changed. Close this confirmation and review it again."
            }
            validateOwner(confirmation.owner)
            if (!isCurrent(ticket)) return@begin
            check(read() == expected) { "The saved shell changed. Close this confirmation and review it again." }
            val bound = expected.copy(owner = confirmation.owner)
            save(bound)
            if (bound.enabled) start(bound, ticket) else finishDisabled(bound, ticket)
        }
    }

    private fun requireOwnerConfirmation(service: SavedShell, ticket: Long) {
        val action = if (service.enabled) "resume exposing it" else "finish removing its advertisement"
        finish(ticket, PublicationState(service,
            error = "Confirm the account for this saved shell before you $action.",
            needsOwnerConfirmation = true), release = true)
    }

    private fun resolveForPublication(service: SavedShell, ticket: Long): SavedShell? {
        if (service.owner != null) return service
        val owner = resolveLegacyOwner(service)
        if (!isCurrent(ticket)) return null
        if (owner == null) {
            requireOwnerConfirmation(service, ticket)
            return null
        }
        validateOwner(owner)
        if (!isCurrent(ticket)) return null
        check(read() == service) { "The saved shell changed. Review its account before retrying." }
        return service.copy(owner = owner).also(save)
    }

    private fun finishDisabled(service: SavedShell, ticket: Long) {
        check(!service.enabled)
        synchronized(lock) { if (current(ticket)) runtime = null }
        // Local shutdown is unconditional. An unknown owner never licenses remote cleanup.
        stop(service, null)
        if (!isCurrent(ticket)) return
        val bound = if (service.owner == null) resolveForPublication(service, ticket) ?: return else service
        if (bound !== service) stop(bound, null)
        if (!isCurrent(ticket)) return
        check(read() == bound) { "The saved shell changed. Review its cleanup before retrying." }
        save(null)
        finish(ticket, PublicationState(), release = true)
    }

    /** The generation belongs to a specific listener, not its reusable loopback port. */
    fun listenerExited(ticket: Long, message: String = "System shell stopped unexpectedly") = synchronized(lock) {
        if (!current(ticket) || runtime != ticket) return@synchronized
        val next = ++generation
        cancelReconciliation()
        runtime = null
        retry?.cancel(false)
        retry = null
        update(state.copy(ready = false, busy = true, error = message))
        worker.execute {
            if (!isCurrent(next)) return@execute
            val service = runCatching(read).getOrNull() ?: snapshot().service
            if (service == null || !service.enabled) {
                finish(next, PublicationState(service, error = message), release = true)
            } else {
                val failure = IllegalStateException(message)
                runCatching { stop(service, ticket) }.exceptionOrNull()?.let(failure::addSuppressed)
                failed(service, next, failure)
            }
        }
    }

    fun accessUnavailable(): Boolean = synchronized(lock) {
        if (closed) return@synchronized false
        begin(resetRetries = false) { ticket ->
            val service = read()
            synchronized(lock) { if (current(ticket)) runtime = null }
            if (service != null) stop(service, null)
            synchronized(lock) { if (current(ticket)) runtime = null }
            finish(ticket, PublicationState(service, error = "Grant ${BuildConfig.CENTERAL_PROVIDER_NAME} access before exposing a shell"), release = true)
        }
    }

    fun hostDestroyed() {
        val ticket = synchronized(lock) { runtime } ?: return
        listenerExited(ticket, "Background shell hosting stopped")
    }

    private fun begin(resetRetries: Boolean, operation: (Long) -> Unit): Boolean {
        initialized = true
        cancelReconciliation()
        retry?.cancel(false)
        retry = null
        if (resetRetries) retries = 0
        val priorRuntime = runtime
        val priorService = state.service
        val ticket = ++generation
        update(state.copy(ready = false, busy = true, error = null))
        worker.execute {
            if (!isCurrent(ticket)) return@execute
            try {
                operation(ticket)
            } catch (failure: Exception) {
                if (isCurrent(ticket)) {
                    val service = runCatching(read).getOrNull() ?: snapshot().service
                    // Persistence can fail before start replaces an already-ready listener.
                    // Retire that captured runtime before releasing its foreground owner.
                    val retirePrevious = synchronized(lock) {
                        if (current(ticket) && priorRuntime != null && runtime == priorRuntime) {
                            runtime = null
                            true
                        } else false
                    }
                    if (retirePrevious && priorService != null) {
                        runCatching { stop(priorService, priorRuntime) }.exceptionOrNull()?.let(failure::addSuppressed)
                    }
                    val confirmation = snapshot().ownerConfirmation?.takeIf { it.expected == service }
                    finish(ticket, PublicationState(service, error = failure.message ?: "Shell publication failed",
                        needsOwnerConfirmation = service != null && service.owner == null,
                        ownerConfirmation = confirmation), release = true)
                }
            }
        }
        return true
    }

    private fun start(service: SavedShell, ticket: Long) {
        if (!isCurrent(ticket)) return
        val previous = synchronized(lock) { runtime to state.service }
        try {
            validateOwner(checkNotNull(service.owner) { "Confirm the saved shell account before exposing it" })
            acquireHost()
            synchronized(lock) {
                if (!current(ticket)) return
                runtime = ticket
                update(state.copy(service = service))
            }
            publish(service, ticket)
            finish(ticket, PublicationState(service, ready = true))
        } catch (failure: Exception) {
            if (!isCurrent(ticket)) return
            val cleanup = synchronized(lock) {
                if (!current(ticket)) return
                val priorStillOwned = previous.first != null && runtime == previous.first
                runtime = null
                if (priorStillOwned) (previous.second ?: service) to previous.first else service to ticket
            }
            runCatching { stop(cleanup.first, cleanup.second) }.exceptionOrNull()?.let(failure::addSuppressed)
            failed(service, ticket, failure)
        }
    }

    private fun failed(service: SavedShell, ticket: Long, failure: Exception) = synchronized(lock) {
        if (!current(ticket)) return@synchronized
        val message = failure.message ?: "Could not host the system shell"
        if (retries >= retryDelaysMillis.size) {
            update(PublicationState(service, error = "$message. Retry Expose or Stop exposing."))
            releaseHost()
            return@synchronized
        }
        val delay = retryDelaysMillis[retries++]
        update(PublicationState(service, busy = true, error = "$message. Retrying…"))
        retry = worker.schedule({
            synchronized(lock) {
                if (!current(ticket)) return@schedule
                retry = null
                val next = ++generation
                worker.execute { start(service, next) }
            }
        }, delay, TimeUnit.MILLISECONDS)
    }

    private fun finish(ticket: Long, next: PublicationState, release: Boolean = false) = synchronized(lock) {
        if (!current(ticket)) return@synchronized
        update(next)
        if (release) {
            cancelReconciliation()
            releaseHost()
        } else if (next.ready) {
            next.service?.let { scheduleReconciliation(it, ticket) }
        }
    }

    private fun cancelReconciliation() {
        reconciliation?.cancel(false)
        reconciliation = null
    }

    /** One serialized probe at a time, owned by the existing listener rather than a screen. */
    private fun scheduleReconciliation(service: SavedShell, ticket: Long) {
        val reconcilePublication = reconcile ?: return
        if (!current(ticket) || runtime != ticket || !service.enabled || service.owner == null) return
        cancelReconciliation()
        reconciliation = worker.schedule({
            synchronized(lock) {
                if (!current(ticket) || runtime != ticket) return@schedule
                reconciliation = null
            }
            val failure = runCatching {
                check(read() == service) { "The saved shell changed; review its publication" }
                reconcilePublication(service, ticket) {
                    synchronized(lock) { current(ticket) && runtime == ticket }
                }
            }.exceptionOrNull()
            synchronized(lock) {
                if (!current(ticket) || runtime != ticket) return@schedule
                val next = if (failure == null) state.copy(ready = true, busy = false, error = null)
                else state.copy(ready = false, busy = false,
                    error = "Shell availability could not be confirmed: " + (failure.message ?: "Provider unavailable") + ". Retrying…")
                if (next != state) update(next)
                scheduleReconciliation(service, ticket)
            }
        }, reconciliationIntervalMillis, TimeUnit.MILLISECONDS)
    }

    private fun current(ticket: Long): Boolean = !closed && generation == ticket
    private fun isCurrent(ticket: Long): Boolean = synchronized(lock) { current(ticket) }

    private fun update(next: PublicationState) {
        state = next.copy(version = state.version + 1)
        listeners.keys.toList().forEach { deliver(it, state) }
    }

    private fun deliver(token: Any, value: PublicationState) {
        dispatch {
            val listener = synchronized(lock) { if (state.version == value.version) listeners[token] else null }
            listener?.invoke(value)
        }
    }

    override fun close() = synchronized(lock) {
        if (closed) return@synchronized
        closed = true
        generation++
        retry?.cancel(false)
        cancelReconciliation()
        listeners.clear()
        worker.shutdownNow()
        Unit
    }
}
