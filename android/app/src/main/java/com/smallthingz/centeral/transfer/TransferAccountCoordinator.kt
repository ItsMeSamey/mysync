package com.smallthingz.centeral.transfer

import android.content.Context
import android.os.Handler
import android.os.Looper
import com.smallthingz.centeral.AccountOperation
import com.smallthingz.centeral.AccountOperationOwner
import com.smallthingz.centeral.AccountOperationState
import com.smallthingz.centeral.Identity
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.managedsync.ManagedRuntimeClosure
import com.smallthingz.centeral.network.CenteralVpnController
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.Executor
import java.util.concurrent.Executors

internal data class TransferAccountTransition(
    val operation: AccountOperation?,
    val error: String?,
    val cleanupPending: Boolean = false,
    val cleanupRunning: Boolean = false,
    val canRetryCleanup: Boolean = false,
)

internal interface AccountTransitionTransfers {
    fun retire(): CompletableFuture<TransferRuntimeRetirement>
    fun release(retirement: CompletableFuture<TransferRuntimeRetirement>): CompletableFuture<Unit>
    fun listen(identity: Identity, accountGeneration: Long)
}

internal interface AccountTransitionVpnLease : AutoCloseable {
    fun stopAndAwait(timeoutMillis: Long): Boolean
}

internal interface AccountTransitionManaged {
    fun retire(): CompletableFuture<ManagedRuntimeClosure>
    fun retryCleanup(retirement: CompletableFuture<ManagedRuntimeClosure>): CompletableFuture<ManagedRuntimeClosure>
    fun transitionCompleted(retirement: CompletableFuture<ManagedRuntimeClosure>): CompletableFuture<Unit>
    fun authenticated(identity: Identity, accountGeneration: Long): CompletableFuture<Unit>
}

