package com.smallthingz.centeral.livefolder

import android.content.Context
import android.content.Intent
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.transfer.TransferDataSyncLease
import com.smallthingz.centeral.transfer.TransferForegroundSession
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CopyOnWriteArraySet
import java.util.concurrent.ExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeout
import org.json.JSONObject

internal enum class SafCopyProcessPhase {
    Opening, Browsing, AwaitingDestination, SelectingDestination, Copying, Stopping, CleanupRequired, Saved, Ended,
}
internal data class SafCopyProcessView(
    val revision: Long, val operationId: String, val owner: SafExportOwner, val target: FolderRequesterTarget?,
    val context: FolderRequesterContext?, val catalog: FolderCatalogSnapshot?, val phase: SafCopyProcessPhase,
    val admissionOpen: Boolean,
    val browseReply: FolderRequesterReply?, val directory: String?, val item: String?,
    val pickerRequest: SafCopyPickerRequest?, val pickerLaunchClaimed: Boolean, val resultSubmitted: Boolean,
    val stagedBytes: Long?, val copyRecovery: SafCopyRecovery?, val copyJoined: SafCopyJoined?,
    val sourceSettlement: SafCopySettlement?, val sourceCleanup: NativeSafCopyCleanup?,
    val requesterClosure: FolderRequesterClosure?, val foregroundReleased: Boolean,
    val controllerTasksCompleted: Boolean, val stopRequested: Boolean, val failureClass: String?,
    val canDismiss: Boolean, val workerOwnershipRetired: Boolean,
)
internal data class SafCopyProcessSnapshot(val revision: Long, val operations: List<SafCopyProcessView>, val captureTasksCompleted: Boolean,
    val admissionReady: Boolean, val coldInventory: SafCopyColdInventory)
internal data class SafCopyProcessClosure(val snapshot: SafCopyProcessSnapshot, val settled: Boolean)

/** Port only for bounded source tests. Production uses the captured facade below. */
internal interface SafCopyOriginalRequester {
    fun context(): FolderRequesterContext
    fun catalogEntries(deadlineNanos: Long): FolderCatalogSnapshot
    fun request(operation: JSONObject, signal: android.os.CancellationSignal, deadlineNanos: Long): FolderRequesterReply
    fun acknowledge(requestId: Long)
    fun originalAdmissionOpen(): Boolean
    fun stopAdmission()
    fun closeAndSettle(deadlineNanos: Long): FolderRequesterClosure
    fun copySource(binding: SafCopyBinding): SafCopySource
    fun copyCleanup(): NativeSafCopyCleanup?
    fun retirementProof(closure: FolderRequesterClosure): NativeSafCopySource.RetirementProof
}
internal interface SafCopyProcessEnvironment {
    val context: Context
    val initialInventory: SafCopyInitialInventory
    fun accountCurrent(owner: SafExportOwner): Boolean
    fun captureOwner(expectedAccount: String, accountGeneration: Long): SafExportOwner
    fun openCatalog(owner: SafExportOwner, retain: (SafCopyOriginalRequester) -> Unit): SafCopyOriginalRequester
    fun open(owner: SafExportOwner, target: FolderRequesterTarget, deadlineNanos: Long,
        retain: (SafCopyOriginalRequester) -> Unit): SafCopyOriginalRequester
}

/** Application-lifetime retained original session owner. Activity recreation only resubscribes.
 * Controller coroutines are retained Jobs; only their observed completion publishes idle state.
 * The destination's dedicated IO thread is separately joined by SafCopyWorker.await. */
internal class SafCopyProcessOwner internal constructor(private val environment: SafCopyProcessEnvironment) {
    private val monitor = Any()
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val entries = linkedMapOf<String, Entry>()
    private val listeners = CopyOnWriteArraySet<(SafCopyProcessSnapshot) -> Unit>()
    private var revision = 0L
    private var foreground: TransferForegroundSession? = null
    private var admissionClosed = false
    private var accountBarrierRequested = false
    private var serviceCleanupNeeded = false
    private var transitionReceipt: SafCopyProcessClosure? = null
    private val captureJobs = mutableListOf<Job>()
    private val barrierJobs = mutableListOf<Job>()
    private class CleanupFlight(val result: CompletableFuture<SafCopyProcessClosure>) {
        lateinit var job: Job
        var closure: SafCopyProcessClosure? = null
    }
    private var cleanupFlight: CleanupFlight? = null
    private var coldInventory = SafCopyColdInventory(SafCopyColdStatus.Pending, emptyList(), 0)

    init {
        val inventoryJob = scope.launch(start = CoroutineStart.LAZY) {
            val observed = try { environment.initialInventory.read() }
            catch (failure: Exception) { coldStartupFailure(failure) }
            synchronized(monitor) { coldInventory = observed }
        }
        captureJobs += inventoryJob
        inventoryJob.invokeOnCompletion { publish() }
        inventoryJob.start()
    }

