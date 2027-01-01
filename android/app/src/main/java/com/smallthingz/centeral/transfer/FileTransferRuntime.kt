package com.smallthingz.centeral.transfer

import android.content.Context
import android.net.Uri
import android.os.Handler
import android.os.Looper
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

internal data class TransferRuntimeSnapshot(
    val transfer: TransferSnapshot?,
    val attaching: Boolean,
    val retiring: Boolean,
    val error: String?,
)

internal data class TransferRuntimeRetirement(
    val errors: List<String>,
    val workerJoined: Boolean,
    val foregroundReleased: Boolean,
) {
    val safeForAccountShutdown: Boolean get() = workerJoined && foregroundReleased
}

/** Main-thread recipient reads for one mounted owner/selection; no timers or transfer actions. */
internal class TransferRecipientRefresh(
    private val isCurrent: () -> Boolean,
    private val fetch: (() -> Boolean) -> CompletableFuture<List<TransferRecipient>>,
    private val post: (() -> Unit) -> Unit,
    private val loading: (Boolean) -> Unit,
    private val result: (List<TransferRecipient>?, Throwable?) -> Unit,
) : AutoCloseable {
    private val active = AtomicBoolean(true)
    private var inFlight = false
    private var requested = Any()

    fun refresh() {
        if (!active.get() || !isCurrent()) return
        requested = Any()
        if (!inFlight) start()
    }

    private fun start() {
        if (!active.get() || !isCurrent()) return
        val ticket = requested
        inFlight = true
        loading(true)
        val pending = try { fetch(active::get) } catch (failure: Exception) {
            CompletableFuture<List<TransferRecipient>>().apply { completeExceptionally(failure) }
        }
        pending.whenComplete { recipients, failure -> post {
            if (active.get() && isCurrent()) {
                inFlight = false
                if (ticket !== requested) {
                    // A burst during this read needs one successor; never publish the stale answer.
                    start()
                } else {
                    loading(false)
                    result(recipients, failure)
                }
            }
        } }
    }

    override fun close() { active.set(false) }
}

/** A process owner. Activity disposal only removes its observation subscription. */
internal class FileTransferRuntime private constructor(context: Context) {
    private val app = context.applicationContext
    private val main = Handler(Looper.getMainLooper())
    private val coordinator = Executors.newSingleThreadExecutor { job ->
        Thread(job, "Centeral-transfer-owner")
    }
    private val listeners = CopyOnWriteArrayList<(TransferRuntimeSnapshot) -> Unit>()
    private val admissionClosed = AtomicBoolean(false)
    private val retirementLock = Any()
    @Volatile private var retirement: CompletableFuture<TransferRuntimeRetirement>? = null
    @Volatile private var foreground: TransferForegroundSession? = null
    @Volatile private var current = TransferRuntimeSnapshot(null, false, false, null)
    // The following fields are confined to coordinator, never the account-operation worker.
    private var slot: Slot? = null
    private var attaching = false
    private var retirementErrors = emptyList<String>()

    private class Slot(
        val controller: FileTransferController,
        val owner: TransferOwner,
        val foreground: TransferForegroundSession,
    ) {
        var observer: AutoCloseable? = null
        var dataSync: TransferDataSyncLease? = null
        var pendingActions = 0
        var automaticInFlight = false
        var automaticRetryScheduled = false
        var automaticRetryDelayMs = 250L
        val automaticAttempted = mutableSetOf<String>()
        var pendingReleases = 0
        val lifecycleErrors = mutableListOf<String>()
        var retirementOutcome: TransferRetirement? = null
        var workerJoined = false
        var retiringPickerClaim: String? = null
        var retirementResult: CompletableFuture<TransferRuntimeRetirement>? = null
    }

    fun snapshot(): TransferRuntimeSnapshot = current

    fun incomingReview(accountId: String, accountGeneration: Long): IncomingFileReview? =
        synchronized(retirementLock) {
            if (admissionClosed.get() || foreground?.isActive() != true) null
            else current.incomingFileReview(accountId, accountGeneration)
        }

    fun originalRecovery(accountId: String, accountGeneration: Long): TransferRecovery? =
        synchronized(retirementLock) {
            if (admissionClosed.get() || foreground?.isActive() != true || current.retiring) null
            else current.transfer?.recovery?.takeIf {
                it.owner.accountId == accountId && it.owner.accountGeneration == accountGeneration
            }
        }

    fun subscribe(listener: (TransferRuntimeSnapshot) -> Unit): AutoCloseable {
        listeners += listener
        main.post { if (listener in listeners) listener(current) }
        return AutoCloseable { listeners -= listener }
    }

