package com.smallthingz.centeral.managedsync

import android.content.Context
import android.net.Uri
import android.os.SystemClock
import com.smallthingz.centeralsync.ManagedFolderEngine
import com.smallthingz.centeralsync.ManagedFolderEngineBinding
import com.smallthingz.centeralsync.ManagedFolderEngineOutcome
import com.smallthingz.centeralsync.ManagedFolderRunProgress
import com.smallthingz.centeralsync.NativeSyncRootReservations
import com.smallthingz.centeralsync.SyncMode
import com.smallthingz.centeral.transfer.TransferForegroundSession
import com.smallthingz.centeral.transfer.TransferDataSyncLease
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.launch
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.isActive
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

internal data class ManagedRunResult(val attachmentId: String, val syncError: String?, val cleanupError: String?)
internal enum class ManagedInitialSync { Started, DeferredBusy, ObservedChanged }
/** Identity-distinct lifecycle observation. Ended does not mean successful; no history is persisted. */
internal class ManagedCycleActivity(val binding: ManagedNativeBinding, val attachmentId: String,
    val running: Boolean = true, val progress: ManagedFolderRunProgress? = null,
    val cycle: Any = Any())
internal data class ManagedRuntimeClosure(val joined: Boolean, val nativeReleased: Boolean,
    val foregroundReleased: Boolean, val errors: List<String>)
internal class ManagedAppStopLease internal constructor(private val releaseAction: suspend () -> Unit) {
    /** Release only at the actual UnregisterApp terminal callback, never when its UI closes. */
    suspend fun release() = releaseAction()
}
internal data class ManagedPeerObservation(val terminal: Boolean, val receipt: ManagedPeerReceipt?, val error: String? = null)
internal interface ManagedPeerCheck {
    /** Local cancellation signal only; the original worker remains owned until it actually returns. */
    fun cancel()
    suspend fun await(): ManagedPeerObservation
    suspend fun reconcile(): ManagedPeerObservation
}

