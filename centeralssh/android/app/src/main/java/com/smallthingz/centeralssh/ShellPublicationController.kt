package com.smallthingz.centeralssh

import java.util.concurrent.Executors
import java.util.UUID

internal data class SavedShell(val id: String, val name: String, val enabled: Boolean = true)
internal data class PublicationState(
    val service: SavedShell? = null,
    val ready: Boolean = false,
    val busy: Boolean = false,
    val error: String? = null,
    val version: Long = 0,
)

/** Process-owned serialized publication intent; screens only observe its current state. */
internal class ShellPublicationController(
    private val read: () -> SavedShell?,
    private val save: (SavedShell?) -> Unit,
    private val publish: (SavedShell) -> Unit,
    private val stop: (SavedShell) -> Unit,
    private val dispatch: (() -> Unit) -> Unit,
) : AutoCloseable {
    private val lock = Any()
    private val worker = Executors.newSingleThreadExecutor()
    private val listeners = LinkedHashMap<Any, (PublicationState) -> Unit>()
    private var state = PublicationState()
    private var initialized = false
    private var closed = false

    fun observe(listener: (PublicationState) -> Unit): () -> Unit {
        val token = Any()
        synchronized(lock) { check(!closed); listeners[token] = listener }
        deliver(token, snapshot())
        return { synchronized(lock) { listeners.remove(token) }; Unit }
    }

    fun snapshot(): PublicationState = synchronized(lock) { state }

    fun restore(providerAccessGranted: Boolean): Boolean = synchronized(lock) {
        if (!providerAccessGranted) return@synchronized false
        if (initialized || closed || state.busy) return@synchronized false
        initialized = true
        submit {
            val service = read()
            if (service == null) PublicationState()
            else if (service.enabled) { publish(service); PublicationState(service, ready = true) }
            else { stop(service); save(null); PublicationState() }
        }
    }

    fun expose(name: String): Boolean = submit {
        require(name.isNotBlank() && name.encodeToByteArray().size <= 256) { "Use a shell name of at most 256 bytes" }
        val service = SavedShell(read()?.id ?: UUID.randomUUID().toString().replace("-", ""), name)
        save(service)
        publish(service)
        PublicationState(service, ready = true)
    }

    fun stopExposing(): Boolean = submit {
        val service = read()
        if (service != null) {
            val pending = service.copy(enabled = false)
            save(pending)
            stop(pending)
            save(null)
        }
        PublicationState()
    }

    private fun submit(operation: () -> PublicationState): Boolean = synchronized(lock) {
        if (closed || state.busy) return@synchronized false
        initialized = true
        state = state.copy(busy = true, error = null, version = state.version + 1)
        emit(state)
        worker.execute {
            val result = runCatching(operation)
            val next = result.getOrElse { error ->
                val service = runCatching(read).getOrElse { readFailure -> error.addSuppressed(readFailure); snapshot().service }
                PublicationState(service, error = error.message ?: "Shell publication failed")
            }
            synchronized(lock) {
                state = next.copy(version = state.version + 1)
                emit(state)
            }
        }
        true
    }

    private fun emit(value: PublicationState) {
        listeners.keys.toList().forEach { deliver(it, value) }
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
        listeners.clear()
        worker.shutdown()
    }
}