    /** Called only after the real service has successfully entered remoteMessaging foreground. */
    fun foregroundStarted(session: TransferForegroundSession) {
        synchronized(retirementLock) {
            check(foreground == null || foreground === session) { "Retire the previous foreground owner first" }
            foreground = session
        }
    }

    /** Invalidate admission synchronously, then retain cleanup until the actual actor has joined. */
    fun foregroundLost(session: TransferForegroundSession): CompletableFuture<TransferRuntimeRetirement> {
        synchronized(retirementLock) {
            if (foreground !== session) return CompletableFuture.completedFuture(TransferRuntimeRetirement(emptyList(), true, true))
            foreground = null
            admissionClosed.set(true)
        }
        return retire()
    }

    /** Invoke after authenticated state settles; a mere Activity recreation reuses this slot. */
    fun listen(accountId: String, accountGeneration: Long): CompletableFuture<TransferOwner> = task {
        check(retirementErrors.isEmpty()) { "Transfer cleanup is unresolved: ${retirementErrors.joinToString()}" }
        val previousRetirement = synchronized(retirementLock) { retirement }
        check(previousRetirement == null) { "The account transition has not released transfer admission" }
        val service = checkNotNull(foreground) { "The Provider foreground service is not running" }
        check(service.isActive()) { "The Provider foreground service ended" }
        slot?.let { existing ->
            check(existing.owner.accountId == accountId && existing.owner.accountGeneration == accountGeneration &&
                existing.foreground === service) { "Retire transfers before changing account or Provider" }
            check(!admissionClosed.get()) { "Transfer cleanup is pending" }
            return@task existing.owner
        }
        synchronized(retirementLock) {
            check(retirement == null && !admissionClosed.get()) { "Transfer cleanup is pending" }
        }
        attaching = true
        publish(null)
        try {
            // Both capture and construction can touch disk/Binder; neither runs on main/account worker.
            val captured = FileTransferProvider.capture(app, accountId, accountGeneration)
            check(!admissionClosed.get() && foreground === service && service.isActive()) { "Transfer owner changed" }
            val controller = FileTransferController(app, accountId, accountGeneration, providerFactory = { _, _, _ -> captured }, automaticReceives = true, startupSavedReclaim = true)
            val installed = Slot(controller, captured.owner, service)
            slot = installed
            installed.observer = controller.subscribe {
                coordinator.execute {
                    if (slot === installed) {
                        releaseIdleForeground(installed)
                        publish(null)
                        maybeAutomaticReceive(installed)
                    }
                }
            }
            captured.owner
        } finally {
            attaching = false
            publish(null)
        }
    }

    private fun maybeAutomaticReceive(selected: Slot) {
        if (slot !== selected || selected.automaticInFlight || selected.automaticRetryScheduled || selected.pendingActions != 0 || admissionClosed.get() ||
            foreground !== selected.foreground || !selected.foreground.isActive()) return
        val snapshot = selected.controller.snapshot()
        if (snapshot.owner != selected.owner || snapshot.retiring || !snapshot.canStartTransfer) return
        selected.automaticAttempted.retainAll(snapshot.entries.map { it.id }.toSet())
        val row = snapshot.entries.firstOrNull { it.incoming && it.incomingSessionOpen &&
            it.phase == TransferPhase.AwaitingDestination && it.offer != null && it.recipient.accountId == selected.owner.accountId &&
            !it.canResolve && it.id !in selected.automaticAttempted } ?: return
        val offer = checkNotNull(row.offer)
        selected.automaticAttempted += row.id
        selected.automaticInFlight = true
        var actorInvoked = false // confined to coordinator, never an admission receipt
        action(selected.owner, true) {
            actorInvoked = true
            it.acceptAutomatic(selected.owner, row.id, offer, row.recipient)
        }.whenComplete { accepted, failure -> coordinator.execute {
            if (slot !== selected) return@execute
            selected.automaticInFlight = false
            if (failure == null && accepted == false) selected.automaticAttempted.remove(row.id)
            if (failure != null && !actorInvoked && !admissionClosed.get()) {
                // Foreground promotion failed before the actor could reserve or
                // Accept. Retain the same pending offer; there was no effect to replay.
                selected.automaticAttempted.remove(row.id)
                selected.automaticRetryScheduled = true
                val delay = selected.automaticRetryDelayMs
                selected.automaticRetryDelayMs = (delay * 2).coerceAtMost(30_000L)
                main.postDelayed({ coordinator.execute {
                    if (slot === selected) {
                        selected.automaticRetryScheduled = false
                        maybeAutomaticReceive(selected)
                    }
                } }, delay)
                publish(failure.message)
            } else {
                selected.automaticRetryDelayMs = 250L
                publish(failure?.message); maybeAutomaticReceive(selected)
            }
        } }
    }