/** One process-owned account/Provider generation. Activity recreation never constructs a replacement. */
internal class ManagedSyncRuntime internal constructor(
    private val context: Context,
    private val store: ManagedAttachmentStore,
    private val roots: ManagedRootBackend,
    private val native: NativeManagedSync,
    private val foreground: TransferForegroundSession,
    private val engine: ManagedEngineRunner = ActualManagedEngineRunner,
) {
    val binding get() = native.binding
    private val control = Mutex()
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val rootTransactions = NativeSyncRootReservations(context)
    @Volatile private var accepting = true
    @Volatile private var fault: Throwable? = null
    @Volatile private var foregroundFailure: Throwable? = null
    private var nativeReleased = false
    private val blockedApps = mutableSetOf<String>()
    private val appStopTokens = mutableMapOf<String, String>()
    private val issuedAppStops = mutableSetOf<String>()
    private var running: Pair<String, Deferred<ManagedRunResult>>? = null
    private val activityMonitor = Any()
    private var progressTask: Job? = null
    private val mutableActivity = MutableStateFlow<ManagedCycleActivity?>(null)
    private val activity = mutableActivity.asStateFlow()
    private val peerMonitor = Any()
    private val peerReports = native.peerReports()
    private var peerCheck: OwnedPeerCheck? = null
    private var peerInventory: Pair<CompletableDeferred<Unit>, Deferred<*>>? = null
    private var peerEpoch = 0L

    /** A short read of the retained ledger, never a new store or a data-command lock. */
    internal fun verifyPeerRow(expected: ManagedAttachment) {
        check(accepting && foreground.isActive() && fault == null &&
            expected.request.intent.expectedAccount == binding.account &&
            expected.request.status == ManagedSyncStatus.Approved && expected.phase == ManagedLocalPhase.Active &&
            expected.request.attachmentId == expected.attachmentId && expected.request.selectedMode == expected.mode &&
            store.snapshot().singleOrNull { it.attachmentId == expected.attachmentId } == expected) {
            "The approved folder or its owner changed. Refresh before checking a device."
        }
    }

    /** Retain ordinary local inventory reads until return; a timeout cannot preempt synchronous JNI. */
    internal suspend fun <T> readPeerInventory(expected: ManagedAttachment, cancelled: Deferred<Unit>,
        work: (() -> Unit) -> T): T = withContext(Dispatchers.IO) {
        val signal = CompletableDeferred<Unit>()
        val task = synchronized(peerMonitor) {
            check(accepting && peerCheck == null && peerInventory == null) { "The previous device observation is still closing." }
            scope.async(start = CoroutineStart.LAZY) {
                fun admitted() {
                    check(!signal.isCompleted && !cancelled.isCompleted) { "Device discovery was cancelled." }
                    verifyPeerRow(expected)
                }
                admitted()
                work(::admitted).also { admitted() }
            }.also { peerInventory = signal to it }
        }
        try { withContext(NonCancellable) { task.await() } }
        finally { synchronized(peerMonitor) { if (peerInventory?.second === task && task.isCompleted) peerInventory = null } }
    }

    suspend fun startPeerCheck(expected: ManagedAttachment, target: ManagedPeerTarget,
        deadline: Long = SystemClock.elapsedRealtime() + 10_000): ManagedPeerCheck = withContext(Dispatchers.IO) {
        verifyPeerRow(expected)
        synchronized(peerMonitor) {
            check(accepting && peerCheck == null && peerInventory == null && SystemClock.elapsedRealtime() < deadline) { "The previous device report check still needs to close, or this check expired." }
            OwnedPeerCheck(expected, peerReports.reserve(expected.request, target), peerEpoch, deadline).also {
                peerCheck = it
                it.start()
            }
        }
    }

    private inner class OwnedPeerCheck(val row: ManagedAttachment, val query: ManagedPeerQuery, val epoch: Long,
        val deadline: Long) : ManagedPeerCheck {
        val cancellation = CompletableDeferred<Unit>()
        private lateinit var task: Deferred<ManagedPeerObservation>
        private val reconciliation = Mutex()
        @Volatile private var terminal: ManagedPeerObservation? = null
        fun start() {
            task = scope.async(start = CoroutineStart.LAZY) {
                coroutineScope {
                    val cancelWorker = launch(Dispatchers.IO) {
                        cancellation.await()
                        // Cancellation failure is not terminal proof. observe/reconcile retains the original.
                        try { peerReports.cancel(query) } catch (_: ManagedPeerUncertain) { }
                    }
                    try {
                        val valid = try { verifyPeerRow(row); true } catch (_: IllegalStateException) { false }
                        val receipt = if (!valid || cancellation.isCompleted || SystemClock.elapsedRealtime() >= deadline) {
                            cancellation.complete(Unit)
                            cancelWorker.join()
                            peerReports.reconcile(query)
                        } else peerReports.observe(query)
                        accept(receipt, deadline)
                    } finally { withContext(NonCancellable) { cancelWorker.cancelAndJoin() } }
                }
            }
            // The retained handle reaches its UI owner before await starts this lazy original.
            // Hide/rebind can therefore latch cancellation before any native observation.
        }
        override fun cancel() { cancellation.complete(Unit) }
        private fun accept(receipt: ManagedPeerReceipt, deadline: Long?): ManagedPeerObservation {
            check(receipt.query === query)
            val current = try { verifyPeerRow(row); true } catch (_: IllegalStateException) { false }
            val valid = synchronized(peerMonitor) { peerEpoch == epoch && !cancellation.isCompleted && current } &&
                (deadline == null || SystemClock.elapsedRealtime() < deadline)
            return ManagedPeerObservation(receipt.terminal, receipt.takeIf { valid },
                if (!valid) "The check ended after the folder, connection or view changed. Check again for a current report." else null)
        }
        private fun completed(outcome: ManagedPeerObservation): ManagedPeerObservation {
            val stillCurrent = try { verifyPeerRow(row); true } catch (_: IllegalStateException) { false }
            val visible = synchronized(peerMonitor) {
                if (stillCurrent && peerEpoch == epoch && !cancellation.isCompleted) outcome
                else outcome.copy(receipt = null, error = "The folder or view changed before the report was accepted.")
            }
            if (outcome.terminal) synchronized(peerMonitor) {
                terminal = visible
                if (peerCheck === this) peerCheck = null
            }
            return visible
        }
        override suspend fun await(): ManagedPeerObservation = withContext(NonCancellable) {
            completed(task.await()) // Awaiting the original includes its cancellation worker's normal return.
        }
        override suspend fun reconcile(): ManagedPeerObservation = reconciliation.withLock {
            withContext(NonCancellable + Dispatchers.IO) {
                terminal?.let { return@withContext completed(it) }
                // A caller cannot use a native cached receipt as a substitute for this original join.
                try { task.await().let { if (it.terminal) return@withContext completed(it) } }
                catch (_: Exception) { }
                completed(accept(peerReports.reconcile(query), null))
            }
        }
    }

    private fun cancelPeerCheck() = synchronized(peerMonitor) {
        peerEpoch++
        peerCheck?.cancel()
        peerInventory?.first?.complete(Unit)
    }
    private suspend fun joinPeerCheck(): String? {
        val inventory = synchronized(peerMonitor) { peerInventory?.also { it.first.complete(Unit) } }
        if (inventory != null) {
            try { inventory.second.await() } catch (_: Exception) { }
            synchronized(peerMonitor) { if (peerInventory === inventory && inventory.second.isCompleted) peerInventory = null }
        }
        val owned = synchronized(peerMonitor) { peerCheck?.also { it.cancel() } } ?: return null
        return try {
            val outcome = try { owned.await() } catch (_: Exception) { owned.reconcile() }
            if (outcome.terminal) null else "The original device report check is still closing."
        } catch (_: Exception) { "The original device report check needs cleanup reconciliation." }
    }
    fun activityFor(expected: ManagedNativeBinding): StateFlow<ManagedCycleActivity?> {
        check(expected == binding) { "The application-folder activity owner changed" }
        return activity
    }
    private data class CycleAttempt(val row: ManagedAttachment, var receipt: ManagedCycleReceipt? = null,
        var engineInvoked: Boolean = false, var closed: ManagedFolderEngineOutcome? = null,
        var finishConsumed: Boolean = false)
    @Volatile private var unfinished: CycleAttempt? = null

    companion object {
        suspend fun open(context: Context, binding: ManagedNativeBinding, roots: ManagedRootBackend,
            foreground: TransferForegroundSession, onOwned: (ManagedSyncRuntime) -> Unit,
            onOpenUncertain: (ManagedOpenUncertain) -> Unit): ManagedSyncRuntime =
            withContext(Dispatchers.IO) {
                val application = context.applicationContext
                val store = ManagedAttachmentStore.open(application)
                roots.initialize(store)
                // JNI validates this exact account and live Provider generation; no endpoint token is manufactured here.
                val native = try { NativeManagedSync.open(binding) } catch (uncertain: ManagedOpenUncertain) {
                    onOpenUncertain(uncertain)
                    throw uncertain
                }
                ManagedSyncRuntime(application, store, roots, native, foreground).also(onOwned)
            }
    }

    suspend fun folders(): List<ManagedAttachment> = withContext(Dispatchers.IO) { store.snapshot() }
    /** Serialize a reviewed access operation with local folder changes; no engine or SAF work. */
    suspend fun <T> withFolderAccess(expected: ManagedAttachment, work: () -> T): T =
        control.withLock { withContext(Dispatchers.IO) {
            admission(expected.request.appId)
            check(managedFolderAccessEligible(binding, expected) &&
                store.snapshot().singleOrNull { it.attachmentId == expected.attachmentId } == expected) {
                "The saved folder changed. Refresh before reviewing access."
            }
            check(running?.second?.isCompleted != false) { "Wait for the current folder operation before changing access." }
            work()
        } }
    suspend fun preservedCopies(expected: ManagedAttachment): com.smallthingz.centeralsync.ManagedPreservedCopies =
        control.withLock { withContext(Dispatchers.IO) {
            admission(expected.request.appId)
            check(expected.request.intent.expectedAccount == binding.account &&
                store.snapshot().singleOrNull { it.attachmentId == expected.attachmentId } == expected) {
                "The saved folder changed. Refresh before reviewing preserved copies."
            }
            check(running?.second?.isCompleted != false) { "Wait for the current folder operation before reviewing copies." }
            ManagedFolderEngine.preservedCopies(context, expected.engineBinding())
        } }
    /** Synchronous fence only; retirement still awaits the actual actor and service release. */
    fun closeAdmission() {
        synchronized(activityMonitor) {
            accepting = false
            withdrawProgress()
        }
        peerReports.closeAdmission()
        cancelPeerCheck()
    }
    suspend fun requests(after: ManagedPageCursor? = null): List<ManagedSyncRequestRecord> =
        control.withLock { withContext(Dispatchers.IO) { admission(); native.list(after) } }

    /** A verified caller notification or startup scan wakes the retained owner, never a UI removal. */
    suspend fun reconcileCallerStops(expected: ManagedNativeBinding, appId: String? = null,
        operationId: ManagedSyncOperationId? = null) = control.withLock { withContext(Dispatchers.IO) {
        require(expected == binding) { "The managed Stop owner changed" }
        require((appId == null) == (operationId == null))
        admission()
        val candidates = store.snapshot().filter {
            it.request.intent.expectedAccount == binding.account &&
                (appId == null || (it.request.appId == appId && it.request.operationId == operationId)) &&
                it.lastSyncError?.startsWith(CALLER_STOP_REVIEW) != true
        }
        for (saved in candidates) {
            // One unrelated live cycle owns the shared native facade. Leave its row/task
            // untouched; the durable Stop is discovered by a later scheduled pass.
            if (running?.let { it.first != saved.attachmentId && !it.second.isCompleted } == true) continue
            if (unfinished?.let { it.row.attachmentId != saved.attachmentId } == true) continue
            try {
                admission(saved.request.appId)
                val observed = currentRecord(saved)
                if (observed.status !in setOf(ManagedSyncStatus.Stopping, ManagedSyncStatus.Stopped)) continue
                require(observed.attachmentId == saved.attachmentId && observed.selectedMode == saved.mode) {
                    "The managed Stop attachment changed"
                }
                cancelPeerCheck()
                // Cancelling a local job is only a request. Keep this owner until its engine,
                // native Finish/ACK and foreground release have actually returned.
                joinRunning(saved.attachmentId)
                admission(saved.request.appId)
                val row = store.snapshot().single { it.attachmentId == saved.attachmentId }
                require(row.request.intent == saved.request.intent && row.request.appId == saved.request.appId &&
                    row.request.operationId == saved.request.operationId)
                check(unfinished == null && store.cycle(row.attachmentId) == null &&
                    store.pendingAcknowledgement(row.attachmentId) == null) {
                    "The original folder cycle requires explicit cleanup recovery"
                }
                val actual = currentRecord(row)
                require(actual.attachmentId == row.attachmentId && actual.selectedMode == row.mode &&
                    actual.status in setOf(ManagedSyncStatus.Stopping, ManagedSyncStatus.Stopped)) {
                    "The managed Stop request changed during cleanup"
                }
                val stopped = if (actual.status == ManagedSyncStatus.Stopped) actual else native.stop(actual)
                check(stopped.status == ManagedSyncStatus.Stopped)
                if (row.request != stopped || row.phase != ManagedLocalPhase.Stopping) {
                    store.update(row, row.copy(request = stopped, phase = ManagedLocalPhase.Stopping,
                        version = row.version + 1))
                }
                // Stopping the integration retains the user's folder, SAF grant and configuration.
            } catch (failure: Throwable) {
                if (running?.let { it.first == saved.attachmentId && !it.second.isCompleted } == true) {
                    // A rejected observation must not race the live actor's exact-row commit.
                    // Keep its owner/failure retained; explicit recovery first joins that actor.
                    fault = failure
                    throw failure
                }
                withContext(NonCancellable) {
                    try {
                        val row = store.snapshot().single { it.attachmentId == saved.attachmentId }
                        check(row.request.intent == saved.request.intent && row.request.appId == saved.request.appId &&
                            row.request.operationId == saved.request.operationId)
                        store.update(row, row.copy(phase = ManagedLocalPhase.NeedsReview, version = row.version + 1,
                            lastSyncError = CALLER_STOP_REVIEW + failure.diagnostic()))
                    } catch (saveFailure: Throwable) { fault = failure; failure.addDistinct(saveFailure) }
                }
                // A failed drain is visible and requires explicit recovery. Worker/startup
                // notifications must not silently retry a mutation or reconcile a lost reply.
                throw failure
            }
        }
    } }

    /** Picker adapter must match its outstanding ACTION_OPEN_DOCUMENT_TREE token before calling this. */
    suspend fun approve(expected: ManagedSyncRequestRecord, tree: Uri, localName: String,
        mode: ManagedSyncMode): ManagedAttachment = control.withLock { withContext(Dispatchers.IO) {
        admission(expected.appId)
        check(expected.intent.expectedAccount == binding.account && expected.status == ManagedSyncStatus.Pending)
        val id = UUID.randomUUID().toString().replace("-", "")
        val pending = ManagedAttachment(id, expected, tree.toString(), localName, mode, ManagedLocalPhase.ApprovalPending, 1)
        roots.stage(pending)
        try { rootTransactions.reserve(id, tree) } catch (failure: Throwable) {
            roots.discardUnreserved(id)
            throw failure
        }
        // A failure or lost reply retains the durable pending reservation. Never replay approval automatically.
        val approved = native.approve(expected, id, mode)
        check(approved.appId == expected.appId && approved.operationId == expected.operationId &&
            approved.intent == expected.intent && approved.attachmentId == id && approved.selectedMode == mode &&
            approved.status == ManagedSyncStatus.Approved)
        pending.copy(request = approved, phase = ManagedLocalPhase.Active, version = 2).also { store.update(pending, it) }
    } }

    suspend fun decline(expected: ManagedSyncRequestRecord): ManagedSyncRequestRecord = control.withLock {
        withContext(Dispatchers.IO) { admission(expected.appId); check(expected.status == ManagedSyncStatus.Pending); native.decline(expected) }
    }

    /** Approval is already committed. The process owner retains this task independently of the UI caller. */
    suspend fun startApprovedAttachment(expected: ManagedAttachment): ManagedInitialSync = control.withLock {
        withContext(Dispatchers.IO) {
            admission(expected.request.appId)
            check(expected.request.intent.expectedAccount == binding.account)
            // A completed task has finished its store commit. Never snapshot its row while
            // it is still running and then admit that stale snapshot just after it completes.
            if (running?.second?.isCompleted == false) return@withContext ManagedInitialSync.DeferredBusy
            val row = store.snapshot().singleOrNull { it.attachmentId == expected.attachmentId }
                ?: return@withContext ManagedInitialSync.ObservedChanged
            if (row != expected) return@withContext ManagedInitialSync.ObservedChanged
            if (startCycle(row, explicitRetry = false, deferIfBusy = true) == null)
                ManagedInitialSync.DeferredBusy else ManagedInitialSync.Started
        }
    }

    /** Periodic work never silently retries a failed or cleanup-pending folder. */
    suspend fun runScheduledAttachment(id: String): ManagedRunResult? = awaitAttachment(id, false, true)

    /** Explicit Sync now may retry sync errors; cancellation still joins the task this call started. */
    suspend fun runAttachment(id: String, explicitRetry: Boolean = false): ManagedRunResult =
        checkNotNull(awaitAttachment(id, explicitRetry, false))

    private suspend fun awaitAttachment(id: String, explicitRetry: Boolean, scheduled: Boolean): ManagedRunResult? {
        var ownedJob: Deferred<ManagedRunResult>? = null
        try {
        val job = control.withLock {
            withContext(Dispatchers.IO) {
                admission()
                if (running?.second?.isCompleted == false) {
                    // This snapshot is only an ownership check and is never used to start work.
                    val blockedRow = store.snapshot().single { it.attachmentId == id }
                    admission(blockedRow.request.appId)
                    check(blockedRow.request.intent.expectedAccount == binding.account)
                    if (scheduled) return@withContext null
                    error("Another application folder is still running")
                }
                val row = store.snapshot().single { it.attachmentId == id }
                admission(row.request.appId)
                if (scheduled && (row.phase != ManagedLocalPhase.Active || row.request.status != ManagedSyncStatus.Approved))
                    return@withContext null
                startCycle(row, explicitRetry, deferIfBusy = scheduled).also { ownedJob = it }
            }
        }
        return job?.await()
        }
        finally {
            // WorkManager cancellation is a request, not proof of closure. Wait for the actual actor and SAF calls.
            withContext(NonCancellable) {
                ownedJob?.let { job ->
                    if (!job.isCompleted) cancelCycle(job)
                    control.withLock { if (running?.second === job) running = null }
                }
            }
        }
    }

    /** Called only under control. A deferred caller owns no task and must never clear another caller's task. */
    private fun startCycle(row: ManagedAttachment, explicitRetry: Boolean, deferIfBusy: Boolean): Deferred<ManagedRunResult>? {
        admission(row.request.appId)
        if (running?.second?.isCompleted == false) {
            if (deferIfBusy) return null
            error("Another application folder is still running")
        }
        check(unfinished == null) { "The original owned folder cycle still needs cleanup recovery" }
        check(row.request.intent.expectedAccount == binding.account && row.request.status == ManagedSyncStatus.Approved)
        check(row.phase == ManagedLocalPhase.Active || (explicitRetry && row.phase == ManagedLocalPhase.NeedsReview))
        check(store.cycle(row.attachmentId) == null && store.pendingAcknowledgement(row.attachmentId) == null) {
            "The previous folder cycle requires explicit cleanup recovery"
        }
        cancelPeerCheck()
        val active = ManagedCycleActivity(binding, row.attachmentId)
        return scope.async(start = CoroutineStart.LAZY) {
            try { runCycle(row, active) }
            catch (cancelled: CancellationException) { throw cancelled }
            catch (failure: Throwable) {
                // No UI awaiter is required to observe an unexpected detached-task failure.
                // Keep the exact runtime fenced even if saving its diagnostic also fails.
                fault = failure
                withContext(NonCancellable + Dispatchers.IO) {
                    try {
                        val current = store.snapshot().single { it.attachmentId == row.attachmentId }
                        store.update(current, current.copy(version = current.version + 1,
                            phase = ManagedLocalPhase.NeedsReview, lastSyncError = failure.diagnostic()))
                    } catch (saveFailure: Throwable) { failure.addDistinct(saveFailure) }
                }
                ManagedRunResult(row.attachmentId, failure.diagnostic(), failure.diagnostic())
            }
        }.also { task ->
            running = row.attachmentId to task
            synchronized(activityMonitor) {
                mutableActivity.value = active
                if (accepting) progressTask = task
            }
            task.invokeOnCompletion {
                synchronized(activityMonitor) {
                    if (progressTask === task) progressTask = null
                    if (mutableActivity.value?.cycle === active.cycle) {
                        mutableActivity.value = ManagedCycleActivity(binding, row.attachmentId, running = false, cycle = active.cycle)
                    }
                }
            }
            task.start()
        }
    }

    private fun publishProgress(active: ManagedCycleActivity, progress: ManagedFolderRunProgress?) {
        synchronized(activityMonitor) {
            val current = mutableActivity.value ?: return
            if (current.cycle !== active.cycle || !current.running || current.progress == progress) return
            if (progressTask == null) return
            mutableActivity.value = ManagedCycleActivity(binding, active.attachmentId, progress = progress, cycle = active.cycle)
        }
    }

    private suspend fun runCycle(row: ManagedAttachment, active: ManagedCycleActivity): ManagedRunResult = withContext(Dispatchers.IO) {
        var receipt: ManagedCycleReceipt? = null
        var engineInvoked = false
        var closed: ManagedFolderEngineOutcome? = null
        var syncFailure: Throwable? = null
        var cleanupFailure: Throwable? = null
        var completionAcknowledged = false
        var foregroundLease: TransferDataSyncLease? = null
        val attempt = CycleAttempt(row).also { unfinished = it }
        var retained = false
        try {
            admission(row.request.appId)
            check(store.snapshot().singleOrNull { it.attachmentId == row.attachmentId } == row)
            // Blocking completion is on IO. Cancellation cannot discard an in-flight promotion token.
            foregroundLease = foreground.acquireDataSync().get()
            currentCoroutineContext().ensureActive()
            admission(row.request.appId)
            receipt = native.begin(row.request)
            attempt.receipt = receipt
            store.retainCycle(row, receipt)
            retained = true
            engineInvoked = true
            attempt.engineInvoked = true
            val operation = currentCoroutineContext()
            engine.run(context, row.engineBinding(), ManagedCycleTransport(native, row.request, receipt),
                { if (operation.isActive && closed == null) publishProgress(active, it) }) {
                closed = it
                attempt.closed = it
                publishProgress(active, null)
            }
            syncFailure = closed?.syncError
        } catch (failure: Throwable) { syncFailure = failure }
        finally { withContext(NonCancellable + Dispatchers.IO) {
            publishProgress(active, null)
            val actual = receipt
            cleanupFailure = closed?.cleanupError ?: if (engineInvoked && closed == null) {
                IllegalStateException("The actual folder engine cleanup outcome is unavailable")
            } else null
            if (actual != null && retained && !native.hasUncertainCommand()) {
                try {
                    try { native.finish(actual, cleanupFailure?.diagnostic(),
                        managedRunCompletion(row, actual, closed, syncFailure, cleanupFailure)); attempt.finishConsumed = true }
                    catch (failure: ManagedCommandRejected) { attempt.finishConsumed = true; throw failure }
                    if (cleanupFailure == null) {
                        acknowledgeCompletion(actual)
                        completionAcknowledged = true
                    }
                } catch (failure: Throwable) {
                    if (cleanupFailure == null) cleanupFailure = failure else cleanupFailure.addDistinct(failure)
                }
            } else if (native.hasUncertainCommand()) {
                cleanupFailure = cleanupFailure ?: IllegalStateException("Reconcile the original native command before continuing")
            } else if (actual != null && !retained) {
                cleanupFailure = cleanupFailure ?: IllegalStateException("The native cycle is retained until its local receipt can be saved")
            }
            try { foregroundLease?.release()?.get() } catch (failure: Throwable) {
                fault = failure
                foregroundFailure = failure
                if (cleanupFailure == null) cleanupFailure = failure else cleanupFailure.addDistinct(failure)
            }
            try {
                val current = store.snapshot().single { it.attachmentId == row.attachmentId }
                check(current == row)
                val error = syncFailure?.diagnostic() ?: cleanupFailure?.diagnostic()
                // Only a fully closed cycle records success; resume/recovery and later errors
                // retain the previous fact. A lost acknowledgement never creates this history.
                val completedAt = if (error == null && completionAcknowledged)
                    System.currentTimeMillis().takeIf { it > 0 } ?: current.lastCompletedSyncMs
                else current.lastCompletedSyncMs
                store.update(current, current.copy(version = current.version + 1,
                    phase = if (error == null) ManagedLocalPhase.Active else ManagedLocalPhase.NeedsReview,
                    lastSyncError = error, lastCompletedSyncMs = completedAt))
            } catch (failure: Throwable) {
                fault = failure
                if (cleanupFailure == null) cleanupFailure = failure else cleanupFailure.addDistinct(failure)
            }
            if (cleanupFailure == null && unfinished === attempt) unfinished = null
        } }
        ManagedRunResult(row.attachmentId, syncFailure?.diagnostic(), cleanupFailure?.diagnostic())
    }

    suspend fun pause(id: String): ManagedAttachment = control.withLock { withContext(Dispatchers.IO) {
        cancelPeerCheck()
        admission()
        joinRunning(id)
        val row = store.snapshot().single { it.attachmentId == id }
        check(store.cycle(id) == null && store.pendingAcknowledgement(id) == null) {
            "Finish the actual folder cycle cleanup before pausing"
        }
        val paused = native.pause(row.request)
        check(paused.status == ManagedSyncStatus.Paused)
        row.copy(request = paused, phase = ManagedLocalPhase.Paused, version = row.version + 1).also { store.update(row, it) }
    } }

    suspend fun resume(id: String): ManagedAttachment = control.withLock { withContext(Dispatchers.IO) {
        cancelPeerCheck()
        val row = store.snapshot().single { it.attachmentId == id }
        admission(row.request.appId)
        check(row.request.status == ManagedSyncStatus.Paused && store.cycle(id) == null && store.pendingAcknowledgement(id) == null)
        val resumed = native.resume(row.request, row.mode)
        check(resumed.status == ManagedSyncStatus.Approved)
        row.copy(request = resumed, phase = ManagedLocalPhase.Active, version = row.version + 1, lastSyncError = null)
            .also { store.update(row, it) }
    } }

    suspend fun remove(id: String) = control.withLock { withContext(Dispatchers.IO) { stopAndRemove(id) } }

    /** Explicit recovery only: reconcile an exact cached JNI outcome, then actual owned local journals. */
    suspend fun recover(id: String, cleanupForeground: TransferForegroundSession = foreground): ManagedAttachment = control.withLock { withContext(Dispatchers.IO) {
        cancelPeerCheck()
        joinRunning()
        check(cleanupForeground.isActive()) { "The Provider foreground service is unavailable" }
        var row = store.snapshot().single { it.attachmentId == id }
        check(row.request.intent.expectedAccount == binding.account)
        var lease: TransferDataSyncLease? = null
        try {
            lease = cleanupForeground.acquireDataSync().get()
            currentCoroutineContext().ensureActive()
            if (native.hasUncertainCommand()) {
                val command = native.pendingCommand()
                check(command != "release") { "Use account cleanup retry for the original owner release" }
                val attachment = native.pendingAttachmentId()
                val nonce = native.pendingCycleNonce()
                val expected = native.pendingExpectedRecord()
                if (attachment != null) check(attachment == id) { "The uncertain command belongs to another folder" }
                if (expected != null) check(expected.appId == row.request.appId &&
                    expected.operationId == row.request.operationId && expected.intent == row.request.intent) {
                    "The uncertain request belongs to another folder"
                }
                if (nonce != null) {
                    val owned = listOfNotNull(store.cycle(id), store.pendingAcknowledgement(id),
                        unfinished?.takeIf { it.row.attachmentId == id }?.receipt)
                    check(owned.any { it.nonce == nonce }) { "The uncertain cycle belongs to another folder" }
                }
                check(command == "list" || attachment != null || expected != null || nonce != null) {
                    "The uncertain native action has no matching folder binding"
                }
                if (command == "begin") check(unfinished?.row?.attachmentId == id) {
                    "Retain the original Begin owner before reconciling its reply"
                }
                val outcome = native.reconcile() // Cached exact invocation, never a fresh execution.
                if (outcome.command == "finish" || (outcome.successful && outcome.command == "acknowledge_cycle_completion")) {
                    unfinished?.takeIf { it.row.attachmentId == id }?.finishConsumed = true
                }
                if (outcome.successful && outcome.command == "begin") {
                    val receipt = ManagedCycleReceipt.fromJson(outcome.data().getJSONObject("receipt"))
                    check(receipt.attachmentId == id)
                    val attempt = checkNotNull(unfinished?.takeIf { it.row.attachmentId == id && !it.engineInvoked }) {
                        "The original begin owner is unavailable; retain the receipt for restart recovery"
                    }
                    attempt.receipt = receipt
                }
                if (!outcome.successful) {
                    // The real failed result remains visible. Read-only refresh below checks any durable partial state.
                    fault = null
                }
            }
            val attempt = unfinished?.takeIf { it.row.attachmentId == id }
            val liveReceipt = attempt?.receipt
            if (liveReceipt != null) {
                val ownedAttempt = checkNotNull(attempt)
                if (store.cycle(id) == null && store.pendingAcknowledgement(id) == null) store.retainCycle(row, liveReceipt)
                // Ownership belongs to this exact attempt, not whichever unrelated read ran most recently.
                if (!ownedAttempt.finishConsumed && store.pendingAcknowledgement(id) == null) {
                    val closed = if (!ownedAttempt.engineInvoked) ManagedFolderEngineOutcome(null, null) else
                        checkNotNull(ownedAttempt.closed) { "The original engine's actual closure outcome is unavailable" }
                    try { native.finish(liveReceipt, closed.cleanupError?.diagnostic()); ownedAttempt.finishConsumed = true }
                    catch (failure: ManagedCommandRejected) {
                        ownedAttempt.finishConsumed = true
                        // finish with cleanup debt relinquishes the live cycle but retains its durable nonce.
                        check(closed.cleanupError != null) { failure.message ?: "Native finish failed" }
                    }
                }
                unfinished = null
            }
            // During retirement only cleanup capabilities remain; do not reopen ordinary List admission.
            if (accepting) row = refreshRecord(row)
            val local = store.cycle(id)
            val ack = store.pendingAcknowledgement(id)
            val retainedReceipt = ack ?: local
            if (retainedReceipt != null) {
                val completion = native.completedCycle(retainedReceipt)
                if (completion != null) {
                    check(completion.receipt == retainedReceipt)
                    if (local != null) store.acknowledgeCycle(retainedReceipt)
                    if (!completion.acknowledged) native.acknowledgeCycleCompletion(retainedReceipt)
                    store.clearAcknowledged(retainedReceipt)
                } else {
                    check(ack == null) { "The exact native completion for this acknowledgement is unavailable" }
                    recoverLocalCycle(row, retainedReceipt)
                }
            } else {
                // Covers process death after native begin but before the first local receipt commit.
                val actual = native.recoveryReceipt(row.request)
                if (actual != null) { store.retainCycle(row, actual); recoverLocalCycle(row, actual) }
            }
            check(store.cycle(id) == null && store.pendingAcknowledgement(id) == null)
            fault = null
            // Only explicit recovery can clear a failed automatic Stop marker, after the
            // original uncertain command and all local/native cycle receipts are settled.
            if (row.lastSyncError?.startsWith(CALLER_STOP_REVIEW) == true) {
                row = row.copy(lastSyncError = null, version = row.version + 1).also { store.update(row, it) }
            }
            row
        } finally { withContext(NonCancellable + Dispatchers.IO) {
            try { lease?.release()?.get() } catch (failure: Throwable) {
                foregroundFailure = failure; fault = failure; throw failure
            }
        } }
    } }

    private suspend fun recoverLocalCycle(row: ManagedAttachment, receipt: ManagedCycleReceipt) {
        check(native.recoveryReceipt(row.request) == receipt) { "The saved native cycle changed" }
        native.recover(row.request, receipt)
        var closed: ManagedFolderEngineOutcome? = null
        try {
            engine.recover(context, row.engineBinding(), admit = {
                val admitted = native.validateRecovery(receipt)
                check(admitted.receipt == receipt && admitted.approval.appId == row.request.appId &&
                    admitted.approval.operationId == row.request.operationId && admitted.approval.intent == row.request.intent)
            }) { closed = it }
        } finally { withContext(NonCancellable + Dispatchers.IO) {
            val outcome = closed ?: ManagedFolderEngineOutcome(null,
                IllegalStateException("The cleanup worker's closure outcome is unavailable"))
            native.finish(receipt, outcome.cleanupError?.diagnostic())
            if (outcome.cleanupError == null) acknowledgeCompletion(receipt)
        } }
    }

    private fun currentRecord(expected: ManagedAttachment): ManagedSyncRequestRecord {
        var after: ManagedPageCursor? = null
        while (true) {
            val page = native.list(after)
            val actual = page.singleOrNull { it.appId == expected.request.appId && it.operationId == expected.request.operationId }
            if (actual != null) {
                check(actual.intent == expected.request.intent)
                return actual
            }
            check(page.isNotEmpty()) { "The application request is no longer available; its local data is retained" }
            val last = page.last()
            val next = ManagedPageCursor(last.appId, last.operationId.namespace, last.operationId.sequence)
            check(next != after) { "The native request cursor did not advance" }
            after = next
        }
    }

    private fun refreshRecord(expected: ManagedAttachment): ManagedAttachment {
        val actual = currentRecord(expected)
        if (actual == expected.request) return expected
        val phase = when (actual.status) {
            ManagedSyncStatus.Approved -> if (expected.phase == ManagedLocalPhase.ApprovalPending) ManagedLocalPhase.Active else expected.phase
            ManagedSyncStatus.Paused -> ManagedLocalPhase.Paused
            ManagedSyncStatus.Pausing, ManagedSyncStatus.Stopping, ManagedSyncStatus.Stopped -> ManagedLocalPhase.Stopping
            else -> ManagedLocalPhase.NeedsReview
        }
        return expected.copy(request = actual, phase = phase, version = expected.version + 1).also { store.update(expected, it) }
    }

    /** Main integration removal must await this before UnregisterApp; external removal is not a join. */
    suspend fun stopAppAndAwait(appId: String, onOwned: (ManagedAppStopLease) -> Unit): ManagedAppStopLease = control.withLock { withContext(Dispatchers.IO) {
        cancelPeerCheck()
        check(appId.isNotEmpty())
        blockedApps += appId
        val token = appStopTokens.getOrPut(appId) { UUID.randomUUID().toString() }
        check(token !in issuedAppStops) { "This integration already has an owned removal operation" }
        val owned = store.snapshot().filter { it.request.appId == appId && it.request.intent.expectedAccount == binding.account }
        for (row in owned) stopAndRemove(row.attachmentId)
        check(issuedAppStops.add(token))
        ManagedAppStopLease { withContext(NonCancellable) { control.withLock {
            if (appStopTokens[appId] == token) {
                appStopTokens.remove(appId); issuedAppStops.remove(token); blockedApps.remove(appId)
            }
        } } }.also(onOwned)
    } }

    private suspend fun stopAndRemove(id: String) {
        cancelPeerCheck()
        joinRunning(id)
        check(!native.hasUncertainCommand()) { "Reconcile the original native command before removing this folder" }
        var row = store.snapshot().single { it.attachmentId == id }
        check(row.request.intent.expectedAccount == binding.account && store.cycle(id) == null &&
            store.pendingAcknowledgement(id) == null) {
            "Folder cleanup requires its original account and acknowledged cycle"
        }
        // A caller can close admission after the saved folder was approved. Refresh that
        // exact request only after local work joined; native Stop still compares it atomically.
        if (row.request.status != ManagedSyncStatus.Stopped && !row.request.isUnapprovedTerminal()) {
            row = refreshRecord(row)
        }
        val stopped = when {
            row.request.status == ManagedSyncStatus.Stopped || row.request.isUnapprovedTerminal() -> row.request
            row.request.status == ManagedSyncStatus.Pending && row.request.attachmentId == null -> native.decline(row.request)
            else -> native.stop(row.request)
        }
        check(stopped.status == ManagedSyncStatus.Stopped || stopped.isUnapprovedTerminal())
        if (row.request != stopped || row.phase != ManagedLocalPhase.Stopping) {
            val next = row.copy(request = stopped, phase = ManagedLocalPhase.Stopping, version = row.version + 1)
            store.update(row, next); row = next
        }
        var closed: ManagedFolderEngineOutcome? = null
        engine.remove(context, row.engineBinding()) { closed = it }
        checkNotNull(closed).let { outcome ->
            outcome.cleanupError?.let { throw it }; outcome.syncError?.let { throw it }
        }
        roots.stageJoinedRemoval(row)
        rootTransactions.settle(id)
        // SAF access remains package-wide and is retained; this operation promises configuration removal only.
    }

    /** Called under activityMonitor. Retain task ownership until its actual cleanup ends. */
    private fun withdrawProgress() {
        progressTask = null
        val active = mutableActivity.value ?: return
        if (active.running && active.progress != null) {
            mutableActivity.value = ManagedCycleActivity(binding, active.attachmentId, cycle = active.cycle)
        }
    }

    private suspend fun cancelCycle(task: Job) {
        synchronized(activityMonitor) {
            if (progressTask === task) withdrawProgress()
        }
        task.cancelAndJoin()
    }

    private suspend fun joinRunning(id: String? = null) {
        val current = running ?: return
        if (id != null && current.first != id) return
        withContext(NonCancellable) { cancelCycle(current.second) }
        if (running?.second === current.second) running = null
    }

    /** Move local debt durably before native ACK; a lost ACK remains independently queryable. */
    private fun acknowledgeCompletion(receipt: ManagedCycleReceipt) {
        if (store.cycle(receipt.attachmentId) == receipt) store.acknowledgeCycle(receipt)
        check(store.pendingAcknowledgement(receipt.attachmentId) == receipt)
        native.acknowledgeCycleCompletion(receipt)
        store.clearAcknowledged(receipt)
    }

    /** Keep this process owner installed/admission closed through the actual account transition. */
    suspend fun retireAndAwait(): ManagedRuntimeClosure = control.withLock { withContext(NonCancellable + Dispatchers.IO) {
        retireOwned()
    } }

    /** Explicit cleanup retry, restricted to the original uncertain Release command. */
    suspend fun retryRetirementAndAwait(): ManagedRuntimeClosure = control.withLock { withContext(NonCancellable + Dispatchers.IO) {
        accepting = false
        joinRunning()
        if (native.pendingCommand() == "release") {
            val result = native.reconcile()
            if (result.successful) {
                check(result.command == "release" && result.data().getBoolean("released"))
                nativeReleased = true
            }
        }
        retireOwned()
    } }

    private suspend fun retireOwned(): ManagedRuntimeClosure {
        closeAdmission()
        joinRunning()
        val errors = mutableListOf<String>()
        val peerError = joinPeerCheck()
        peerError?.let { errors += it }
        fault?.let { errors += it.diagnostic() }
        if (!nativeReleased && peerError == null) try { native.release(); nativeReleased = true } catch (failure: Throwable) { errors += failure.diagnostic() }
        store.snapshot().filter { it.request.intent.expectedAccount == binding.account }.forEach {
            if (store.cycle(it.attachmentId) != null || store.pendingAcknowledgement(it.attachmentId) != null)
                errors += "${it.localName}: folder cycle recovery remains pending"
        }
        return ManagedRuntimeClosure(peerError == null, nativeReleased, foregroundFailure == null, errors.distinct())
    }

    private fun admission(appId: String? = null) {
        check(accepting && foreground.isActive() && fault == null && !native.hasUncertainCommand()) {
            "Application folder cleanup, foreground service, or owner recovery is pending"
        }
        check(appId == null || appId !in blockedApps) { "This integration is being removed" }
        store.requireCurrentOwner()
    }
}
private fun ManagedAttachment.engineBinding() = ManagedFolderEngineBinding(attachmentId, request.appId,
    request.intent.expectedAccount, request.operationId.namespace, request.operationId.sequence,
    request.intent.descriptor.setId, treeUri, localName, SyncMode.entries.single { it.wireName == mode.wire })