    private class Entry(val owner: SafExportOwner, val target: FolderRequesterTarget?,
        val foreground: TransferForegroundSession, val observedOwnerCurrent: (SafExportOwner) -> Boolean) {
        val stop = AtomicBoolean(false)
        val signalSent = AtomicBoolean(false)
        var admissionObserved = false
        var userCancelled = false
        var revision = 0L
        var phase = SafCopyProcessPhase.Opening
        var active: Job? = null
        val jobs = mutableListOf<Job>()
        var native: SafCopyOriginalRequester? = null
        var context: FolderRequesterContext? = null
        var catalog: FolderCatalogSnapshot? = null
        var leaseFuture: CompletableFuture<TransferDataSyncLease>? = null
        var releaseFuture: CompletableFuture<Unit>? = null
        var leaseNotAcquired = false
        var foregroundReleased = false
        var browse: FolderRequesterReply? = null
        var browseOperation: JSONObject? = null
        var directory: String? = null
        val files = linkedMapOf<String, JSONObject>()
        var request: SafCopyPickerRequest? = null
        var destination: SafCopyDestination? = null
        var source: SafCopySource? = null
        var worker: SafCopyWorker? = null
        var pickerClaimed = false
        var resultSubmitted = false
        var joined: SafCopyJoined? = null
        var recovery: SafCopyRecovery? = null
        var sourceSettlement: SafCopySettlement? = null
        var settlementEntered = false
        var closure: FolderRequesterClosure? = null
        var failure: Throwable? = null
        var cleanupRecorded = false
    }

    fun foregroundStarted(session: TransferForegroundSession) {
        var previous: TransferForegroundSession? = null
        var resumeCleanup = false
        synchronized(monitor) {
            check(session.isActive())
            check(foreground == null || foreground === session || foreground?.isActive() == false)
            previous = foreground?.takeIf { it !== session }
            foreground = session
            resumeCleanup = serviceCleanupNeeded && !accountBarrierRequested
            if (!accountBarrierRequested && !serviceCleanupNeeded && barrierJobs.all(Job::isCompleted) &&
                entries.values.all { settled(it) && it.jobs.all(Job::isCompleted) }) admissionClosed = false
        }
        previous?.let(::foregroundLost)
        if (resumeCleanup) startCleanup(SERVICE_CLEANUP_MILLIS, accountBarrier = false)
        publish()
    }
    fun foregroundLost(session: TransferForegroundSession) {
        val needsCleanup = synchronized(monitor) {
            val current = foreground === session
            if (current) foreground = null
            val outstanding = entries.values.any { it.foreground === session && (!settled(it) || it.jobs.any { job -> !job.isCompleted }) }
            if (current || outstanding) { serviceCleanupNeeded = true; admissionClosed = true }
            current || outstanding
        }
        if (needsCleanup) startCleanup(SERVICE_CLEANUP_MILLIS, accountBarrier = false)
        publish()
    }
    /** Required host notification when its observed original Provider/selection is invalidated. */
    fun invalidate(expected: SafExportOwner) {
        val affected = synchronized(monitor) { entries.values.filter { it.owner == expected }.onEach { it.stop.set(true) } }
        affected.forEach(::signalStop)
    }
    fun closeAdmission() {
        val affected = synchronized(monitor) {
            accountBarrierRequested = true; admissionClosed = true
            entries.values.toList().onEach { it.stop.set(true) }
        }
        affected.forEach(::signalStop)
        publish()
    }

    fun openOriginal(owner: SafExportOwner, target: FolderRequesterTarget,
        observedOwnerCurrent: (SafExportOwner) -> Boolean, timeoutMillis: Long): CompletableFuture<SafCopyProcessView> {
        val entry = synchronized(monitor) {
            check(!admissionClosed && !coldInventory.admissionBlocked && owner.app == SHARED_FOLDERS_APP && !entries.containsKey(owner.nonce))
            check(entries.values.any { catalog -> catalog.target == null && !catalog.stop.get() &&
                catalog.phase == SafCopyProcessPhase.Browsing && catalog.admissionObserved && catalog.closure == null &&
                catalog.jobs.all(Job::isCompleted) && samePrincipal(catalog.owner, owner) &&
                catalog.catalog?.rows?.any { it.target == target } == true }) { "Original catalog row is no longer available" }
            val session = checkNotNull(foreground?.takeIf { it.isActive() })
            check(environment.accountCurrent(owner) && observedOwnerCurrent(owner))
            Entry(owner, target, session, observedOwnerCurrent).also { entries[owner.nonce] = it }
        }
        return command(entry, SafCopyProcessPhase.Opening, timeoutMillis) { deadline ->
            requireLocalAdmission(entry)
            val acquired = entry.foreground.acquireDataSync()
            synchronized(monitor) { entry.leaseFuture = acquired }
            acquired.get(remainingMillis(deadline), TimeUnit.MILLISECONDS)
            requireLocalAdmission(entry)
            val original = environment.open(owner, target, deadline) { captured ->
                synchronized(monitor) { check(entry.native == null); entry.native = captured }
                if (entry.stop.get()) captured.stopAdmission()
            }
            check(synchronized(monitor) { entry.native === original })
            val actual = original.context()
            check(actual.owner == owner && actual.peerAccount == target.peerAccount && actual.peerDevice == target.peerDevice &&
                actual.resource == target.resource && actual.exportId == target.exportId && actual.exportRevision == target.exportRevision)
            requireAdmission(entry)
            synchronized(monitor) { entry.context = actual; entry.phase = SafCopyProcessPhase.Browsing }
        }
    }

