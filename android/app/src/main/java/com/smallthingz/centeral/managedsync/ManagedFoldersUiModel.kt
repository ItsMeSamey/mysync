package com.smallthingz.centeral.managedsync

import android.content.Intent
import android.net.Uri
import android.os.SystemClock
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.RustBridge
import org.json.JSONObject
import com.smallthingz.centeralsync.ManagedPreservedCopies
import java.util.UUID
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Job
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext

internal data class ManagedFoldersOwner(val account: String, val accountGeneration: Long, val providerGeneration: String)
internal enum class ManagedFolderAction { Sync, Pause, Resume, Recover, Remove }
internal data class ManagedApprovalSelection(val token: String, val binding: ManagedNativeBinding,
    val request: ManagedSyncRequestRecord, val localName: String, val mode: ManagedSyncMode)
internal data class ManagedFoldersUiState(
    val owner: ManagedFoldersOwner? = null,
    val binding: ManagedNativeBinding? = null,
    val requests: List<ManagedSyncRequestRecord> = emptyList(),
    val folders: List<ManagedAttachment> = emptyList(),
    val observedFolderRequests: Map<String, ManagedSyncRequestRecord> = emptyMap(),
    val nextPage: ManagedPageCursor? = null,
    val busy: Boolean = false,
    val busyAttachment: String? = null,
    val activeCycle: ManagedCycleActivity? = null,
    val failedAttachment: String? = null,
    val picker: ManagedApprovalSelection? = null,
    val error: String? = null,
    val notice: String? = null,
    val copyReview: ManagedCopiesUiReview? = null,
    val folderAccess: ManagedFolderAccess? = null,
    val accessReview: ManagedFolderAccessReview? = null,
    val peerReview: ManagedPeerUiReview? = null,
    val peerPending: Boolean = false,
    val peerNeedsReconcile: Boolean = false,
) {
    val activeAttachmentId: String? get() = activeCycle?.attachmentId
}
internal data class ManagedPeerCandidate(val target: ManagedPeerTarget, val name: String, val needsIdentity: Boolean)
internal data class ManagedPeerUiReview(val binding: ManagedNativeBinding, val row: ManagedAttachment,
    val candidates: List<ManagedPeerCandidate> = emptyList(), val selected: ManagedPeerTarget? = null,
    val details: Boolean = false, val loading: Boolean = false, val checking: Boolean = false,
    val receipt: ManagedPeerReceipt? = null, val checkedAtMs: Long? = null, val error: String? = null,
    val inventoryResolved: Boolean = false,
    val lastReports: Map<ManagedPeerTarget, ManagedPeerSummary> = emptyMap())
internal data class ManagedPeerSummary(val status: ManagedPeerStatus, val checkedAtMs: Long)
internal fun managedPeerEligible(binding: ManagedNativeBinding, row: ManagedAttachment) =
    row.request.intent.expectedAccount == binding.account && row.request.status == ManagedSyncStatus.Approved &&
        row.phase == ManagedLocalPhase.Active && row.request.attachmentId == row.attachmentId && row.request.selectedMode == row.mode
/** Cache-only reconciliation must retain the original reply time, not manufacture a fresh check. */
internal fun managedPeerCheckedAt(receipt: ManagedPeerReceipt, nowElapsed: Long, nowWall: Long): Long? {
    if (receipt.receiptAgeMs < 0 || receipt.observedAtElapsedRealtimeMs < 0 || nowElapsed < receipt.observedAtElapsedRealtimeMs) return null
    val elapsed = nowElapsed - receipt.observedAtElapsedRealtimeMs
    if (receipt.receiptAgeMs > Long.MAX_VALUE - elapsed) return null
    val age = receipt.receiptAgeMs + elapsed
    return (nowWall - age).takeIf { nowWall > 0 && age <= nowWall }
}

/** Names are presentation only. An ambiguous name requires deliberate public-identity disclosure. */
internal fun managedPeerCandidates(account: String, metrics: org.json.JSONArray,
    devices: org.json.JSONArray, people: org.json.JSONArray): List<ManagedPeerCandidate> {
    require(metrics.length() <= 4096 && devices.length() <= 4096 && people.length() <= 4096)
    fun name(value: String?) = value?.takeIf { it.isNotBlank() && it != "null" && it.length <= 160 && it.none(Char::isISOControl) }
    val own = (0 until devices.length()).map { devices.getJSONObject(it) }
        .filter { !it.getBoolean("current") && !it.getBoolean("revoked") }.groupBy { it.getString("id") }
    val connections = (0 until people.length()).map { people.getJSONObject(it) }
        .filter { it.getString("status") == "connected" }.groupBy { it.getString("public_key") }
    val targets = (0 until metrics.length()).map { metrics.getJSONObject(it) }.map {
        ManagedPeerTarget(it.getString("account_public_key"), it.getString("device_id"), it.getLong("generation"))
    }
    require(targets.map { it.accountPublicKey to it.deviceId }.distinct().size == targets.size)
    val counts = targets.groupingBy { it.accountPublicKey }.eachCount()
    val rows = targets.map { target ->
        val label = if (target.accountPublicKey == account) own[target.deviceId]?.singleOrNull()?.let { name(it.optString("name")) }
        else if (counts[target.accountPublicKey] == 1) connections[target.accountPublicKey]?.singleOrNull()
            ?.let { name(it.optString("display_name")) }?.let { "$it's device" } else null
        ManagedPeerCandidate(target, label ?: "Connected device", label == null)
    }
    val labels = rows.groupingBy { it.name }.eachCount()
    return rows.map { it.copy(needsIdentity = it.needsIdentity || labels.getValue(it.name) > 1) }
        .sortedWith(compareBy<ManagedPeerCandidate> { it.name }.thenBy { it.target.accountPublicKey }.thenBy { it.target.deviceId })
}
internal data class ManagedCopiesUiReview(val owner: ManagedNativeBinding, val row: ManagedAttachment,
    val details: ManagedPreservedCopies)