    fun connectedRecipients(owner: TransferOwner, observed: () -> Boolean = { true }) =
        action(owner) { it.connectedRecipients(observed) }
    fun chooseDestination(owner: TransferOwner, sessionId: String) = action(owner) { it.chooseDestination(sessionId) }
    fun abandonDestination(owner: TransferOwner, token: String) = action(owner) { it.abandonDestination(token) }
    fun decline(owner: TransferOwner, sessionId: String) = action(owner) { it.decline(sessionId) }
    fun cancel(owner: TransferOwner, id: String) = action(owner) { it.cancel(id) }
    fun retrySessionClose(owner: TransferOwner, id: String) = action(owner) { it.retrySessionClose(id) }
    fun reconcile(owner: TransferOwner, id: String) = action(owner) { it.reconcile(id) }
    fun recoverOriginal(expected: TransferRecovery) = action(expected.owner) { it.recoverOriginal(expected) }
    fun reclaimSavedDuplicates(owner: TransferOwner) = action(owner) { it.reclaimSavedDuplicates(owner) }

    // Explicit Send/retry and authenticated automatic receives request the dataSync foreground type.
    fun send(owner: TransferOwner, uri: Uri, flags: Int, recipient: TransferRecipient) =
        action(owner, true) { it.send(uri, flags, recipient) }
    fun resume(owner: TransferOwner, id: String) = action(owner, true) { it.resume(id) }
    fun acceptSavedDestination(owner: TransferOwner, sessionId: String) =
        action(owner, true) { it.acceptSavedDestination(sessionId) }
    fun destinationResult(owner: TransferOwner, token: String, uri: Uri?, flags: Int) =
        action(owner, uri != null) { it.destinationResult(token, uri, flags) }

    /** Call BEFORE AccountOperationOwner.submit(Logout/Create/Restore/Join), never inside its action. */
    fun retire(): CompletableFuture<TransferRuntimeRetirement> = synchronized(retirementLock) {
        retirement?.let { return@synchronized it }
        admissionClosed.set(true)
        val result = CompletableFuture<TransferRuntimeRetirement>()
        retirement = result
        coordinator.execute {
            val retiringSlot = slot
            retiringSlot?.let { it.retiringPickerClaim = ProcessSharedFileInbox.instance.destinationClaim(it.owner) }
            publish(null, retiring = true)
            if (retiringSlot == null) {
                finishRetirement(null, TransferRetirement(emptyList()), true, result)
            } else {
                retiringSlot.controller.retire().whenComplete { outcome, failure ->
                    coordinator.execute {
                        val actual = outcome ?: TransferRetirement(listOf(failure?.message ?: "Transfer retirement failed"))
                        finishRetirement(retiringSlot, actual, outcome != null && failure == null, result)
                    }
                }
            }
        }
        result
    }

    /** Only the completed account/Provider transition (or explicit abort) releases its exact barrier. */
    fun releaseRetirementBarrier(completed: CompletableFuture<TransferRuntimeRetirement>): CompletableFuture<Unit> = task {
        synchronized(retirementLock) {
            check(retirement === completed && completed.isDone && !completed.isCompletedExceptionally) {
                "The transfer retirement does not match this account transition"
            }
            check(completed.getNow(null)?.safeForAccountShutdown == true && slot == null) {
                "Transfer cleanup remains unresolved"
            }
            retirement = null
            admissionClosed.set(false)
            // The controller's private journals retain transfer outcomes; do not show old-account errors on a new owner.
            retirementErrors = emptyList()
        }
        publish(null, retiring = false)
    }

    private fun finishRetirement(retired: Slot?, outcome: TransferRetirement, workerJoined: Boolean,
                                 result: CompletableFuture<TransferRuntimeRetirement>) {
        if (retired == null) {
            retirementErrors = outcome.errors
            publish(outcome.errors.takeIf { it.isNotEmpty() }?.joinToString(), retiring = false)
            result.complete(TransferRuntimeRetirement(outcome.errors, workerJoined, true))
        } else {
            retired.retirementOutcome = outcome
            retired.workerJoined = workerJoined
            retired.retirementResult = result
            tryFinishRetirement(retired)
        }
    }

    private fun tryFinishRetirement(retired: Slot) {
        val outcome = retired.retirementOutcome ?: return
        val result = retired.retirementResult ?: return
        if (result.isDone || retired.pendingActions != 0) return
        retired.dataSync?.let {
            retired.dataSync = null
            releaseLease(retired, it)
        }
        if (retired.pendingReleases != 0) return
        val errors = (outcome.errors + retired.lifecycleErrors).toMutableList()
        runCatching { retired.observer?.close() }.onFailure { errors += it.message ?: "Observer cleanup failed" }
        val foregroundReleased = retired.lifecycleErrors.isEmpty()
        if (slot === retired && retired.workerJoined && foregroundReleased) slot = null
        val completed = TransferRuntimeRetirement(errors, retired.workerJoined, foregroundReleased)
        // Inbox requires actual worker/foreground closure of this captured retiring controller.
        // Session/history errors remain reported below; local picker retirement does not erase them.
        ProcessSharedFileInbox.instance.retiredDestination(retired.owner, retired.retiringPickerClaim, completed)
        retirementErrors = errors
        publish(errors.takeIf { it.isNotEmpty() }?.joinToString(), retiring = false)
        result.complete(completed)
    }