    /** Read-only identity capture is itself retained across account-barrier waits. It does not
     * create a session or derive a replacement for an existing item's original session. */
    fun captureOwner(expectedAccount: String, accountGeneration: Long): CompletableFuture<SafExportOwner> {
        val result = CompletableFuture<SafExportOwner>()
        var value: SafExportOwner? = null
        var failure: Throwable? = null
        lateinit var job: Job
        synchronized(monitor) {
            check(!admissionClosed && !coldInventory.admissionBlocked)
            val session = checkNotNull(foreground?.takeIf { it.isActive() })
            job = scope.launch(start = CoroutineStart.LAZY) {
                try {
                    val captured = environment.captureOwner(expectedAccount, accountGeneration)
                    synchronized(monitor) { check(!admissionClosed && foreground === session && session.isActive()) }
                    check(captured.account == expectedAccount && captured.accountGeneration == accountGeneration && environment.accountCurrent(captured))
                    value = captured
                } catch (caught: Throwable) { failure = caught }
            }
            captureJobs += job
        }
        job.invokeOnCompletion {
            publish()
            val caught = failure
            if (caught != null) result.completeExceptionally(caught) else result.complete(checkNotNull(value))
        }
        publish(); job.start(); return result
    }
    fun openCatalog(owner: SafExportOwner, observedOwnerCurrent: (SafExportOwner) -> Boolean,
        timeoutMillis: Long): CompletableFuture<SafCopyProcessView> {
        val entry = synchronized(monitor) {
            check(!admissionClosed && !coldInventory.admissionBlocked && owner.app == SHARED_FOLDERS_APP && !entries.containsKey(owner.nonce))
            check(entries.values.none { it.target == null && !settled(it) && samePrincipal(it.owner, owner) })
            val session = checkNotNull(foreground?.takeIf { it.isActive() })
            check(environment.accountCurrent(owner) && observedOwnerCurrent(owner))
            Entry(owner, null, session, observedOwnerCurrent).also { entries[owner.nonce] = it }
        }
        return command(entry, SafCopyProcessPhase.Opening, timeoutMillis) { deadline ->
            requireLocalAdmission(entry)
            val acquired = entry.foreground.acquireDataSync()
            synchronized(monitor) { entry.leaseFuture = acquired }
            acquired.get(remainingMillis(deadline), TimeUnit.MILLISECONDS)
            requireLocalAdmission(entry)
            val original = environment.openCatalog(owner) { captured ->
                synchronized(monitor) { check(entry.native == null); entry.native = captured }
                if (entry.stop.get()) captured.stopAdmission()
            }
            check(synchronized(monitor) { entry.native === original })
            requireAdmission(entry)
            val catalog = original.catalogEntries(deadline)
            check(catalog.owner == owner)
            requireAdmission(entry)
            synchronized(monitor) { entry.catalog = catalog; entry.phase = SafCopyProcessPhase.Browsing }
        }
    }
    fun refreshCatalog(operationId: String, expectedOwner: SafExportOwner,
        timeoutMillis: Long): CompletableFuture<SafCopyProcessView> {
        val entry = owned(operationId, expectedOwner)
        return command(entry, SafCopyProcessPhase.Browsing, timeoutMillis, admit = {
            check(entry.target == null && entry.phase == SafCopyProcessPhase.Browsing)
        }) { deadline ->
            requireAdmission(entry)
            val catalog = checkNotNull(entry.native).catalogEntries(deadline)
            check(catalog.owner == expectedOwner)
            requireAdmission(entry)
            synchronized(monitor) { entry.catalog = catalog }
        }
    }

