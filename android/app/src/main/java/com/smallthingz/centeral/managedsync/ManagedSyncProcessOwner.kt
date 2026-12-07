package com.smallthingz.centeral.managedsync

import android.content.Context
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.transfer.TransferForegroundSession
import java.util.UUID
import java.util.Collections
import java.util.concurrent.CompletableFuture
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

/** Read-only saved metadata. The actual nonce is retained for subsequent exact-owner action lookup. */
internal data class ManagedFolderSnapshot(val binding: ManagedNativeBinding, val folders: List<ManagedAttachment>)

/** Application lifetime owner. Service/Activity callbacks never wait for its control work. */
internal class ManagedSyncProcessOwner(context: Context, val roots: ManagedRootBackend) {
    private val application = context.applicationContext as CenteralApplication
    private val monitor = Any()
    private val control = Mutex()
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private var foreground: TransferForegroundSession? = null
    private var runtimeForeground: TransferForegroundSession? = null
    @Volatile private var runtime: ManagedSyncRuntime? = null
    private var uncertainOpen: ManagedOpenUncertain? = null
    private var provisionalOpened = false
    private var provisionalReleased = false
    private var scheduledNonce: String? = null
    private var retirement: CompletableFuture<ManagedRuntimeClosure>? = null
    private var accountTransitionRetirement = false

    fun foregroundStarted(session: TransferForegroundSession) = synchronized(monitor) {
        check(session.isActive())
        check(foreground == null || foreground === session) { "The previous managed foreground owner has not ended" }
        foreground = session
    }

    /** Ends admission now. The returned future is the actual retained cleanup, not a Service callback receipt. */
    fun foregroundLost(session: TransferForegroundSession): CompletableFuture<ManagedRuntimeClosure>? = synchronized(monitor) {
        if (foreground !== session) return@synchronized null
        foreground = null
        retire(accountTransition = false)
    }

    /** Call on an authenticated idle account observation; capture the Provider off the account worker. */
    fun authenticated(account: String, accountGeneration: Long): CompletableFuture<ManagedNativeBinding> {
        val result = CompletableFuture<ManagedNativeBinding>()
        scope.launch {
            try {
                completeServiceRetirement()
                control.withLock {
                    val service = synchronized(monitor) {
                        check(retirement == null) { "Managed account retirement has not completed its transition" }
                        checkNotNull(foreground?.takeIf { it.isActive() }) { "The Provider foreground service is unavailable" }
                    }
                    check(uncertainOpen == null) { "The original managed owner open still needs reconciliation" }
                    val captured = capture(account, accountGeneration)
                    val previous = runtime
                    val owned = if (previous != null) {
                        check(matches(previous.binding, captured.account, captured.accountGeneration, captured.providerGeneration) &&
                            runtimeForeground === service) { "Retire the original managed owner before replacing it" }
                        previous
                    } else {
                        ManagedSyncRuntime.open(application, captured, roots, service,
                            onOwned = { owned -> synchronized(monitor) {
                                runtime = owned
                                runtimeForeground = service
                                if (retirement != null) owned.closeAdmission()
                            } },
                            onOpenUncertain = { uncertainOpen = it; provisionalOpened = false; provisionalReleased = false })
                    }
                    val scheduling = synchronized(monitor) {
                        check(retirement == null && foreground === service && service.isActive()) {
                            "The managed owner changed during startup; its cleanup remains retained"
                        }
                        if (scheduledNonce != owned.binding.nonce) ManagedSyncWorker.schedule(application, owned.binding) else null
                    }
                    scheduling?.result?.get()
                    scheduledNonce = owned.binding.nonce
                    synchronized(monitor) {
                        check(retirement == null && foreground === service && service.isActive()) { "Managed startup was retired" }
                    }
                    // The native Stopping record survives a lost Binder callback/process death.
                    // Failed drains remain saved for explicit recovery, not automatic mutation replay.
                    runCatching { owned.reconcileCallerStops(owned.binding) }.onFailure {
                        android.util.Log.w("Centeral", "Application folder Stop needs cleanup review")
                    }
                    result.complete(owned.binding)
                }
            } catch (failure: Throwable) { result.completeExceptionally(failure) }
        }
        return result
    }

    /** Binder only wakes the exact existing owner. It never opens a replacement account/runtime. */
    fun callerStopped(account: String, providerGeneration: String, appId: String,
        operationId: ManagedSyncOperationId): CompletableFuture<Unit> {
        val owned = synchronized(monitor) {
            runtime?.takeIf { it.binding.account == account && it.binding.providerGeneration == providerGeneration &&
                retirement == null && uncertainOpen == null && foreground?.isActive() == true &&
                foreground === runtimeForeground }
        } ?: return CompletableFuture.completedFuture(Unit) // Startup scans the durable native request.
        val expected = owned.binding
        val result = CompletableFuture<Unit>()
        scope.launch {
            try {
                control.withLock {
                    synchronized(monitor) {
                        check(runtime === owned && owned.binding == expected && retirement == null &&
                            foreground === runtimeForeground && foreground?.isActive() == true) {
                            "The managed Stop owner was retired"
                        }
                    }
                    owned.reconcileCallerStops(expected, appId, operationId)
                    result.complete(Unit)
                }
            } catch (failure: Throwable) { result.completeExceptionally(failure) }
        }
        return result
    }