internal data class ManagedFoldersPage(val folders: List<ManagedAttachment>, val requests: List<ManagedSyncRequestRecord>)

private fun ManagedSyncRequestRecord.matchesFolderObservation(binding: ManagedNativeBinding, folder: ManagedAttachment) =
    intent.expectedAccount == binding.account && folder.request.intent.expectedAccount == binding.account &&
        appId == folder.request.appId && operationId == folder.request.operationId && intent == folder.request.intent &&
        attachmentId == folder.attachmentId && selectedMode == folder.mode &&
        (revision > folder.request.revision || this == folder.request)

/** Read-only observations never replace the local row that owns cleanup and worker receipts. */
internal fun ManagedFoldersUiState.observedRequest(folder: ManagedAttachment): ManagedSyncRequestRecord {
    val current = binding ?: return folder.request
    if (owner != current.owner() || folder !in folders) return folder.request
    return observedFolderRequests[folder.attachmentId]?.takeIf { it.matchesFolderObservation(current, folder) } ?: folder.request
}

internal fun ManagedFoldersUiState.canReviewPeerReports(row: ManagedAttachment): Boolean {
    val current = binding ?: return false
    return owner == current.owner() && row in folders && managedPeerEligible(current, row) &&
        observedRequest(row) == row.request
}

private fun ManagedFoldersUiState.folderObservations(binding: ManagedNativeBinding, page: ManagedFoldersPage): Map<String, ManagedSyncRequestRecord> {
    val prior = if (this.binding == binding && owner == binding.owner()) observedFolderRequests.values else emptyList()
    return page.folders.mapNotNull { folder ->
        // A paged response that omits a known folder is not evidence that its stopping state disappeared.
        (prior + page.requests).filter { it.matchesFolderObservation(binding, folder) }.maxByOrNull { it.revision }
            ?.let { folder.attachmentId to it }
    }.toMap()
}

/** Test seam covers only the platform boundary; production always uses the retained typed runtime. */
internal interface ManagedFoldersGateway {
    suspend fun binding(owner: ManagedFoldersOwner): ManagedNativeBinding?
    suspend fun page(binding: ManagedNativeBinding, after: ManagedPageCursor?): ManagedFoldersPage
    suspend fun saved(binding: ManagedNativeBinding): List<ManagedAttachment>
    suspend fun preservedCopies(binding: ManagedNativeBinding, row: ManagedAttachment): ManagedPreservedCopies
    suspend fun approve(selection: ManagedApprovalSelection, uri: Uri, flags: Int): ManagedAttachment
    suspend fun startApproved(binding: ManagedNativeBinding, row: ManagedAttachment): ManagedInitialSync = error("Initial sync unavailable")
    suspend fun activity(binding: ManagedNativeBinding): StateFlow<ManagedCycleActivity?> =
        MutableStateFlow<ManagedCycleActivity?>(null).asStateFlow()
    suspend fun decline(binding: ManagedNativeBinding, request: ManagedSyncRequestRecord)
    suspend fun act(binding: ManagedNativeBinding, row: ManagedAttachment, action: ManagedFolderAction): String?
    suspend fun folderAccess(binding: ManagedNativeBinding, row: ManagedAttachment): ManagedFolderAccess = error("Folder access unavailable")
    suspend fun reviewAccess(access: ManagedFolderAccess, groupId: String, revoke: Boolean): ManagedFolderAccessReview = error("Folder access unavailable")
    suspend fun applyAccess(review: ManagedFolderAccessReview): Unit = error("Folder access unavailable")
    suspend fun peerCandidates(binding: ManagedNativeBinding, row: ManagedAttachment, cancelled: Deferred<Unit>): List<ManagedPeerCandidate> =
        error("Device reports unavailable")
    suspend fun startPeerCheck(binding: ManagedNativeBinding, row: ManagedAttachment, target: ManagedPeerTarget): ManagedPeerCheck =
        error("Device reports unavailable")
}

