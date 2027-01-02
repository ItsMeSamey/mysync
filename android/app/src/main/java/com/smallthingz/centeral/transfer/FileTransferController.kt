package com.smallthingz.centeral.transfer

import android.content.Context
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import java.io.RandomAccessFile
import java.security.SecureRandom
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ScheduledExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONArray
import org.json.JSONObject

internal enum class TransferPhase {
    Preparing, AwaitingAcceptance, AwaitingDestination, ReadyToResume, Sending, Receiving,
    SavingToProvider, SavedToProvider, Completed, Interrupted, Cancelled, Declined, OutcomeUnknown,
}
internal data class TransferView(
    val id: String, val incoming: Boolean, val offer: TransferOffer?, val recipient: TransferRecipient,
    val phase: TransferPhase, val transferredBytes: Long, val error: String?, val destinationUri: String?,
    val sessionCleanupPending: Boolean,
    val canResolve: Boolean,
    val historicalReceipt: Boolean,
    val timing: TransferTimingSummary? = null,
    val restoredVerifiedOutgoing: Boolean = false,
    val incomingSessionOpen: Boolean = false,
)
internal enum class TransferStartBlock {
    HistoryRecovery, DocumentClosing, IncomingClosing, PreviousTransferRecovery, ActiveTransfer, SessionClosing,
}
internal data class TransferRecovery(val owner: TransferOwner, val transferId: String,
    val operationId: TransferOperationId)
internal data class TransferSnapshot(val owner: TransferOwner?, val entries: List<TransferView>, val error: String?, val retiring: Boolean,
    val canStartTransfer: Boolean = false, val startBlock: TransferStartBlock? = null,
    val recipientRevision: Long = 0, val recovery: TransferRecovery? = null)
internal data class TransferDestinationRequest(val token: String, val sessionId: String, val fileName: String,
    val existingDestination: Boolean = false)
internal data class TransferRetirement(val errors: List<String>)