    /** A queued Worker can only reuse its exact live owner; lookup never bootstraps/rebinds work. */
    internal fun ownsReportRuntime(expected: ManagedNativeBinding, owned: ManagedSyncRuntime): Boolean = synchronized(monitor) {
        retirement == null && uncertainOpen == null && runtime === owned && owned.binding == expected &&
            foreground != null && foreground === runtimeForeground && foreground?.isActive() == true
    }

    /** A queued Worker can only reuse its exact live owner; lookup never bootstraps/rebinds work. */
    suspend fun managedSyncRuntime(account: String, accountGeneration: Long, providerGeneration: String,
        ownerNonce: String): ManagedSyncRuntime? =
        withContext(Dispatchers.IO) { control.withLock {
            val service = synchronized(monitor) {
                if (retirement != null) return@withLock null
                foreground?.takeIf { it.isActive() } ?: return@withLock null
            }
            val owned = runtime ?: return@withLock null
            if (uncertainOpen != null || runtimeForeground !== service ||
                owned.binding.nonce != ownerNonce ||
                !matches(owned.binding, account, accountGeneration, providerGeneration)) return@withLock null
            val actual = try { capture(account, accountGeneration) } catch (_: IllegalStateException) { return@withLock null }
            if (actual.providerGeneration != providerGeneration) return@withLock null
            synchronized(monitor) {
                if (retirement != null || foreground !== service || !service.isActive()) null else owned
            }
        } }

    /** Call before AccountOperationOwner.submit: the native cleanup must not queue behind account shutdown. */
    fun retire(): CompletableFuture<ManagedRuntimeClosure> = retire(accountTransition = true)

    /** Explicit cleanup retry never replays a discarded account action or creates a new native owner. */
    fun retryCleanup(expected: CompletableFuture<ManagedRuntimeClosure>): CompletableFuture<ManagedRuntimeClosure> = synchronized(monitor) {
        check(retirement === expected && expected.isDone && !expected.isCancelled) { "The managed cleanup attempt changed" }
        val result = CompletableFuture<ManagedRuntimeClosure>()
        retirement = result
        scope.launch {
            try {
                control.withLock {
                    val provisional = uncertainOpen
                    val closure = if (provisional != null) {
                        val native = provisional.owner
                        if (!provisionalOpened) { native.reconcileOpen(); provisionalOpened = true }
                        if (!provisionalReleased) {
                            if (native.pendingCommand() == "release") {
                                val receipt = native.reconcile()
                                check(receipt.successful && receipt.command == "release" && receipt.data().getBoolean("released")) {
                                    "The original managed owner release remains unresolved"
                                }
                            } else {
                                check(native.pendingCommand() == null)
                                native.release()
                            }
                            provisionalReleased = true
                        }
                        uncertainOpen = null
                        ManagedRuntimeClosure(true, true, true, emptyList())
                    } else runtime?.retryRetirementAndAwait() ?: ManagedRuntimeClosure(true, true, true, emptyList())
                    result.complete(closure)
                }
            } catch (failure: Throwable) { result.completeExceptionally(failure) }
        }
        result
    }

    /** Explicit folder recovery uses the retained exact process owner, including while admission is closed. */
    fun recover(expected: ManagedNativeBinding, attachmentId: String): CompletableFuture<ManagedAttachment> {
        val result = CompletableFuture<ManagedAttachment>()
        scope.launch {
            try {
                control.withLock {
                    val owned = checkNotNull(runtime)
                    check(owned.binding == expected && uncertainOpen == null) { "The original folder recovery owner changed" }
                    val service = synchronized(monitor) {
                        checkNotNull(foreground?.takeIf { it.isActive() }) { "The Provider foreground service is unavailable" }
                    }
                    val recovered = owned.recover(attachmentId, service)
                    if (recovered.request.status == ManagedSyncStatus.Stopping) {
                        owned.reconcileCallerStops(expected, recovered.request.appId, recovered.request.operationId)
                        result.complete(owned.folders().single { it.attachmentId == attachmentId })
                    } else result.complete(recovered)
                }
            } catch (failure: Throwable) { result.completeExceptionally(failure) }
        }
        return result
    }

