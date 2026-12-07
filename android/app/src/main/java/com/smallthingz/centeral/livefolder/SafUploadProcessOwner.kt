package com.smallthingz.centeral.livefolder

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.transfer.TransferDataSyncLease
import com.smallthingz.centeral.transfer.TransferForegroundSession
import java.security.MessageDigest
import java.util.UUID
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

/** Test port retains the same real facade/source-owner objects before any effect. */
internal interface SafUploadProcessEnvironment {
    val context: Context
    fun accountCurrent(owner: SafExportOwner): Boolean
    fun open(owner: SafExportOwner, target: FolderRequesterTarget, deadlineNanos: Long,
        retain: (SafUploadOriginalRequester) -> Unit): SafUploadOriginalRequester
    fun stage(journal: SafUploadStageJournal, limit: Long) = SafUploadSourceStage(journal, limit)
    fun capture(uri: Uri, request: SafUploadPickerRequest, stage: SafUploadSourceStage, limit: Long, deadlineNanos: Long,
        current: () -> Boolean, retain: (SafUploadSourceCapture) -> Unit): SafUploadSourceCapture
}

/** Process lifetime, one original native session per entry. A canceled UI future never cancels
 * an admitted native/source job. Stop, source join, host receipt and session retirement differ. */
internal class SafUploadProcessOwner internal constructor(private val environment: SafUploadProcessEnvironment) {
    private val monitor = Any()
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val entries = linkedMapOf<String, Entry>()
    private val listeners = CopyOnWriteArraySet<(SafUploadProcessSnapshot) -> Unit>()
    private val inventoryJobs = mutableListOf<Job>()
    private val barrierJobs = mutableListOf<Job>()
    private var cold = SafUploadColdInventory(SafUploadInventoryStatus.Pending, emptyList(), 0)
    private var foreground: TransferForegroundSession? = null
    private var admissionClosed = false
    private var accountBarrier = false
    private var serviceCleanup = false
    private var revision = 0L
    private var transitionReceipt: SafUploadProcessClosure? = null
    private class Flight(val future: CompletableFuture<SafUploadProcessClosure>) {
        lateinit var job: Job
        var closure: SafUploadProcessClosure? = null
    }
    private var flight: Flight? = null
    private class Entry(val owner: SafExportOwner, val target: FolderRequesterTarget,
        val foreground: TransferForegroundSession, val observedCurrent: (SafExportOwner) -> Boolean,
        val journal: SafUploadProcessJournal) {
        val stop = AtomicBoolean(false)
        val forced = AtomicBoolean(false)
        val signalled = AtomicBoolean(false)
        val forceSignalled = AtomicBoolean(false)
        var revision = 0L
        var phase = SafUploadProcessPhase.Opening
        val jobs = mutableListOf<Job>()
        var active: Job? = null
        var cleanupJob: Job? = null
        var cleanupResult: CompletableFuture<SafUploadProcessView>? = null
        var native: SafUploadOriginalRequester? = null
        var context: FolderUploadContext? = null
        var capability: SafUploadCapabilities? = null
        var page: SafUploadDirectoryPage? = null
        val directories = mutableSetOf("root")
        val cursors = mutableMapOf<String, MutableSet<String>>()
        var request: SafUploadPickerRequest? = null
        var pickerClaimed = false
        var resultSubmitted = false
        var source: SafUploadSourceCapture? = null
        var sourceEntered = false
        var sourceJoined = false
        var sourceDisposed = false
        var captured: SafUploadCapturedSource? = null
        var intent: SafUploadIntent? = null
        var operation: Long? = null
        var receipt: SafUploadReceipt? = null
        var uncertain: Long? = null
        var notAdmitted = false
        var localBeginNotEntered = false
        var forgotten = false
        var pending: JSONObject? = null
        var pendingId: Long? = null
        var closure: FolderRequesterClosure? = null
        var lease: CompletableFuture<TransferDataSyncLease>? = null
        var release: CompletableFuture<Unit>? = null
        var foregroundReleased = false
        var journalSettled = false
        var admitted = false
        var failure: Throwable? = null
    }
    init {
        val job = scope.launch(start = CoroutineStart.LAZY) {
            val result = SafUploadProcessJournal.inventory(environment.context)
            synchronized(monitor) { cold = result }
        }
        inventoryJobs += job; job.invokeOnCompletion { publish() }; job.start()
    }