/** Process-owned serial worker; Activity pause/recreation never cancels a transfer. */
internal class FileTransferController(
    context: Context,
    private val accountId: String,
    private val accountGeneration: Long,
    private val cancelDocumentIo: (SafTransferStorage) -> Unit = { it.cancelPendingIo() },
    private val monotonicNanos: () -> Long = SystemClock::elapsedRealtimeNanos,
    workerFactory: () -> ScheduledExecutorService = {
        Executors.newSingleThreadScheduledExecutor { action ->
            Thread(action, "Centeral-file-transfers").apply { isDaemon = false }
        }
    },
    private val diagnosticFactory: () -> SenderAggregate? = SenderAggregate::createQa,
    private val automaticReceives: Boolean = false,
    private val startupSavedReclaim: Boolean = false,
    private val providerFactory: (Context, String, Long) -> TransferTransport = FileTransferProvider::capture,
) {
    private val app = context.applicationContext
    private val storage = SafTransferStorage(app)
    private val queue = TransferQueueStore(app)
    private val incomingHistory = IncomingTransferHistory(app)
    private val worker = workerFactory()
    private val main = Handler(Looper.getMainLooper())
    private val listeners = CopyOnWriteArrayList<(TransferSnapshot) -> Unit>()
    private val publicationQueued = AtomicBoolean(false)
    private val deliverLatest = Runnable {
        // Clear before delivery: a publication from a listener must queue its own delivery.
        publicationQueued.set(false)
        val published = current
        listeners.forEach { listener -> if (listener in listeners) listener(published) }
    }
    private val retiring = AtomicBoolean(false)
    private val cancelIo = AtomicBoolean(false)
    private var provider: TransferTransport? = null
    private var operations: TransferSessionOperations? = null
    private var operationStorageBlocked = true
    private var sequence = 0L
    private var recipientRevision = 0L
    private val rows = linkedMapOf<String, Row>()
    private val incomingCleanup = linkedSetOf<String>()
    private var globalError: String? = null
    // Only one outstanding durable operation exists. Automatic recovery is at most once
    // per original token per process owner; explicit status checks use the same token.
    private var lastAutomaticRecovery: TransferOperationId? = null
    @Volatile private var current = TransferSnapshot(null, emptyList(), null, false)
    // Only the actor writes this alongside a successfully published snapshot.
    // External retirement/cancellation can change while an empty wait is in flight.
    private var publishedDocumentClosing = false
    private var retirement: CompletableFuture<TransferRetirement>? = null
    private var pendingCancellation: CompletableFuture<List<String>>? = null
    // Only the original worker touches the cursor. Actual user/transfer work
    // may interrupt hashing immediately; resume only on real idle publication.
    private val startupReclaimInterrupt = AtomicBoolean(false)
    private var startupReclaimCursor: SafTransferStorage.SavedReclaimCursor? = null
    private var startupReclaimQueued = false
    private var startupReclaimFinished = false

    private class Row(
        val id: String, val incoming: Boolean, val recipient: TransferRecipient,
        var offer: TransferOffer?, var phase: TransferPhase,
        var selection: JSONObject? = null,
        val restoredVerifiedOutgoing: Boolean = false,
    ) {
        var session: String? = null
        var sessionClosed = true
        var decoder = TransferFrameDecoder()
        var decoderTerminal: Result<Unit>? = null
        var prepared: PreparedOutgoing? = null
        var receive: SafTransferStorage.ReceiveStage? = null
        var bytes = 0L
        var sentThrough = 0L
        val inflight = java.util.ArrayDeque<Long>()
        var authenticated = false
        var finishSent = false
        var timing: OutgoingTransferTiming? = null
        var error: String? = null
        var pickerToken: String? = null
        var destinationUri: String? = null
        var historicalReceipt = false
        var operationPending = false
        var operationId: TransferOperationId? = null
        var legacyCleanupPending = false
        val cancelled = AtomicBoolean(false)
    }

    init {
        worker.execute {
            try {
                loadSelections()
                check(!retiring.get())
                provider = providerFactory(app, accountId, accountGeneration).also {
                    check(it.owner.accountId == accountId && it.owner.accountGeneration == accountGeneration)
                    it.register()
                }
                operations = TransferSessionOperations(queue, wire())
                restoreSessionBindings()
                restoreOperationBinding()
                operationStorageBlocked = false
                if (automaticReceives) rows.values.singleOrNull { it.operationPending }?.let(::tryAutomaticRecovery)
                if (automaticReceives) {
                    // Local-only original receive recovery, separate from outgoing settlement.
                    val selected = wire().owner
                    val recovered = storage.recoverAutomaticReservations(selected, wire().appId,
                        authorize = { binding, attempts ->
                            check(!retiring.get() && wire().owner == selected)
                            wire().automaticRecoveryDevice(binding, attempts)
                        }, stopped = { retiring.get() || wire().owner != selected })
                    if (recovered.retained != 0)
                        globalError = "Some previously received files remain safely staged; automatic recovery could not confirm their original reservation."
                }
            } catch (failure: Exception) { globalError = message(failure) }
            publish()
        }
        schedulePoll(0)
    }

    fun snapshot(): TransferSnapshot = current
    fun connectedRecipients(observed: () -> Boolean = { true }): CompletableFuture<List<TransferRecipient>> = submit {
        if (observed()) wire().connectedRecipients() else emptyList()
    }
    fun subscribe(listener: (TransferSnapshot) -> Unit): AutoCloseable {
        listeners += listener
        main.post { if (listener in listeners) listener(current) }
        return AutoCloseable { listeners -= listener }
    }

    fun send(uri: Uri, flags: Int, recipient: TransferRecipient): CompletableFuture<String> = submit {
        ensureIdle()
        val id = nonce()
        val selected = JSONObject().put("id", id).put("local_account", accountId)
            .put("peer_account", recipient.accountId).put("peer_device", recipient.deviceId)
            .put("source_uri", uri.toString()).put("flags", flags).put("state", "preparing")
        val row = Row(id, false, recipient, null, TransferPhase.Preparing, selected)
        rows[id] = row
        persistSelections() // Persist the user selection before network admission.
        publish()
        try {
            row.prepared = storage.prepareOutgoing(uri, flags, id) { cancelled(row) }
            row.offer = row.prepared!!.offer
            selected.put("offer", row.offer!!.toJson()).put("state", "prepared")
            persistSelections()
            openOutgoing(row)
        } catch (failure: Exception) { fail(row, failure) }
        id
    }

    /** Explicit user retry; never opens a second session while the old outcome is unknown. */
    fun resume(id: String): CompletableFuture<Unit> = submit {
        ensureIdle()
        val row = rows.getValue(id)
        check(!row.incoming && row.phase in setOf(TransferPhase.Interrupted, TransferPhase.ReadyToResume))
        check(row.sessionClosed) { "The previous session must finish closing before another offer" }
        row.cancelled.set(false)
        val selection = checkNotNull(row.selection)
        row.phase = TransferPhase.Preparing
        publish()
        try {
            row.prepared = storage.prepareOutgoing(Uri.parse(selection.transferString("source_uri")),
                selection.getInt("flags"), row.id) { cancelled(row) }
            check(row.offer == null || row.offer == row.prepared!!.offer) { "Prepared transfer identity changed" }
            row.offer = row.prepared!!.offer
            selection.put("offer", row.offer!!.toJson()).put("state", "prepared")
            persistSelections()
            openOutgoing(row, measureFreshAttempt = false)
        } catch (failure: Exception) { fail(row, failure); throw failure }
    }

    fun acceptAutomatic(selected: TransferOwner, sessionId: String, expected: TransferOffer,
        sender: TransferRecipient): CompletableFuture<Boolean> = submit {
        check(automaticReceives && wire().owner == selected && sender.accountId == accountId)
        val row = rows.getValue(sessionId)
        check(row.incoming && !row.sessionClosed && row.session == sessionId && row.phase == TransferPhase.AwaitingDestination &&
            row.offer == expected && row.recipient == sender && row.pickerToken == null)
        // Another serialized transfer may win admission before this queued action.
        // Leave this untouched original offer pending; no network or storage effect.
        if (!current.canStartTransfer) return@submit false
        try {
            ensureIdle()
            revalidateIncoming(row)
            val binding = TransferBinding(wire().appId, accountId, sender.accountId, sender.deviceId, expected)
            val local = wire().automaticPeer(sessionId, binding)
            val stage = receiveStage(row)
            stage.prepareAutomatic(selected, sessionId, local) { previous -> wire().automaticSessionTerminal(previous, binding) }
            // The original durable reservation is already recorded; a changed
            // roster/session must fail rather than accept or recreate it.
            check(wire().owner == selected && wire().automaticPeer(sessionId, binding) == local && !cancelled(row))
            wire().accept(sessionId)
            row.phase = TransferPhase.Receiving
            wire().write(sessionId, TransferFrame.Checkpoint(stage.nextOffset))
            true
        } catch (failure: Exception) { fail(row, failure); throw failure }
    }

    fun chooseDestination(sessionId: String): CompletableFuture<TransferDestinationRequest> = submit {
        ensureIdle()
        val row = rows.getValue(sessionId)
        check(row.incoming && row.phase == TransferPhase.AwaitingDestination)
        revalidateIncoming(row)
        val stage = receiveStage(row)
        if (stage.destinationUri != null) return@submit TransferDestinationRequest("", sessionId, row.offer!!.fileName, true)
        check(row.pickerToken == null) { "A destination picker is already outstanding" }
        TransferDestinationRequest(nonce(), sessionId, row.offer!!.fileName).also { row.pickerToken = it.token }
    }

    /** Drop only this outstanding local picker token after failed launch or foreground admission. */
    fun abandonDestination(token: String): CompletableFuture<Unit> = submit {
        rows.values.singleOrNull { it.pickerToken == token }?.pickerToken = null
    }

    /** Called only for the matching ACTION_CREATE_DOCUMENT Activity result, never a tree grant. */
    fun destinationResult(token: String, uri: Uri?, flags: Int): CompletableFuture<Unit> = submit {
        val row = rows.values.singleOrNull { it.pickerToken == token } ?: error("Stale destination result")
        row.pickerToken = null // Consume before any uncertain grant or Provider operation.
        if (uri != null) {
            try {
                ensureIdle()
                revalidateIncoming(row)
                receiveStage(row).chooseNewDestination(uri, flags)
                row.destinationUri = uri.toString()
                acceptIncoming(row)
            } catch (failure: Exception) { fail(row, failure); throw failure }
        }
    }

    /** Existing grants are used only for this exact previously selected transfer binding. */
    fun acceptSavedDestination(sessionId: String): CompletableFuture<Unit> = submit {
        ensureIdle()
        val row = rows.getValue(sessionId)
        check(row.incoming && row.phase == TransferPhase.AwaitingDestination)
        try {
            revalidateIncoming(row)
            check(receiveStage(row).destinationUri != null)
            acceptIncoming(row)
        } catch (failure: Exception) { fail(row, failure); throw failure }
    }

    fun decline(sessionId: String): CompletableFuture<Unit> = submit {
        val row = rows.getValue(sessionId)
        check(row.incoming && row.phase == TransferPhase.AwaitingDestination)
        try {
            rememberIncomingDecision(row, IncomingTransferDecision.Declined)
            wire().reject(sessionId)
            row.sessionClosed = true
            row.pickerToken = null
            row.receive?.close(); row.receive = null
            row.phase = if (row.historicalReceipt) TransferPhase.SavedToProvider else TransferPhase.Cancelled
        } catch (failure: Exception) { fail(row, failure); throw failure }
    }

    @Synchronized fun cancel(id: String): CompletableFuture<Unit> {
        if (retiring.get() || cancelIo.get()) return CompletableFuture<Unit>().apply {
            completeExceptionally(IllegalStateException("Transfer cleanup is already pending"))
        }
        val visible = current.entries.singleOrNull { it.id == id }
            ?: return CompletableFuture<Unit>().apply { completeExceptionally(IllegalArgumentException("Unknown transfer")) }
        if (visible.phase == TransferPhase.OutcomeUnknown) return CompletableFuture<Unit>().apply {
            completeExceptionally(IllegalStateException("Resolve the previous offer before cancelling it"))
        }
        val interruptsIo = visible.phase in setOf(TransferPhase.Preparing, TransferPhase.Receiving,
            TransferPhase.Sending, TransferPhase.SavingToProvider)
        val cancellation = if (interruptsIo) requestIoCancellation() else CompletableFuture.completedFuture(emptyList())
        val result = submit {
            val row = rows.getValue(id)
            check(row.phase != TransferPhase.OutcomeUnknown) { "Resolve the previous offer before cancelling it" }
            check(row.phase !in setOf(TransferPhase.Completed, TransferPhase.SavedToProvider)) { "This file was already delivered." }
            row.timing?.invalidate()
            row.cancelled.set(true)
            row.pickerToken = null
            try {
                if (row.incoming) rememberIncomingDecision(row, IncomingTransferDecision.Cancelled)
                row.session?.takeUnless { row.sessionClosed }?.let { session ->
                    if (row.legacyCleanupPending) validateOutgoingPeer(row)
                    runCatching { wire().write(session, TransferFrame.Cancel) }
                        .onFailure { row.error = "Cancellation notice was not confirmed; closing the session." }
                    wire().close(session)
                    row.sessionClosed = true
                }
                row.phase = if (row.historicalReceipt) TransferPhase.SavedToProvider else TransferPhase.Cancelled
                persistOutcome(row)
                if (row.operationPending) settleOperation(row)
            } catch (failure: Exception) {
                if (row.phase != TransferPhase.Cancelled) row.phase = TransferPhase.Interrupted
                row.error = "Cancellation or session closure was not confirmed. ${message(failure)}"
                throw failure
            } finally {
                row.receive?.close(); row.receive = null
            }
        }
        val complete = CompletableFuture<Unit>()
        CompletableFuture.allOf(result, cancellation).whenComplete { _, failure ->
            val cleanupFailure = failure ?: cancellation.join().takeIf { it.isNotEmpty() }
                ?.let { IllegalStateException(it.joinToString(" ")) }
            fun finish(error: Throwable?) {
                if (error == null) complete.complete(Unit) else complete.completeExceptionally(error)
            }
            // Document cancellation may finish off-worker. Serialize final publication
            // with retirement's worker shutdown before completing the caller's future.
            synchronized(this) {
                val retiringOwner = retirement
                if (retiringOwner != null) {
                    retiringOwner.whenComplete { _, retirementFailure -> finish(cleanupFailure ?: retirementFailure) }
                } else {
                    try {
                        worker.execute {
                            try {
                                if (interruptsIo && !retiring.get()) cancelIo.set(false)
                                publish()
                                finish(cleanupFailure)
                            } catch (publicationFailure: Exception) {
                                finish(cleanupFailure ?: publicationFailure)
                            }
                        }
                    } catch (schedulingFailure: Exception) {
                        finish(cleanupFailure ?: schedulingFailure)
                    }
                }
            }
        }
        return complete
    }

    fun retrySessionClose(id: String): CompletableFuture<Unit> = submit {
        val row = rows.getValue(id)
        if (row.operationPending) {
            settleOperation(row)
            return@submit
        }
        check(row.phase != TransferPhase.OutcomeUnknown && !row.sessionClosed && row.session != null)
        if (row.legacyCleanupPending) validateOutgoingPeer(row)
        wire().close(row.session!!)
        row.sessionClosed = true
        persistOutcome(row)
    }

    /** Explicit maintenance on the original idle owner, no new transfer or polling. */
    fun reclaimSavedDuplicates(expected: TransferOwner): CompletableFuture<SavedStageReclaimResult> = submit {
        check(wire().owner == expected && current.owner == expected && current.canStartTransfer &&
            !operationStorageBlocked && !cancelIo.get() && incomingCleanup.isEmpty())
        startupReclaimFinished = true
        startupReclaimCursor?.close(); startupReclaimCursor = null
        storage.reclaimSavedDuplicates(expected, wire().appId, finalOwner = { wire().verifyCurrentOwner() }) {
            !retiring.get() && !cancelIo.get() && wire().owner == expected
        }
    }

    /** Status-only recovery: the displayed token cannot target a successor row. */
    fun recoverOriginal(expected: TransferRecovery): CompletableFuture<Boolean> = submit {
        check(automaticReceives && wire().owner == expected.owner)
        val row = rows.getValue(expected.transferId)
        check(row.operationPending && row.operationId == expected.operationId &&
            recoveryTicket() == expected) { "The original transfer recovery changed" }
        settleOriginal(row, terminalOnly = true)
    }

    /** Resolve a discovered previous offer without replaying OpenSession or its payload. */
    fun reconcile(id: String): CompletableFuture<Unit> = submit {
        val row = rows.getValue(id)
        if (row.operationPending) {
            settleOperation(row)
            return@submit
        }
        check(!row.incoming && row.phase == TransferPhase.OutcomeUnknown)
        check(row.selection?.optString("provider_generation") == wire().owner.providerGeneration)
        val session = checkNotNull(row.session) { "The previous offer has not been located in this Provider." }
        val peer = wire().peer(session)
        check(peer.sessionId == session && peer.initiatedLocally &&
            peer.accountId == row.recipient.accountId && peer.deviceId == row.recipient.deviceId)
        wire().close(session)
        row.sessionClosed = true
        row.phase = TransferPhase.ReadyToResume
        row.error = null
        persistOutcome(row)
    }

    /** Queue cleanup first, then wait for the actual worker to terminate before completing. */
    @Synchronized fun retire(): CompletableFuture<TransferRetirement> {
        retirement?.let { return it }
        retiring.set(true)
        val joined = CompletableFuture<TransferRetirement>()
        retirement = joined
        val cancellation = requestIoCancellation()
        val cleanup = CompletableFuture<Pair<Thread, TransferRetirement>>()
        worker.execute {
            val errors = mutableListOf<String>()
            try {
            runCatching { startupReclaimCursor?.close() }.onFailure { errors += "Saved-copy maintenance cleanup unresolved" }
            startupReclaimCursor = null
            incomingCleanup.toList().forEach { session ->
                try { provider?.close(session) ?: error("Provider unavailable"); incomingCleanup.remove(session) }
                catch (failure: Exception) { errors += "Unaccepted session cleanup: ${message(failure)}" }
            }
            rows.values.forEach { row ->
                row.timing?.invalidate()
                row.cancelled.set(true)
                row.pickerToken = null
                if (row.operationPending) {
                    try { settleOperation(row) }
                    catch (failure: Exception) {
                        errors += "File-session operation cleanup: ${message(failure)}"
                        runCatching { operations?.closeReturnedAfterStorageFailure() }
                            .onFailure { errors += "Returned-session cleanup: ${message(it)}" }
                    }
                }
                try {
                    row.session?.takeUnless { row.sessionClosed || row.operationPending }?.let { session ->
                        if (row.legacyCleanupPending) validateOutgoingPeer(row)
                        provider?.close(session) ?: error("Provider owner unavailable for session cleanup")
                        row.sessionClosed = true
                        if (row.phase == TransferPhase.OutcomeUnknown) row.phase = TransferPhase.Interrupted
                    }
                } catch (failure: Exception) { errors += "Session cleanup: ${message(failure)}" }
                try { row.receive?.close(); row.receive = null }
                catch (failure: Exception) { errors += "Storage cleanup: ${message(failure)}" }
                if (row.phase !in setOf(TransferPhase.Completed, TransferPhase.SavedToProvider, TransferPhase.Cancelled,
                        TransferPhase.Declined, TransferPhase.OutcomeUnknown)) {
                    row.phase = TransferPhase.Interrupted
                }
                if (row.phase == TransferPhase.OutcomeUnknown) errors += "An outgoing session outcome remains unknown."
                if (row.operationPending) errors += "A durable file-session operation remains unresolved."
                recordOutcome(row)
                if (row.legacyCleanupPending) errors += "A legacy file-session closure remains unresolved."
            }
            runCatching { persistSelections() }.onFailure { errors += "History save: ${message(it)}" }
            publish()
            } catch (failure: Exception) { errors += "Worker cleanup: ${message(failure)}" }
            finally { cleanup.complete(Thread.currentThread() to TransferRetirement(errors)) }
        }
        worker.shutdown()
        CompletableFuture.runAsync {
            var interrupted = false
            try {
                while (true) {
                    try { if (worker.awaitTermination(1, TimeUnit.DAYS)) break }
                    catch (_: InterruptedException) { interrupted = true }
                }
                val (cleanupThread, stopped) = cleanup.join()
                // Executor termination is signalled before its last worker returns from run().
                // Join the thread that performed cleanup before releasing this actor's owner.
                while (true) {
                    try { cleanupThread.join(); break }
                    catch (_: InterruptedException) { interrupted = true }
                }
                joined.complete(TransferRetirement(stopped.errors + cancellation.join()))
            } catch (failure: Exception) {
                joined.completeExceptionally(failure)
            } finally { if (interrupted) Thread.currentThread().interrupt() }
        }
        return joined
    }

    /** Cancellation can block in an ordinary DocumentProvider close; it must never block the UI. */
    @Synchronized private fun requestIoCancellation(): CompletableFuture<List<String>> {
        pendingCancellation?.takeUnless { it.isDone }?.let { return it }
        cancelIo.set(true)
        return CompletableFuture.supplyAsync {
            try { cancelDocumentIo(storage); emptyList<String>() }
            catch (failure: Exception) { listOf("Document operation cancellation: ${message(failure)}") }
        }.also { pendingCancellation = it }
    }

    private fun schedulePoll(delayMillis: Long) {
        if (retiring.get()) return
        try {
            worker.schedule(Runnable {
                val progressed = poll()
                // One bounded batch per task. Already queued commands precede this continuation.
                schedulePoll(if (progressed) 0 else 100)
            }, delayMillis, TimeUnit.MILLISECONDS)
        } catch (failure: RejectedExecutionException) {
            if (!retiring.get()) throw failure
        }
    }

    private fun poll(): Boolean {
        if (retiring.get() || provider == null) return false
        val receiveBatch = ReceiveBatch()
        val progressed = try {
            val records = wire().events(sequence)
            if (records.isEmpty()) {
                // No event, frame, timing or journal mutation occurred. Avoid
                // rebuilding all TransferViews and waking the process/UI observers.
                // Preserve independently changed admission/retirement flags.
                if (current.retiring != retiring.get() || publishedDocumentClosing != cancelIo.get()) publish()
                return false
            }
            for (record in records) {
                val next = record.sequence
                check(next > sequence)
                val event = record.event()
                receiveBatch.beforeEvent(event)
                sequence = next // Each returned event is handled at most once, including failed mutations.
                handle(record, event, receiveBatch)
            }
            receiveBatch.flush()
            // Emit only after terminal decoder validation and the complete batch succeeds.
            if (!retiring.get()) rows.values.forEach {
                if (!it.incoming && it.phase == TransferPhase.Completed && it.sessionClosed &&
                    !it.operationPending && it.error == null) it.timing?.emitDiagnostic(provider?.owner, it.session)
            }
            true
        } catch (failure: Exception) {
            receiveBatch.discard(failure)
            rows.values.forEach { it.timing?.invalidate() }
            globalError = message(failure)
            false
        }
        publish()
        return progressed
    }

    // Exists for one already-returned event batch only; queued commands run before
    // another poll. No bytes cross a session/control boundary or wait for a timer.
    private inner class ReceiveBatch {
        private var row: Row? = null
        private var session: String? = null
        private var transport: TransferTransport? = null
        private var owner: TransferOwner? = null
        private val chunks = ArrayList<TransferFrame.Chunk>(MAX_RECEIVE_BATCH_CHUNKS)

        fun beforeEvent(event: JSONObject) {
            if (event.optString("type") != "session_data" || event.optString("session_id") != session) flush()
        }

        fun append(target: Row, chunk: TransferFrame.Chunk) {
            if (row !== target || session != target.session || transport !== provider) flush()
            check(!target.sessionClosed && !cancelled(target))
            check(target.phase == TransferPhase.Receiving)
            if (row == null) {
                row = target
                session = checkNotNull(target.session)
                transport = wire()
                owner = transport!!.owner
            }
            chunks += chunk
            if (chunks.size == MAX_RECEIVE_BATCH_CHUNKS) flush()
        }

        fun flush() {
            val target = row ?: return
            val boundSession = checkNotNull(session)
            val boundTransport = checkNotNull(transport)
            val boundOwner = checkNotNull(owner)
            val batch = chunks.toList()
            clear() // A failed durable write or acknowledgment is never replayed.
            try {
                check(ownsReceive(target, boundSession, boundTransport, boundOwner))
                check(!cancelled(target) && target.phase == TransferPhase.Receiving)
                val stage = checkNotNull(target.receive)
                check(!stage.committed && !stage.pendingCommit)
                val offsets = stage.appendBatch(batch) { cancelled(target) }
                target.bytes = stage.nextOffset
                for (offset in offsets) {
                    check(!cancelled(target) && ownsReceive(target, boundSession, boundTransport, boundOwner))
                    boundTransport.write(boundSession, TransferFrame.Checkpoint(offset))
                }
            } catch (failure: Exception) {
                if (ownsReceive(target, boundSession, boundTransport, boundOwner)) fail(target, failure)
                throw failure
            }
        }

        fun discard(failure: Exception) {
            val target = row
            val boundSession = session
            val boundTransport = transport
            val boundOwner = owner
            clear()
            if (target != null && boundSession != null && boundTransport != null && boundOwner != null &&
                ownsReceive(target, boundSession, boundTransport, boundOwner)) fail(target, failure)
        }

        private fun clear() {
            row = null
            session = null
            transport = null
            owner = null
            chunks.clear()
        }
    }

    private fun ownsSession(row: Row, session: String, transport: TransferTransport, owner: TransferOwner): Boolean =
        rows[row.id] === row && provider === transport && transport.owner == owner &&
            row.session == session

    private fun ownsReceive(row: Row, session: String, transport: TransferTransport, owner: TransferOwner): Boolean =
        ownsSession(row, session, transport, owner) && !row.sessionClosed

    private fun handle(record: TransferEventRecord, event: JSONObject, receiveBatch: ReceiveBatch) {
        when (event.optString("type")) {
            "connection_changed", "device_changed" -> recipientRevision = sequence
            "session_requested" -> {
                if (event.optString("owner_app") != wire().appId || event.optString("protocol") != TRANSFER_PROTOCOL ||
                    event.optString("transport") != "reliable_stream") return
                val session = event.transferString("id")
                require(session.isNotBlank() && session.length <= 256)
                if (session in rows || session in incomingCleanup) return
                incomingCleanup += session
                var rejectionAttempted = false
                try {
                    val offer = TransferOffer.fromMetadata(event.getJSONObject("metadata"))
                    val peer = wire().peer(session)
                    check(!peer.initiatedLocally && peer.sessionId == session)
                    if (automaticReceives && peer.accountId != accountId) {
                        rejectionAttempted = true; wire().reject(session); incomingCleanup.remove(session); return
                    }
                    val binding = TransferBinding(wire().appId, accountId, peer.accountId, peer.deviceId, offer)
                    val decision = incomingHistory.reserve(binding)
                    if (decision != null) {
                        rejectionAttempted = true
                        wire().reject(session)
                        incomingCleanup.remove(session)
                        return
                    }
                    if (rows.values.any { it.incoming && !it.sessionClosed && it.offer == offer &&
                            it.recipient.accountId == peer.accountId && it.recipient.deviceId == peer.deviceId }) {
                        rejectionAttempted = true
                        wire().reject(session)
                        incomingCleanup.remove(session)
                        return
                    }
                    val row = Row(session, true, TransferRecipient(peer.accountId, peer.deviceId), offer,
                        TransferPhase.AwaitingDestination)
                    row.session = session; row.sessionClosed = false
                    rows[session] = row
                    incomingCleanup -= session
                } catch (failure: Exception) {
                    if (!rejectionAttempted) runCatching { wire().reject(session); incomingCleanup.remove(session) }
                    throw failure
                }
            }
            "session_data" -> {
                val row = rows.values.singleOrNull { it.session == event.optString("session_id") } ?: return
                if (row.sessionClosed || cancelled(row)) return
                val boundSession = checkNotNull(row.session)
                val boundTransport = wire()
                val boundOwner = boundTransport.owner
                try {
                    val bytes = record.payload(event)
                    row.decoder.push(bytes).forEach { frame ->
                        if (row.incoming && frame is TransferFrame.Chunk) receiveBatch.append(row, frame)
                        else {
                            receiveBatch.flush()
                            onFrame(row, frame)
                        }
                    }
                } catch (failure: Exception) {
                    receiveBatch.discard(failure)
                    // Outgoing Complete closes the session before settling its operation.
                    // A settlement failure still belongs to this attempt and invalidates its timing.
                    if (!row.cancelled.get() && ownsSession(row, boundSession, boundTransport, boundOwner) &&
                        (!row.incoming || !row.sessionClosed)) fail(row, failure)
                }
            }
            "session_changed" -> {
                val session = event.optString("id")
                if (event.optString("status") in setOf("closed", "rejected")) incomingCleanup.remove(session)
                discoverUncertainOutgoing(event)
                val row = rows.values.singleOrNull { it.session == session } ?: return
                if (event.optString("status") in setOf("closed", "rejected")) {
                    if (row.phase != TransferPhase.Completed) row.timing?.invalidate()
                    row.sessionClosed = true
                    row.pickerToken = null
                    // Provider terminal observations may repeat after the local close.
                    // Keep this decoder's first result; settlement retries still run below.
                    val terminal = row.decoderTerminal ?: runCatching { row.decoder.finish() }
                        .also { row.decoderTerminal = it }
                    terminal.onSuccess { row.timing?.terminalValidated(provider?.owner, row.session) }
                        .onFailure { row.timing?.invalidate(); row.error = message(it) }
                    row.receive?.close(); row.receive = null
                    if (row.incoming && row.phase != TransferPhase.SavedToProvider) {
                        val offer = checkNotNull(row.offer)
                        val receipt = storage.committedReceipt(TransferBinding(wire().appId, accountId,
                            row.recipient.accountId, row.recipient.deviceId, offer))
                        if (receipt != null) {
                            // Replayed closure cannot erase an exact, verified historical save.
                            // Keep any replay/decoder error; the receipt does not validate new traffic.
                            row.phase = TransferPhase.SavedToProvider
                            row.bytes = offer.size
                            row.destinationUri = receipt.uri
                            row.historicalReceipt = true
                        }
                    }
                    if (!row.incoming && event.optString("status") == "rejected" &&
                        row.phase !in setOf(TransferPhase.Completed, TransferPhase.Cancelled)) {
                        row.phase = TransferPhase.Declined
                        row.cancelled.set(true)
                    }
                    if (row.phase !in setOf(TransferPhase.Completed, TransferPhase.SavedToProvider,
                            TransferPhase.Cancelled, TransferPhase.Declined)) {
                        row.phase = TransferPhase.Interrupted
                        row.error = row.error ?: "The session closed before transfer completion."
                    }
                    persistOutcome(row)
                    if (row.operationPending) settleOperation(row)
                }
            }
        }
    }

    private fun onFrame(row: Row, frame: TransferFrame) {
        check(!cancelled(row))
        if (frame == TransferFrame.Cancel) {
            row.timing?.invalidate()
            if (row.incoming && row.phase != TransferPhase.SavedToProvider) {
                rememberIncomingDecision(row, IncomingTransferDecision.Cancelled)
            }
            wire().close(row.session!!); row.sessionClosed = true
            row.receive?.close(); row.receive = null
            if (row.phase !in setOf(TransferPhase.Completed, TransferPhase.SavedToProvider)) {
                row.phase = if (row.historicalReceipt) TransferPhase.SavedToProvider else TransferPhase.Cancelled
            }
            persistOutcome(row)
            if (row.operationPending) settleOperation(row)
            return
        }
        if (row.incoming) {
            check(row.phase in setOf(TransferPhase.Receiving, TransferPhase.SavingToProvider, TransferPhase.SavedToProvider))
            val stage = checkNotNull(row.receive)
            when (frame) {
                is TransferFrame.Chunk -> {
                    check(!stage.committed && !stage.pendingCommit)
                    stage.append(frame.offset, frame.bytes)
                    row.bytes = stage.nextOffset
                    wire().write(row.session!!, TransferFrame.Checkpoint(stage.nextOffset))
                }
                TransferFrame.Finish -> {
                    row.phase = TransferPhase.SavingToProvider; publish()
                    val saved = stage.finish { cancelled(row) }
                    row.destinationUri = saved.uri
                    row.phase = TransferPhase.SavedToProvider; publish()
                    wire().write(row.session!!, TransferFrame.Complete)
                }
                else -> error("Unexpected sender frame")
            }
        } else {
            when (frame) {
                is TransferFrame.Checkpoint -> {
                    check(!row.finishSent)
                    val offer = checkNotNull(row.offer)
                    if (!row.authenticated) {
                        val peer = wire().peer(row.session!!)
                        check(peer.initiatedLocally && peer.sessionId == row.session &&
                            peer.accountId == row.recipient.accountId && peer.deviceId == row.recipient.deviceId)
                        require(frame.nextOffset <= offer.size)
                        row.sentThrough = frame.nextOffset
                        row.authenticated = true
                    } else {
                        check(row.inflight.peekFirst() == frame.nextOffset) { "Unexpected receiver checkpoint" }
                        row.inflight.removeFirst()
                    }
                    row.bytes = frame.nextOffset
                    if (row.bytes == offer.size) {
                        row.timing?.finalDurableAcknowledgment(wire().owner, row.session, row.bytes, monotonicNanos)
                        wire().write(row.session!!, TransferFrame.Finish)
                        row.finishSent = true
                    } else {
                        row.phase = TransferPhase.Sending
                        publish() // Make cancellation interruptible before the first bounded batch.
                        while (row.sentThrough < offer.size && row.inflight.size < 16) {
                            check(!cancelled(row))
                            val offset = row.sentThrough
                            val chunk = ByteArray(minOf(PREFERRED_TRANSFER_CHUNK.toLong(), offer.size - offset).toInt())
                            val aggregate = row.timing?.aggregate(provider?.owner, row.session)
                            if (aggregate == null) {
                                RandomAccessFile(checkNotNull(row.prepared).stage, "r").use {
                                    check(it.length() == offer.size)
                                    it.seek(offset); it.readFully(chunk)
                                }
                            } else aggregate.measure(SenderStage.StagedRead) {
                                RandomAccessFile(checkNotNull(row.prepared).stage, "r").use {
                                    check(it.length() == offer.size)
                                    it.seek(offset); it.readFully(chunk)
                                }
                            }
                            check(!cancelled(row))
                            // A failed write may have been delivered; never replay it in this session.
                            row.sentThrough = offset + chunk.size
                            row.inflight.addLast(row.sentThrough)
                            row.timing?.firstPayloadWrite(wire().owner, row.session, offset, monotonicNanos)
                            val frame = TransferFrame.Chunk(offset, chunk)
                            if (aggregate == null) wire().write(row.session!!, frame)
                            else wire().writeObservedChunk(row.session!!, frame, aggregate)
                        }
                    }
                }
                TransferFrame.Complete -> {
                    check(row.authenticated && row.finishSent && row.bytes == row.offer!!.size)
                    val completedOwner = wire().owner
                    row.timing?.complete(completedOwner, row.session, monotonicNanos)
                    row.phase = TransferPhase.Completed
                    row.selection!!.put("state", "completed")
                    persistSelections()
                    wire().close(row.session!!); row.sessionClosed = true
                    settleOperation(row)
                    row.prepared?.let { prepared ->
                        storage.retireCompletedOutgoing(prepared) {
                            !retiring.get() && !cancelIo.get() && wire().owner == completedOwner
                        }
                    }
                    row.prepared = null
                }
                else -> error("Unexpected receiver frame")
            }
        }
    }

    private fun revalidateIncoming(row: Row) {
        check(!retiring.get() && row.incoming && row.session != null && !row.sessionClosed)
        val peer = wire().peer(row.session!!)
        check(!peer.initiatedLocally && peer.sessionId == row.session &&
            peer.accountId == row.recipient.accountId && peer.deviceId == row.recipient.deviceId)
        check(incomingHistory.decision(TransferBinding(wire().appId, accountId, peer.accountId, peer.deviceId, row.offer!!)) == null) {
            "This offer was already declined or cancelled. The sender must create a new offer."
        }
    }
    private fun rememberIncomingDecision(row: Row, decision: IncomingTransferDecision) {
        check(row.incoming)
        val binding = TransferBinding(wire().appId, accountId, row.recipient.accountId, row.recipient.deviceId, row.offer!!)
        if (row.historicalReceipt || storage.hasCommittedReceipt(binding)) {
            row.historicalReceipt = true
            row.bytes = row.offer!!.size
            return
        }
        incomingHistory.record(binding, decision)
    }
    private fun receiveStage(row: Row): SafTransferStorage.ReceiveStage = row.receive ?: storage.receive(
        TransferBinding(wire().appId, accountId, row.recipient.accountId, row.recipient.deviceId, row.offer!!),
    ).also { row.receive = it; row.destinationUri = it.destinationUri; row.bytes = it.nextOffset; row.historicalReceipt = it.committed }
    private fun acceptIncoming(row: Row) {
        check(!cancelled(row))
        revalidateIncoming(row)
        val stage = receiveStage(row)
        check(stage.destinationUri != null)
        wire().accept(row.session!!)
        row.phase = TransferPhase.Receiving
        wire().write(row.session!!, TransferFrame.Checkpoint(stage.nextOffset))
    }
    private fun openOutgoing(row: Row, measureFreshAttempt: Boolean = true) {
        check(row.sessionClosed && !cancelled(row))
        row.timing?.invalidate()
        row.timing = null
        row.decoder = TransferFrameDecoder(); row.decoderTerminal = null
        row.authenticated = false; row.finishSent = false
        row.bytes = 0; row.sentThrough = 0; row.inflight.clear()
        val selection = checkNotNull(row.selection)
        val previous = selection.optJSONArray("previous_session_ids") ?: JSONArray()
        (row.session ?: selection.optString("session_id").takeIf { it.isNotBlank() })?.let { old ->
            if ((0 until previous.length()).none { previous.getString(it) == old }) {
                check(previous.length() < 128) { "This transfer has reached its saved session history limit." }
                previous.put(old)
            }
        }
        check(previous.length() <= 128) { "This transfer has reached its saved session history limit." }
        selection.put("previous_session_ids", previous)
        selection.remove("session_id"); selection.remove("session_closed")
        row.session = null
        selection.put("state", "opening").put("provider_generation", wire().owner.providerGeneration)
        row.phase = TransferPhase.OutcomeUnknown
        row.operationPending = true
        try {
            val journal = checkNotNull(operations)
            val operation = journal.begin(row.id, row.recipient, row.offer!!)
            row.operationId = operation.id
            val session = journal.admit(operation) { cancelled(row) }
            row.session = session.transferString("id")
            row.sessionClosed = session.transferString("status") in setOf("closed", "rejected")
            row.selection!!.put("state", "offered").put("session_id", row.session)
            persistSelections()
            if (row.sessionClosed) settleOperation(row) else {
                if (measureFreshAttempt && previous.length() == 0) {
                    row.timing = OutgoingTransferTiming(wire().owner, checkNotNull(row.session), checkNotNull(row.offer).size,
                        runCatching { diagnosticFactory() }.getOrNull())
                }
                row.phase = TransferPhase.AwaitingAcceptance
            }
        } catch (failure: Exception) {
            // A failed commit may still have left a complete queue.next. Recover it before
            // deciding whether any admission could have happened; never allocate again here.
            try {
                val retained = checkNotNull(operations).pending()
                row.operationPending = retained != null
                if (retained != null) row.operationId = retained.id
                if (!row.operationPending) row.phase = TransferPhase.Interrupted
            } catch (_: Exception) { operationStorageBlocked = true }
            throw failure
        }
    }
    private fun fail(row: Row, failure: Exception) {
        row.timing?.invalidate()
        row.error = message(failure)
        row.cancelled.set(true)
        if (row.phase !in setOf(TransferPhase.SavedToProvider, TransferPhase.Completed, TransferPhase.Declined, TransferPhase.OutcomeUnknown)) {
            row.phase = TransferPhase.Interrupted
        }
        row.pickerToken = null
        row.session?.takeUnless { row.sessionClosed }?.let { id ->
            runCatching {
                wire().close(id); row.sessionClosed = true
                if (row.phase == TransferPhase.OutcomeUnknown) row.phase = TransferPhase.Interrupted
            }
                .onFailure { row.error += " Session closure remains unconfirmed." }
        }
        runCatching { row.receive?.close(); row.receive = null }
            .onFailure { row.error += " Storage closure remains unconfirmed." }
        runCatching { persistOutcome(row) }.onFailure { row.error += " Transfer history save remains unconfirmed." }
        tryAutomaticRecovery(row)
        publish()
    }
    private fun loadSelections() {
        queue.read().filter { it.transferString("local_account") == accountId }.forEach { record ->
            val id = record.transferString("id")
            require(Regex("[0-9a-f]{32}").matches(id) && id !in rows)
            val offer = record.optJSONObject("offer")?.let(TransferOffer::fromJson)
            if (offer != null) require(offer.id == id)
            val phase = when (record.transferString("state")) {
                "completed" -> TransferPhase.Completed
                "cancelled" -> TransferPhase.Cancelled
                "declined" -> TransferPhase.Declined
                "opening", "offered" -> TransferPhase.OutcomeUnknown
                else -> TransferPhase.ReadyToResume
            }
            val row = Row(id, false, TransferRecipient(record.transferString("peer_account"), record.transferString("peer_device")),
                offer, phase, record, restoredVerifiedOutgoing = phase == TransferPhase.Completed)
            // Completed is persisted only after the authenticated receiver Complete and full checkpoint.
            if (phase == TransferPhase.Completed) row.bytes = checkNotNull(offer).size
            row.legacyCleanupPending = record.has("session_id") && !record.optBoolean("session_closed")
            if (phase == TransferPhase.OutcomeUnknown) row.error = "Finish the previous attempt before resuming this file."
            rows[id] = row
        }
    }
    private fun restoreSessionBindings() {
        rows.values.filter { it.phase == TransferPhase.OutcomeUnknown || it.legacyCleanupPending }.forEach { row ->
            row.timing?.invalidate()
            row.cancelled.set(true)
            val selection = checkNotNull(row.selection)
            if (selection.optString("provider_generation") == wire().owner.providerGeneration) {
                selection.optString("session_id").takeIf { it.isNotBlank() && it.length <= 256 }?.let {
                    row.session = it
                    row.sessionClosed = false
                }
            }
        }
    }
    private fun restoreOperationBinding() {
        val operation = checkNotNull(operations).pending() ?: return
        val row = rows.getValue(operation.transferId)
        row.operationPending = true
        row.legacyCleanupPending = false
        row.operationId = operation.id
        row.cancelled.set(true)
        if (row.phase !in setOf(TransferPhase.Completed, TransferPhase.Cancelled, TransferPhase.Declined)) row.phase = TransferPhase.OutcomeUnknown
        row.error = "Finish the previous attempt before sending another file."
    }
    private fun recoveryTicket(): TransferRecovery? {
        if (!automaticReceives || retiring.get()) return null
        val owner = provider?.owner ?: return null
        val row = rows.values.singleOrNull { it.operationPending && !it.incoming &&
            (it.cancelled.get() || it.sessionClosed || it.phase == TransferPhase.OutcomeUnknown) } ?: return null
        return TransferRecovery(owner, row.id, row.operationId ?: return null)
    }

    private fun tryAutomaticRecovery(row: Row): Boolean {
        if (!automaticReceives || retiring.get() || !row.operationPending) return false
        val id = row.operationId ?: return false
        if (lastAutomaticRecovery == id) return false
        lastAutomaticRecovery = id
        return try { settleOriginal(row, terminalOnly = true) }
        catch (_: Exception) { false } // Durable unresolved state remains available for an exact status check.
    }

    private fun settleOperation(row: Row) { check(settleOriginal(row, terminalOnly = false)) }

    private fun settleOriginal(row: Row, terminalOnly: Boolean): Boolean {
        check(!row.incoming && row.operationPending)
        val journal = checkNotNull(operations)
        // Reconcile an uncertain final queue commit: absence is accepted only when this
        // exact outgoing row already has the atomic durable closure outcome.
        val operation = journal.pending()
        if (operation != null) {
            check(operation.transferId == row.id)
            check(operation.id == row.operationId)
            if (terminalOnly) {
                if (!journal.settleObservedTerminal(operation)) return false
            } else {
                try { journal.settle(operation) }
                catch (failure: Exception) {
                    if (tryAutomaticRecovery(row)) return true
                    throw failure
                }
            }
        }
        check(journal.retirementAcknowledged(checkNotNull(row.operationId)))
        val saved = queue.read().single { it.transferString("local_account") == accountId && it.transferString("id") == row.id }
        check(saved.optBoolean("session_closed") && saved.transferString("state") in setOf("interrupted", "completed", "cancelled", "declined"))
        row.selection = saved
        row.sessionClosed = true
        row.operationPending = false
        row.phase = when (saved.transferString("state")) {
            "completed" -> TransferPhase.Completed
            "cancelled" -> TransferPhase.Cancelled
            "declined" -> TransferPhase.Declined
            else -> TransferPhase.ReadyToResume
        }
        if (row.phase == TransferPhase.Completed) row.bytes = checkNotNull(row.offer).size
        // Journal cleanup, including an explicit retry, cannot validate a failed stream.
        row.error = row.decoderTerminal?.exceptionOrNull()?.let { message(it) }
        operationStorageBlocked = false
        return true
    }
    private fun validateOutgoingPeer(row: Row) {
        check(!row.incoming && row.selection?.optString("provider_generation") == wire().owner.providerGeneration)
        val peer = wire().peer(checkNotNull(row.session))
        check(peer.sessionId == row.session && peer.initiatedLocally &&
            peer.accountId == row.recipient.accountId && peer.deviceId == row.recipient.deviceId)
    }
    private fun discoverUncertainOutgoing(event: JSONObject) {
        if (event.optString("owner_app") != wire().appId || event.optString("protocol") != TRANSFER_PROTOCOL ||
            event.optString("transport") != "reliable_stream") return
        if (event.optString("status") !in setOf("requested", "open")) return
        val offer = runCatching { TransferOffer.fromMetadata(event.getJSONObject("metadata")) }.getOrNull() ?: return
        val row = rows.values.singleOrNull { !it.incoming && it.phase == TransferPhase.OutcomeUnknown &&
            !it.operationPending && it.session == null && it.offer == offer &&
            it.selection?.optString("provider_generation") == wire().owner.providerGeneration } ?: return
        val session = event.transferString("id")
        require(session.isNotBlank() && session.length <= 256)
        val previous = row.selection?.optJSONArray("previous_session_ids")
        if (previous != null && (0 until previous.length()).any { previous.getString(it) == session }) return
        val peer = wire().peer(session)
        check(peer.sessionId == session && peer.initiatedLocally &&
            peer.accountId == row.recipient.accountId && peer.deviceId == row.recipient.deviceId)
        row.session = session; row.sessionClosed = false; row.cancelled.set(true)
        row.selection!!.put("session_id", session)
        persistSelections()
        row.error = "The earlier connection was found. Finish the previous attempt before sending again."
    }
    private fun persistSelections() {
        val otherAccounts = queue.read().filter { it.transferString("local_account") != accountId }
        queue.write(otherAccounts + rows.values.mapNotNull { it.selection })
    }
    private fun recordOutcome(row: Row) {
        val selection = row.selection ?: return
        if (row.legacyCleanupPending) {
            if (row.sessionClosed && row.session != null && selection.optString("provider_generation") == provider?.owner?.providerGeneration) {
                row.legacyCleanupPending = false
            } else return
        }
        if (row.sessionClosed && row.phase != TransferPhase.OutcomeUnknown) {
            selection.put("state", when (row.phase) {
                TransferPhase.Completed -> "completed"
                TransferPhase.Cancelled -> "cancelled"
                TransferPhase.Declined -> "declined"
                else -> "interrupted"
            }).put("session_closed", true)
        }
    }
    private fun persistOutcome(row: Row) { recordOutcome(row); if (row.selection != null) persistSelections() }
    private fun ensureIdle() {
        check(!retiring.get())
        check(!operationStorageBlocked) { "Transfer operation history needs recovery" }
        check(!cancelIo.get()) { "Document operation cleanup is still pending" }
        wire()
        check(checkNotNull(operations).pending() == null) { "Resolve the saved file-session operation before another transfer" }
        check(rows.values.none { it.legacyCleanupPending }) { "The previous file-session closure remains unresolved" }
        check(incomingCleanup.isEmpty()) { "An unaccepted session still needs cleanup" }
        check(rows.values.none { it.phase == TransferPhase.OutcomeUnknown }) {
            "Finish the previous attempt before starting another transfer."
        }
        check(rows.values.none { !it.sessionClosed && it.phase != TransferPhase.AwaitingDestination }) {
            "Close the previous transfer session before starting another transfer."
        }
        check(rows.values.none { it.phase in setOf(TransferPhase.Preparing, TransferPhase.Sending,
            TransferPhase.Receiving, TransferPhase.SavingToProvider, TransferPhase.AwaitingAcceptance) }) {
            "Finish or cancel the current transfer first."
        }
    }
    private fun wire(): TransferTransport = checkNotNull(provider) { "The transfer Provider is not ready" }
    private fun cancelled(row: Row): Boolean = retiring.get() || cancelIo.get() || row.cancelled.get()
    private fun startupReclaimIdle(): Boolean =
        !retiring.get() && !cancelIo.get() && !startupReclaimInterrupt.get() &&
            provider != null && current.owner == provider?.owner && current.canStartTransfer &&
            !operationStorageBlocked && incomingCleanup.isEmpty() &&
            current.entries.none { it.incoming && it.incomingSessionOpen }

    /** A single event-driven continuation at a time, only on original idle
     * worker. No timer; one cold-owner stage-name scan, not a repeated poll. Real incoming
     * or UI work queued before continuation wins the serial worker. */
    private fun maybeScheduleStartupReclaim() {
        if (!startupSavedReclaim || startupReclaimFinished || startupReclaimQueued || !startupReclaimIdle()) return
        startupReclaimQueued = true
        try {
            worker.execute {
                startupReclaimQueued = false
                if (startupReclaimFinished || !startupReclaimIdle()) return@execute
                val original = wire().owner
                var ownerLost = false
                val currentOwner = { !ownerLost && startupReclaimIdle() && wire().owner == original }
                val finalOwner = {
                    val valid = currentOwner() && wire().verifyCurrentOwner()
                    if (!valid && currentOwner()) ownerLost = true
                    valid
                }
                try {
                    if (startupReclaimCursor == null) {
                        if (!finalOwner()) {
                            if (ownerLost) startupReclaimFinished = true
                            return@execute
                        }
                        startupReclaimCursor = storage.beginSavedReclaim(original, wire().appId,
                            wire().localDeviceId(), currentOwner)
                        if (startupReclaimCursor == null) { startupReclaimFinished = true; return@execute }
                    }
                    when (val step = checkNotNull(startupReclaimCursor).step(currentOwner, finalOwner)) {
                        SavedReclaimStep.More -> maybeScheduleStartupReclaim()
                        SavedReclaimStep.Paused -> if (ownerLost) {
                            startupReclaimCursor?.close(); startupReclaimCursor = null; startupReclaimFinished = true
                        }
                        is SavedReclaimStep.Complete -> {
                            startupReclaimCursor = null; startupReclaimFinished = true
                            val r = step.result
                            android.util.Log.i("MySyncTransfer", "saved-copy maintenance completed retired=${r.verifiedCopiesRetired} bytes=${r.retiredBytes} retained=${r.retained} uncertain=${r.uncertain}")
                        }
                    }
                } catch (_: Exception) {
                    runCatching { startupReclaimCursor?.close() }
                    startupReclaimCursor = null
                    startupReclaimFinished = true
                    android.util.Log.w("MySyncTransfer", "saved-copy maintenance deferred")
                }
            }
        } catch (_: RejectedExecutionException) { startupReclaimQueued = false }
    }

    private fun publish() {
        val isRetiring = retiring.get()
        val documentClosing = cancelIo.get()
        val canStart = provider != null && !operationStorageBlocked && !isRetiring && !documentClosing && incomingCleanup.isEmpty() &&
            rows.values.none { row -> row.operationPending || row.legacyCleanupPending || row.phase == TransferPhase.OutcomeUnknown ||
                (!row.sessionClosed && row.phase != TransferPhase.AwaitingDestination) ||
                row.phase in setOf(TransferPhase.Preparing, TransferPhase.Sending, TransferPhase.Receiving,
                    TransferPhase.SavingToProvider, TransferPhase.AwaitingAcceptance) }
        // Report local admission state; this does not probe the recipient's file service.
        val startBlock = when {
            canStart || provider == null || isRetiring -> null
            operationStorageBlocked -> TransferStartBlock.HistoryRecovery
            documentClosing -> TransferStartBlock.DocumentClosing
            incomingCleanup.isNotEmpty() -> TransferStartBlock.IncomingClosing
            rows.values.any { it.phase in setOf(TransferPhase.Preparing, TransferPhase.Sending, TransferPhase.Receiving,
                TransferPhase.SavingToProvider, TransferPhase.AwaitingAcceptance) } -> TransferStartBlock.ActiveTransfer
            rows.values.any { it.operationPending || it.legacyCleanupPending || it.phase == TransferPhase.OutcomeUnknown } ->
                TransferStartBlock.PreviousTransferRecovery
            else -> TransferStartBlock.SessionClosing
        }
        current = TransferSnapshot(provider?.owner, rows.values.map { row ->
            TransferView(row.id, row.incoming, row.offer, row.recipient, row.phase, row.bytes, row.error, row.destinationUri,
                !row.sessionClosed || row.operationPending || row.legacyCleanupPending, row.operationPending || (row.phase == TransferPhase.OutcomeUnknown && row.session != null &&
                    row.selection?.optString("provider_generation") == provider?.owner?.providerGeneration), row.historicalReceipt,
                if (!row.incoming && row.phase == TransferPhase.Completed && !isRetiring)
                    row.timing?.snapshot(provider?.owner, row.session) else null,
                restoredVerifiedOutgoing = row.restoredVerifiedOutgoing,
                incomingSessionOpen = row.incoming && row.session != null && !row.sessionClosed)
        }, globalError, isRetiring, canStart, startBlock, recipientRevision, recoveryTicket())
        publishedDocumentClosing = documentClosing
        // Keep the current snapshot synchronous, but retain at most one pending progress callback.
        if (publicationQueued.compareAndSet(false, true) && !main.post(deliverLatest)) {
            publicationQueued.set(false)
        }
        maybeScheduleStartupReclaim()
    }
    private fun <T> submit(action: () -> T): CompletableFuture<T> {
        val result = CompletableFuture<T>()
        if (retiring.get()) return result.apply { completeExceptionally(IllegalStateException("Transfer worker is closing")) }
        if (startupSavedReclaim) startupReclaimInterrupt.set(true)
        try {
            worker.execute {
                startupReclaimInterrupt.set(false)
                try {
                    check(!retiring.get())
                    val value = action()
                    // Completion callbacks can run inline and inspect the snapshot.
                    publish()
                    result.complete(value)
                } catch (failure: Exception) {
                    globalError = message(failure)
                    try { publish() }
                    finally { result.completeExceptionally(failure) }
                }
            }
        } catch (failure: Exception) { result.completeExceptionally(failure) }
        return result
    }
    private fun nonce(): String = ByteArray(16).also(SecureRandom()::nextBytes)
        .joinToString("") { "%02x".format(it.toInt() and 255) }
    private fun message(failure: Throwable): String = failure.message?.take(180) ?: "File transfer did not finish."
}