    private fun checkedSlot(owner: TransferOwner): Slot {
        check(!admissionClosed.get()) { "Transfer cleanup is pending" }
        return checkNotNull(slot) { "Transfers are not attached" }.also {
            check(it.owner == owner && it.foreground === foreground && it.foreground.isActive()) { "Transfer owner changed" }
        }
    }

    private fun <T> action(owner: TransferOwner, dataTransfer: Boolean = false,
                           start: (FileTransferController) -> CompletableFuture<T>): CompletableFuture<T> {
        val result = CompletableFuture<T>()
        coordinator.execute {
            try {
                val selected = checkedSlot(owner)
                selected.pendingActions++
                val promotion = try {
                    if (dataTransfer && selected.dataSync == null) selected.foreground.acquireDataSync()
                    else CompletableFuture.completedFuture<TransferDataSyncLease?>(null)
                } catch (failure: Throwable) {
                    selected.pendingActions--
                    tryFinishRetirement(selected)
                    throw failure
                }
                promotion.whenComplete { lease, promotionFailure ->
                    coordinator.execute {
                        try {
                            if (promotionFailure != null) throw promotionFailure
                            check(checkedSlot(owner) === selected) { "Transfer owner changed" }
                            if (lease != null) {
                                if (selected.dataSync == null) selected.dataSync = lease else releaseLease(selected, lease)
                            }
                            start(selected.controller).whenComplete { value, failure ->
                                coordinator.execute {
                                    selected.pendingActions--
                                    releaseIdleForeground(selected)
                                    tryFinishRetirement(selected)
                                    if (failure == null) result.complete(value) else result.completeExceptionally(failure)
                                    if (slot === selected) publish(failure?.message)
                                }
                            }
                        } catch (failure: Throwable) {
                            if (lease != null && selected.dataSync !== lease) releaseLease(selected, lease)
                            selected.pendingActions--
                            releaseIdleForeground(selected)
                            tryFinishRetirement(selected)
                            result.completeExceptionally(failure)
                        }
                    }
                }
            } catch (failure: Throwable) {
                result.completeExceptionally(failure)
            }
        }
        return result
    }

    private fun releaseIdleForeground(selected: Slot) {
        if (selected.pendingActions != 0 || selected.controller.snapshot().entries.any { row ->
                row.phase in setOf(TransferPhase.Preparing, TransferPhase.Sending, TransferPhase.Receiving,
                    TransferPhase.SavingToProvider) || (!row.incoming && row.phase == TransferPhase.AwaitingAcceptance)
            }) return
        val lease = selected.dataSync
        selected.dataSync = null
        if (lease != null) releaseLease(selected, lease)
    }

    private fun releaseLease(selected: Slot, lease: TransferDataSyncLease) {
        selected.pendingReleases++
        lease.release().whenComplete { _, failure ->
            coordinator.execute {
                selected.pendingReleases--
                if (failure != null) selected.lifecycleErrors += failure.message ?: "Foreground cleanup failed"
                tryFinishRetirement(selected)
                if (slot === selected) publish(failure?.message)
            }
        }
    }

    private fun publish(error: String?, retiring: Boolean = admissionClosed.get() && retirement?.isDone == false) {
        current = TransferRuntimeSnapshot(slot?.controller?.snapshot(), attaching, retiring,
            error ?: retirementErrors.takeIf { it.isNotEmpty() }?.joinToString())
        val emitted = current
        main.post { listeners.forEach { it(emitted) } }
    }

    private fun <T> task(block: () -> T): CompletableFuture<T> {
        val result = CompletableFuture<T>()
        coordinator.execute {
            try { result.complete(block()) }
            catch (failure: Throwable) { publish(failure.message); result.completeExceptionally(failure) }
        }
        return result
    }

    companion object {
        private var instance: FileTransferRuntime? = null
        private var path: String? = null
        @Synchronized fun get(context: Context): FileTransferRuntime {
            val app = context.applicationContext
            check(path == null || path == app.filesDir.absolutePath) { "Transfer runtime belongs to another app profile" }
            return instance ?: FileTransferRuntime(app).also { path = app.filesDir.absolutePath; instance = it }
        }
    }
}