    fun browse(operationId: String, expectedContext: FolderRequesterContext, operation: JSONObject,
        timeoutMillis: Long): CompletableFuture<SafCopyProcessView> {
        val entry = ownedContext(operationId, expectedContext)
        val selected = JSONObject(operation.toString())
        check(selected.opt("kind") == "browse")
        val nested = selected.getJSONObject("operation")
        check(nested.opt("kind") in setOf("list", "stat", "read_range"))
        return command(entry, SafCopyProcessPhase.Browsing, timeoutMillis, admit = {
            check(entry.request == null && entry.browse == null && entry.phase == SafCopyProcessPhase.Browsing && entry.target != null)
        }) { deadline ->
            requireAdmission(entry)
            val reply = checkNotNull(entry.native).request(selected, android.os.CancellationSignal(), deadline)
            requireAdmission(entry)
            synchronized(monitor) { entry.browse = cloneReply(reply); entry.browseOperation = selected }
        }
    }
    fun acknowledgeBrowse(operationId: String, expectedContext: FolderRequesterContext, requestId: Long,
        timeoutMillis: Long): CompletableFuture<SafCopyProcessView> {
        val entry = ownedContext(operationId, expectedContext)
        return command(entry, SafCopyProcessPhase.Browsing, timeoutMillis, admit = {
            check(entry.request == null && entry.browse?.requestId == requestId && entry.phase == SafCopyProcessPhase.Browsing)
        }) { _ ->
            requireAdmission(entry)
            val reply = synchronized(monitor) { checkNotNull(entry.browse).also { check(it.requestId == requestId) } }
            checkNotNull(entry.native).acknowledge(requestId)
            requireAdmission(entry)
            synchronized(monitor) {
                val operation = checkNotNull(entry.browseOperation).getJSONObject("operation")
                if (operation.opt("kind") == "list") {
                    val directory = operation.getString("directory")
                    if (entry.directory != directory || operation.isNull("cursor") || !operation.has("cursor")) entry.files.clear()
                    entry.directory = directory
                    reply.results.filter { it.opt("kind") == "entries" }.forEach { result ->
                        val values = result.getJSONArray("entries")
                        for (index in 0 until values.length()) {
                            val row = values.getJSONObject(index)
                            if (row.get("directory") == false) entry.files[row.getString("handle")] = JSONObject(row.toString())
                        }
                    }
                }
                entry.browse = null; entry.browseOperation = null
            }
        }
    }

    fun prepareCopy(operationId: String, expectedContext: FolderRequesterContext, expectedRevision: Long,
        directory: String, item: String, mime: String, displayName: String, timeoutMillis: Long): CompletableFuture<SafCopyProcessView> {
        val entry = ownedContext(operationId, expectedContext)
        return command(entry, SafCopyProcessPhase.Browsing, timeoutMillis, admit = {
            check(entry.revision == expectedRevision && entry.phase == SafCopyProcessPhase.Browsing && entry.browse == null &&
                entry.request == null && entry.directory == directory && entry.files.containsKey(item))
        }) { _ ->
            requireAdmission(entry)
            val original = checkNotNull(entry.native)
            check(original.context() == expectedContext)
            val binding = SafCopyBinding(entry.owner, expectedContext.peerAccount, expectedContext.peerDevice,
                expectedContext.resource, expectedContext.session, expectedContext.exportId, expectedContext.exportRevision, item, entry.owner.nonce)
            val request = SafCopyPickerRequest(binding, mime, displayName)
            synchronized(monitor) { check(entry.request == null); entry.request = request }
            val destination = SafCopyDestination.create(environment.context, request)
            val source = original.copySource(binding)
            synchronized(monitor) { entry.destination = destination; entry.source = source }
            requireAdmission(entry)
            synchronized(monitor) { entry.phase = SafCopyProcessPhase.AwaitingDestination }
        }
    }
    /** Durable once-only claim before the UI launches the original request. A lost launch outcome
     * stays claimed; recreation must restore the original ActivityResult registration, not relaunch. */
    fun claimPicker(operationId: String, originalRequest: SafCopyPickerRequest,
        timeoutMillis: Long): CompletableFuture<SafCopyProcessView> {
        val entry = owned(operationId, originalRequest.binding.owner)
        return command(entry, SafCopyProcessPhase.AwaitingDestination, timeoutMillis, admit = {
            check(entry.request == originalRequest && entry.phase == SafCopyProcessPhase.AwaitingDestination && !entry.pickerClaimed)
        }) { _ ->
            requireAdmission(entry)
            synchronized(monitor) { check(!entry.pickerClaimed); entry.pickerClaimed = true }
            checkNotNull(entry.destination).record("picker_pending") { it.put("picker_launch_claimed", true) }
            requireAdmission(entry)
        }
    }
    fun submitDestination(operationId: String, originalRequest: SafCopyPickerRequest, resultCode: Int, result: Intent?,
        copyTimeoutMillis: Long, cleanupTimeoutMillis: Long): CompletableFuture<SafCopyProcessView> {
        val entry = owned(operationId, originalRequest.binding.owner)
        val retainedResult = result?.let(::Intent)
        return command(entry, SafCopyProcessPhase.SelectingDestination, copyTimeoutMillis, admit = {
            check(entry.request == originalRequest && entry.pickerClaimed && !entry.resultSubmitted &&
                entry.phase == SafCopyProcessPhase.AwaitingDestination)
            entry.resultSubmitted = true
        }) { deadline ->
            requireAdmission(entry)
            val destination = checkNotNull(entry.destination)
            val accepted = destination.selected(originalRequest, resultCode, retainedResult) { admissionCurrent(entry) }
            if (accepted) {
                requireAdmission(entry)
                val worker = SafCopyWorker.start(destination, checkNotNull(entry.source), { admissionCurrent(entry) }, remainingMillis(deadline))
                synchronized(monitor) { entry.worker = worker; entry.phase = SafCopyProcessPhase.Copying }
                publish(entry)
                val joined = worker.await(remainingMillis(deadline))
                synchronized(monitor) { entry.joined = joined }
                if (entry.joined == null) { entry.stop.set(true); worker.cancel() }
            } else entry.stop.set(true)
            cleanup(entry, deadlineAfter(cleanupTimeoutMillis))
        }
    }

