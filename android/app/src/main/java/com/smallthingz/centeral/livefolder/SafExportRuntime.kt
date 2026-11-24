package com.smallthingz.centeral.livefolder

import android.os.Looper
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.managedsync.ManagedRootBackend
import com.smallthingz.centeral.managedsync.ValidatedSafRoot
import com.smallthingz.centeral.transfer.TransferForegroundSession
import com.smallthingz.centeral.transfer.TransferDataSyncLease
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ExecutionException
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.json.JSONArray
import org.json.JSONObject

internal enum class SafExportStatus { Reserved, Reviewed, Active, Stopping, IoPending, ProviderPending, Uncertain, Settled }
internal enum class SafProviderClosureKind { Pending, NoNativeOwner, NoApprovalEntered, OriginalProviderJoined }
internal data class SafFolderPolicyView(val revision: Long, val state: FolderPolicyState?,
    val preview: FolderPolicyPreview?, val busy: Boolean, val current: Boolean, val issue: String?)
internal data class SafExportRuntimeView(val record: SafExportRecord, val status: SafExportStatus,
    val localIoJoined: Boolean, val providerJoined: Boolean, val reservationSettled: Boolean,
    val foregroundReleased: Boolean, val pendingNativeInvocation: Boolean, val activeTicket: String?,
    val copySupported: Boolean = false, val providerClosureKind: SafProviderClosureKind = SafProviderClosureKind.Pending,
    val hostPumpJoined: Boolean = true, val hostPumpFailure: String? = null,
    val copyOwnersJoined: Boolean = true, val published: Boolean = false, val reviewedAudience: FolderExportAudience? = null,
    val policy: SafFolderPolicyView? = null)

/** Nonserializable local review, issued only after the actual shared root reservation and native
 * resource review. This is not a UI flag or a ManagedAttachment. One explicit approval consumes it. */
internal class SafExportReview private constructor(private val runtime: SafExportRuntime,
    private val original: SafExportRecord, val audience: FolderExportAudience) {
    private val consumed = AtomicBoolean(false)
    fun consume(owner: SafExportRuntime, row: SafExportRecord) {
        check(owner === runtime && row == original && consumed.compareAndSet(false, true))
    }
    companion object {
        internal fun issued(runtime: SafExportRuntime, row: SafExportRecord, audience: FolderExportAudience) = SafExportReview(runtime, row, audience)
    }
}

/** Actual reservation/lease and original Provider owner. All administrative methods run off main.
 * Cancellation closes admission immediately, but retained objects leave only after real joins.
 * Original-session dispatch is retained separately from SAF I/O. No Copy-hosting or grant revocation. */