    fun foregroundStarted(session: TransferForegroundSession) {
        var previous: TransferForegroundSession? = null
        var retry = false
        synchronized(monitor) {
            check(session.isActive() && (foreground == null || foreground === session || foreground?.isActive() == false))
            previous = foreground?.takeIf { it !== session }; foreground = session
            retry = serviceCleanup && !accountBarrier
            if (!accountBarrier && !serviceCleanup && barrierJobs.all(Job::isCompleted) && entries.values.all { settled(it) && it.jobs.all(Job::isCompleted) }) admissionClosed = false
        }
        previous?.let(::foregroundLost)
        if (retry) startBarrier(SERVICE_CLEANUP_MILLIS, false)
        publish()
    }
    fun foregroundLost(session: TransferForegroundSession) {
        val needed = synchronized(monitor) {
            val original = foreground === session
            if (original) foreground = null
            val debt = entries.values.any { it.foreground === session && (!settled(it) || it.jobs.any { job -> !job.isCompleted }) }
            if (original || debt) { serviceCleanup = true; admissionClosed = true }
            original || debt
        }
        if (needed) startBarrier(SERVICE_CLEANUP_MILLIS, false)
        publish()
    }
    fun invalidate(owner: SafExportOwner) {
        val originals = synchronized(monitor) { entries.values.filter { it.owner == owner }.onEach { it.stop.set(true); it.forced.set(true) } }
        originals.forEach { reconcile(it.owner.nonce, it.owner, SERVICE_CLEANUP_MILLIS) }; publish()
    }
    fun closeAdmission() {
        val originals = synchronized(monitor) { accountBarrier = true; admissionClosed = true
            entries.values.toList().onEach { it.stop.set(true); it.forced.set(true) } }
        originals.forEach(::signalStop); publish()
    }