    /** Admission is closed immediately; native Stop runs in a retained independent controller Job,
     * so it remains callable while the original command is waiting for native completion. */
    fun cancel(operationId: String, expectedOwner: SafExportOwner, cleanupTimeoutMillis: Long): CompletableFuture<SafCopyProcessView> {
        val entry = owned(operationId, expectedOwner)
        synchronized(monitor) { entry.userCancelled = true }
        entry.stop.set(true)
        signalStop(entry)
        return reconcile(operationId, expectedOwner, cleanupTimeoutMillis)
    }
    fun reconcile(operationId: String, expectedOwner: SafExportOwner, cleanupTimeoutMillis: Long): CompletableFuture<SafCopyProcessView> {
        val entry = owned(operationId, expectedOwner)
        entry.stop.set(true)
        signalStop(entry)
        var previous = emptyList<Job>()
        return command(entry, SafCopyProcessPhase.Stopping, cleanupTimeoutMillis, allowConcurrentWait = true,
            admit = { previous = entry.jobs.toList() }) { deadline ->
            for (job in previous) withTimeout(remainingMillis(deadline)) { job.join() }
            cleanup(entry, deadline)
        }
    }

    fun settleAll(timeoutMillis: Long): CompletableFuture<SafCopyProcessClosure> = startCleanup(timeoutMillis, accountBarrier = true)

    /** Service destruction and account retirement share one retained cleanup flight. A later
     * account barrier adopts that flight; service completion cannot reopen its admission. */
    private fun startCleanup(timeoutMillis: Long, accountBarrier: Boolean): CompletableFuture<SafCopyProcessClosure> {
        val deadline = deadlineAfter(timeoutMillis)
        var outcome: SafCopyProcessClosure? = null
        var failure: Throwable? = null
        val flight: CleanupFlight
        val affected: List<Entry>
        synchronized(monitor) {
            admissionClosed = true
            if (accountBarrier) accountBarrierRequested = true
            cleanupFlight?.takeIf { !it.job.isCompleted || !it.result.isDone }?.let {
                if (accountBarrier && it.job.isCompleted) transitionReceipt = it.closure
                return it.result
            }
            transitionReceipt = null
            flight = CleanupFlight(CompletableFuture())
            affected = entries.values.toList().onEach { it.stop.set(true) }
            flight.job = scope.launch(start = CoroutineStart.LAZY) {
            try {
                val captures = synchronized(monitor) { captureJobs.toList() }
                for (job in captures) withTimeout(remainingMillis(deadline)) { job.join() }
                val retained = synchronized(monitor) { entries.values.toList() }
                val futures = retained.map { reconcile(it.owner.nonce, it.owner, remainingMillis(deadline)) }
                CompletableFuture.allOf(*futures.toTypedArray()).get(remainingMillis(deadline), TimeUnit.MILLISECONDS)
                val snapshot = snapshot()
                val closure = SafCopyProcessClosure(snapshot, snapshot.captureTasksCompleted && !snapshot.coldInventory.admissionBlocked && snapshot.operations.all { it.canDismiss })
                outcome = closure
            } catch (caught: Throwable) { failure = caught }
            }
            cleanupFlight = flight
            barrierJobs += flight.job
        }
        flight.job.invokeOnCompletion {
            synchronized(monitor) {
                flight.closure = outcome
                if (cleanupFlight === flight) {
                    if (accountBarrierRequested) transitionReceipt = outcome
                    else if (outcome?.settled == true) {
                        serviceCleanupNeeded = false
                        admissionClosed = foreground?.isActive() != true
                    }
                }
            }
            publish()
            val caught = failure
            if (caught != null) flight.result.completeExceptionally(caught) else flight.result.complete(checkNotNull(outcome))
        }
        affected.forEach(::signalStop)
        publish(); flight.job.start()
        return flight.result
    }
    fun transitionCompleted(expected: SafCopyProcessClosure) {
        synchronized(monitor) {
            check(accountBarrierRequested && admissionClosed && !coldInventory.admissionBlocked && transitionReceipt === expected && expected.settled)
            check(barrierJobs.all(Job::isCompleted) && captureJobs.all(Job::isCompleted) && entries.values.all { settled(it) && it.jobs.all(Job::isCompleted) })
            entries.clear(); transitionReceipt = null; accountBarrierRequested = false; serviceCleanupNeeded = false
            admissionClosed = false
        }
        publish()
    }
    fun dismiss(operationId: String, expectedOwner: SafExportOwner, expectedRevision: Long): Boolean {
        synchronized(monitor) {
            val entry = checkNotNull(entries[operationId])
            check(entry.owner == expectedOwner && entry.revision == expectedRevision && settled(entry) && entry.jobs.all(Job::isCompleted))
            entries.remove(operationId)
        }
        publish(); return true
    }
    fun snapshot(): SafCopyProcessSnapshot = synchronized(monitor) {
        SafCopyProcessSnapshot(revision, entries.values.map(::view), captureJobs.all(Job::isCompleted),
            !admissionClosed && !coldInventory.admissionBlocked && foreground?.isActive() == true, coldInventory)
    }
    /** Callback may run on IO or caller thread, never under the owner monitor. */
    fun subscribe(listener: (SafCopyProcessSnapshot) -> Unit): AutoCloseable {
        val active = AtomicBoolean(true)
        val guarded: (SafCopyProcessSnapshot) -> Unit = { if (active.get()) listener(it) }
        listeners += guarded
        runCatching { guarded(snapshot()) }
        return AutoCloseable { active.set(false); listeners -= guarded }
    }