/** One process-owned barrier for feature cleanup and the subsequent account mutation. */
internal class TransferAccountCoordinator internal constructor(
    private val account: AccountOperationOwner<Identity>,
    private val transfers: AccountTransitionTransfers,
    private val managed: AccountTransitionManaged,
    private val beginVpnTransition: () -> AccountTransitionVpnLease,
    private val post: (() -> Unit) -> Unit,
    private val checkUiThread: () -> Unit,
    private val cleanupExecutor: Executor,
) {
    private val listeners = CopyOnWriteArrayList<(TransferAccountTransition) -> Unit>()
    private var pending: Pending? = null
    private var attachmentToken = Any()
    @Volatile private var state = TransferAccountTransition(null, null)

    private class Pending(
        val kind: AccountOperation,
        val baseline: AccountOperationState<Identity>,
        val vpn: AccountTransitionVpnLease,
        var action: (() -> Identity)?,
    ) {
        var retirement: CompletableFuture<TransferRuntimeRetirement>? = null
        var managedRetirement: CompletableFuture<ManagedRuntimeClosure>? = null
        var attempt = 0L
        var transferDone = false
        var transferReady = false
        var vpnDone = false
        var vpnStopped = false
        var managedDone = false
        var managedReady = false
        var running = false
        var cleanupComplete = false
        var submitted = false
        var accountFinished = false
        var releasing = false
        var transfersReleased = false
        var vpnReleased = false
        var managedReleased = false
        var releaseAttempt = 0L
        var transferReleaseDone = false
        var vpnReleaseDone = false
        var managedReleaseDone = false
        var completionError: String? = null
        val cleanupErrors = mutableListOf<String>()
        val historyErrors = mutableListOf<String>()
    }

    // Reconciliation belongs to ProcessAccountOperations/service. Observing must not start Bootstrap
    // while the user's first account action is being admitted.
    @Suppress("unused")
    private val accountSubscription = account.observe { observed -> post { settled(observed) } }

    fun snapshot(): TransferAccountTransition = state

    fun clearError() {
        checkUiThread()
        publish(state.copy(error = null))
    }

    fun subscribe(listener: (TransferAccountTransition) -> Unit): AutoCloseable {
        listeners += listener
        post { if (listener in listeners) listener(state) }
        return AutoCloseable { listeners -= listener }
    }

    fun submit(kind: AccountOperation, action: () -> Identity): Boolean {
        checkUiThread()
        require(kind != AccountOperation.Bootstrap)
        val baseline = account.snapshot()
        if (pending != null || baseline.operation != null || baseline.dashboard.operation != null) return false
        val vpn = try {
            // This admission is atomic with VPN Start/Retry. Its contract throws only before acquiring.
            beginVpnTransition()
        } catch (failure: Throwable) {
            publish(TransferAccountTransition(null, failure.message ?: "VPN admission could not be paused. Account data was not changed."))
            return false
        }
        val admitted = Pending(kind, baseline, vpn, action)
        pending = admitted
        attachmentToken = Any()
        beginCleanup(admitted)
        return true
    }

    /** Finishes cleanup only. An earlier account action/secret is never retained or replayed. */
    fun retryCleanup(): Boolean {
        checkUiThread()
        val admitted = pending ?: return false
        if (admitted.running || admitted.releasing || (admitted.submitted && !admitted.accountFinished)) return false
        check(admitted.action == null) { "An admitted account action is still pending" }
        if (admitted.cleanupComplete) release(admitted)
        else beginCleanup(admitted)
        return true
    }

    private fun beginCleanup(admitted: Pending) {
        check(pending === admitted && !admitted.running && !admitted.submitted)
        admitted.running = true
        admitted.cleanupErrors.clear()
        admitted.transferDone = false
        admitted.transferReady = false
        admitted.vpnDone = admitted.vpnStopped
        admitted.managedDone = admitted.managedReady
        val attempt = ++admitted.attempt
        publishPending(admitted)
        val retirement = try {
            admitted.retirement ?: transfers.retire().also { admitted.retirement = it }
        } catch (failure: Throwable) {
            admitted.transferDone = true
            cleanupFailure(admitted, failure.message ?: "Transfer cleanup could not start. Account data was not changed.")
            null
        }
        retirement?.whenComplete { outcome, failure ->
            post {
                if (pending !== admitted || admitted.attempt != attempt) return@post
                admitted.transferDone = true
                admitted.transferReady = failure == null && outcome?.safeForAccountShutdown == true
                outcome?.errors?.let { admitted.historyErrors += it }
                if (!admitted.transferReady) cleanupFailure(admitted,
                    failure?.message ?: "Transfer cleanup has not finished. Account data was not changed.")
                cleanupProgress(admitted)
            }
        }
        if (!admitted.managedDone) {
            val retirement = try {
                val previous = admitted.managedRetirement
                (if (previous == null) managed.retire() else managed.retryCleanup(previous))
                    .also { admitted.managedRetirement = it }
            } catch (failure: Throwable) {
                admitted.managedDone = true
                cleanupFailure(admitted, failure.message ?: "Managed folder cleanup could not start. Account data was not changed.")
                null
            }
            retirement?.whenComplete { outcome, failure ->
                post {
                    if (pending !== admitted || admitted.attempt != attempt) return@post
                    admitted.managedDone = true
                    admitted.managedReady = failure == null && outcome?.let {
                        it.joined && it.nativeReleased && it.foregroundReleased
                    } == true
                    outcome?.errors?.let { admitted.historyErrors += it }
                    if (!admitted.managedReady) cleanupFailure(admitted,
                        failure?.message ?: "Managed folder cleanup has not finished. Account data was not changed.")
                    cleanupProgress(admitted)
                }
            }
        }
        if (!admitted.vpnDone) {
            try {
                cleanupExecutor.execute {
                    val stopped = runCatching { admitted.vpn.stopAndAwait(VPN_STOP_TIMEOUT_MS) }
                    post {
                        if (pending !== admitted || admitted.attempt != attempt) return@post
                        admitted.vpnDone = true
                        admitted.vpnStopped = stopped.getOrNull() == true
                        if (!admitted.vpnStopped) cleanupFailure(admitted,
                            stopped.exceptionOrNull()?.message ?: "VPN cleanup has not finished. Account data was not changed.")
                        cleanupProgress(admitted)
                    }
                }
            } catch (failure: Throwable) {
                admitted.vpnDone = true
                cleanupFailure(admitted, failure.message ?: "VPN cleanup could not start. Account data was not changed.")
            }
        }
        cleanupProgress(admitted)
    }

    private fun cleanupFailure(admitted: Pending, error: String) {
        admitted.action = null
        admitted.completionError = error
        admitted.cleanupErrors += error
        publishPending(admitted)
    }

    private fun cleanupProgress(admitted: Pending) {
        if (pending !== admitted || !admitted.running) return
        if (!admitted.transferDone || !admitted.vpnDone || !admitted.managedDone) return
        admitted.running = false
        if (!admitted.transferReady || !admitted.vpnStopped || !admitted.managedReady) {
            publishPending(admitted)
            return
        }
        admitted.cleanupComplete = true
        val once = admitted.action
        admitted.action = null
        if (once == null) {
            // An earlier failed attempt discarded its action. Completing cleanup cannot reinstate it.
            admitted.completionError = "Cleanup finished. The requested account action was not sent. Choose it again to continue."
            release(admitted)
            return
        }
        val baseline = admitted.baseline
        val current = account.snapshot()
        if (current.identity != baseline.identity || current.accountGeneration != baseline.accountGeneration ||
            current.operation != null || current.dashboard.operation != null) {
            admitted.completionError = "The account changed while features were closing. The requested action was not sent."
            release(admitted)
            return
        }
        admitted.submitted = true
        val accepted = try {
            account.submit(admitted.kind) {
                val entered = account.snapshot()
                check(entered.identity == baseline.identity &&
                    entered.accountGeneration == baseline.accountGeneration + 1 && entered.operation == admitted.kind) {
                    "The original account changed before the operation entered."
                }
                once()
            }
        } catch (failure: Throwable) {
            // Submission may have changed AccountOperationOwner state before an executor failure.
            // Retain both barriers; no fabricated completion and no retry of the account action.
            admitted.completionError = failure.message ?: "Account submission outcome is unknown. Cleanup ownership is retained."
            val observed = account.snapshot()
            if (observed.revision == baseline.revision && observed.accountGeneration == baseline.accountGeneration &&
                observed.identity == baseline.identity && observed.operation == null && observed.dashboard.operation == null) {
                admitted.submitted = false
                release(admitted)
                return
            }
            publishPending(admitted)
            return
        }
        if (!accepted) {
            admitted.submitted = false
            admitted.completionError = "Another account operation started. The requested action was not sent."
            release(admitted)
        } else {
            publishPending(admitted)
            // A fast action can settle before an observer delivery.
            settled(account.snapshot())
        }
    }

    private fun settled(observed: AccountOperationState<Identity>) {
        val admitted = pending ?: return
        if (!admitted.submitted || admitted.accountFinished || admitted.releasing || observed.operation != null) return
        if (observed.revision <= admitted.baseline.revision + 1 ||
            observed.accountGeneration <= admitted.baseline.accountGeneration) return
        admitted.accountFinished = true
        admitted.completionError = observed.error
        release(admitted)
    }

    private fun release(admitted: Pending) {
        if (pending !== admitted || admitted.releasing) return
        check(admitted.cleanupComplete && (!admitted.submitted || admitted.accountFinished))
        admitted.releasing = true
        admitted.transferReleaseDone = admitted.transfersReleased
        admitted.vpnReleaseDone = admitted.vpnReleased
        admitted.managedReleaseDone = admitted.managedReleased
        val attempt = ++admitted.releaseAttempt
        publishPending(admitted)
        if (!admitted.transfersReleased) {
            val release = try { transfers.release(checkNotNull(admitted.retirement)) } catch (failure: Throwable) {
                admitted.transferReleaseDone = true
                releaseFailure(admitted, failure)
                null
            }
            release?.whenComplete { _, failure ->
                post {
                    if (pending !== admitted || admitted.releaseAttempt != attempt) return@post
                    admitted.transferReleaseDone = true
                    if (failure != null) releaseFailure(admitted, failure) else admitted.transfersReleased = true
                    releaseProgress(admitted)
                }
            }
        }
        if (!admitted.vpnReleased) {
            try {
                admitted.vpn.close()
                admitted.vpnReleased = true
            } catch (failure: Throwable) {
                releaseFailure(admitted, failure)
            } finally { admitted.vpnReleaseDone = true }
        }
        if (!admitted.managedReleased) {
            val release = try { managed.transitionCompleted(checkNotNull(admitted.managedRetirement)) } catch (failure: Throwable) {
                admitted.managedReleaseDone = true
                releaseFailure(admitted, failure)
                null
            }
            release?.whenComplete { _, failure ->
                post {
                    if (pending !== admitted || admitted.releaseAttempt != attempt) return@post
                    admitted.managedReleaseDone = true
                    if (failure != null) releaseFailure(admitted, failure) else admitted.managedReleased = true
                    releaseProgress(admitted)
                }
            }
        }
        releaseProgress(admitted)
    }

    private fun releaseProgress(admitted: Pending) {
        if (pending !== admitted || !admitted.releasing) return
        if (!admitted.transferReleaseDone || !admitted.vpnReleaseDone || !admitted.managedReleaseDone) return
        admitted.releasing = false
        if (!admitted.transfersReleased || !admitted.vpnReleased || !admitted.managedReleased) {
            publishPending(admitted)
            return
        }
        val token = attachmentToken
        pending = null
        publish(TransferAccountTransition(null, (admitted.historyErrors + listOfNotNull(admitted.completionError))
            .distinct().takeIf { it.isNotEmpty() }?.joinToString("\n")))
        // A completion listener may synchronously admit another transition.
        if (pending != null || attachmentToken !== token) return
        val current = account.snapshot()
        current.identity?.takeIf { it.authenticated && current.operation == null && current.dashboard.operation == null }?.let { identity ->
            runCatching { transfers.listen(identity, current.accountGeneration) }.onFailure { failure ->
                attachmentFailure(token, identity, current.accountGeneration, failure,
                    "Transfers could not attach to the settled account.")
            }
            if (pending != null || attachmentToken !== token) return@let
            val attached = try { managed.authenticated(identity, current.accountGeneration) } catch (failure: Throwable) {
                attachmentFailure(token, identity, current.accountGeneration, failure,
                    "Managed folders could not attach to the settled account.")
                null
            }
            attached?.whenComplete { _, failure ->
                if (failure != null) post {
                    attachmentFailure(token, identity, current.accountGeneration, failure,
                        "Managed folders could not attach to the settled account.")
                }
            }
        }
    }

    private fun attachmentFailure(token: Any, identity: Identity, generation: Long, failure: Throwable, fallback: String) {
        val latest = account.snapshot()
        if (attachmentToken === token && pending == null && latest.identity == identity && latest.accountGeneration == generation &&
            latest.operation == null && latest.dashboard.operation == null) {
            publish(TransferAccountTransition(null, (listOfNotNull(state.error) + (failure.message ?: fallback))
                .distinct().joinToString("\n")))
        }
    }

    private fun releaseFailure(admitted: Pending, failure: Throwable) {
        admitted.cleanupErrors += failure.message ?: "Feature cleanup ownership could not be released."
    }

    private fun publishPending(admitted: Pending) {
        val accountRunning = admitted.submitted && !admitted.accountFinished
        publish(TransferAccountTransition(
            operation = if (admitted.action != null || accountRunning) admitted.kind else null,
            error = (admitted.cleanupErrors + admitted.historyErrors + listOfNotNull(admitted.completionError))
                .distinct().takeIf { it.isNotEmpty() }?.joinToString("\n"),
            cleanupPending = true,
            cleanupRunning = admitted.running || admitted.releasing,
            canRetryCleanup = !admitted.running && !admitted.releasing && !accountRunning && admitted.action == null,
        ))
    }

    private fun publish(value: TransferAccountTransition) {
        state = value
        listeners.forEach { listener -> runCatching { listener(value) } }
    }

    companion object {
        private const val VPN_STOP_TIMEOUT_MS = 30_000L
        @Volatile private var instance: TransferAccountCoordinator? = null
        fun get(context: Context): TransferAccountCoordinator = instance ?: synchronized(this) {
            instance ?: create(context.applicationContext).also { instance = it }
        }

        private fun create(context: Context): TransferAccountCoordinator {
            val main = Handler(Looper.getMainLooper())
            val runtime = FileTransferRuntime.get(context)
            val managedRuntime = (context.applicationContext as CenteralApplication).managedSync
            return TransferAccountCoordinator(
                account = ProcessAccountOperations.get(context),
                transfers = object : AccountTransitionTransfers {
                    override fun retire() = runtime.retire()
                    override fun release(retirement: CompletableFuture<TransferRuntimeRetirement>) = runtime.releaseRetirementBarrier(retirement)
                    override fun listen(identity: Identity, accountGeneration: Long) {
                        runtime.listen(identity.publicId, accountGeneration)
                    }
                },
                managed = com.smallthingz.centeral.livefolder.SafUploadAccountBarrier(com.smallthingz.centeral.livefolder.SafDraftAccountBarrier(com.smallthingz.centeral.livefolder.SafCopyAccountBarrier(com.smallthingz.centeral.livefolder.SafExportAccountBarrier(object : AccountTransitionManaged {
                    override fun retire() = managedRuntime.retire()
                    override fun retryCleanup(retirement: CompletableFuture<ManagedRuntimeClosure>) = managedRuntime.retryCleanup(retirement)
                    override fun transitionCompleted(retirement: CompletableFuture<ManagedRuntimeClosure>) = managedRuntime.transitionCompleted(retirement)
                    override fun authenticated(identity: Identity, accountGeneration: Long) =
                        managedRuntime.authenticated(identity.publicId, accountGeneration).thenApply { Unit }
                }, (context.applicationContext as CenteralApplication).liveFolders), (context.applicationContext as CenteralApplication).sharedFolderCopies), (context.applicationContext as CenteralApplication).liveFolderDrafts), (context.applicationContext as CenteralApplication).sharedFolderUploads),
                beginVpnTransition = {
                    val lease = CenteralVpnController.beginAccountTransition(context)
                    object : AccountTransitionVpnLease {
                        override fun stopAndAwait(timeoutMillis: Long) = lease.stopAndAwait(timeoutMillis)
                        override fun close() = lease.close()
                    }
                },
                post = { action -> main.post { action() }; Unit },
                checkUiThread = { check(Looper.myLooper() == Looper.getMainLooper()) },
                cleanupExecutor = Executors.newSingleThreadExecutor { job -> Thread(job, "CenteralAccountCleanup") },
            )
        }
    }
}
