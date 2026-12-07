package com.smallthingz.centeral.transfer

import android.os.Handler
import android.os.Looper
import java.util.concurrent.CompletableFuture
import java.util.concurrent.atomic.AtomicBoolean

internal fun interface TransferDataSyncLease {
    fun release(): CompletableFuture<Unit>
}

/** One actual Service lifetime, created only after successful remoteMessaging promotion. */
internal class TransferForegroundSession(
    private val promoteDataSync: () -> Unit,
    private val returnToMessaging: () -> Unit,
    private val invalidated: (TransferForegroundSession, String) -> Unit,
) {
    private val main = Handler(Looper.getMainLooper())
    private val active = AtomicBoolean(true)
    // Service callbacks and lease mutations are serialized on Android's main thread.
    private val leases = mutableSetOf<Any>()

    fun isActive(): Boolean = active.get()

    fun acquireDataSync(): CompletableFuture<TransferDataSyncLease> {
        val result = CompletableFuture<TransferDataSyncLease>()
        main.post {
            try {
                check(active.get()) { "The Provider foreground service ended" }
                if (leases.isEmpty()) promoteDataSync()
                check(active.get()) { "The Provider foreground service ended" }
                val token = Any()
                leases += token
                val released = AtomicBoolean(false)
                val releaseResult = CompletableFuture<Unit>()
                result.complete(TransferDataSyncLease {
                    if (released.compareAndSet(false, true)) main.post {
                        try {
                            if (leases.remove(token) && leases.isEmpty() && active.get()) returnToMessaging()
                            releaseResult.complete(Unit)
                        } catch (failure: RuntimeException) {
                            end(failure.message ?: "Cannot update foreground service type")
                            releaseResult.completeExceptionally(failure)
                        }
                    }
                    releaseResult
                })
            } catch (failure: RuntimeException) {
                result.completeExceptionally(failure)
            }
        }
        return result
    }

    /** Main-thread service destruction, startup failure, or dataSync timeout. No joined claim here. */
    fun end(reason: String) {
        check(Looper.myLooper() == Looper.getMainLooper())
        if (active.compareAndSet(true, false)) {
            leases.clear()
            invalidated(this, reason)
        }
    }
}