    private fun retire(accountTransition: Boolean): CompletableFuture<ManagedRuntimeClosure> = synchronized(monitor) {
        if (accountTransition) accountTransitionRetirement = true
        runtime?.closeAdmission()
        retirement?.let { return@synchronized it }
        val result = CompletableFuture<ManagedRuntimeClosure>()
        accountTransitionRetirement = accountTransition
        retirement = result
        scope.launch {
            try {
                control.withLock {
                    // Cancellation is scheduling policy, not proof that an entered worker has joined.
                    val schedulingFailure = runCatching { ManagedSyncWorker.cancelScheduling(application).result.get() }.exceptionOrNull()
                    if (schedulingFailure == null) scheduledNonce = null
                    val uncertain = uncertainOpen
                    val closure = if (uncertain != null) {
                        ManagedRuntimeClosure(false, false, false, listOf("The original managed owner open needs explicit reconciliation"))
                    } else runtime?.retireAndAwait() ?: ManagedRuntimeClosure(true, true, true, emptyList())
                    result.complete(if (schedulingFailure == null) closure else closure.copy(
                        errors = closure.errors + "Managed periodic scheduling cancellation was not confirmed"))
                }
            } catch (failure: Throwable) { result.completeExceptionally(failure) }
        }
        result
    }

    /** Only actual completed account/Provider transition (or explicit abort) may release this exact barrier. */
    fun transitionCompleted(expected: CompletableFuture<ManagedRuntimeClosure>): CompletableFuture<Unit> {
        val result = CompletableFuture<Unit>()
        scope.launch {
            try {
                control.withLock { synchronized(monitor) {
                    check(retirement === expected && expected.isDone && !expected.isCompletedExceptionally && !expected.isCancelled)
                    val closed = expected.getNow(null)
                    check(closed != null && closed.joined && closed.nativeReleased && closed.foregroundReleased) {
                        "The original managed owner has not closed safely"
                    }
                    check(uncertainOpen == null)
                    runtime = null
                    runtimeForeground = null
                    retirement = null
                    accountTransitionRetirement = false
                } }
                result.complete(Unit)
            } catch (failure: Throwable) { result.completeExceptionally(failure) }
        }
        return result
    }

    // A new real Service may replace an ended Service after actual cleanup. It cannot consume
    // a barrier claimed by an account transition, even if that claim arrived while cleanup ran.
    private suspend fun completeServiceRetirement() {
        val expected = synchronized(monitor) { retirement?.takeUnless { accountTransitionRetirement } } ?: return
        val closed = withContext(Dispatchers.IO) { expected.get() }
        control.withLock { synchronized(monitor) {
            if (retirement !== expected || accountTransitionRetirement) return@withLock
            check(foreground?.isActive() == true && closed.joined && closed.nativeReleased && closed.foregroundReleased) {
                "The original managed Service owner has not closed safely"
            }
            check(uncertainOpen == null)
            runtime = null
            runtimeForeground = null
            retirement = null
        } }
    }

    private fun capture(account: String, generation: Long): ManagedNativeBinding {
        val owner = application.builtinRequests.syncTransport().forAccount(account, generation)
        return ManagedNativeBinding(account, generation, checkNotNull(owner.providerGeneration),
            UUID.randomUUID().toString().replace("-", ""))
    }

    /** Existing owner metadata only. Subsequent actions still require fresh managedSyncRuntime admission. */
    suspend fun bindingForOwner(account: String, accountGeneration: Long, providerGeneration: String): ManagedNativeBinding? =
        withContext(Dispatchers.IO) { control.withLock {
            val owned = runtime ?: return@withLock null
            synchronized(monitor) {
                val service = foreground
                if (retirement != null || uncertainOpen != null || service == null || !service.isActive() ||
                    runtimeForeground !== service || !matches(owned.binding, account, accountGeneration, providerGeneration)) null
                else owned.binding
            }
        } }

    /** Local saved-folder summary for an already reviewed exact owner; never dispatches a native command or job. */
    suspend fun foldersFor(expected: ManagedNativeBinding, appId: String): List<ManagedAttachment>? =
        folderSnapshot(expected.account, expected.accountGeneration, expected.providerGeneration, expected.nonce, appId)?.folders

    /** Metadata only: captures the existing managed nonce without bootstrapping or granting action authority. */
    suspend fun foldersForOwner(account: String, accountGeneration: Long, providerGeneration: String,
        appId: String): ManagedFolderSnapshot? = folderSnapshot(account, accountGeneration, providerGeneration, null, appId)

    private suspend fun folderSnapshot(account: String, accountGeneration: Long, providerGeneration: String,
        expectedNonce: String?, appId: String): ManagedFolderSnapshot? =
        withContext(Dispatchers.IO) { control.withLock {
            require(appId.isNotEmpty())
            val owned = runtime ?: return@withLock null
            val service = synchronized(monitor) {
                if (retirement != null || !matches(owned.binding, account, accountGeneration, providerGeneration) ||
                    expectedNonce?.let { it != owned.binding.nonce } == true) return@withLock null
                foreground?.takeIf { it.isActive() && it === runtimeForeground } ?: return@withLock null
            }
            val rows = owned.folders().filter { it.request.intent.expectedAccount == account && it.request.appId == appId }
            synchronized(monitor) {
                if (retirement != null || runtime !== owned || foreground !== service || !service.isActive()) null
                else ManagedFolderSnapshot(owned.binding, Collections.unmodifiableList(rows))
            }
        } }

    private fun matches(binding: ManagedNativeBinding, account: String, generation: Long, provider: String) =
        binding.account == account && binding.accountGeneration == generation && binding.providerGeneration == provider
}