internal class ActualManagedFoldersGateway(private val application: CenteralApplication) : ManagedFoldersGateway {
    override suspend fun binding(owner: ManagedFoldersOwner) = application.managedSync.bindingForOwner(
        owner.account, owner.accountGeneration, owner.providerGeneration)
    private suspend fun runtime(binding: ManagedNativeBinding) = checkNotNull(application.managedSync.managedSyncRuntime(
        binding.account, binding.accountGeneration, binding.providerGeneration, binding.nonce)) {
        "The application-folder owner is unavailable or changed. Refresh before acting."
    }
    override suspend fun page(binding: ManagedNativeBinding, after: ManagedPageCursor?): ManagedFoldersPage {
        val runtime = runtime(binding)
        return ManagedFoldersPage(runtime.folders(), runtime.requests(after))
    }
    override suspend fun saved(binding: ManagedNativeBinding) = runtime(binding).folders()
    override suspend fun preservedCopies(binding: ManagedNativeBinding, row: ManagedAttachment) = runtime(binding).preservedCopies(row)
    override suspend fun peerCandidates(binding: ManagedNativeBinding, row: ManagedAttachment, cancelled: Deferred<Unit>): List<ManagedPeerCandidate> = withContext(Dispatchers.IO) {
        val deadline = SystemClock.elapsedRealtime() + 10_000
        val owned = runtime(binding)
        owned.readPeerInventory(row, cancelled) { admitted ->
        fun current() { admitted(); check(application.managedSync.ownsReportRuntime(binding, owned)) { "The application-folder owner changed." } }
        fun read(operation: String, result: String): org.json.JSONArray {
            current()
            val response = JSONObject(RustBridge.nativeRequestForOwner(row.request.appId,
                JSONObject().put("operation", operation).toString(), binding.account, binding.providerGeneration))
            check(response.optString("result") == result && response.optString("provider_generation") == binding.providerGeneration) {
                "Connected devices are unavailable. Refresh devices to try again."
            }
            current()
            return response.getJSONArray("data")
        }
        val metrics = read("get_connection_metrics", "connection_metrics")
        check(SystemClock.elapsedRealtime() < deadline) { "The device list took too long. Refresh devices to try again." }
        val devices = read("list_devices", "devices")
        check(SystemClock.elapsedRealtime() < deadline) { "The device list took too long. Refresh devices to try again." }
        val people = read("list_people", "people")
        current()
        check(SystemClock.elapsedRealtime() < deadline) { "The device list took too long. Refresh devices to try again." }
        managedPeerCandidates(binding.account, metrics, devices, people)
        }
    }
    override suspend fun startPeerCheck(binding: ManagedNativeBinding, row: ManagedAttachment, target: ManagedPeerTarget): ManagedPeerCheck {
        val deadline = SystemClock.elapsedRealtime() + 10_000
        val owned = runtime(binding)
        check(application.managedSync.ownsReportRuntime(binding, owned)) { "The application-folder owner changed." }
        return owned.startPeerCheck(row, target, deadline)
    }
    private suspend fun <T> access(binding: ManagedNativeBinding, row: ManagedAttachment, work: (ManagedFolderAccessProtocol) -> T): T {
        val owned = runtime(binding)
        // Enter the account worker before the runtime lock, never queue an account request
        // while holding that lock. Account changes queue behind the admitted operation.
        return ProcessAccountOperations.get(application).executeBuiltin(eligible = {
                it.identity?.authenticated == true && it.identity.publicId == binding.account && it.accountGeneration == binding.accountGeneration
            }) {
            runBlocking { owned.withFolderAccess(row) {
                work(ManagedFolderAccessProtocol { request ->
                    val reply = JSONObject(RustBridge.nativeRequestForOwner(row.request.appId, request.toString(),
                        binding.account, binding.providerGeneration))
                    if (reply.optString("result") != "error") check(reply.getString("provider_generation") == binding.providerGeneration)
                    reply
                })
            } }
        }
    }
    override suspend fun folderAccess(binding: ManagedNativeBinding, row: ManagedAttachment) = access(binding, row) { it.load(binding, row) }
    override suspend fun reviewAccess(access: ManagedFolderAccess, groupId: String, revoke: Boolean) =
        access(access.binding, access.folder) { it.review(access, groupId, revoke) }
    override suspend fun applyAccess(review: ManagedFolderAccessReview) =
        access(review.access.binding, review.access.folder) { it.apply(review) }
    override suspend fun approve(selection: ManagedApprovalSelection, uri: Uri, flags: Int): ManagedAttachment {
        val owned = runtime(selection.binding)
        var cursor: ManagedPageCursor? = null
        while (true) {
            val page = owned.requests(cursor)
            val current = page.singleOrNull { it.appId == selection.request.appId && it.operationId == selection.request.operationId }
            if (current != null) {
                check(current == selection.request && current.status == ManagedSyncStatus.Pending) {
                    "The application changed this request while the picker was open. No folder access was retained."
                }
                break
            }
            check(page.size == 8) { "The application folder request is no longer pending. No folder access was retained." }
            val next = page.last().let { ManagedPageCursor(it.appId, it.operationId.namespace, it.operationId.sequence) }
            check(next != cursor) { "The request cursor did not advance." }
            cursor = next
        }
        val required = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
        require(uri.scheme == "content" && flags and required == required &&
            flags and Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION != 0) {
            "Choose a document-tree provider that offers persistent read and write access."
        }
        val resolver = application.contentResolver
        check(runtime(selection.binding) === owned) { "The connection service changed before folder access was retained." }
        resolver.takePersistableUriPermission(uri, required)
        check(resolver.persistedUriPermissions.any { it.uri == uri && it.isReadPermission && it.isWritePermission }) {
            "The document provider did not retain the selected folder access."
        }
        // The exact pending request is compared again by native approval. Never release a package-wide
        // grant on failure: another native/managed folder may already own the same provider permission.
        return owned.approve(selection.request, uri, selection.localName, selection.mode)
    }
    override suspend fun startApproved(binding: ManagedNativeBinding, row: ManagedAttachment) =
        runtime(binding).startApprovedAttachment(row)
    override suspend fun activity(binding: ManagedNativeBinding) = runtime(binding).activityFor(binding)
    override suspend fun decline(binding: ManagedNativeBinding, request: ManagedSyncRequestRecord) {
        runtime(binding).decline(request)
    }
    override suspend fun act(binding: ManagedNativeBinding, row: ManagedAttachment, action: ManagedFolderAction): String? {
        if (action == ManagedFolderAction.Recover) {
            application.managedSync.recover(binding, row.attachmentId).get()
            return "Recovery finished. Review the saved folder state before syncing again."
        }
        val runtime = runtime(binding)
        check(runtime.folders().singleOrNull { it.attachmentId == row.attachmentId } == row) {
            "This folder changed. Refresh before acting."
        }
        return when (action) {
            ManagedFolderAction.Sync -> runtime.runAttachment(row.attachmentId, explicitRetry = true).let {
                check(it.cleanupError == null) { it.cleanupError ?: "Folder cleanup remains incomplete." }
                check(it.syncError == null) { it.syncError ?: "The folder did not finish syncing." }
                "Folder sync finished."
            }
            ManagedFolderAction.Pause -> { runtime.pause(row.attachmentId); "Folder sync is paused." }
            ManagedFolderAction.Resume -> { runtime.resume(row.attachmentId); "Folder sync is enabled." }
            ManagedFolderAction.Remove -> { runtime.remove(row.attachmentId); "Folder configuration removed. Local files and Android folder access were retained." }
            ManagedFolderAction.Recover -> error("Recovery uses the retained original owner")
        }
    }
}