    private fun requireLocalAdmission(entry: Entry) {
        check(!entry.stop.get() && entry.foreground.isActive() && environment.accountCurrent(entry.owner) &&
            entry.observedOwnerCurrent(entry.owner)) { "Original copy owner is no longer admitted" }
    }
    private fun requireAdmission(entry: Entry) {
        try {
            requireLocalAdmission(entry)
            check(checkNotNull(entry.native).originalAdmissionOpen()) { "Captured requester is no longer admitted" }
            synchronized(monitor) { entry.admissionObserved = true }
        } catch (failure: Throwable) {
            synchronized(monitor) { entry.admissionObserved = false }
            throw failure
        }
    }
    private fun admissionCurrent(entry: Entry): Boolean = runCatching { requireAdmission(entry); true }.getOrDefault(false)
    private fun owned(id: String, owner: SafExportOwner): Entry = synchronized(monitor) {
        checkNotNull(entries[id]).also { check(it.owner == owner && it.owner.nonce == id) }
    }
    private fun ownedContext(id: String, context: FolderRequesterContext): Entry = owned(id, context.owner).also {
        synchronized(monitor) { check(it.context == context) }
    }
    private fun command(entry: Entry, phase: SafCopyProcessPhase, timeoutMillis: Long, allowConcurrentWait: Boolean = false,
        admit: () -> Unit = {},
        action: suspend (Long) -> Unit): CompletableFuture<SafCopyProcessView> {
        val deadline = deadlineAfter(timeoutMillis)
        val result = CompletableFuture<SafCopyProcessView>()
        lateinit var job: Job
        synchronized(monitor) {
            check(entries[entry.owner.nonce] === entry) { "Original operation was already dismissed" }
            if (!allowConcurrentWait) check(entry.active?.isCompleted != false) { "Original controller command is still active" }
            admit()
            entry.phase = phase
            job = scope.launch(start = CoroutineStart.LAZY) {
                try { action(deadline) }
                catch (failure: Throwable) { synchronized(monitor) { entry.failure = failure; entry.phase = SafCopyProcessPhase.CleanupRequired } }
            }
            entry.jobs += job; entry.active = job
        }
        job.invokeOnCompletion {
            publish(entry)
            result.complete(synchronized(monitor) { view(entry) })
        }
        publish(entry); job.start()
        return result
    }
    private fun signalStop(entry: Entry) {
        if (!entry.signalSent.compareAndSet(false, true)) return
        if (synchronized(monitor) { settled(entry) && entry.jobs.all(Job::isCompleted) }) return
        val job = scope.launch(start = CoroutineStart.LAZY) {
            try {
                val worker = synchronized(monitor) { entry.worker }
                if (worker != null) worker.cancel()
                else synchronized(monitor) { entry.source }?.cancel() ?: synchronized(monitor) { entry.native }?.stopAdmission()
            } catch (failure: Throwable) { synchronized(monitor) { entry.failure = failure } }
        }
        synchronized(monitor) { entry.phase = SafCopyProcessPhase.Stopping; entry.jobs += job }
        job.invokeOnCompletion { publish(entry) }
        publish(entry); job.start()
    }
    private fun cleanup(entry: Entry, deadline: Long) {
        val worker = synchronized(monitor) { entry.worker }
        if (worker != null) {
            if (entry.stop.get()) worker.cancel()
            val joined = worker.await(remainingMillis(deadline))
            synchronized(monitor) { entry.joined = joined }
            if (joined == null) { synchronized(monitor) { entry.phase = SafCopyProcessPhase.CleanupRequired }; return }
            if (joined.descriptorCloseDebt > 0) worker.closeRetainedDescriptors()
            val refreshed = worker.await(remainingMillis(deadline))
            synchronized(monitor) { entry.joined = refreshed }
            if (!entry.settlementEntered) {
                entry.settlementEntered = true
                try { entry.sourceSettlement = worker.settleSource(remainingMillis(deadline)) }
                catch (failure: Throwable) { synchronized(monitor) { entry.failure = failure } }
            }
        }
        val native = synchronized(monitor) { entry.native }
        // This always addresses the original retained facade, including no-token Open failure and
        // partial adapter settlement. It never calls open/request/acknowledge or replays closeCopy.
        if (native != null) {
            val closure = native.closeAndSettle(deadline)
            synchronized(monitor) { entry.closure = closure }
            if (!nativeSettled(closure)) {
                // A joined, absent native owner with no copy worker no longer needs dataSync.
                // Local lease release does not settle or dismiss the retained journal debt.
                if (worker == null && closure.nativeTaskJoined && closure.nativeOwnerAbsent) releaseForeground(entry, deadline)
                synchronized(monitor) { entry.phase = SafCopyProcessPhase.CleanupRequired }; return
            }
            if (worker != null && !worker.ownershipRetired()) worker.retireAfterOriginalClosure(native.retirementProof(closure))
        } else {
            // Production open retains its wrapper before journal initialization or native capture.
            synchronized(monitor) { entry.closure = FolderRequesterClosure(true, false, false, false, true, true) }
        }
        releaseForeground(entry, deadline)
        val request = synchronized(monitor) { entry.request }
        if (request != null && entry.destination != null) {
            val destination = checkNotNull(entry.destination)
            check(destination.binding == request.binding && request.binding.owner == entry.owner)
            check(synchronized(monitor) { resourcesSettled(entry) })
            val closure = checkNotNull(entry.closure)
            if (!entry.cleanupRecorded) {
                destination.record(destination.snapshot().getString("phase")) {
                    it.put("process_cleanup_complete", JSONObject().put("requester_nonce", entry.owner.nonce)
                        .put("native_owner_absent", closure.nativeOwnerAbsent).put("copy_worker_absent", worker == null)
                        .put("worker_joined", worker != null && entry.joined?.joinReceiptDurable == true)
                        .put("descriptor_close_debt", entry.joined?.descriptorCloseDebt ?: 0)
                        .put("worker_ownership_retired", worker?.ownershipRetired() != false).put("foreground_released", entry.foregroundReleased))
                }
                synchronized(monitor) { entry.cleanupRecorded = true }
            }
            val recovery = SafCopyDestination.recover(environment.context, request)
            synchronized(monitor) { entry.recovery = recovery }
        }
        synchronized(monitor) { entry.phase = if (saved(entry)) SafCopyProcessPhase.Saved else SafCopyProcessPhase.Ended }
    }
    private fun releaseForeground(entry: Entry, deadline: Long) {
        val acquisition = synchronized(monitor) { entry.leaseFuture }
        if (acquisition == null) synchronized(monitor) { entry.foregroundReleased = true }
        else {
            val lease = try { acquisition.get(remainingMillis(deadline), TimeUnit.MILLISECONDS) }
            catch (failure: ExecutionException) {
                synchronized(monitor) { entry.leaseNotAcquired = true }
                null
            }
            if (lease != null) {
                val release = synchronized(monitor) { entry.releaseFuture ?: lease.release().also { entry.releaseFuture = it } }
                release.get(remainingMillis(deadline), TimeUnit.MILLISECONDS)
            }
            synchronized(monitor) { entry.foregroundReleased = true }
        }
    }
    private fun nativeSettled(closure: FolderRequesterClosure): Boolean = closure.nativeTaskJoined && closure.journalSettled &&
        (closure.nativeOwnerAbsent || closure.localSessionClosed && closure.durableOperationRetired)
    private fun settled(entry: Entry): Boolean = resourcesSettled(entry) && (entry.destination == null || entry.cleanupRecorded)
    private fun resourcesSettled(entry: Entry): Boolean = entry.foregroundReleased &&
        entry.closure?.let(::nativeSettled) == true &&
        (entry.worker == null || entry.worker?.ownershipRetired() == true && entry.joined?.let { it.joinReceiptDurable && it.descriptorCloseDebt == 0 } == true)
    private fun saved(entry: Entry): Boolean {
        val joined = entry.joined ?: return false
        val destination = joined.destination ?: return false
        val sourceCleanup = entry.native?.copyCleanup()
        val copyClosed = entry.sourceSettlement?.closeAcknowledged == true ||
            sourceCleanup?.let { it.tokenReplyObserved && it.closeReplyConsumed } == true
        return settled(entry) && !entry.userCancelled && !joined.cancelled && joined.failureClass == null &&
            destination.outputClosed && destination.readbackMatched && joined.sourceComplete != null &&
            entry.sourceSettlement?.finishAcknowledged == true && copyClosed && entry.closure?.nativeOwnerAbsent == false
    }
    private fun view(entry: Entry): SafCopyProcessView {
        val completed = entry.jobs.all(Job::isCompleted)
        val terminal = settled(entry) && completed
        val phase = if (terminal && saved(entry)) SafCopyProcessPhase.Saved else entry.phase.let {
            if (it == SafCopyProcessPhase.Saved && !terminal) SafCopyProcessPhase.Stopping else it
        }
        return SafCopyProcessView(entry.revision, entry.owner.nonce, entry.owner, entry.target, entry.context, entry.catalog, phase,
            entry.admissionObserved && entry.closure == null && !entry.stop.get() && entry.foreground.isActive(),
            entry.browse?.let(::cloneReply), entry.directory, entry.request?.binding?.item,
            entry.request,
            entry.pickerClaimed, entry.resultSubmitted, entry.recovery?.stagedBytes, entry.recovery, entry.joined,
            entry.sourceSettlement, entry.native?.copyCleanup(), entry.closure, entry.foregroundReleased,
            completed, entry.stop.get(), entry.failure?.javaClass?.simpleName, terminal, entry.worker?.ownershipRetired() != false)
    }
    private fun publish(changed: Entry? = null) {
        val snapshot = synchronized(monitor) {
            revision++
            changed?.let { it.revision++ }
            SafCopyProcessSnapshot(revision, entries.values.map(::view), captureJobs.all(Job::isCompleted),
                !admissionClosed && !coldInventory.admissionBlocked && foreground?.isActive() == true, coldInventory)
        }
        listeners.forEach { listener -> runCatching { listener(snapshot) } }
    }