    fun openOriginal(owner: SafExportOwner, target: FolderRequesterTarget,
        observedOwnerCurrent: (SafExportOwner) -> Boolean, timeoutMillis: Long): CompletableFuture<SafUploadProcessView> {
        check(environment.accountCurrent(owner) && observedOwnerCurrent(owner))
        deadline(timeoutMillis)
        val start = synchronized(monitor) {
            check(owner.app == SHARED_FOLDERS_APP && !admissionClosed && !cold.admissionBlocked && !entries.containsKey(owner.nonce))
            check(entries.values.all { settled(it) && it.jobs.all(Job::isCompleted) }) { "Finish the original upload before opening another" }
            val session = checkNotNull(foreground?.takeIf { it.isActive() })
            val entry = Entry(owner, target, session, observedOwnerCurrent, SafUploadProcessJournal(environment.context, owner, target))
            entries[owner.nonce] = entry
            // Shutdown cannot observe an Entry without its retained initial Job. Publication
            // and execution stay outside this monitor, including arbitrary observer callbacks.
            prepareCommand(entry, SafUploadProcessPhase.Opening, timeoutMillis) { deadline ->
            entry.journal.initialize(); requireLocal(entry)
            val lease = entry.foreground.acquireDataSync(); synchronized(monitor) { entry.lease = lease }
            lease.get(remaining(deadline), TimeUnit.MILLISECONDS); requireLocal(entry)
            val native = environment.open(owner, target, deadline) { original ->
                synchronized(monitor) { check(entry.native == null); entry.native = original }
                if (entry.stop.get()) original.stopAdmission()
                if (entry.forced.get()) original.independentClose()
            }
            check(synchronized(monitor) { entry.native === native })
            val context = native.context(); check(context.owner == owner && context.target == target && copyId(context.session))
            synchronized(monitor) { entry.context = context }
            entry.journal.record("session_open") { it.put("session", context.session).put("upload_profile",context.profile.json()).put("upload_limits",context.profile.limits()) }
            requireAdmission(entry)
            val reply = invoke(entry, JSONObject().put("kind", "capabilities"), deadline)
            val capability = SafUploadCapabilities.parse(checkNotNull(reply.reply),context.profile)
            synchronized(monitor) { entry.capability = capability; entry.phase = SafUploadProcessPhase.Browsing }
            }
        }
        return start()
    }
    fun list(operationId: String, expectedContext: FolderUploadContext, parent: String, cursor: String?,
        expectedRevision: Long, timeoutMillis: Long): CompletableFuture<SafUploadProcessView> {
        val entry = ownedContext(operationId, expectedContext)
        return command(entry, SafUploadProcessPhase.Browsing, timeoutMillis, admit = {
            check(entry.revision == expectedRevision && entry.request == null && entry.capability != null && parent in entry.directories)
            check(cursor == null || cursor in (entry.cursors[parent] ?: emptySet()))
        }) { deadline ->
            requireAdmission(entry)
            val response = invoke(entry, JSONObject().put("kind", "list").put("parent", parent).put("cursor", cursor ?: JSONObject.NULL), deadline)
            val page = SafUploadDirectoryPage.parse(parent, response.requestId, checkNotNull(response.reply), cursor)
            requireAdmission(entry)
            synchronized(monitor) {
                entry.page = page; entry.directories += page.entries.filter { it.directory }.map { it.handle }
                page.nextCursor?.let { entry.cursors.getOrPut(parent) { mutableSetOf() }.add(it) }
                entry.phase = SafUploadProcessPhase.Browsing
            }
        }
    }
    fun prepareSource(operationId: String, expectedContext: FolderUploadContext, parent: String, newName: String,
        expectedRevision: Long, timeoutMillis: Long): CompletableFuture<SafUploadProcessView> {
        val entry = ownedContext(operationId, expectedContext)
        return command(entry, SafUploadProcessPhase.AwaitingSource, timeoutMillis, admit = {
            check(entry.revision == expectedRevision && entry.request == null && entry.capability != null && entry.page?.parent == parent && parent in entry.directories)
            require(uploadNameValid(newName))
        }) { _ ->
            requireAdmission(entry)
            val request = SafUploadPickerRequest(SafUploadSourceClaim(entry.owner, entry.target, expectedContext.session,
                UUID.randomUUID().toString().replace("-", "")), parent, newName)
            entry.journal.record("source_prepared") { it.put("picker", request.json()) }
            synchronized(monitor) { entry.request = request; entry.phase = SafUploadProcessPhase.AwaitingSource }
        }
    }
    fun claimPicker(operationId: String, original: SafUploadPickerRequest, timeoutMillis: Long): CompletableFuture<SafUploadProcessView> {
        val entry = owned(operationId, original.claim.owner)
        return command(entry, SafUploadProcessPhase.AwaitingSource, timeoutMillis, admit = {
            check(entry.request === original && !entry.pickerClaimed && !entry.resultSubmitted && entry.phase == SafUploadProcessPhase.AwaitingSource)
        }) { _ ->
            requireAdmission(entry)
            synchronized(monitor) { entry.pickerClaimed = true }
            entry.journal.record("picker_pending") { it.put("picker_claimed", true) }
        }
    }
    fun submitSource(operationId: String, original: SafUploadPickerRequest, resultCode: Int, result: Intent?,
        timeoutMillis: Long): CompletableFuture<SafUploadProcessView> {
        val entry = owned(operationId, original.claim.owner); val delivered = result?.let(::Intent)
        return command(entry, SafUploadProcessPhase.Capturing, timeoutMillis, admit = {
            check(entry.request === original && entry.pickerClaimed && !entry.resultSubmitted && entry.phase == SafUploadProcessPhase.AwaitingSource)
            entry.resultSubmitted = true
        }) { deadline ->
            requireAdmission(entry)
            entry.journal.record("source_result") { it.put("result_submitted", true).put("result_ok", resultCode == Activity.RESULT_OK) }
            if (resultCode != Activity.RESULT_OK) { entry.stop.set(true); cleanup(entry, deadline); return@command }
            val intent = checkNotNull(delivered); val uri = checkNotNull(intent.data)
            require(uri.scheme == "content" && !uri.authority.isNullOrBlank() && '@' !in uri.authority!! && uri.fragment == null)
            require(intent.flags and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0 && (intent.clipData?.itemCount ?: 0) <= 1)
            intent.clipData?.let { require(it.getItemAt(0).uri == uri) }
            entry.journal.record("source_open_pending") { it.put("source_uri", uri.toString()).put("source_read_grant", true) }
            requireAdmission(entry)
            val limit=checkNotNull(entry.capability).maxFileBytes
            val stage=environment.stage(entry.journal.stageJournal(original.claim),limit)
            val source = environment.capture(uri, original, stage, limit, deadline,
                { admissionCurrent(entry) }) { held -> synchronized(monitor) { check(!entry.sourceEntered); entry.source = held; entry.sourceEntered = true }
                    if (entry.stop.get()) held.cancel() }
            check(synchronized(monitor) { entry.source === source })
            if (!source.awaitJoined(minOf(60_000, remaining(deadline)))) { source.cancel(); error("Original source worker remains retained") }
            synchronized(monitor) { entry.sourceJoined = true }
            val capture = source.result(); check(capture.claim === original.claim); requireAdmission(entry)
            entry.journal.record("source_captured") { it.put("captured_size", capture.size).put("captured_sha256", capture.sha256).put("source_joined", true) }
            synchronized(monitor) { entry.captured = capture; entry.phase = SafUploadProcessPhase.AwaitingConfirmation }
        }
    }
    fun confirmUpload(operationId: String, original: SafUploadPickerRequest, expectedRevision: Long,
        timeoutMillis: Long): CompletableFuture<SafUploadProcessView> {
        val entry = owned(operationId, original.claim.owner)
        val originalDeadline=deadline(timeoutMillis)
        val sending=command(entry, SafUploadProcessPhase.Uploading, timeoutMillis, admit = {
            check(entry.request === original && entry.revision == expectedRevision && entry.phase == SafUploadProcessPhase.AwaitingConfirmation && entry.operation == null && entry.captured != null && entry.sourceJoined)
        }) { deadline ->
            requireAdmission(entry)
            val captured = checkNotNull(entry.captured); val capability = checkNotNull(entry.capability)
            check(captured.claim === original.claim && captured.size <= capability.maxFileBytes)
            val intent = SafUploadIntent(original.parent, original.newName, captured.size, captured.sha256)
            val native = checkNotNull(entry.native); val cursor = native.inspect(deadline)
            val operation = checkNotNull(cursor.nextRequestId); check(cursor.uncertainOperation == null)
            entry.journal.record("begin_intent") { it.put("remote_operation", operation).put("intent", intent.json()) }
            synchronized(monitor) { entry.operation = operation; entry.intent = intent }
            invoke(entry, JSONObject().put("kind", "begin").put("intent", intent.json()), deadline, expectedId = operation)
            check(entry.receipt?.let { it.phase == SafUploadRemotePhase.Receiving && it.bytes == 0L } == true)
            var offset = 0L
            while (offset < captured.size) {
                requireAdmission(entry)
                val count = minOf(capability.maxChunkBytes.toLong(), captured.size - offset).toInt()
                val bytes = captured.chunk(offset, count)
                invoke(entry, JSONObject().put("kind", "chunk").put("operation", operation).put("offset", offset)
                    .put("length",bytes.size).put("sha256",MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it.toInt() and 255) }), deadline, payload=bytes)
                offset += count
                check(entry.receipt?.let { it.phase == SafUploadRemotePhase.Receiving && it.bytes == offset } == true)
                publish(entry)
            }
            requireAdmission(entry)
            invoke(entry, JSONObject().put("kind", "commit").put("operation", operation), deadline)
            check(entry.receipt?.phase == SafUploadRemotePhase.Committed)
            synchronized(monitor) { entry.phase=SafUploadProcessPhase.Stopping;entry.admitted=false }
        }
        return sending.thenCompose { observed ->
            val cleanupMillis=(originalDeadline-System.nanoTime())/1_000_000
            if(observed.receipt?.phase!=SafUploadRemotePhase.Committed || observed.phase!=SafUploadProcessPhase.Stopping)
                CompletableFuture.completedFuture(observed)
            else if(cleanupMillis>0)
                reconcile(operationId,original.claim.owner,cleanupMillis)
            else {
                val outcome=synchronized(monitor) {
                    if(entry.cleanupJob?.isCompleted==false) checkNotNull(entry.cleanupResult)
                    else {
                        if(entry.phase==SafUploadProcessPhase.Stopping && entry.jobs.all(Job::isCompleted)) {
                            entry.phase=SafUploadProcessPhase.CleanupRequired
                            entry.failure=java.util.concurrent.TimeoutException("Original upload deadline ended before cleanup")
                            entry.admitted=false;entry.stop.set(true)
                        }
                        CompletableFuture.completedFuture(view(entry))
                    }
                }
                publish(entry)
                outcome
            }
        }
    }

    fun cancel(operationId: String, expectedOwner: SafExportOwner, timeoutMillis: Long): CompletableFuture<SafUploadProcessView> =
        reconcile(operationId, expectedOwner, timeoutMillis)
    fun reconcile(operationId: String, expectedOwner: SafExportOwner, timeoutMillis: Long): CompletableFuture<SafUploadProcessView> {
        val entry = owned(operationId, expectedOwner); entry.stop.set(true); signalStop(entry)
        var previous = emptyList<Job>()
        return command(entry, SafUploadProcessPhase.Stopping, timeoutMillis, cleanup = true, admit = { previous = entry.jobs.toList() }) { deadline ->
            for (job in previous) withTimeout(remaining(deadline)) { job.join() }
            cleanup(entry, deadline)
        }
    }
    private fun signalStop(entry: Entry) {
        val first = entry.signalled.compareAndSet(false, true)
        val force = entry.forced.get() && entry.forceSignalled.compareAndSet(false, true)
        if (!first && !force) return
        val job = scope.launch(start = CoroutineStart.LAZY) {
            try {
                if (first) synchronized(monitor) { entry.source }?.cancel()
                synchronized(monitor) { entry.native }?.let { native ->
                    if (first) native.stopAdmission()
                    if (force) native.independentClose()
                }
            } catch (failure: Throwable) { synchronized(monitor) { entry.failure = failure } }
        }
        synchronized(monitor) { entry.jobs += job; entry.admitted = false }
        job.invokeOnCompletion { publish(entry) }; job.start()
    }
    private fun invoke(entry: Entry, command: JSONObject, deadline: Long, cleanup: Boolean = false, expectedId: Long? = null, payload: ByteArray? = null): FolderUploadReply {
        val native = checkNotNull(entry.native)
        val retained = JSONObject(command.toString())
        val id: Long
        try {
            if (!cleanup) requireAdmission(entry)
            val cursor = native.inspect(deadline); id = checkNotNull(cursor.nextRequestId)
            if (expectedId != null) check(id == expectedId)
            val recorded = JSONObject(command.toString())
            if (recorded.has("bytes")) { recorded.put("length", recorded.getJSONArray("bytes").length()); recorded.remove("bytes") }
            entry.journal.record("command_pending") { it.put("pending", JSONObject().put("request_id", id).put("command", recorded)) }
            synchronized(monitor) { entry.pending = retained; entry.pendingId = id }
        } catch (failure: Throwable) {
            // This exclusive command has not entered facade.request. A failed journal write
            // remains poisoned; it cannot be replaced by an optimistic cleanup marker.
            if (command.text("kind") == "begin" && expectedId != null && entry.journal.healthy() && entry.receipt == null) {
                try {
                    synchronized(monitor) { entry.pending = retained; entry.pendingId = expectedId }
                    accept(entry, retained, expectedId, FolderUploadReply(expectedId, null,
                        "Local admission ended before dispatch", FolderUploadCursor(expectedId, null), sdkEntered = false))
                } catch (evidence: Throwable) { failure.addSuppressed(evidence) }
            }
            throw failure
        }
        val response = if(payload!=null) {
            check(!cleanup && command.text("kind")=="chunk" && command.integer("length")==payload.size.toLong())
            native.chunk(command.integer("operation"),command.integer("offset"),payload,deadline)
        } else native.request(command, null, deadline, cleanup)
        accept(entry, retained, id, response)
        if (response.failure != null || response.reply?.opt("kind") == "failed") error("Original upload request was refused")
        return response
    }
    private fun accept(entry: Entry, command: JSONObject, id: Long, response: FolderUploadReply) {
        check(response.requestId == id)
        val value = response.reply
        if (!response.sdkEntered) {
            check(value == null && response.failure != null)
            check(response.cursor.nextRequestId == id && response.cursor.uncertainOperation == null)
            val begin = command.text("kind") == "begin"
            if (begin) check(entry.operation == id && entry.receipt == null && entry.pendingId == id &&
                SafUploadIntent.parse(command.getJSONObject("intent")) == entry.intent)
            entry.journal.record("local_command_not_entered") { j ->
                j.put("pending", JSONObject.NULL).put("uncertain_operation", JSONObject.NULL)
                if (begin) j.put("local_begin_not_entered", JSONObject().put("request_id", id)
                    .put("next_request_id", id).put("intent", checkNotNull(entry.intent).json()))
            }
            synchronized(monitor) {
                if (begin) entry.localBeginNotEntered = true
                entry.uncertain = null; entry.pending = null; entry.pendingId = null
            }
            return
        }
        var receipt = entry.receipt; var notAdmitted = entry.notAdmitted; var forgotten = entry.forgotten
        if (value != null) when (value.text("kind")) {
            "state" -> {
                value.exact("kind", "receipt")
                val observed = SafUploadReceipt.parse(value.getJSONObject("receipt"))
                check(observed.operation == entry.operation && observed.intent == entry.intent)
                receipt?.let { prior -> check(observed.bytes >= prior.bytes && (!prior.terminal || prior == observed)) }
                receipt = observed
            }
            "not_admitted" -> {
                value.exact("kind", "operation", "code")
                check(command.text("kind") in setOf("begin", "get") && value.integer("operation") == entry.operation)
                check(receipt == null); notAdmitted = true
            }
            "forgotten" -> {
                value.exact("kind", "operation")
                check(command.text("kind") == "forget" && value.integer("operation") == entry.operation && receipt?.terminal == true)
                forgotten = true
            }
            "capabilities", "directory", "failed" -> Unit
            else -> error("Unexpected upload reply")
        }
        entry.journal.record("command_complete") { j ->
            j.put("pending", JSONObject.NULL).put("uncertain_operation", response.cursor.uncertainOperation ?: JSONObject.NULL)
                .put("receipt", receipt?.json() ?: JSONObject.NULL).put("remote_not_admitted", notAdmitted).put("receipt_forgotten", forgotten)
        }
        synchronized(monitor) { entry.receipt = receipt; entry.notAdmitted = notAdmitted; entry.forgotten = forgotten
            entry.uncertain = response.cursor.uncertainOperation; entry.pending = null; entry.pendingId = null }
    }
    private fun cleanup(entry: Entry, deadline: Long) {
        var first: Throwable? = null
        fun attempt(action: () -> Unit) {
            try { action() } catch (caught: Throwable) {
                val prior = first
                if (prior == null) first = caught else if (prior !== caught) prior.addSuppressed(caught)
            }
        }
        val source = synchronized(monitor) { entry.source }
        if (source != null) attempt {
            if (entry.stop.get()) source.cancel()
            check(source.awaitJoined(minOf(60_000, remaining(deadline)))) { "Original source cleanup remains retained" }
            synchronized(monitor) { entry.sourceJoined = true }
        }
        val native = synchronized(monitor) { entry.native }
        if (native != null) {
            attempt {
                val recovered = native.reconcile(deadline)
                val pending = entry.pending
                if (pending != null) { checkNotNull(recovered); accept(entry, pending, checkNotNull(entry.pendingId), recovered) }
                if (!entry.forced.get() && !remoteClear(entry)) {
                    val operation = checkNotNull(entry.operation)
                    if (entry.receipt?.terminal != true) invoke(entry, JSONObject().put("kind", "get").put("operation", operation), deadline, cleanup = true)
                    if (!remoteClear(entry) && entry.receipt?.phase == SafUploadRemotePhase.Receiving) invoke(entry,
                        JSONObject().put("kind", "cancel").put("operation", operation), deadline, cleanup = true)
                    val receipt = entry.receipt
                    if (!entry.forgotten && receipt?.terminal == true) invoke(entry, JSONObject().put("kind", "forget").put("receipt", receipt.json()), deadline, cleanup = true)
                }
            }
            // Preserve a usable original session for an explicit reconciliation after a failed
            // Get/Cancel/Forget. Forced service/account closure may leave remote receipt debt.
            if (remoteClear(entry) || entry.forced.get()) attempt {
                val closure = native.closeAndSettle(deadline); synchronized(monitor) { entry.closure = closure }
            }
        } else synchronized(monitor) { entry.closure = FolderRequesterClosure(true, false, false, false, true, true) }
        if(source!=null && entry.closure?.let(::nativeSettled)==true) attempt {
            check(source.disposeAfterJoined()) { "Original source stage disposal remains retained" }
            synchronized(monitor) { entry.sourceDisposed=true }
        }
        if ((!entry.sourceEntered || entry.sourceJoined && entry.sourceDisposed) && entry.closure?.let(::nativeSettled) == true) attempt {
            val acquisition = entry.lease
            if (acquisition != null) {
                val acquired = try { acquisition.get(remaining(deadline), TimeUnit.MILLISECONDS) } catch (_: ExecutionException) { null }
                if (acquired != null) {
                    val release = synchronized(monitor) { entry.release ?: acquired.release().also { entry.release = it } }
                    release.get(remaining(deadline), TimeUnit.MILLISECONDS)
                }
            }
            synchronized(monitor) { entry.foregroundReleased = true }
        }
        if (remoteClear(entry) && entry.foregroundReleased && (!entry.sourceEntered || entry.sourceJoined && entry.sourceDisposed)) attempt {
            entry.journal.finish(checkNotNull(entry.closure), native?.journalEntered() == true, !entry.sourceEntered, entry.sourceEntered && entry.sourceJoined, true, true, !entry.sourceEntered || entry.sourceDisposed)
            val recorded = entry.journal.settled()
            synchronized(monitor) { entry.journalSettled = recorded }
        }
        synchronized(monitor) {
            first?.let { entry.failure = it }
            if (entry.sourceJoined && entry.sourceDisposed && (entry.stop.get() || entry.operation != null)) {
                entry.captured = null; entry.source = null
            }
            if (settled(entry)) {
                entry.captured = null
                entry.phase = if (entry.receipt?.phase == SafUploadRemotePhase.Committed) SafUploadProcessPhase.Added else SafUploadProcessPhase.Ended
            } else entry.phase = SafUploadProcessPhase.CleanupRequired
        }
    }

    fun settleAll(timeoutMillis: Long): CompletableFuture<SafUploadProcessClosure> = startBarrier(timeoutMillis, true)
    private fun startBarrier(timeoutMillis: Long, account: Boolean): CompletableFuture<SafUploadProcessClosure> {
        val deadline = deadline(timeoutMillis); val selected: Flight; val originals: List<Entry>
        var result: SafUploadProcessClosure? = null; var failure: Throwable? = null
        synchronized(monitor) {
            admissionClosed = true; if (account) accountBarrier = true
            flight?.takeIf { !it.job.isCompleted || !it.future.isDone }?.let { return it.future }
            selected = Flight(CompletableFuture()); originals = entries.values.toList().onEach { it.stop.set(true); it.forced.set(true) }
            selected.job = scope.launch(start = CoroutineStart.LAZY) {
                try {
                    for (job in inventoryJobs) withTimeout(remaining(deadline)) { job.join() }
                    val futures = originals.map { reconcile(it.owner.nonce, it.owner, remaining(deadline)) }
                    CompletableFuture.allOf(*futures.toTypedArray()).get(remaining(deadline), TimeUnit.MILLISECONDS)
                    val snapshot = snapshot(); result = SafUploadProcessClosure(snapshot, !snapshot.coldInventory.admissionBlocked && snapshot.operations.all { it.canDismiss })
                } catch (caught: Throwable) { failure = caught }
            }
            flight = selected; barrierJobs += selected.job
        }
        selected.job.invokeOnCompletion {
            synchronized(monitor) {
                selected.closure = result
                if (flight === selected) {
                    if (accountBarrier) transitionReceipt = result
                    else if (result?.settled == true) { serviceCleanup = false; admissionClosed = foreground?.isActive() != true }
                }
            }
            publish(); failure?.let { selected.future.completeExceptionally(it) } ?: selected.future.complete(checkNotNull(result))
        }
        originals.forEach(::signalStop); publish(); selected.job.start(); return selected.future
    }
    fun transitionCompleted(expected: SafUploadProcessClosure) {
        synchronized(monitor) {
            check(accountBarrier && admissionClosed && transitionReceipt === expected && expected.settled && !cold.admissionBlocked)
            check(barrierJobs.all(Job::isCompleted) && inventoryJobs.all(Job::isCompleted) && entries.values.all { settled(it) && it.jobs.all(Job::isCompleted) })
            entries.clear(); transitionReceipt = null; accountBarrier = false; serviceCleanup = false; admissionClosed = false
        }
        publish()
    }
    fun dismiss(operationId: String, expectedOwner: SafExportOwner, expectedRevision: Long): Boolean {
        synchronized(monitor) { val entry = checkNotNull(entries[operationId])
            check(entry.owner == expectedOwner && entry.revision == expectedRevision && settled(entry) && entry.jobs.all(Job::isCompleted)); entries.remove(operationId) }
        publish(); return true
    }
    fun snapshot(): SafUploadProcessSnapshot = synchronized(monitor) { snapshotLocked() }
    fun subscribe(listener: (SafUploadProcessSnapshot) -> Unit): AutoCloseable {
        val active = AtomicBoolean(true); val wrapped: (SafUploadProcessSnapshot) -> Unit = { if (active.get()) listener(it) }
        listeners += wrapped; runCatching { wrapped(snapshot()) }
        return AutoCloseable { active.set(false); listeners -= wrapped }
    }
    private fun requireLocal(entry: Entry) { check(!entry.stop.get() && entry.foreground.isActive() && environment.accountCurrent(entry.owner) && entry.observedCurrent(entry.owner)) }
    private fun requireAdmission(entry: Entry) {
        try { requireLocal(entry); check(checkNotNull(entry.native).originalAdmissionOpen()); synchronized(monitor) { entry.admitted = true } }
        catch (failure: Throwable) { synchronized(monitor) { entry.admitted = false }; throw failure }
    }
    private fun admissionCurrent(entry: Entry) = runCatching { requireAdmission(entry); true }.getOrDefault(false)
    private fun owned(id: String, owner: SafExportOwner): Entry = synchronized(monitor) { checkNotNull(entries[id]).also { check(it.owner == owner && id == owner.nonce) } }
    private fun ownedContext(id: String, context: FolderUploadContext): Entry = owned(id, context.owner).also { synchronized(monitor) { check(it.context == context) } }
    private fun command(entry: Entry, phase: SafUploadProcessPhase, timeoutMillis: Long, cleanup: Boolean = false,
        admit: () -> Unit = {}, action: suspend (Long) -> Unit): CompletableFuture<SafUploadProcessView> {
        return prepareCommand(entry, phase, timeoutMillis, cleanup, admit, action)()
    }
    private fun prepareCommand(entry: Entry, phase: SafUploadProcessPhase, timeoutMillis: Long, cleanup: Boolean = false,
        admit: () -> Unit = {}, action: suspend (Long) -> Unit): () -> CompletableFuture<SafUploadProcessView> {
        val until = deadline(timeoutMillis); val future = CompletableFuture<SafUploadProcessView>(); lateinit var job: Job
        synchronized(monitor) {
            check(entries[entry.owner.nonce] === entry)
            if (cleanup && entry.cleanupJob?.isCompleted == false) {
                val original = checkNotNull(entry.cleanupResult)
                return { original }
            }
            if (!cleanup) check(!entry.stop.get() && !admissionClosed && entry.active?.isCompleted != false)
            admit(); entry.phase = phase
            job = scope.launch(start = CoroutineStart.LAZY) {
                try { action(until) }
                catch (caught: Throwable) {
                    synchronized(monitor) { entry.failure = caught; entry.admitted = false; entry.phase = SafUploadProcessPhase.CleanupRequired; entry.stop.set(true) }
                    signalStop(entry)
                }
            }
            entry.jobs += job; entry.active = job
            if (cleanup) { entry.cleanupJob = job; entry.cleanupResult = future }
        }
        job.invokeOnCompletion { publish(entry); future.complete(synchronized(monitor) { view(entry) }) }
        return { publish(entry); job.start(); future }
    }
    private fun remoteClear(entry: Entry) = entry.operation == null || entry.localBeginNotEntered || entry.notAdmitted || entry.receipt?.terminal == true && entry.forgotten
    private fun nativeSettled(closure: FolderRequesterClosure) = closure.nativeTaskJoined && closure.journalSettled &&
        (closure.nativeOwnerAbsent || closure.localSessionClosed && closure.durableOperationRetired)
    private fun settled(entry: Entry) = entry.journalSettled && remoteClear(entry) && entry.foregroundReleased &&
        (!entry.sourceEntered || entry.sourceJoined && entry.sourceDisposed) && entry.closure?.let { it.nativeTaskJoined && it.journalSettled && (it.nativeOwnerAbsent || it.localSessionClosed && it.durableOperationRetired) } == true
    private fun view(entry: Entry): SafUploadProcessView {
        val done = entry.jobs.all(Job::isCompleted); val terminal = done && settled(entry)
        val ready = done && !entry.stop.get() && entry.admitted && entry.foreground.isActive() && entry.closure == null
        return SafUploadProcessView(entry.revision, entry.owner.nonce, entry.owner, entry.target, entry.context,
            if (entry.phase == SafUploadProcessPhase.Added && !terminal) SafUploadProcessPhase.Stopping else entry.phase,
            ready, entry.capability, entry.page, entry.request, entry.pickerClaimed, entry.resultSubmitted,
            entry.intent?.size ?: entry.captured?.size, entry.intent?.sha256 ?: entry.captured?.sha256,
            entry.sourceJoined, !entry.sourceEntered, entry.intent, entry.operation, entry.receipt, entry.uncertain,
            entry.notAdmitted, entry.forgotten, entry.closure, entry.foregroundReleased, entry.journalSettled, done,
            entry.stop.get(), entry.failure?.javaClass?.simpleName,
            ready && entry.request == null && entry.page != null && entry.capability != null,
            ready && entry.phase == SafUploadProcessPhase.AwaitingConfirmation && entry.sourceJoined && entry.captured != null && entry.operation == null,
            done && !terminal, terminal, entry.localBeginNotEntered, !entry.sourceEntered || entry.sourceDisposed)
    }
    private fun snapshotLocked() = SafUploadProcessSnapshot(revision, entries.values.map(::view),
        !admissionClosed && !cold.admissionBlocked && foreground?.isActive() == true, cold)
    private fun publish(entry: Entry? = null) {
        val snapshot = synchronized(monitor) { revision++; entry?.let { it.revision++ }; snapshotLocked() }
        listeners.forEach { runCatching { it(snapshot) } }
    }
    companion object {
        private const val SERVICE_CLEANUP_MILLIS = 30_000L
        private var process: SafUploadProcessOwner? = null
        private var path: String? = null
        @Synchronized fun get(application: CenteralApplication): SafUploadProcessOwner {
            process?.let { check(path == application.filesDir.absolutePath); return it }
            val environment = object : SafUploadProcessEnvironment {
                override val context: Context = application
                override fun accountCurrent(owner: SafExportOwner): Boolean {
                    val s = ProcessAccountOperations.get(application).snapshot()
                    return s.operation == null && s.dashboard.operation == null && s.accountGeneration == owner.accountGeneration && s.identity?.let { it.authenticated && it.publicId == owner.account } == true
                }
                override fun open(owner: SafExportOwner, target: FolderRequesterTarget, deadlineNanos: Long, retain: (SafUploadOriginalRequester) -> Unit) =
                    NativeFolderUploadRequester.open(application, owner, target, deadlineNanos, retain)
                override fun capture(uri: Uri, request: SafUploadPickerRequest, stage: SafUploadSourceStage, limit: Long, deadlineNanos: Long,
                    current: () -> Boolean, retain: (SafUploadSourceCapture) -> Unit) =
                    SafUploadSourceCapture.start(application.contentResolver, uri, request.claim, stage, limit, deadlineNanos, current, retain)
            }
            return SafUploadProcessOwner(environment).also { process = it; path = application.filesDir.absolutePath }
        }
        private fun deadline(millis: Long): Long { require(millis in 1..300_000); return Math.addExact(System.nanoTime(), TimeUnit.MILLISECONDS.toNanos(millis)) }
        private fun remaining(until: Long): Long { val n = until - System.nanoTime(); check(n > 0); return maxOf(1, TimeUnit.NANOSECONDS.toMillis(n)) }
    }
}
