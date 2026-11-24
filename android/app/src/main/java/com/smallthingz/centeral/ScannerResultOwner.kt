package com.smallthingz.centeral

import java.util.concurrent.atomic.AtomicInteger

/** Claims one terminal result off-thread and rechecks ownership on the main-thread dispatcher. */
internal class ScannerResultOwner(
    private val dispatch: (() -> Unit) -> Unit,
    private val isCurrent: () -> Boolean,
) : AutoCloseable {
    private val state = AtomicInteger(OPEN)

    val accepting: Boolean get() = state.get() == OPEN

    fun submit(deliver: () -> Unit): Boolean {
        if (!state.compareAndSet(OPEN, QUEUED)) return false
        dispatch {
            // finish/onDestroy and this callback run on the same main thread.
            if (state.compareAndSet(QUEUED, CLOSED) && isCurrent()) deliver()
        }
        return true
    }

    override fun close() {
        state.set(CLOSED)
    }

    private companion object {
        const val OPEN = 0
        const val QUEUED = 1
        const val CLOSED = 2
    }
}