    companion object {
        private const val SERVICE_CLEANUP_MILLIS = 30_000L
        private var process: SafCopyProcessOwner? = null
        private var filesPath: String? = null
        @Synchronized fun get(application: CenteralApplication): SafCopyProcessOwner {
            process?.let { check(filesPath == application.filesDir.absolutePath); return it }
            val environment = object : SafCopyProcessEnvironment {
                override val context: Context = application
                override val initialInventory get() = application.sharedFolderInitialInventory
                override fun captureOwner(expectedAccount: String, accountGeneration: Long) =
                    NativeFolderRequester.captureOwner(application, expectedAccount, accountGeneration)
                override fun openCatalog(owner: SafExportOwner, retain: (SafCopyOriginalRequester) -> Unit): SafCopyOriginalRequester {
                    var retained: RealOriginal? = null
                    val actual = NativeFolderRequester.openCatalog(application, owner) {
                        RealOriginal(it).also { wrapper -> retained = wrapper; retain(wrapper) }
                    }
                    return checkNotNull(retained).also { check(it.native === actual) }
                }
                override fun accountCurrent(owner: SafExportOwner): Boolean {
                    val state = ProcessAccountOperations.get(application).snapshot()
                    return state.accountGeneration == owner.accountGeneration &&
                        state.identity?.let { it.authenticated && it.publicId == owner.account } == true
                }
                override fun open(owner: SafExportOwner, target: FolderRequesterTarget, deadlineNanos: Long,
                    retain: (SafCopyOriginalRequester) -> Unit): SafCopyOriginalRequester {
                    var retained: RealOriginal? = null
                    val actual = NativeFolderRequester.open(application, owner, target, deadlineNanos) {
                        RealOriginal(it).also { wrapper -> retained = wrapper; retain(wrapper) }
                    }
                    return checkNotNull(retained).also { check(it.native === actual) }
                }
            }
            return SafCopyProcessOwner(environment).also { process = it; filesPath = application.filesDir.absolutePath }
        }
        private fun cloneReply(reply: FolderRequesterReply) = FolderRequesterReply(reply.requestId, reply.results.map { JSONObject(it.toString()) })
        private fun samePrincipal(first: SafExportOwner, second: SafExportOwner) = first.copy(nonce = second.nonce) == second
        private fun deadlineAfter(millis: Long): Long { require(millis > 0); return Math.addExact(System.nanoTime(), TimeUnit.MILLISECONDS.toNanos(millis)) }
        private fun remainingMillis(deadline: Long): Long {
            val nanos = deadline - System.nanoTime()
            check(nanos > 0) { "Original copy cleanup deadline expired" }
            return maxOf(1, TimeUnit.NANOSECONDS.toMillis(nanos))
        }
    }
    private class RealOriginal(val native: NativeFolderRequester) : SafCopyOriginalRequester {
        private var source: NativeSafCopySource? = null
        override fun context() = native.context()
        override fun catalogEntries(deadlineNanos: Long) = native.catalogEntries(deadlineNanos)
        override fun request(operation: JSONObject, signal: android.os.CancellationSignal, deadlineNanos: Long) = native.request(operation, signal, deadlineNanos)
        override fun acknowledge(requestId: Long) = native.acknowledge(requestId)
        override fun originalAdmissionOpen() = native.originalAdmissionOpen()
        override fun stopAdmission() = native.stopAdmission()
        override fun closeAndSettle(deadlineNanos: Long) = native.closeAndSettle(deadlineNanos)
        override fun copySource(binding: SafCopyBinding): SafCopySource {
            check(source == null)
            return NativeSafCopySource(binding, native).also { source = it }
        }
        override fun copyCleanup() = source?.cleanupEvidence
        override fun retirementProof(closure: FolderRequesterClosure) = checkNotNull(source).retirementProof(closure)
    }
}