/** Process lifetime state. Disposing a screen unsubscribes only; it never cancels accepted work. */
internal class ManagedFoldersUiModel(
    private val gateway: ManagedFoldersGateway,
    private val scope: CoroutineScope = CoroutineScope(SupervisorJob() + Dispatchers.IO),
) {
    private val monitor = Any()
    private val mutable = MutableStateFlow(ManagedFoldersUiState())
    val state: StateFlow<ManagedFoldersUiState> get() = mutable
    private var operation: Any? = null
    private var activityBinding: ManagedNativeBinding? = null
    private var activityJob: Job? = null
    private var activityTicket: Any? = null
    private var operationEpoch = 0L
    private class PeerOperation(val review: ManagedPeerUiReview) {
        val cancelled = CompletableDeferred<Unit>()
        var check: ManagedPeerCheck? = null
        var reconciling = false
    }
    private var peerOperation: PeerOperation? = null

    private fun cancelPeerLocked() {
        peerOperation?.let { it.cancelled.complete(Unit); it.check?.cancel() }
    }

    fun showPeerReports(row: ManagedAttachment): Boolean = synchronized(monitor) {
        val current = mutable.value
        val binding = current.binding ?: return false
        if (!current.canReviewPeerReports(row)) return false
        cancelPeerLocked()
        mutable.value = current.copy(peerReview = ManagedPeerUiReview(binding, row))
        if (peerOperation == null) refreshPeerDevices() else true
    }

    /** Only the report is cancelled on screen disposal; the process-owned data actor is untouched. */
    fun hidePeerReports() = synchronized(monitor) {
        cancelPeerLocked()
        mutable.value = mutable.value.copy(peerReview = null)
    }
    fun cancelPeerCheck() = synchronized(monitor) {
        cancelPeerLocked()
        mutable.value.peerReview?.let {
            mutable.value = mutable.value.copy(peerReview = it.copy(receipt = null, checkedAtMs = null,
                error = "Cancelling the original check..."))
        }
    }

    fun peerDetails(show: Boolean) = synchronized(monitor) {
        mutable.value.peerReview?.let { mutable.value = mutable.value.copy(peerReview = it.copy(details = show)) }
    }

    fun selectPeer(target: ManagedPeerTarget): Boolean = synchronized(monitor) {
        val review = mutable.value.peerReview ?: return false
        val candidate = review.candidates.singleOrNull { it.target == target } ?: return false
        if (candidate.needsIdentity && !review.details) return false
        if (review.selected == target) return true
        cancelPeerLocked()
        mutable.value = mutable.value.copy(peerReview = review.copy(selected = target, receipt = null, checkedAtMs = null,
            checking = false, loading = false, error = null))
        true
    }

    fun refreshPeerDevices(): Boolean = startPeerWork(check = false)
    fun checkPeer(): Boolean = startPeerWork(check = true)

    private fun startPeerWork(check: Boolean): Boolean {
        val ticket: PeerOperation
        synchronized(monitor) {
            val current = mutable.value
            val review = current.peerReview ?: return false
            if (peerOperation != null || current.binding != review.binding ||
                !current.canReviewPeerReports(review.row) || check && review.selected == null) return false
            ticket = PeerOperation(review)
            peerOperation = ticket
            mutable.value = current.copy(peerPending = true, peerNeedsReconcile = false,
                peerReview = review.copy(loading = !check, checking = check, error = null,
                    inventoryResolved = check && review.inventoryResolved))
        }
        scope.launch {
            var observation: ManagedPeerObservation? = null
            var candidates: List<ManagedPeerCandidate>? = null
            var failure: Throwable? = null
            try {
                if (ticket.cancelled.isCompleted) {
                    // No query was reserved. This cancelled queued action cannot acquire a new peer owner.
                } else if (check) {
                    val owned = gateway.startPeerCheck(ticket.review.binding, ticket.review.row, checkNotNull(ticket.review.selected))
                    synchronized(monitor) { ticket.check = owned; if (ticket.cancelled.isCompleted) owned.cancel() }
                    observation = owned.await()
                } else candidates = gateway.peerCandidates(ticket.review.binding, ticket.review.row, ticket.cancelled)
            } catch (caught: Throwable) { failure = caught }
            finishPeerWork(ticket, observation, candidates, failure)
        }
        return true
    }

    /** Unknown JNI outcomes retain the original query; this action only reads its cached outcome. */
    fun reconcilePeerCheck(): Boolean {
        val ticket = synchronized(monitor) {
            val pending = peerOperation ?: return false
            if (!mutable.value.peerNeedsReconcile || pending.reconciling || pending.check == null) return false
            pending.reconciling = true
            pending
        }
        scope.launch {
            var observation: ManagedPeerObservation? = null
            var failure: Throwable? = null
            try { observation = checkNotNull(ticket.check).reconcile() } catch (caught: Throwable) { failure = caught }
            finishPeerWork(ticket, observation, null, failure)
        }
        return true
    }

    private fun finishPeerWork(ticket: PeerOperation, observation: ManagedPeerObservation?, candidates: List<ManagedPeerCandidate>?, failure: Throwable?) = synchronized(monitor) {
        if (peerOperation !== ticket) return@synchronized
        ticket.reconciling = false
        val retained = ticket.check != null && observation?.terminal != true
        val receipt = observation?.receipt
        if (!retained) peerOperation = null
        val current = mutable.value
        val review = current.peerReview
        val matches = !ticket.cancelled.isCompleted && current.owner == ticket.review.binding.owner() &&
            current.binding == ticket.review.binding && ticket.review.row in current.folders && review != null && review.binding == ticket.review.binding &&
            review.row == ticket.review.row && review.selected == ticket.review.selected
        val cancelledReview = ticket.cancelled.isCompleted && review != null && review.binding == ticket.review.binding &&
            review.row == ticket.review.row && review.selected == ticket.review.selected
        val updated = if (!matches) review?.copy(loading = false, checking = retained && cancelledReview,
            error = if (cancelledReview) if (retained) "The original check is still closing." else "Check cancelled." else review.error)
        else {
            val exact = checkNotNull(review)
            val roster = candidates ?: exact.candidates
            val targets = roster.mapTo(mutableSetOf()) { it.target }
            val checkedAt = receipt?.takeUnless { it.status == ManagedPeerStatus.Pending }
                ?.let { managedPeerCheckedAt(it, SystemClock.elapsedRealtime(), System.currentTimeMillis()) }
            val previous = exact.lastReports.filterKeys { it in targets }
            val query = receipt?.query
            val target = query?.target
            val checkedReport = receipt?.status?.takeIf {
                it == ManagedPeerStatus.ReportedRunning || it == ManagedPeerStatus.ReportedCompleted
            }
            val summaries = if (!retained && checkedReport != null && checkedAt != null && target != null &&
                target == exact.selected && target in targets && query != null && query.binding == exact.binding && query.expected == exact.row.request) {
                previous + (target to ManagedPeerSummary(checkedReport, checkedAt))
            } else previous
            exact.copy(
                loading = false, checking = retained, candidates = roster,
                inventoryResolved = candidates != null || exact.inventoryResolved,
                selected = exact.selected?.takeIf { candidates == null || it in targets },
                receipt = receipt?.takeUnless { it.status == ManagedPeerStatus.Pending },
                checkedAtMs = checkedAt, lastReports = summaries,
                error = if (retained) "The original check has not closed. Finish report check to inspect its outcome."
                    else observation?.error ?: failure?.let { "Device report unavailable. Refresh devices or check again." },
            )
        }
        mutable.value = current.copy(peerPending = retained, peerNeedsReconcile = retained, peerReview = updated)
    }

    fun bind(owner: ManagedFoldersOwner?) = synchronized(monitor) {
        // Null also means an Activity is reattaching and has not captured the Provider yet.
        // Do not destroy its retained picker. The screen and gateway still require a fresh owner.
        if (owner == null) return@synchronized
        if (mutable.value.owner != owner) {
            cancelPeerLocked()
            activityJob?.cancel()
            activityJob = null
            activityBinding = null
            activityTicket = null
            // An old picker result must not retain a grant or approve for a replacement account.
            mutable.value = ManagedFoldersUiState(owner = owner, busy = operation != null,
                peerPending = peerOperation != null, peerNeedsReconcile = mutable.value.peerNeedsReconcile)
        }
    }

    fun refresh(): Boolean = dispatch { initial ->
        val owner = checkNotNull(initial.owner) { "Sign in to manage application folders." }
        val binding = checkNotNull(gateway.binding(owner)) { "Application folders are not ready. Refresh after Centeral's background service is ready." }
        val page = gateway.page(binding, null)
        update(owner) { it.copy(binding = binding, folders = page.folders.forAccount(binding), requests = page.requests.requestsForAccount(binding),
            observedFolderRequests = it.folderObservations(binding, page),
            nextPage = page.nextCursor(), error = null,
            activeCycle = if (it.binding == binding) it.activeCycle else null) }
        observeActivity(binding)
        null
    }

    /** The process model observes work; ending/replacing this collector never cancels runtime work. */
    private suspend fun observeActivity(binding: ManagedNativeBinding) {
        synchronized(monitor) {
            val current = mutable.value
            if (current.owner != binding.owner() || current.binding != binding) return
            if (activityBinding == binding && activityJob?.isActive == true) return
            activityTicket = null
            activityJob?.cancel()
            activityJob = null
            activityBinding = null
            mutable.value = current.copy(activeCycle = null)
        }
        val flow = gateway.activity(binding)
        synchronized(monitor) {
            val current = mutable.value
            if (current.owner != binding.owner() || current.binding != binding) return
            if (activityBinding == binding && activityJob?.isActive == true) return
            activityJob?.cancel()
            activityBinding = binding
            val ticket = Any()
            activityTicket = ticket
            mutable.value = current.copy(activeCycle = null)
            activityJob = scope.launch(start = CoroutineStart.LAZY) {
                try {
                    flow.collectLatest { observed ->
                        synchronized(monitor) {
                            val saved = mutable.value
                            if (activityTicket === ticket && activityBinding == binding && saved.owner == binding.owner() && saved.binding == binding) {
                                mutable.value = saved.copy(activeCycle = observed?.takeIf {
                                    it.binding == binding && it.running
                                },
                                    peerReview = saved.peerReview?.let { review ->
                                        if (observed?.binding == binding && observed.attachmentId == review.row.attachmentId)
                                            review.copy(receipt = null, checkedAtMs = null) else review
                                    })
                            }
                        }
                        if (observed != null && observed.binding == binding && !observed.running)
                            readCompletedActivity(binding, ticket, flow, observed)
                    }
                } finally { synchronized(monitor) {
                    if (activityTicket === ticket) mutable.value = mutable.value.copy(activeCycle = null)
                } }
            }.also { it.start() }
        }
    }

    /** Read-only completion feedback. Never replay approval, native requests or folder sync. */
    private suspend fun readCompletedActivity(binding: ManagedNativeBinding, ticket: Any,
        flow: StateFlow<ManagedCycleActivity?>, observed: ManagedCycleActivity) {
        while (true) {
            mutable.first { !it.busy || it.owner != binding.owner() || it.binding != binding }
            val epoch = synchronized(monitor) {
                val saved = mutable.value
                if (activityTicket !== ticket || saved.owner != binding.owner() || saved.binding != binding ||
                    flow.value !== observed) return
                if (operation != null) null else operationEpoch
            } ?: continue
            var failure: Exception? = null
            val rows = try { gateway.saved(binding) }
            catch (cancelled: CancellationException) { throw cancelled }
            catch (caught: Exception) { failure = caught; null }
            val retry = synchronized(monitor) {
                val saved = mutable.value
                if (activityTicket !== ticket || saved.owner != binding.owner() || saved.binding != binding ||
                    flow.value !== observed) return
                if (operation != null || operationEpoch != epoch) true
                else {
                    if (rows != null) publishFolderUpdateLocked(saved.copy(folders = rows.forAccount(binding)))
                    else mutable.value = saved.copy(error = "The folder task ended, but its saved result could not be read. Use Refresh to see the result: " +
                        (failure?.message ?: "Saved folder status unavailable"))
                    false
                }
            }
            if (!retry) return
        }
    }

    fun loadMore(): Boolean = dispatch { initial ->
        val binding = checkNotNull(initial.binding)
        val cursor = checkNotNull(initial.nextPage)
        val page = gateway.page(binding, cursor)
        update(initial.owner) { current ->
            check(current.binding == binding)
            val combined = (current.requests + page.requests.requestsForAccount(binding)).associateBy { it.appId to it.operationId }.values.toList()
            current.copy(folders = page.folders.forAccount(binding), requests = combined,
                observedFolderRequests = current.folderObservations(binding, page), nextPage = page.nextCursor())
        }
        null
    }

    fun beginApproval(request: ManagedSyncRequestRecord, localName: String, mode: ManagedSyncMode): ManagedApprovalSelection =
        synchronized(monitor) {
            val current = mutable.value
            check(operation == null && current.picker == null) { "Finish the current operation or folder selection first." }
            val binding = checkNotNull(current.binding) { "Refresh application folders first." }
            check(current.requests.contains(request) && request.status == ManagedSyncStatus.Pending &&
                request.intent.expectedAccount == binding.account) { "This request changed. Refresh before approving." }
            require(localName.isNotBlank() && localName.toByteArray(Charsets.UTF_8).size <= 240 &&
                localName.none(Char::isISOControl)) { "Choose a folder name of at most 240 UTF-8 bytes without control characters." }
            ManagedApprovalSelection(UUID.randomUUID().toString(), binding, request, localName, mode).also {
                mutable.value = current.copy(picker = it, error = null, notice = null)
            }
        }

    fun cancelPicker(token: String) = synchronized(monitor) {
        if (mutable.value.picker?.token == token) mutable.value = mutable.value.copy(picker = null)
    }

    fun pickerResult(token: String, uri: Uri?, flags: Int): Boolean {
        val selection = synchronized(monitor) {
            val current = mutable.value
            val selected = current.picker
            if (selected == null || selected.token != token || current.binding != selected.binding ||
                current.owner != selected.binding.owner()) return false
            // Consume before any permission, storage or native side effect. This token cannot be replayed.
            mutable.value = current.copy(picker = null)
            selected
        }
        if (uri == null) return true
        return dispatch { initial ->
            check(initial.binding == selection.binding && gateway.binding(selection.binding.owner()) == selection.binding) {
                "The account or connection service changed while the folder picker was open. No folder was approved."
            }
            val approved = try { gateway.approve(selection, uri, flags) }
            catch (failure: Throwable) {
                throw IllegalStateException((failure.message ?: "The folder approval did not finish.") +
                    " Any folder access already retained by Android is kept; approval is not automatically retried.", failure)
            }
            // The approval is committed. A failed first-cycle start must never be reported as
            // an approval failure or cause this consumed picker token to be replayed.
            update(selection.binding.owner()) { it.copy(notice = "Folder approved.") }
            val notice = try {
                when (gateway.startApproved(selection.binding, approved)) {
                    ManagedInitialSync.Started -> "Folder approved. First sync started in the background."
                    ManagedInitialSync.DeferredBusy -> "Folder approved. Another folder is syncing; this folder will wait for automatic background sync."
                    ManagedInitialSync.ObservedChanged -> "Folder approved. Its saved state changed; review the current folder status."
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                "Folder approved, but first sync could not start: ${failure.message ?: failure.javaClass.simpleName}"
            }
            update(selection.binding.owner()) { it.copy(notice = notice) }
            reload(selection.binding)
            notice
        }
    }

    fun decline(request: ManagedSyncRequestRecord): Boolean = dispatch { initial ->
        val binding = checkNotNull(initial.binding)
        check(initial.requests.contains(request) && request.status == ManagedSyncStatus.Pending)
        gateway.decline(binding, request)
        reload(binding)
        "Application folder request declined."
    }

    fun act(row: ManagedAttachment, action: ManagedFolderAction): Boolean = dispatch(row.attachmentId) { initial ->
        val binding = checkNotNull(initial.binding)
        check(initial.folders.contains(row)) { "This saved folder changed. Refresh before acting." }
        if (action in setOf(ManagedFolderAction.Sync, ManagedFolderAction.Pause, ManagedFolderAction.Resume)) {
            check(initial.observedRequest(row).status !in setOf(ManagedSyncStatus.Pausing, ManagedSyncStatus.Stopping, ManagedSyncStatus.Stopped)) {
                "This folder is waiting for cleanup. Recover or remove its saved configuration."
            }
        }
        val message = gateway.act(binding, row, action)
        // A failed refresh never causes replay of a successful action.
        try { reload(binding) } catch (failure: Throwable) {
            throw IllegalStateException("${message ?: "The action finished."} Could not refresh: ${failure.message}", failure)
        }
        message
    }

    fun showError(message: String) = synchronized(monitor) { mutable.value = mutable.value.copy(error = message) }
    fun reviewCopies(row: ManagedAttachment): Boolean = dispatch { initial ->
        val binding = checkNotNull(initial.binding)
        check(initial.folders.contains(row) && row.request.intent.expectedAccount == binding.account) {
            "This saved folder changed. Refresh before reviewing copies."
        }
        val details = gateway.preservedCopies(binding, row)
        val local = details.binding
        check(local.attachmentId == row.attachmentId && local.account == binding.account && local.appId == row.request.appId &&
            local.operationNamespace == row.request.operationId.namespace && local.operationSequence == row.request.operationId.sequence &&
            local.setId == row.request.intent.descriptor.setId && local.treeUri == row.treeUri && local.localName == row.localName &&
            local.mode.wireName == row.mode.wire) { "The preserved-copy snapshot belongs to a different attachment" }
        update(initial.owner) { current ->
            check(current.binding == binding && current.folders.contains(row))
            current.copy(copyReview = ManagedCopiesUiReview(binding, row, details))
        }
        null
    }
    fun hideCopies() = synchronized(monitor) { mutable.value = mutable.value.copy(copyReview = null) }
    fun reviewFolderAccess(row: ManagedAttachment): Boolean = dispatch { initial ->
        val binding = checkNotNull(initial.binding)
        check(initial.folders.contains(row))
        val access = gateway.folderAccess(binding, row)
        check(access.binding == binding && access.folder == row)
        update(initial.owner) { current ->
            check(current.binding == binding && row in current.folders)
            current.copy(folderAccess = access)
        }
        null
    }
    fun reviewGroupAccess(access: ManagedFolderAccess, groupId: String, revoke: Boolean): Boolean = synchronized(monitor) {
        if (mutable.value.folderAccess !== access || mutable.value.binding != access.binding) return false
        dispatch { initial ->
            val review = gateway.reviewAccess(access, groupId, revoke)
            check(review.access == access && review.group.id == groupId && review.revoke == revoke)
            update(initial.owner) { current ->
                check(current.binding == access.binding && access.folder in current.folders)
                current.copy(folderAccess = access, accessReview = review)
            }
            null
        }
    }
    fun confirmFolderAccess(review: ManagedFolderAccessReview): Boolean = synchronized(monitor) {
        val current = mutable.value
        if (current.accessReview !== review || current.binding != review.access.binding || review.access.folder !in current.folders) return false
        // dispatch consumes the review before entering the gateway, including unknown replies.
        dispatch {
            gateway.applyAccess(review)
            "Folder group access changed. Refresh folder access to inspect the current grants."
        }
    }
    fun hideFolderAccess() = synchronized(monitor) {
        if (!mutable.value.busy) mutable.value = mutable.value.copy(folderAccess = null, accessReview = null)
    }
    fun dismissMessage() = synchronized(monitor) { mutable.value = mutable.value.copy(error = null, notice = null) }

    private suspend fun reload(binding: ManagedNativeBinding) {
        val page = gateway.page(binding, null)
        update(binding.owner()) { current ->
            check(current.binding == binding)
            current.copy(folders = page.folders.forAccount(binding), requests = page.requests.requestsForAccount(binding),
                observedFolderRequests = current.folderObservations(binding, page), nextPage = page.nextCursor())
        }
    }

    private fun dispatch(attachmentId: String? = null, work: suspend (ManagedFoldersUiState) -> String?): Boolean {
        val initial: ManagedFoldersUiState
        val ticket = Any()
        synchronized(monitor) {
            if (operation != null || mutable.value.picker != null) return false
            initial = mutable.value
            if (attachmentId != null) cancelPeerLocked()
            operation = ticket
            operationEpoch++
            mutable.value = initial.copy(busy = true, busyAttachment = attachmentId, error = null, notice = null,
                copyReview = null, folderAccess = null, accessReview = null,
                peerReview = initial.peerReview?.let { review ->
                    if (attachmentId == review.row.attachmentId) review.copy(receipt = null, checkedAtMs = null) else review
                })
        }
        scope.launch {
            var notice: String? = null
            var failure: Throwable? = null
            try { notice = work(initial) } catch (caught: Throwable) {
                failure = caught
                // Failed/unknown approval may already have reserved a local root. Expose that durable
                // row without issuing another native command or replaying the original action.
                initial.binding?.let { binding ->
                    try {
                        val saved = gateway.saved(binding)
                        update(initial.owner) { it.copy(folders = saved.forAccount(binding)) }
                    } catch (readFailure: Throwable) {
                        if (readFailure !== caught) caught.addSuppressed(readFailure)
                    }
                }
            }
            finally { synchronized(monitor) {
                check(operation === ticket)
                operation = null
                val current = mutable.value
                mutable.value = if (current.owner == initial.owner) current.copy(busy = false, busyAttachment = null,
                    failedAttachment = if (failure != null) attachmentId ?: current.failedAttachment
                        else if (attachmentId == current.failedAttachment) null else current.failedAttachment,
                    error = failure?.let { it.message ?: "The application folder operation did not finish." }, notice = notice ?: current.notice)
                else current.copy(busy = false, busyAttachment = null)
            } }
        }
        return true
    }

    private fun update(owner: ManagedFoldersOwner?, transform: (ManagedFoldersUiState) -> ManagedFoldersUiState) = synchronized(monitor) {
        if (mutable.value.owner == owner) publishFolderUpdateLocked(transform(mutable.value))
    }

    private fun publishFolderUpdateLocked(next: ManagedFoldersUiState) {
        val review = next.peerReview
        if (review == null) {
            mutable.value = next
            return
        }
        val previous = review.row
        val refreshed = next.folders.singleOrNull { it.attachmentId == previous.attachmentId }
            ?.takeIf { row -> next.binding == review.binding && next.canReviewPeerReports(row) &&
                row.request == previous.request &&
                row.treeUri == previous.treeUri && row.localName == previous.localName &&
                row.mode == previous.mode && row.phase == previous.phase }
        if (refreshed == previous) {
            mutable.value = next
            return
        }
        // Drain the original ticket or leave its unknown result available to explicit reconciliation.
        // A newer local row must never receive that ticket's receipt or trigger a new request.
        cancelPeerLocked()
        mutable.value = next.copy(peerReview = refreshed?.let { row ->
            review.copy(row = row, loading = false, checking = false, receipt = null, checkedAtMs = null, error = null,
                inventoryResolved = false, lastReports = emptyMap())
        })
    }
    private fun ManagedFoldersPage.nextCursor(): ManagedPageCursor? = if (requests.size < 8) null else requests.last().let {
        ManagedPageCursor(it.appId, it.operationId.namespace, it.operationId.sequence)
    }
    private fun List<ManagedAttachment>.forAccount(binding: ManagedNativeBinding) =
        filter { it.request.intent.expectedAccount == binding.account }
    private fun List<ManagedSyncRequestRecord>.requestsForAccount(binding: ManagedNativeBinding) =
        filter { it.intent.expectedAccount == binding.account }
}

private fun ManagedNativeBinding.owner() = ManagedFoldersOwner(account, accountGeneration, providerGeneration)