/** Optional engine observation cannot authorize another cycle or change real Finish/cleanup errors. */
internal fun managedRunCompletion(row: ManagedAttachment, receipt: ManagedCycleReceipt,
    outcome: ManagedFolderEngineOutcome?, syncFailure: Throwable?, cleanupFailure: Throwable?): ManagedRunCompletion? {
    if (syncFailure != null || cleanupFailure != null || outcome?.syncError != null || outcome?.cleanupError != null) return null
    val completed = outcome?.completed ?: return null
    if (receipt.appId != row.request.appId || receipt.operationId != row.request.operationId ||
        receipt.account != row.request.intent.expectedAccount || receipt.approvalRevision != row.request.revision ||
        receipt.attachmentId != row.attachmentId || receipt.selectedMode != row.mode ||
        completed.bundle.appId != row.request.appId || completed.bundle.setId != row.request.intent.descriptor.setId ||
        completed.mode.wireName != row.mode.wire) return null
    val id = row.request.intent.descriptor.setId
    val resources = row.request.intent.expectedBundle
    fun matches(suffix: String, key: String) = resources.singleOrNull {
        it.key.appId == row.request.appId && it.key.resourceId == "sync/$id/$suffix"
    }?.publicKey == key
    if (!matches("files", completed.bundle.filesPublicKey) || !matches("manifest", completed.bundle.manifestPublicKey) ||
        !matches("entries", completed.bundle.entriesPublicKey)) return null
    return ManagedRunCompletion(completed.checkpointHex, completed.logicalEntries, completed.uploaded, completed.downloaded,
        completed.deletedLocal, completed.deletedRemote, completed.conflicts, completed.preservedLocal).takeIf { it.toJsonOrNull() != null }
}
private fun Throwable.diagnostic(): String = (message ?: javaClass.simpleName).take(1000)
private const val CALLER_STOP_REVIEW = "Stop cleanup requires review: "
private fun Throwable.addDistinct(other: Throwable) { if (other !== this && suppressed.none { it === other }) addSuppressed(other) }
