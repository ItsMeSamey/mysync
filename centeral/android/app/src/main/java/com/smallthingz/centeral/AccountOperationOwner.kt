package com.smallthingz.centeral

import java.util.concurrent.Executors

internal enum class AccountOperation { Bootstrap, Create, Restore, Join, Logout }

internal data class AccountOperationState<T>(
    val identity: T? = null,
    val error: String? = null,
    val operation: AccountOperation? = null,
    val revision: Long = 0,
)

/** Process-owned account work survives the Activity that accepted it. */
internal class AccountOperationOwner<T>(
    private val bootstrap: () -> T,
    private val signedOut: T,
    private val dispatch: (() -> Unit) -> Unit,
) : AutoCloseable {
    private val lock = Any()
    private val worker = Executors.newSingleThreadExecutor()
    private val listeners = mutableMapOf<Long, (AccountOperationState<T>) -> Unit>()
    private var nextListener = 0L
    private var closed = false
    private var state = AccountOperationState<T>()

    fun snapshot(): AccountOperationState<T> = synchronized(lock) { state }

    fun subscribe(listener: (AccountOperationState<T>) -> Unit): AutoCloseable {
        val id = synchronized(lock) {
            check(!closed) { "Account owner is closed" }
            (++nextListener).also { listeners[it] = listener; deliver(it, state) }
        }
        // Reconcile external/native account changes when idle; a pending mutation
        // remains the sole owner and delivers its completion to the new Activity.
        reconcile()
        return AutoCloseable { synchronized(lock) { listeners.remove(id) }; Unit }
    }

    fun submit(operation: AccountOperation, action: () -> T): Boolean = synchronized(lock) {
        if (closed || state.operation != null) return@synchronized false
        state = state.copy(
            error = if (operation == AccountOperation.Bootstrap) state.error else null,
            operation = operation,
            revision = state.revision + 1,
        )
        publish()
        worker.execute {
            val result = runCatching(action)
            synchronized(lock) {
                state = state.copy(
                    identity = result.getOrNull() ?: state.identity ?: signedOut,
                    error = if (result.isFailure) result.exceptionOrNull()?.message ?: "Account operation failed"
                        else if (operation == AccountOperation.Bootstrap) state.error else null,
                    operation = null,
                    revision = state.revision + 1,
                )
                if (!closed) publish()
            }
        }
        true
    }

    fun reconcile(): Boolean = submit(AccountOperation.Bootstrap, bootstrap)

    fun clearError() = synchronized(lock) {
        state = state.copy(error = null, revision = state.revision + 1)
        if (!closed) publish()
    }

    private fun publish() {
        listeners.keys.toList().forEach { deliver(it, state) }
    }

    private fun deliver(id: Long, snapshot: AccountOperationState<T>) {
        dispatch {
            synchronized(lock) {
                if (!closed && snapshot.revision == state.revision) listeners[id]?.invoke(snapshot)
            }
        }
    }

    override fun close() = synchronized(lock) {
        if (!closed) {
            closed = true
            listeners.clear()
            worker.shutdown()
        }
    }
}
