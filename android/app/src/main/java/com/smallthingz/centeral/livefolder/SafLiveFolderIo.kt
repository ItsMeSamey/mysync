package com.smallthingz.centeral.livefolder

import android.os.CancellationSignal
import android.os.Looper
import android.os.OperationCanceledException
import java.io.Closeable
import java.util.concurrent.atomic.AtomicBoolean

/** One actual worker and optional cancellation worker. Completion never means Provider/output join.
 * The reservation owner must retain this object until awaitJoined succeeds. Cancellation can block
 * inside a provider or close; neither timeout nor a requested cancel releases its slot. */
internal class SafLiveFolderIo {
    private val lock = Any()
    private var active: Request? = null
    private var stopped = false

    fun start(action: (Scope) -> SafLiveFolderResult): Request = synchronized(lock) {
        check(!stopped && active == null) { "The preceding owned I/O must be joined first" }
        Request(action).also { request ->
            active = request
            try { request.worker.start() }
            catch (failure: Throwable) { request.startFailure = failure }
        }
    }

    fun stop(): Request? = synchronized(lock) {
        stopped = true
        active?.also { it.cancel() }
    }

    internal class Scope {
        val signal = CancellationSignal()
        private val cancelled = AtomicBoolean(false)
        private val lock = Any()
        private val handles = mutableListOf<OwnedHandle>()
        @Volatile var closeFailure: Throwable? = null
            private set
        private class OwnedHandle(val value: Closeable) {
            private val started = AtomicBoolean(false)
            @Volatile var settled = false
            fun close() {
                if (started.compareAndSet(false, true)) {
                    try { value.close() } finally { settled = true }
                }
            }
        }
        fun check() {
            if (cancelled.get()) throw OperationCanceledException()
            signal.throwIfCanceled()
        }
        fun <T : Closeable> track(value: T): T {
            synchronized(lock) { handles += OwnedHandle(value) }
            // A newly returned descriptor is retained even if cancellation won the open race.
            check()
            return value
        }
        fun cancel() {
            cancelled.set(true)
            try { signal.cancel() } finally { closeOwned() }
        }
        fun requestCancellation() { cancelled.set(true) }
        fun closeOwned() {
            val owned = synchronized(lock) { handles.toList().asReversed() }
            for (handle in owned) try { handle.close() }
            catch (failure: Throwable) {
                synchronized(lock) {
                    if (closeFailure == null) closeFailure = failure
                    else if (closeFailure !== failure) closeFailure!!.addSuppressed(failure)
                }
            }
        }
        fun settled(): Boolean = synchronized(lock) { closeFailure == null && handles.all { it.settled } }
    }

    inner class Request internal constructor(action: (Scope) -> SafLiveFolderResult) {
        private val scope = Scope()
        @Volatile private var output: SafLiveFolderResult? = null
        @Volatile internal var startFailure: Throwable? = null
        private var canceller: Thread? = null
        private var joined = false
        internal val worker = Thread({
            try {
                scope.check()
                output = action(scope)
                scope.check()
            } catch (_: OperationCanceledException) {
                output = SafLiveFolderResult.Failed(SafLiveFolderProblem.Cancelled)
            } catch (_: SecurityException) {
                output = SafLiveFolderResult.Failed(SafLiveFolderProblem.AuthorityLost)
            } catch (_: Throwable) {
                output = SafLiveFolderResult.Failed(SafLiveFolderProblem.ProviderFailure)
            } finally { scope.closeOwned() }
        }, "Centeral-live-folder-read")

        /** Nonblocking caller-side request; actual provider cancellation/close runs off the UI. */
        fun cancel() = synchronized(lock) {
            if (joined || canceller != null) return@synchronized
            scope.requestCancellation()
            val thread = Thread({ scope.cancel() }, "Centeral-live-folder-cancel")
            canceller = thread
            try { thread.start() }
            catch (failure: Throwable) { startFailure = failure }
        }

        /** Real joins only. A close failure deliberately retains the occupied reservation. */
        fun awaitJoined(timeoutMillis: Long): Boolean {
            check(Looper.myLooper() != Looper.getMainLooper()) { "Join off the UI thread" }
            require(timeoutMillis in 0..60_000)
            val end = System.nanoTime() + timeoutMillis * 1_000_000
            fun join(thread: Thread) {
                val remaining = end - System.nanoTime()
                if (thread.isAlive && remaining > 0) thread.join((remaining / 1_000_000).coerceAtLeast(1))
            }
            join(worker)
            val cancellation = synchronized(lock) { canceller }
            cancellation?.let(::join)
            return synchronized(lock) {
                if (joined) true
                else if (worker.isAlive || cancellation !== canceller || canceller?.isAlive == true ||
                    startFailure != null || !scope.settled()) false
                else {
                    check(active === this)
                    joined = true
                    active = null
                    true
                }
            }
        }

        /** Data is withheld until the actual owned I/O and cancellation threads have joined. */
        fun result(): SafLiveFolderResult = synchronized(lock) {
            check(joined)
            // Cancellation after worker output but before join cannot publish that output.
            try { scope.check(); checkNotNull(output) }
            catch (_: OperationCanceledException) { SafLiveFolderResult.Failed(SafLiveFolderProblem.Cancelled) }
        }
    }
}
