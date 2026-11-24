package com.smallthingz.centeralsync

import kotlinx.coroutines.asContextElement

/** Scoped to a real engine coroutine. A sync failure is distinct from an owned close failure. */
internal class ManagedCleanupObservation {
    private val failures = mutableListOf<Throwable>()
    @Synchronized fun record(failure: Throwable) { if (failures.none { it === failure }) failures += failure }
    @Synchronized fun failure(): Throwable? = failures.firstOrNull()?.also { first ->
        failures.drop(1).filter { later -> first.suppressed.none { it === later } }.forEach(first::addSuppressed)
    }
    fun context() = current.asContextElement(this)
    companion object {
        val current = ThreadLocal<ManagedCleanupObservation?>()
        fun closedWithFailure(failure: Throwable) { current.get()?.record(failure) }
    }
}

/** Same close/suppression order as use; records only actual failures of owned closes. */
internal inline fun <T : AutoCloseable?, R> T.trackedUse(block: (T) -> R): R {
    var failure: Throwable? = null
    try { return block(this) } catch (caught: Throwable) { failure = caught; throw caught }
    finally {
        if (this != null) try { close() } catch (close: Throwable) {
            ManagedCleanupObservation.closedWithFailure(close)
            val previous = failure
            if (previous == null) throw close
            if (previous !== close) previous.addSuppressed(close)
        }
    }
}