internal class SafExportRuntime private constructor(private val application: CenteralApplication,
    private val roots: ManagedRootBackend, private val foreground: TransferForegroundSession,
    initial: SafExportRecord) {
    private val administrative = Mutex()
    private val rootTransaction = SafExportRootTransaction(application, roots)
    private val stopping = AtomicBoolean(false)
    @Volatile private var row = initial
    @Volatile private var native: NativeLiveFolder? = null
    @Volatile private var changeListener: (() -> Unit)? = null
    @Volatile private var status = SafExportStatus.Reserved
        set(value) { field=value;changeListener?.let { listener -> runCatching { listener() } } }
    @Volatile private var operation: OwnedOperation? = null
    @Volatile private var hostPump: SafExportHostPump? = null
    @Volatile private var published=false
    @Volatile private var reviewedAudience: FolderExportAudience?=null
    @Volatile private var policyView: SafFolderPolicyView? = null
    @Volatile private var retainedCopies: List<SafLiveFolderCopyOwner> = emptyList()
    @Volatile private var reserved = false
    @Volatile private var approvalAttempted = false
    @Volatile private var providerClosure: FolderNativeClosure? = null
    @Volatile private var settlement: SafExportSettlement? = null
    @Volatile private var settled = false
    @Volatile private var rootSettled = false
    @Volatile private var noApprovalNativeReleased = false
    @Volatile private var preEffectSettled = false
    @Volatile private var foregroundFuture: CompletableFuture<TransferDataSyncLease>? = null
    @Volatile private var foregroundRelease: CompletableFuture<Unit>? = null
    @Volatile private var foregroundNotAcquired = false
    private var review: SafExportReview? = null
    private val sessions = linkedMapOf<String, Session>()
    private class Permit(val runtime: SafExportRuntime, val ticket: FolderNativeTicket,
        val operation: SafLiveFolderOperation) : SafLiveFolderPermit
    private inner class Lease(override val root: ValidatedSafRoot) : SafLiveFolderLease {
        override fun requireCurrent(permit: SafLiveFolderPermit, operation: SafLiveFolderOperation) {
            val exact = permit as? Permit ?: throw SecurityException("Original SAF permit unavailable")
            if (exact.runtime !== this@SafExportRuntime || exact.operation != operation ||
                this@SafExportRuntime.operation?.permit !== exact) throw SecurityException("SAF permit changed")
            requireAdmission()
            roots.requireExport(row)
            checkNotNull(native).requireCurrent(exact.ticket)
        }
    }
    private inner class Session(val id: String, root: ValidatedSafRoot) {
        val adapter = SafLiveFolderAdapter(application, Lease(root))
        val copies = SafLiveFolderCopyOwner(adapter)
        fun local(handle: String) = if (handle == "root") adapter.rootHandle else handle
        fun wire(handle: String) = if (handle == adapter.rootHandle) "root" else handle
    }
    private inner class OwnedOperation(val session: Session, val permit: Permit) {
        @Volatile var request: SafLiveFolderIo.Request? = null
        @Volatile var copyRequest: SafLiveFolderCopyOwner.Request? = null
        @Volatile var monitor: Thread? = null
        val stopMonitor = AtomicBoolean(false)
        @Volatile var monitorFailure: Throwable? = null
        @Volatile var localJoined = false
        @Volatile var outputJoined = false
        @Volatile var ioAcknowledged = false
        fun cancel() { request?.cancel();copyRequest?.cancel() }
    }
    companion object {
        /** The caller retains the original object before any native/storage effect. */
        suspend fun reserve(application: CenteralApplication, roots: ManagedRootBackend,
            foreground: TransferForegroundSession, row: SafExportRecord,
            retain: (SafExportRuntime) -> Unit): Pair<SafExportRuntime, SafExportReview> {
            require(row.phase == SafExportPhase.Reserved && row.revision == 1L && row.providerInstance == null)
            val runtime = SafExportRuntime(application, roots, foreground, row)
            retain(runtime)
            return runtime to runtime.reserveAndReview()
        }
    }
    private fun offMain() { check(Looper.myLooper() != Looper.getMainLooper()) }
    private fun requireAdmission() {
        offMain()
        check(!stopping.get() && foreground.isActive()) { "Original foreground export owner stopped" }
        val owner = row.owner
        val account=ProcessAccountOperations.get(application).snapshot()
        check(account.operation==null && account.dashboard.operation==null && account.accountGeneration==owner.accountGeneration &&
            account.identity?.let { it.authenticated && it.publicId==owner.account }==true)
        // Each native prepare/begin/watch/output independently fences the captured original
        // Provider. Never queue a policy monitor behind the account worker that must join it.
    }
    internal fun observeChanges(listener: ()->Unit) { check(changeListener==null);changeListener=listener }
    private suspend fun reserveAndReview(): SafExportReview = administrative.withLock {
        try {
            requireAdmission()
            native = NativeLiveFolder.open(row.owner, retain = { native = it })
            // No native approval/export exists before the actual root transaction commits.
            rootTransaction.reserve(row)
            reserved = true;rootTransaction.acknowledge(checkNotNull(rootTransaction.pending))
            requireAdmission()
            val audience=checkNotNull(native).prepare(row, roots.exportObservation(row));reviewedAudience=audience
            status = SafExportStatus.Reviewed
            SafExportReview.issued(this, row,audience).also { review = it }
        } catch (failure: Throwable) { status = SafExportStatus.Uncertain;throw failure }
    }
    suspend fun reviewPolicy(selected: SafExportReview, policy: FolderPolicy): SafExportReview = administrative.withLock {
        try {
            requireAdmission();check(review === selected && reserved && status == SafExportStatus.Reviewed)
            roots.revalidateExportObservation(row);requireAdmission()
            selected.consume(this, row);review = null
            val (_, audience) = checkNotNull(native).reviewPolicy(row, policy)
            check(audience.policyCurrent && audience.policyProspective)
            reviewedAudience = audience
            SafExportReview.issued(this, row, audience).also { review = it }
        } catch (failure: Throwable) { status = SafExportStatus.Uncertain;throw failure }
    }
    suspend fun policy(expectedRevision: Long?, requested: FolderPolicy?, apply: Boolean): SafExportRuntimeView = administrative.withLock {
        requireAdmission();roots.requireExport(row);check(status == SafExportStatus.Active && published)
        val old = policyView
        if (expectedRevision != null) check(old != null && old.revision == expectedRevision && !old.busy && old.current)
        val preview = if (apply) checkNotNull(old?.preview) else null
        val revision = (old?.revision ?: 0L) + 1
        policyView = SafFolderPolicyView(revision, old?.state, null, true, false, null);changeListener?.invoke()
        try {
            roots.revalidateExportObservation(row);requireAdmission()
            val original = checkNotNull(native)
            policyView = when {
                apply -> SafFolderPolicyView(revision + 1, original.applyPolicy(row, checkNotNull(preview)), null, false, true, null)
                requested != null -> SafFolderPolicyView(revision + 1, old?.state, original.previewPolicy(row, requested), false, true, null)
                else -> SafFolderPolicyView(revision + 1, original.getPolicy(row), null, false, true, null)
            }
        } catch (failure: Throwable) {
            policyView = SafFolderPolicyView(revision + 1, old?.state, null, false, false, failure.javaClass.simpleName)
            if (native?.pendingInvocation() != null) { stopping.set(true);status = SafExportStatus.Uncertain }
            throw failure
        } finally { changeListener?.invoke() }
        snapshot()
    }
    suspend fun approve(selected: SafExportReview): SafExportRuntimeView = administrative.withLock {
        try {
            requireAdmission();check(review === selected && reserved && status == SafExportStatus.Reviewed)
            selected.consume(this, row);review = null
            val original = checkNotNull(native)
            foregroundFuture = foreground.acquireDataSync()
            foregroundFuture!!.get(30, TimeUnit.SECONDS)
            requireAdmission()
            roots.revalidateExportObservation(row);requireAdmission()
            approvalAttempted = true
            original.approve(row)
            requireAdmission()
            val active = row.copy(revision = row.revision + 1, phase = SafExportPhase.Active,
                providerInstance = original.providerInstance)
            rootTransaction.update(row, active);row = active
            rootTransaction.acknowledge(checkNotNull(rootTransaction.pending))
            status = SafExportStatus.Active
            check(hostPump==null)
            SafExportHostPump.launch(this,original,0) { hostPump=it }
            requireAdmission();check(hostPump?.failure()==null)
            original.publish(row)
            published=true;changeListener?.invoke()
            snapshot()
        } catch (failure: Throwable) { stopping.set(true);status = SafExportStatus.Uncertain;throw failure }
    }
    /** Only the trusted original dispatcher may call this with its admitted operation. */
    suspend fun start(sessionId: String, requestId: Long, requested: SafLiveFolderOperation): String = administrative.withLock {
        try {
            requireAdmission();roots.requireExport(row);check(operation == null && status == SafExportStatus.Active)
            require(sessionId.matches(Regex("[A-Za-z0-9_-]{1,128}")) && requestId > 0)
            val session = sessions[sessionId] ?: run {
                check(sessions.size < 16)
                Session(sessionId, roots.exportObservation(row)).also {
                    sessions[sessionId] = it
                    retainedCopies = sessions.values.map { session -> session.copies }
                }
            }
            val wire = when (requested) {
                is SafLiveFolderOperation.ListDirectory -> {
                    require(requested.limit == 32)
                    JSONObject().put("kind", "list").put("directory", requested.handle).put("cursor", JSONObject.NULL)
                }
                is SafLiveFolderOperation.Stat -> JSONObject().put("kind", "stat").put("item", requested.handle)
                is SafLiveFolderOperation.Read -> JSONObject().put("kind", "read_range").put("item", requested.handle)
                    .put("offset", requested.offset).put("length", requested.length)
                is SafLiveFolderOperation.OpenCopy -> JSONObject().put("kind", "open_copy").put("item", requested.handle)
                is SafLiveFolderOperation.ReadCopy -> JSONObject().put("kind", "read_copy").put("token", requested.token)
                    .put("offset", requested.offset).put("length", requested.length)
                is SafLiveFolderOperation.FinishCopy -> JSONObject().put("kind", "finish_copy").put("token", requested.token)
                is SafLiveFolderOperation.CloseCopy -> JSONObject().put("kind", "close_copy").put("token", requested.token)
            }
            val local = when (requested) {
                is SafLiveFolderOperation.ListDirectory -> requested.copy(handle = session.local(requested.handle))
                is SafLiveFolderOperation.Stat -> requested.copy(handle = session.local(requested.handle))
                is SafLiveFolderOperation.Read -> requested.copy(handle = session.local(requested.handle))
                is SafLiveFolderOperation.OpenCopy -> requested.copy(handle = session.local(requested.handle))
                is SafLiveFolderOperation.ReadCopy, is SafLiveFolderOperation.FinishCopy, is SafLiveFolderOperation.CloseCopy -> requested
            }
            val original = checkNotNull(native)
            val ticket = original.begin(row, sessionId, requestId, wire)
            val owned = OwnedOperation(session, Permit(this, ticket, local));operation = owned
            original.admit(ticket) // Actual Foundation once-claim; lost reply never causes new I/O.
            requireAdmission()
            when (local) {
                is SafLiveFolderOperation.OpenCopy, is SafLiveFolderOperation.ReadCopy,
                is SafLiveFolderOperation.FinishCopy, is SafLiveFolderOperation.CloseCopy ->
                    owned.copyRequest = session.copies.start(owned.permit, local)
                else -> owned.request = session.adapter.start(owned.permit, local)
            }
            val monitor = Thread({
                try {
                    while (!owned.stopMonitor.get()) {
                        requireAdmission();roots.requireExport(row);original.requireCurrent(ticket)
                        Thread.sleep(50)
                    }
                } catch (interrupted: InterruptedException) {
                    if (!owned.stopMonitor.get()) { owned.monitorFailure = interrupted;closeAdmission() }
                } catch (failure: Throwable) {
                    owned.monitorFailure = failure;closeAdmission()
                }
            }, "Centeral-live-folder-policy")
            owned.monitor = monitor;monitor.start();ticket.id
        } catch (failure: Throwable) {
            closeAdmission();status = SafExportStatus.Uncertain;throw failure
        }
    }
    private fun joinLocal(owned: OwnedOperation, timeoutMillis: Long): Boolean {
        offMain();require(timeoutMillis in 0..60_000)
        val end = System.nanoTime() + timeoutMillis * 1_000_000
        check(owned.request == null || owned.copyRequest == null)
        if (owned.request?.awaitJoined(timeoutMillis) == false) return false
        if (owned.copyRequest?.awaitJoined(timeoutMillis) == false) return false
        owned.stopMonitor.set(true);owned.monitor?.interrupt()
        val left = (end - System.nanoTime()) / 1_000_000
        if (left > 0 && owned.monitor?.isAlive == true) owned.monitor?.join(left)
        if (owned.monitor?.isAlive == true) return false
        owned.localJoined = true
        return true
    }
    suspend fun finish(ticketId: String, timeoutMillis: Long): SafExportRuntimeView = administrative.withLock {
        val owned = checkNotNull(operation);check(owned.permit.ticket.id == ticketId)
        try {
            if (!joinLocal(owned, timeoutMillis)) { status = SafExportStatus.IoPending;return@withLock snapshot() }
            val original = checkNotNull(native)
            check(owned.monitorFailure == null);requireAdmission();roots.requireExport(row)
            original.requireCurrent(owned.permit.ticket) // Post-join original Provider fence.
            original.finishIo(owned.permit.ticket);owned.ioAcknowledged = true
            val frames = owned.copyRequest?.let { encodeCopy(owned.session, it.result(), owned.permit.operation) }
                ?: encode(owned.session, checkNotNull(owned.request).result(), owned.permit.operation)
            frames.forEachIndexed { index, frame ->
                requireAdmission();roots.requireExport(row)
                original.output(owned.permit.ticket, index + 1L, frame)
            }
            original.joinOutput(owned.permit.ticket);owned.outputJoined = true
            operation = null;status = SafExportStatus.Active;snapshot()
        } catch (failure: Throwable) { closeAdmission();status = SafExportStatus.Uncertain;throw failure }
    }
    /** Safe from UI/foreground invalidation. It starts no new Provider/I/O work and claims no join. */
    fun closeAdmission() {
        stopping.set(true);operation?.cancel()
        // Immutable snapshots avoid iterating the administrative map on UI/withdrawal threads.
        // Each owner retains its cancellation/idle-close worker until an actual join.
        retainedCopies.forEach { it.stop() }
        if(!settled && status==SafExportStatus.Active)status=SafExportStatus.Stopping
        hostPump?.requestStop()
    }
    internal fun requireHostOwner(original: NativeLiveFolder) {
        check(native===original);requireAdmission();roots.requireExport(row)
        check(row.phase==SafExportPhase.Active && status in setOf(SafExportStatus.Active,SafExportStatus.IoPending))
    }
    internal suspend fun retireHostPrefix(original: NativeLiveFolder,session:String,through:Long) = administrative.withLock {
        requireHostOwner(original);check(operation==null && sessions.containsKey(session))
        when(original.retire(session,through)) {
            is FolderNativeRetirement.Acknowledged -> Unit
            is FolderNativeRetirement.EpochRetired -> { closeAdmission();error("Original export epoch retired") }
        }
    }
    internal suspend fun closeHostSession(original: NativeLiveFolder,session:String) = administrative.withLock {
        offMain();check(native===original && operation?.session?.id!=session)
        original.closeSession(session)
        val owned = sessions[session]
        if (owned != null && !joinCopies(listOf(owned.copies), 5_000)) {
            status = SafExportStatus.IoPending;closeAdmission()
            error("Original shared-folder Copy cleanup remains pending")
        }
        sessions.remove(session)
        retainedCopies = sessions.values.map { it.copies }
        Unit
    }
    private fun joinCopies(owners: List<SafLiveFolderCopyOwner>, timeoutMillis: Long): Boolean {
        offMain();require(timeoutMillis in 0..60_000)
        val end = System.nanoTime() + timeoutMillis * 1_000_000
        owners.forEach { it.stop() }
        for (owner in owners) {
            val remaining = ((end - System.nanoTime()).coerceAtLeast(0) / 1_000_000)
            if (owner.stop()?.awaitJoined(remaining) == false || !owner.isStoppedAndJoined()) return false
        }
        return true
    }
    /** Only a healthy original store can resolve a cancelled transaction return. Unknown DB commits
     * remain poisoned; this never clears storage uncertainty or adopts an unrelated row. */
    private fun reconcileRoot() {
        val reconciled = rootTransaction.reconciliation() ?: return
        val command = reconciled.command;val actual = reconciled.actual
        when (command) {
            is SafExportRootCommand.Reserve -> {
                reserved = actual != null
                if (actual == null) check(roots.discardUnreservedExport(command.requested))
            }
            is SafExportRootCommand.Update -> {
                row = checkNotNull(actual)
            }
            is SafExportRootCommand.Settle -> {
                rootSettled = actual == null
            }
        }
        rootTransaction.acknowledge(command)
    }
    /** Retry means reconcile the original retained command and cleanup only, never reapprove/read. */
    suspend fun stopAndSettle(timeoutMillis: Long): SafExportRuntimeView {
        offMain();require(timeoutMillis in 0..60_000);closeAdmission()
        // The pump may be waiting for start/finish's administrative lock. Never join it while
        // holding that lock, and never let a stopped-but-running pump authorize settlement.
        if(hostPump?.awaitJoined(timeoutMillis)==false){status=SafExportStatus.IoPending;return snapshot()}
        return administrative.withLock {
        if(hostPump?.isJoined()==false){status=SafExportStatus.IoPending;return@withLock snapshot()}
        if (settled) return@withLock snapshot()
        offMain();closeAdmission();status = SafExportStatus.Stopping
        try {
            reconcileRoot()
            if (native == null) {
                check(!reserved && rootTransaction.pending == null && !approvalAttempted && operation == null && foregroundFuture == null)
                check(roots.discardUnreservedExport(row))
                preEffectSettled = true;rootSettled = true;settled = true;status = SafExportStatus.Settled
                return@withLock snapshot()
            }
            val original = checkNotNull(native)
            original.ensureOriginalOpenForCleanup()
            if (rootSettled && original.pendingInvocation()?.let {
                JSONObject(it).getJSONObject("action").optString("command") == "release"
            } == true) {
                original.reconcileRelease();noApprovalNativeReleased = !approvalAttempted && !reserved
                settled = true;status = SafExportStatus.Settled
                return@withLock snapshot()
            }
            if (original.pendingInvocation() != null) {
                try { original.reconcile() } catch (_: FolderNativeRefused) { /* Known original refusal; cleanup remains explicit. */ }
            }
            original.stop()
            if (!reserved) {
                check(!approvalAttempted && roots.discardUnreservedExport(row)) {
                    "Uncertain root reservation is retained for storage reconciliation"
                }
                rootSettled = true
                original.release();noApprovalNativeReleased = true;settled = true;status = SafExportStatus.Settled
                return@withLock snapshot()
            }
            val owned = operation
            if (owned != null) {
                owned.cancel()
                if (!joinLocal(owned, timeoutMillis)) { status = SafExportStatus.IoPending;return@withLock snapshot() }
                if (original.ioRetained(owned.permit.ticket)) original.finishIo(owned.permit.ticket)
                owned.ioAcknowledged = true
                original.close(owned.permit.ticket);original.joinOutput(owned.permit.ticket);owned.outputJoined = true
                operation = null
            }
            // Ticket I/O acknowledgment is not persistent Copy-descriptor closure. Both
            // are required before original Provider/session and root settlement below.
            if (!joinCopies(retainedCopies, timeoutMillis)) {
                status = SafExportStatus.IoPending;return@withLock snapshot()
            }
            if (approvalAttempted) original.recoverApprovalForCleanup(row)
            val proof = providerClosure ?: (if (approvalAttempted) original.stopAndJoin(row)
                else original.stopUnapproved(row)).also { providerClosure = it }
            status = SafExportStatus.ProviderPending
            check(reserved) { "Uncertain root reservation is retained for storage reconciliation" }
            foregroundFuture?.let { acquired ->
                // TransferForegroundSession completes exceptionally only on its main-thread
                // admission/promotion refusal, before publishing a lease. We never cancel this
                // future; cancellation or a timeout still retains uncertain acquisition.
                val lease = try { acquired.get(30, TimeUnit.SECONDS) }
                    catch (refused: ExecutionException) {
                        check(acquired.isCompletedExceptionally && !acquired.isCancelled)
                        foregroundNotAcquired = true
                        null
                    }
                if (lease != null) {
                    val released = foregroundRelease ?: lease.release().also { foregroundRelease = it }
                    released.get(30, TimeUnit.SECONDS)
                }
            }
            if (row.phase != SafExportPhase.Stopping) {
                val next = row.copy(revision = row.revision + 1, phase = SafExportPhase.Stopping,
                    providerInstance = original.providerInstance)
                rootTransaction.update(row, next);row = next
                rootTransaction.acknowledge(checkNotNull(rootTransaction.pending))
            }
            val closed = settlement ?: SafExportSettlement.joined(this, original, row, proof).also { settlement = it }
            if (!rootSettled) {
                rootTransaction.settle(row, closed);rootSettled = true
                rootTransaction.acknowledge(checkNotNull(rootTransaction.pending))
            }
            original.release();settled = true;status = SafExportStatus.Settled;snapshot()
        } catch (failure: Throwable) { status = SafExportStatus.Uncertain;throw failure }
        }
    }
    internal fun requireSettlement(value: SafExportSettlement, expected: SafExportRecord) {
        check(settlement === value && expected == row && stopping.get() && operation == null && providerClosure != null)
        check(foregroundSettled() && native?.pendingInvocation() == null)
        check(hostPump?.isJoined()!=false)
        check(retainedCopies.all { it.isStoppedAndJoined() })
    }
    private fun foregroundSettled() = foregroundFuture == null || foregroundNotAcquired ||
        (foregroundRelease?.let { it.isDone && !it.isCompletedExceptionally && !it.isCancelled } == true)
    fun snapshot() = SafExportRuntimeView(row, status, operation?.localJoined ?: true,
        providerClosure != null || noApprovalNativeReleased, rootSettled,
        foregroundSettled(),
        native?.pendingInvocation() != null || rootTransaction.pending != null, operation?.permit?.ticket?.id,
        copySupported = true, providerClosureKind = when {
            preEffectSettled -> SafProviderClosureKind.NoNativeOwner
            providerClosure != null && approvalAttempted -> SafProviderClosureKind.OriginalProviderJoined
            providerClosure != null || noApprovalNativeReleased -> SafProviderClosureKind.NoApprovalEntered
            else -> SafProviderClosureKind.Pending
        },hostPumpJoined=hostPump?.isJoined()!=false,hostPumpFailure=hostPump?.failure()?.javaClass?.simpleName,
        copyOwnersJoined=retainedCopies.all { it.isStoppedAndJoined() },published=published,reviewedAudience=reviewedAudience,
        policy=policyView?.let { if (stopping.get() || status != SafExportStatus.Active) it.copy(current=false) else it })

    private fun encodeCopy(session: Session, value: SafCopyResult, requested: SafLiveFolderOperation): List<JSONObject> = when (value) {
        is SafCopyResult.Opened -> {
            val operation = requested as SafLiveFolderOperation.OpenCopy
            val descriptor = value.descriptor
            check(descriptor.item == operation.handle && descriptor.size >= 0)
            listOf(JSONObject().put("kind", "copy_opened").put("descriptor", JSONObject()
                .put("token", descriptor.token).put("item", session.wire(descriptor.item))
                .put("version", descriptor.version).put("size", descriptor.size)))
        }
        is SafCopyResult.Bytes -> {
            val operation = requested as SafLiveFolderOperation.ReadCopy
            check(value.offset == operation.offset && value.data.size == operation.length && value.data.isNotEmpty())
            val frames = mutableListOf<JSONObject>();var at = 0
            while (at < value.data.size) {
                val end = minOf(at + 8192, value.data.size)
                frames += JSONObject().put("kind", "chunk").put("offset", value.offset + at)
                    .put("bytes", JSONArray((at until end).map { value.data[it].toInt() and 255 })).put("eof", false)
                at = end
            }
            frames
        }
        is SafCopyResult.Completed -> {
            val operation = requested as SafLiveFolderOperation.FinishCopy
            val completion = value.completion
            check(completion.token == operation.token && completion.eof && completion.size >= 0 &&
                completion.sha256.matches(Regex("[0-9a-f]{64}")))
            listOf(JSONObject().put("kind", "copy_complete").put("completion", JSONObject()
                .put("token", completion.token).put("version", completion.version).put("size", completion.size)
                .put("sha256", completion.sha256).put("eof", true)))
        }
        is SafCopyResult.Closed -> {
            check(value.token == (requested as SafLiveFolderOperation.CloseCopy).token)
            listOf(JSONObject().put("kind", "copy_closed").put("token", value.token))
        }
        is SafCopyResult.Failed -> listOf(failed(value.problem))
    }

    private fun encode(session: Session, value: SafLiveFolderResult, requested: SafLiveFolderOperation): List<JSONObject> {
        fun entry(v: SafLiveFolderEntry) = JSONObject().put("handle", session.wire(v.handle)).put("name", v.name)
            .put("directory", v.directory).put("size", v.size ?: JSONObject.NULL)
        return when (value) {
            is SafLiveFolderResult.Directory -> listOf(JSONObject().put("kind", "entries")
                .put("entries", JSONArray(value.entries.map(::entry))).put("next_cursor", JSONObject.NULL))
            is SafLiveFolderResult.Metadata -> listOf(JSONObject().put("kind", "stat").put("entry", entry(value.entry)))
            is SafLiveFolderResult.Failed -> listOf(failed(value.problem))
            is SafLiveFolderResult.Bytes -> {
                val read = requested as SafLiveFolderOperation.Read
                check(value.offset == read.offset && value.data.size <= read.length)
                if (value.failure != null && value.data.size >= read.length) return listOf(failed(value.failure))
                val frames = mutableListOf<JSONObject>();var at = 0
                while (at < value.data.size) {
                    val end = minOf(at + 8192, value.data.size)
                    frames += JSONObject().put("kind", "chunk").put("offset", value.offset + at)
                        .put("bytes", JSONArray((at until end).map { value.data[it].toInt() and 255 }))
                        .put("eof", end == value.data.size && value.eof && value.failure == null)
                    at = end
                }
                if (value.failure != null) frames += failed(value.failure)
                else if (value.data.isEmpty() && value.eof) frames += JSONObject().put("kind", "chunk")
                    .put("offset", value.offset).put("bytes", JSONArray()).put("eof", true)
                else check(value.eof || value.data.size == read.length)
                frames
            }
        }
    }
    private fun failed(problem: SafLiveFolderProblem): JSONObject {
        val code = when (problem) {
            SafLiveFolderProblem.Cancelled -> "cancelled"
            SafLiveFolderProblem.AuthorityLost -> "permission_lost"
            SafLiveFolderProblem.Changed -> "changed"
            SafLiveFolderProblem.UnsupportedRange, SafLiveFolderProblem.LimitExceeded -> "unsupported"
            else -> "io"
        }
        return JSONObject().put("kind", "failed").put("code", code)
    }
}

/** Opaque dual-closure proof. The backend verifies original object identity under its transaction;
 * no JNI call, coroutine dispatch, wait, or grant mutation occurs under folderGrantLock. */
internal class SafExportSettlement private constructor(private val runtime: SafExportRuntime,
    private val native: NativeLiveFolder, private val row: SafExportRecord, private val closure: FolderNativeClosure) {
    val reservationId get() = row.reservationId
    fun requireJoined(expected: SafExportRecord) {
        check(expected == row && expected.phase == SafExportPhase.Stopping)
        runtime.requireSettlement(this, expected);closure.requireOriginal(native, expected)
    }
    companion object {
        internal fun joined(runtime: SafExportRuntime, native: NativeLiveFolder, row: SafExportRecord,
            closure: FolderNativeClosure) = SafExportSettlement(runtime, native, row, closure)
    }
}
