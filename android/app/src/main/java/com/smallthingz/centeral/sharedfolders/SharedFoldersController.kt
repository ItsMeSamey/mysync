package com.smallthingz.centeral.sharedfolders

import android.os.Handler
import android.os.Looper
import androidx.activity.result.ActivityResult
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.livefolder.*
import java.util.concurrent.CompletableFuture
import org.json.JSONObject

/** Application-lifetime presentation of the retained backend. No Activity, URI, or current-account
 * lookup can replace the original session which issued an entry or a destination request. */
internal class SharedFoldersController private constructor(private val application: CenteralApplication) : SharedFoldersPresentation {
    private val main = Handler(Looper.getMainLooper())
    private val process = SafCopyProcessOwner.get(application)
    private val uploads = SafUploadProcessOwner.get(application)
    private var uploadSnapshot = uploads.snapshot()
    private var selectedUpload: String? = null
    private val uploadDirectories = linkedMapOf<String, DirectoryState>()
    private val exports = application.liveFolders
    private val drafts = application.liveFolderDrafts
    private var draftSnapshot = drafts.currentView()
    private val draftBusy = mutableSetOf<String>()
    private val draftCleanupRequested = mutableSetOf<String>()
    private val draftCleanupBusy = mutableSetOf<String>()
    private val groupChoices = mutableMapOf<String, String?>()
    private val draftPolicyEdits = mutableMapOf<String, Map<String, Boolean>>()
    private var policySelected: Pair<String, SafExportOwner>? = null
    private val policyBusy = mutableSetOf<Pair<String, SafExportOwner>>()
    private val policyChoices = mutableMapOf<Pair<String, SafExportOwner>, Map<String, Boolean>>()
    private val policyDirty = mutableSetOf<Pair<String, SafExportOwner>>()
    private val policyFailures = mutableSetOf<Pair<String, SafExportOwner>>()
    private val draftFailures = mutableSetOf<String>()
    private var preparingFolder = false
    private val account = ProcessAccountOperations.get(application)
    private val mutableBinding = SharedFoldersMutableState<SharedFoldersHostBinding?>(null)
    override val binding: SharedFoldersState<SharedFoldersHostBinding?> get() = mutableBinding
    private val mutableNotice = SharedFoldersMutableState<String?>(null)
    override val notice: SharedFoldersState<String?> get() = mutableNotice
    private val mutableColdRecovery = SharedFoldersMutableState<SharedFoldersColdRecovery?>(null)
    override val coldRecovery: SharedFoldersState<SharedFoldersColdRecovery?> get() = mutableColdRecovery
    private var snapshot = process.snapshot()
    private var exportSnapshot = exports.currentView()
    private var revision = 0L
    private var capturing = false
    private var visibleHosts = 0
    private var catalogAttempted = false
    private var observedAccount = account.snapshot().let { it.identity?.publicId to it.accountGeneration }
    private var selectedOperation: String? = null
    private val pickerAttachments = SharedFoldersPickerAttachments(::publish)
    private val picker: SharedFoldersPickerAttachment? get() = pickerAttachments.current
    private data class DirectoryState(
        val row: SharedFolderRow,
        var directory: SharedFolderDirectory,
        val parents: MutableList<SharedFolderDirectory> = mutableListOf(),
        var entries: SharedFolderListing<SharedFolderEntry> = SharedFolderListing.Loading,
        var cursor: String? = null,
        var reading: Boolean = false,
    )
    private val directories = linkedMapOf<String, DirectoryState>()
    private val quarantined = mutableSetOf<String>()
    private val stoppingExports = mutableSetOf<Pair<String, SafExportOwner>>()
    private inner class Bound(initial: SharedFoldersHostState) : SharedFoldersHostBinding {
        override val state = SharedFoldersMutableState(initial)
        override fun dispatch(intent: SharedFoldersIntent) = this@SharedFoldersController.dispatch(intent)
    }
    private val processSubscription: AutoCloseable
    private val accountSubscription: AutoCloseable
    private val exportSubscription: AutoCloseable
    private val draftSubscription: AutoCloseable
    private val uploadSubscription: AutoCloseable

    init {
        checkMain()
        uploadSubscription = uploads.subscribe { next -> main.post {
            if (next.revision >= uploadSnapshot.revision) { uploadSnapshot = next; publish() }
        } }
        processSubscription = process.subscribe { next -> main.post {
            if (next.revision >= snapshot.revision) { snapshot = next; publish(); retryVisible() }
        } }
        exportSubscription = exports.subscribe { next -> main.post {
            if (next.revision >= exportSnapshot.revision) { exportSnapshot = next; publish() }
        } }
        draftSubscription = drafts.subscribe { next -> main.post {
            if (next.revision >= draftSnapshot.revision) { draftSnapshot = next; publish() }
        } }
        accountSubscription = account.observe { next -> main.post {
            val accountKey = next.identity?.publicId to next.accountGeneration
            if (accountKey != observedAccount) { observedAccount = accountKey; catalogAttempted = false }
            // Signal originals, including an operation whose Activity disappeared during a picker.
            snapshot.operations.filter { !it.localOperationSettled() && (it.owner.accountGeneration != next.accountGeneration ||
                next.identity?.let { identity -> identity.authenticated && identity.publicId == it.owner.account } != true) }
                .forEach { process.invalidate(it.owner) }
            uploads.snapshot().operations.filter { !it.canDismiss && !accountIdentityCurrent(it.owner) }
                .forEach { uploads.invalidate(it.owner) }
            publish()
            retryVisible()
        } }
        publish()
    }

    /** Read-only catalog capture on a real visible Activity; never reopens retained work. */
    fun onVisible() {
        checkMain()
        val actual = process.snapshot()
        if (visibleHosts == 0 || capturing || catalogAttempted || !actual.admissionReady || actual.operations.isNotEmpty()) return
        val current = account.snapshot()
        val identity = current.identity?.takeIf { it.authenticated } ?: return
        capturing = true; catalogAttempted = true
        val future = try { process.captureOwner(identity.publicId, current.accountGeneration) }
        catch (_: Exception) { capturing = false; return }
        future.whenComplete { owner, failure -> main.post {
            capturing = false
            if (failure == null && owner != null && accountCurrent(owner) && process.snapshot().operations.isEmpty()) {
                attempt { process.openCatalog(owner, ::accountCurrent, REQUEST_MILLIS) }
            }
        } }
    }
    override fun attachVisible(): AutoCloseable {
        checkMain(); if (visibleHosts == 0) catalogAttempted = false
        visibleHosts++; onVisible()
        var closed = false
        return AutoCloseable { checkMain(); if (!closed) { closed = true; visibleHosts-- } }
    }
    fun retryVisible() { checkMain(); if (visibleHosts > 0) onVisible() }

    fun attachPicker(launch: (SharedFoldersDestinationClaim) -> Unit,
        treeLaunch: ((SafFolderPickerClaim, android.content.Intent) -> Unit)? = null,
        sourceLaunch: ((SharedFoldersSourceClaim) -> Unit)? = null): SharedFoldersPickerAttachment =
        pickerAttachments.attach(launch, treeLaunch, sourceLaunch)
    fun treeResult(claim: SafFolderPickerClaim, result: ActivityResult) {
        checkMain()
        draftAction(claim.id, { drafts.submitTree(claim, result.resultCode, result.data) }) { review ->
            if (review == null) cleanupDraft(claim.id, claim.owner)
        }
    }
    fun treeAbandoned(claim: SafFolderPickerClaim) { checkMain(); cleanupDraft(claim.id, claim.owner) }

    fun sourceResult(claim: SharedFoldersSourceClaim, result: ActivityResult) {
        checkMain()
        uploadAttempt { uploads.submitSource(claim.operationId, claim.request, result.resultCode, result.data, COPY_MILLIS) }
    }
    fun sourceAbandoned(claim: SharedFoldersSourceClaim) {
        checkMain()
        uploadAttempt { uploads.cancel(claim.operationId, claim.request.claim.owner, CLEANUP_MILLIS) }
    }

    fun destinationResult(claim: SharedFoldersDestinationClaim, result: ActivityResult) {
        checkMain()
        attempt { process.submitDestination(claim.operationId, claim.request, result.resultCode, result.data,
            COPY_MILLIS, CLEANUP_MILLIS) }
    }
    fun destinationAbandoned(claim: SharedFoldersDestinationClaim) {
        checkMain()
        attempt { process.cancel(claim.operationId, claim.request.binding.owner, CLEANUP_MILLIS) }
    }

    private fun accountCurrent(owner: SafExportOwner): Boolean {
        val current = account.snapshot()
        return current.accountGeneration == owner.accountGeneration &&
            current.identity?.let { it.authenticated && it.publicId == owner.account } == true && current.operation == null
    }
    private fun accountIdentityCurrent(owner: SafExportOwner): Boolean {
        val current = account.snapshot()
        return current.accountGeneration == owner.accountGeneration &&
            current.identity?.let { it.authenticated && it.publicId == owner.account } == true
    }
    private fun samePrincipal(first: SafExportOwner, second: SafExportOwner) = first.copy(nonce = second.nonce) == second
    private fun view(id: String): SafCopyProcessView? = process.snapshot().operations.singleOrNull { it.operationId == id }
    private fun catalogFor(owner: SafExportOwner): SafCopyProcessView? = process.snapshot().operations.singleOrNull {
        it.target == null && samePrincipal(it.owner, owner) && it.catalog != null && it.admissionOpen && !it.stopRequested &&
            it.phase == SafCopyProcessPhase.Browsing && it.controllerTasksCompleted
    }

    private fun publish() {
        checkMain()
        mutableColdRecovery.value = snapshot.coldInventory.sharedFoldersColdRecovery()
        mutableNotice.value = buildList {
            snapshot.coldInventory.sharedFoldersNotice()?.let { add(it) }
            if (uploadSnapshot.coldInventory.admissionBlocked)
                add("Earlier file additions need checking or cleanup before new files can be added.")
            if (!draftSnapshot.inventoryObserved) add("Checking earlier folder sharing...")
            if (draftSnapshot.coldDebt.isNotEmpty() || draftSnapshot.inventoryIssue != null)
                add("Earlier folder sharing needs cleanup before a new folder can be shared.")
            if (exportSnapshot.issue != null || exportSnapshot.coldReservations.isNotEmpty())
                add("Earlier folder sharing still needs cleanup. Finish that cleanup before sharing another folder.")
        }.takeIf { it.isNotEmpty() }?.joinToString(" ")
        if (publishUpload()) return
        val operations = snapshot.operations
        val selected = operations.singleOrNull { it.operationId == selectedOperation }
            ?: operations.firstOrNull { it.target != null }
            ?: operations.firstOrNull { !it.localOperationSettled() }
            ?: operations.firstOrNull()
        val exportStates = exportSnapshot.exports.map { original ->
            val projected = original.sharedFoldersHostState(revision + 1, original.record.owner.takeIf(::accountIdentityCurrent),
                "This device", "Read-only sharing").let { state ->
                    val page = state.ui.page as SharedFoldersPage.Overview
                    val own = (page.own as? SharedFolderListing.Ready<SharedFolderRow>)?.entries?.map {
                        it.copy(manageAccessAllowed = original.status == SafExportStatus.Active && original.published &&
                            !original.pendingNativeInvocation && accountCurrent(original.record.owner))
                    }
                    if (own == null) state else state.copy(ui = state.ui.copy(page = page.copy(own = SharedFolderListing.Ready(own))))
                }
            if ((original.record.id to original.record.owner) !in stoppingExports) projected else {
                val page = projected.ui.page as SharedFoldersPage.Overview
                val rows = (page.own as SharedFolderListing.Ready<SharedFolderRow>).entries.map {
                    it.copy(ownerState = SharedFolderOwnerState.StopRequested)
                }
                projected.copy(ui = projected.ui.copy(page = page.copy(own = SharedFolderListing.Ready(rows))), retainedWork = true)
            }
        }
        val retainedExport = exportStates.firstOrNull { it.hasRetainedWork }
        val ownRows = exportStates.flatMap { state ->
            ((state.ui.page as SharedFoldersPage.Overview).own as? SharedFolderListing.Ready<SharedFolderRow>)?.entries.orEmpty()
        }
        val ownListing: SharedFolderListing<SharedFolderRow> = when {
            ownRows.isNotEmpty() -> SharedFolderListing.Ready(ownRows)
            !exportSnapshot.reservationsObserved -> SharedFolderListing.Loading
            exportSnapshot.issue != null || exportSnapshot.coldReservations.isNotEmpty() -> SharedFolderListing.Failed(SharedFolderFailure.Unavailable)
            else -> SharedFolderListing.Ready(ownRows)
        }
        val originalDraft = draftSnapshot.drafts.firstOrNull {
            it.phase != SafExportDraftPhase.Settled &&
                (it.phase != SafExportDraftPhase.Published || it.id in draftCleanupRequested)
        }
        if (originalDraft != null) {
            val busy = originalDraft.id in draftBusy || originalDraft.id in draftSnapshot.busyDraftIds || originalDraft.id in draftCleanupBusy
            val ready = draftSnapshot.admissionOpen && accountCurrent(originalDraft.owner) &&
                !snapshot.coldInventory.admissionBlocked && originalDraft.id !in draftCleanupRequested
            val review = originalDraft.review
            val start = originalDraft.startReview
            val stage = if (originalDraft.id in draftCleanupRequested) SharedFolderReviewStage.Cleanup else when (originalDraft.phase) {
                SafExportDraftPhase.PickerReady, SafExportDraftPhase.PickerLaunched -> SharedFolderReviewStage.Picker
                SafExportDraftPhase.Preparing -> SharedFolderReviewStage.Preparing
                SafExportDraftPhase.Recipients -> SharedFolderReviewStage.Recipients
                SafExportDraftPhase.Review -> SharedFolderReviewStage.Confirmation
                SafExportDraftPhase.Starting -> SharedFolderReviewStage.Starting
                else -> SharedFolderReviewStage.Cleanup
            }
            val groupRows = review?.recipients?.groups.orEmpty().map { group ->
                SharedFolderGroupChoice(group.id, group.name, group.revision, group.members.map {
                    SharedFolderRecipient(it.account, group.id, "Account ${it.account.take(12)} (${it.role})")
                })
            }
            val audience = start?.audience
            val recipients = audience?.resourceGroups.orEmpty().flatMap { group -> group.members.map {
                SharedFolderRecipient(it.account, group.id, "${group.name}: ${it.account} (${it.role})")
            } }
            val page = SharedFoldersPage.Review(originalDraft.id, (start?.row ?: review?.row)?.label ?: "Selected folder",
                (start?.row ?: review?.row)?.tree ?: "Waiting for the folder picker", recipients,
                canStart = ready && start != null && stage == SharedFolderReviewStage.Confirmation && !busy,
                starting = stage == SharedFolderReviewStage.Starting,
                failure = if (originalDraft.issue != null || originalDraft.id in draftFailures) SharedFolderFailure.Unavailable else null,
                stage = stage, groups = groupRows, selectedGroupId = groupChoices[originalDraft.id],
                canReview = ready && review != null && stage == SharedFolderReviewStage.Recipients && !busy,
                canCancel = originalDraft.id !in draftCleanupBusy,
                busy = busy, linkedDevices = audience?.linkedDevices.orEmpty().map { "${it.name.ifBlank { "Device" }} (${it.id})" },
                connectedAccounts = audience?.currentlyConnectedAccounts.orEmpty(),
                remoteDeviceInventoryComplete = audience?.remoteDeviceInventoryComplete ?: false,
                policyPreview = audience?.policy?.let { policyUi("draft:${originalDraft.id}", it.audience, it.accounts, it.groups, audience.policyCurrent,
                    if (audience.policyProspective) SharedFolderPolicyPreviewKind.BeforeStart else SharedFolderPolicyPreviewKind.Current) },
                policyChoices = draftPolicyChoices(originalDraft))
            val capabilities = if (ready) setOf(SharedFoldersCapability.Start) else emptySet()
            val ui = SharedFoldersSnapshot(SharedFoldersContext(originalDraft.owner.sharedFoldersOwner(), ++revision),
                originalDraft.owner.sharedFoldersOwner().takeIf { accountIdentityCurrent(originalDraft.owner) }, page,
                if (ready) SharedFoldersAvailability.Ready else SharedFoldersAvailability.Unavailable, capabilities)
            publishState(SharedFoldersHostState(ui, capabilities, retainedWork = true)); return
        }
        val policyOwner = policySelected?.let { key -> exportSnapshot.exports.singleOrNull { it.record.id == key.first && it.record.owner == key.second } }
        if (policyOwner != null) {
            val key = checkNotNull(policySelected)
            val current = accountCurrent(policyOwner.record.owner) && policyOwner.status == SafExportStatus.Active && policyOwner.published
            val policy = policyOwner.policy
            val busy = key in policyBusy || policy?.busy == true
            val state = policy?.state
            val preview = policy?.preview
            val accounts = preview?.accounts ?: state?.accounts.orEmpty()
            val choices = policyEditorChoices(preview?.policy ?: state?.policy, accounts,
                preview?.groups ?: state?.groups.orEmpty(), policyChoices[key].orEmpty())
            val shown = if (preview != null && key !in policyDirty) policyUi("${key.first}:${checkNotNull(policy).revision}", preview.audience, preview.accounts, preview.groups, current && policy?.current == true && !busy && key !in policyFailures, SharedFolderPolicyPreviewKind.BeforeApply)
                else state?.let { policyUi("${key.first}:${policy?.revision}", it.audience, it.accounts, it.groups, current && policy?.current == true && !busy && key !in policyFailures) }
            val row = ownRows.singleOrNull { it.export == policyOwner.record.sharedFolderExport() } ?: return
            val page = SharedFoldersPage.Access(row, policy?.revision, choices, shown, busy,
                current && policy?.current == true && key !in policyFailures, preview != null && key !in policyDirty,
                policy?.issue != null || key in policyFailures)
            val capabilities = if (current) setOf(SharedFoldersCapability.ManageAccess) else emptySet()
            val ui = SharedFoldersSnapshot(SharedFoldersContext(policyOwner.record.owner.sharedFoldersOwner(), ++revision),
                policyOwner.record.owner.sharedFoldersOwner().takeIf { accountIdentityCurrent(policyOwner.record.owner) }, page,
                if (current) SharedFoldersAvailability.Ready else SharedFoldersAvailability.Unavailable, capabilities)
            publishState(SharedFoldersHostState(ui, capabilities, retainedWork = true));return
        }
        if (selected == null) {
            if (retainedExport == null) { mutableBinding.value = null; return }
            val manage = ownRows.any { it.manageAccessAllowed }
            val capabilities = retainedExport.capabilities + if (manage) setOf(SharedFoldersCapability.ManageAccess) else emptySet()
            val value = retainedExport.copy(capabilities = capabilities, ui = retainedExport.ui.copy(
                context = retainedExport.ui.context.copy(revision = ++revision),
                availability = if (manage) SharedFoldersAvailability.Ready else retainedExport.ui.availability,
                capabilities = capabilities,
                page = SharedFoldersPage.Overview(ownListing, SharedFolderListing.Failed(SharedFolderFailure.Unavailable))))
            publishState(value); return
        }
        selectedOperation = selected.operationId
        val context = SharedFoldersContext(selected.owner.sharedFoldersOwner(), ++revision)
        val current = accountCurrent(selected.owner) && !snapshot.coldInventory.admissionBlocked
        val idle = selected.controllerTasksCompleted && selected.phase == SafCopyProcessPhase.Browsing && selected.admissionOpen
        val capabilities = mutableSetOf<SharedFoldersCapability>()
        if (current && ownRows.any { it.manageAccessAllowed }) capabilities += SharedFoldersCapability.ManageAccess
        val page: SharedFoldersPage
        if (selected.target == null) {
            val typed = selected.catalog
            val settled = selected.localOperationSettled()
            if (current && (idle && typed != null || settled)) capabilities += SharedFoldersCapability.Browse
            if (current && idle && typed != null && !capturing && uploadSnapshot.admissionReady &&
                uploadSnapshot.operations.isEmpty() && picker?.sourceLaunch != null) capabilities += SharedFoldersCapability.CheckAdditions
            if (current && draftSnapshot.admissionOpen && !preparingFolder && !draftSnapshot.capturePending &&
                draftSnapshot.drafts.none { it.phase !in setOf(SafExportDraftPhase.Published, SafExportDraftPhase.Settled) } &&
                picker?.treeLaunch != null) capabilities += SharedFoldersCapability.Start
            val work = selected.sharedFolderCatalogWork()
            page = SharedFoldersPage.Overview(
                ownListing,
                when {
                    work != null && !work.needsCleanup -> SharedFolderListing.Loading
                    work?.needsCleanup == true -> SharedFolderListing.Failed(SharedFolderFailure.Unavailable)
                    settled -> SharedFolderListing.Ready(emptyList())
                    typed != null -> SharedFolderListing.Ready(typed.sharedFolderRows())
                    else -> SharedFolderListing.Failed(SharedFolderFailure.Unavailable)
                }, work,
            )
        } else {
            val target = checkNotNull(selected.target)
            val display = directories.getOrPut(selected.operationId) {
                val name = operations.filter { it.target == null }.flatMap { it.catalog?.rows.orEmpty() }
                    .singleOrNull { it.target == target }?.displayName ?: "Shared folder"
                DirectoryState(SharedFolderRow(target.sharedFolderExport(), name, null,
                    "Read-only access from this account", browseAllowed = true), SharedFolderDirectory("root", name))
            }
            if (current && catalogFor(selected.owner) != null && idle && !display.reading) {
                capabilities += SharedFoldersCapability.Browse
                if (selected.context != null && selected.pickerRequest == null && selected.browseReply == null &&
                    display.entries is SharedFolderListing.Ready<*> && picker != null) capabilities += SharedFoldersCapability.SaveCopy
            }
            var status = selected.sharedFolderBrowseStatus(display.reading)
            val copy = try { selected.sharedFolderCopy() } catch (_: Exception) {
                // A malformed correspondence is not a completed copy. Preserve the original for cleanup.
                if (quarantined.add(selected.operationId)) process.invalidate(selected.owner)
                status = SharedFolderBrowseStatus.Uncertain
                null
            }
            page = SharedFoldersPage.Browse(display.row, display.directory, display.parents.lastOrNull(),
                display.entries, display.cursor, copy, status, selected.operationId)
        }
        val ui = SharedFoldersSnapshot(context, selected.owner.sharedFoldersOwner().takeIf { accountIdentityCurrent(selected.owner) }, page,
            if (capabilities.isNotEmpty()) SharedFoldersAvailability.Ready else SharedFoldersAvailability.Unavailable, capabilities)
        val next = SharedFoldersHostState(ui, capabilities, retainedWork = operations.any { !it.localOperationSettled() } ||
            retainedExport != null || !exportSnapshot.reservationsObserved || exportSnapshot.coldReservations.isNotEmpty() || exportSnapshot.issue != null)
        publishState(next)
    }
    private fun draftPolicyChoices(draft: SafExportDraftView): List<SharedFolderPolicyChoiceUi> {
        val review = draft.review ?: return emptyList()
        val group = groupChoices[draft.id]?.let { id -> review.recipients.groups.singleOrNull { it.id == id } }
        val accounts = listOf(draft.owner.account) + group?.members.orEmpty().map { it.account }
        val edits = draftPolicyEdits[draft.id].orEmpty()
        return listOf(SharedFolderPolicyChoiceUi(POLICY_READ_CEILING, "Allow reading this folder", edits[POLICY_READ_CEILING] ?: true)) +
            accounts.distinct().map { SharedFolderPolicyChoiceUi(it, if (it == draft.owner.account) "My linked devices" else null,
                edits[it] ?: (it == draft.owner.account)) } + listOfNotNull(group?.let { SharedFolderPolicyChoiceUi("group:${it.id}", "Group: ${it.name}", edits["group:${it.id}"] ?: true) })
    }
    private fun requestedPolicy(choices: List<SharedFolderPolicyChoiceUi>) = editedFolderPolicy(null, choices)
    private fun policyUi(id: String, rows: List<FolderPolicyEffectiveAccount>, accounts: List<FolderPolicyAccount>,
        groups: List<FolderAudienceGroup>, current: Boolean, kind: SharedFolderPolicyPreviewKind = SharedFolderPolicyPreviewKind.Current) = SharedFolderPolicyPreviewUi(id, current, rows.map { row ->
        SharedFolderPolicyAccountUi(row.account, accounts.singleOrNull { it.account == row.account }?.let { if (it.isLocal) "My linked devices" else it.displayName },
            row.requested.read, row.requested.write, row.effective.read, row.effective.write, row.sources.map { grant ->
                when (val principal = grant.principal) {
                    is FolderPolicyPrincipal.Account -> accounts.singleOrNull { it.account == principal.account }?.displayName ?: principal.account
                    is FolderPolicyPrincipal.Group -> groups.singleOrNull { it.id == principal.groupId }?.name ?: principal.groupId
                }
            })
    }, false, kind)
    private fun policyAction(original: SafExportRuntimeView, call: () -> CompletableFuture<SafExportRuntimeView>, clearChoices: Boolean = false, acceptPreview: Boolean = false) {
        val key = original.record.id to original.record.owner
        if (!policyBusy.add(key)) return
        publish()
        try {
            call().whenComplete { result, failure -> main.post {
                policyBusy.remove(key)
                if (failure == null && result != null && result.record.owner == key.second && result.record.id == key.first) {
                    policyFailures.remove(key)
                    if (clearChoices) { policyChoices.remove(key);policyDirty.remove(key) }
                    if (acceptPreview && result.policy?.let { it.current && it.preview != null } == true) {
                        policyChoices.remove(key);policyDirty.remove(key)
                    }
                } else policyFailures.add(key)
                exportSnapshot = exports.currentView();publish()
            } }
        } catch (_: Exception) { policyBusy.remove(key);policyFailures.add(key);exportSnapshot = exports.currentView();publish() }
    }
    private fun policyDispatch(intent: SharedFoldersIntent, page: SharedFoldersPage): Boolean {
        if (intent is SharedFoldersIntent.ManageAccess) {
            val original = exportSnapshot.exports.singleOrNull { it.record.sharedFolderExport() == intent.export } ?: return true
            if (!accountCurrent(original.record.owner)) return true
            val key = original.record.id to original.record.owner
            policySelected = key;policyChoices.remove(key);policyDirty.remove(key);policyFailures.remove(key)
            policyAction(original, { exports.getPolicyOriginal(key.first, key.second) });return true
        }
        if (page !is SharedFoldersPage.Access) return false
        val key = policySelected ?: return true
        val original = exportSnapshot.exports.singleOrNull { it.record.id == key.first && it.record.owner == key.second } ?: return true
        when (intent) {
            is SharedFoldersIntent.ClosePolicy -> { policySelected = null;publish() }
            is SharedFoldersIntent.SelectPolicyRead -> {
                policyChoices[key] = policyChoices[key].orEmpty() + (intent.accountId to intent.read)
                policyDirty.add(key);publish()
            }
            is SharedFoldersIntent.RefreshPolicy -> policyAction(original, { exports.getPolicyOriginal(key.first, key.second) }, true)
            is SharedFoldersIntent.PreviewPolicy -> {
                val policy = try { editedFolderPolicy(original.policy?.preview?.policy ?: original.policy?.state?.policy, page.choices) }
                    catch (_: IllegalArgumentException) { mutableNotice.value = "Too many access rules. Remove a rule before adding another.";return true }
                policyAction(original, { exports.previewPolicyOriginal(key.first, key.second, intent.policyRevision, policy) }, acceptPreview = true)
            }
            is SharedFoldersIntent.ApplyPolicy -> policyAction(original, { exports.applyPolicyOriginal(key.first, key.second, intent.policyRevision) }, true)
            else -> return false
        }
        return true
    }
    private fun publishState(next: SharedFoldersHostState) {
        val old = mutableBinding.value as? Bound
        if (old == null) mutableBinding.value = Bound(next) else old.state.value = next
    }

    private fun dispatch(intent: SharedFoldersIntent) {
        checkMain()
        val rendered = binding.value?.state?.value ?: return
        if (!rendered.ui.accepts(intent)) return
        if (uploadDispatch(intent, rendered.ui.page)) return
        if (policyDispatch(intent, rendered.ui.page)) return
        when (intent) {
            is SharedFoldersIntent.SelectFolder -> { selectFolder(); return }
            is SharedFoldersIntent.SelectRecipient -> {
                val original = originalDraft(intent.draftId, intent.context) ?: return
                val review = original.review ?: return
                if (intent.groupId != null && review.recipients.groups.count { it.id == intent.groupId } != 1) return
                groupChoices[original.id] = intent.groupId;draftPolicyEdits.remove(original.id); publish(); return
            }
            is SharedFoldersIntent.SelectDraftPolicyRead -> {
                val original = originalDraft(intent.draftId, intent.context) ?: return
                if (draftPolicyChoices(original).none { it.accountId == intent.accountId }) return
                draftPolicyEdits[original.id] = draftPolicyEdits[original.id].orEmpty() + (intent.accountId to intent.read)
                publish();return
            }
            is SharedFoldersIntent.ReviewRecipients -> {
                val original = originalDraft(intent.draftId, intent.context) ?: return
                val review = original.review ?: return
                val selected = groupChoices[original.id]
                val group = if (selected == null) null else review.recipients.groups.singleOrNull { it.id == selected } ?: return
                val policy = try { requestedPolicy(draftPolicyChoices(original)) }
                    catch (_: IllegalArgumentException) { mutableNotice.value = "Too many access rules. Remove a rule before adding another.";return }
                draftAction(original.id, { drafts.reviewRecipients(review, group, policy) }); return
            }
            is SharedFoldersIntent.Start -> {
                val original = originalDraft(intent.draftId, intent.context) ?: return
                val review = original.startReview ?: return
                draftAction(original.id, { drafts.start(review) }); return
            }
            is SharedFoldersIntent.CancelDraft -> {
                val original = originalDraft(intent.draftId, intent.context) ?: return
                cleanupDraft(original.id, original.owner); return
            }
            else -> Unit
        }
        if (intent is SharedFoldersIntent.Stop || intent is SharedFoldersIntent.FinishSharingCleanup) {
            val export = when (intent) {
                is SharedFoldersIntent.Stop -> intent.export
                is SharedFoldersIntent.FinishSharingCleanup -> intent.export
                else -> error("Handled above")
            }
            val original = exportSnapshot.exports.singleOrNull { it.record.sharedFolderExport() == export } ?: return
            drafts.currentView().drafts.singleOrNull {
                it.localRuntimeId == original.record.id && it.owner == original.record.owner
            }?.let { cleanupDraft(it.id, it.owner); return }
            val key = original.record.id to original.record.owner
            if (!stoppingExports.add(key)) return
            publish()
            try {
                exports.stopOriginal(original.record.id, original.record.owner).whenComplete { _, _ -> main.post {
                    stoppingExports.remove(key); exportSnapshot = exports.currentView(); publish()
                } }
            } catch (_: Exception) { stoppingExports.remove(key); exportSnapshot = exports.currentView(); publish() }
            return
        }
        val selected = view(checkNotNull(selectedOperation)) ?: return
        if (selected.owner.sharedFoldersOwner() != intent.context.owner) return
        when (intent) {
            is SharedFoldersIntent.Refresh -> {
                if (selected.target != null) return
                if (selected.localOperationSettled()) {
                    if (!dismissOriginal(selected)) return
                    selectedOperation = null; snapshot = process.snapshot(); publish(); catalogAttempted = false; onVisible()
                } else attempt { process.refreshCatalog(selected.operationId, selected.owner, REQUEST_MILLIS) }
            }
            is SharedFoldersIntent.Browse -> openBrowse(selected, intent)
            is SharedFoldersIntent.ListDirectory -> list(selected, intent.directory, intent.cursor)
            is SharedFoldersIntent.ChooseCopyDestination -> chooseCopy(selected, intent)
            is SharedFoldersIntent.Back -> {
                if (selected.localOperationSettled()) returnToCatalog(selected)
                else attempt({ process.cancel(selected.operationId, selected.owner, CLEANUP_MILLIS) }) { final ->
                    if (final.localOperationSettled()) returnToCatalog(final)
                }
            }
            is SharedFoldersIntent.CancelCopy -> attempt { process.cancel(intent.operationId, selected.owner, CLEANUP_MILLIS) }
            is SharedFoldersIntent.ReconcileCopy, is SharedFoldersIntent.FinishBrowsingCleanup ->
                attempt { process.reconcile(selected.operationId, selected.owner, CLEANUP_MILLIS) }
            is SharedFoldersIntent.DismissCopy -> returnToCatalog(selected)
            is SharedFoldersIntent.FinishCatalogCleanup -> attempt({ process.reconcile(intent.operationId, selected.owner, CLEANUP_MILLIS) }, ::finishCatalog)
            is SharedFoldersIntent.CancelCatalog -> attempt({ process.cancel(intent.operationId, selected.owner, CLEANUP_MILLIS) }, ::finishCatalog)
            // Start actions were handled with their original draft before requester dispatch.
            is SharedFoldersIntent.CheckFileAdditions, is SharedFoldersIntent.ListUploadDirectory,
            is SharedFoldersIntent.ChooseUploadSource, is SharedFoldersIntent.ConfirmUpload,
            is SharedFoldersIntent.CancelUpload, is SharedFoldersIntent.ReconcileUpload, is SharedFoldersIntent.DismissUpload,
            is SharedFoldersIntent.SelectFolder, is SharedFoldersIntent.SelectRecipient, is SharedFoldersIntent.ReviewRecipients,
            is SharedFoldersIntent.Start, is SharedFoldersIntent.CancelDraft,
            is SharedFoldersIntent.Stop, is SharedFoldersIntent.FinishSharingCleanup,
            is SharedFoldersIntent.SelectDraftPolicyRead, is SharedFoldersIntent.ManageAccess,
            is SharedFoldersIntent.SelectPolicyRead, is SharedFoldersIntent.PreviewPolicy,
            is SharedFoldersIntent.ApplyPolicy, is SharedFoldersIntent.RefreshPolicy, is SharedFoldersIntent.ClosePolicy -> Unit
        }
    }

    private fun uploadView(id: String) = uploads.snapshot().operations.singleOrNull { it.operationId == id }

    private fun publishUpload(): Boolean {
        val original = uploadSnapshot.operations.singleOrNull { it.operationId == selectedUpload }
            ?: uploadSnapshot.operations.firstOrNull() ?: return false
        selectedUpload = original.operationId
        val display = uploadDirectories.getOrPut(original.operationId) {
            val name = snapshot.operations.flatMap { it.catalog?.rows.orEmpty() }
                .singleOrNull { it.target == original.target }?.displayName ?: "Shared folder"
            DirectoryState(SharedFolderRow(original.target.sharedFolderExport(), name, null,
                "File additions use a separate checked connection"), SharedFolderDirectory("root", name))
        }
        val work = original.sharedFolderUploadWork().let {
            it.copy(canPrepareSource = it.canPrepareSource && !display.reading && picker?.sourceLaunch != null,
                canConfirm = it.canConfirm && !display.reading, busy = it.busy || display.reading)
        }
        val current = accountCurrent(original.owner) && !uploadSnapshot.coldInventory.admissionBlocked
        val caps = if (current && original.admissionOpen && original.capabilities != null)
            setOf(SharedFoldersCapability.AddFiles) else emptySet()
        val ui = SharedFoldersSnapshot(SharedFoldersContext(original.owner.sharedFoldersOwner(), ++revision),
            original.owner.sharedFoldersOwner().takeIf { accountIdentityCurrent(original.owner) },
            SharedFoldersPage.Upload(display.row, display.directory, display.parents.lastOrNull(), display.entries, display.cursor, work),
            if (caps.isEmpty()) SharedFoldersAvailability.Unavailable else SharedFoldersAvailability.Ready, caps)
        publishState(SharedFoldersHostState(ui, caps, retainedWork = true))
        return true
    }

    private fun uploadDispatch(intent: SharedFoldersIntent, page: SharedFoldersPage): Boolean {
        if (intent is SharedFoldersIntent.CheckFileAdditions) {
            val catalog = snapshot.operations.singleOrNull { it.target == null && it.owner.sharedFoldersOwner() == intent.context.owner }
                ?: return true
            openUpload(catalog, intent.export); return true
        }
        if (page !is SharedFoldersPage.Upload) return false
        val original = uploadView(page.work.operationId) ?: return true
        if (original.owner.sharedFoldersOwner() != intent.context.owner || original.target.sharedFolderExport() != page.share.export) return true
        when (intent) {
            is SharedFoldersIntent.ListUploadDirectory -> {
                if (original.revision != intent.operationRevision) return true
                listUpload(original, intent.directory, intent.cursor)
            }
            is SharedFoldersIntent.ChooseUploadSource -> chooseUploadSource(original, intent)
            is SharedFoldersIntent.ConfirmUpload -> {
                val request = original.pickerRequest ?: return true
                if (original.revision != intent.operationRevision || request.claim.pickerId != intent.pickerId || !original.canConfirm) return true
                uploadAttempt { uploads.confirmUpload(original.operationId, request, original.revision, COPY_MILLIS) }
            }
            is SharedFoldersIntent.CancelUpload -> uploadAttempt { uploads.cancel(original.operationId, original.owner, CLEANUP_MILLIS) }
            is SharedFoldersIntent.ReconcileUpload -> uploadAttempt { uploads.reconcile(original.operationId, original.owner, CLEANUP_MILLIS) }
            is SharedFoldersIntent.DismissUpload -> {
                if (!original.canDismiss) return true
                try {
                    if (uploads.dismiss(original.operationId, original.owner, original.revision)) {
                        uploadDirectories.remove(original.operationId); selectedUpload = null
                    }
                } catch (_: Exception) { /* Original work stays reachable. */ }
                uploadSnapshot = uploads.snapshot(); publish()
            }
            else -> Unit
        }
        return true
    }

    private fun openUpload(catalog: SafCopyProcessView, export: SharedFolderExport) {
        val observed = catalog.catalog ?: return
        val row = observed.rows.singleOrNull { it.target.sharedFolderExport() == export } ?: return
        if (capturing || !accountCurrent(catalog.owner) || !uploads.snapshot().admissionReady || uploads.snapshot().operations.isNotEmpty()) return
        capturing = true; publish()
        val capture = try { process.captureOwner(catalog.owner.account, catalog.owner.accountGeneration) }
            catch (_: Exception) { capturing = false; publish(); return }
        capture.whenComplete { owner, failure -> main.post {
            capturing = false
            val still = view(catalog.operationId)
            if (failure != null || owner == null || still == null || !samePrincipal(owner, catalog.owner) ||
                still.revision != catalog.revision || still.catalog != observed || !accountCurrent(owner)) { publish(); return@post }
            val admissible: (SafExportOwner) -> Boolean = { checked ->
                accountCurrent(checked) && samePrincipal(checked, catalog.owner) && view(catalog.operationId)?.let {
                    !it.stopRequested && it.admissionOpen && it.phase == SafCopyProcessPhase.Browsing && it.catalog == observed &&
                        it.catalog?.rows?.any { candidate -> candidate.target == row.target } == true
                } == true
            }
            selectedUpload = owner.nonce
            uploadDirectories[owner.nonce] = DirectoryState(SharedFolderRow(export, row.displayName, null,
                "File additions use a separate checked connection"), SharedFolderDirectory("root", row.displayName))
            uploadAttempt({ uploads.openOriginal(owner, row.target, admissible, REQUEST_MILLIS) }) { opened ->
                if (opened.phase == SafUploadProcessPhase.Browsing && opened.controllerTasksCompleted && opened.context != null)
                    listUpload(opened, "root", null)
            }
        } }
    }

    private fun listUpload(original: SafUploadProcessView, directory: String, cursor: String?) {
        val context = original.context ?: return
        val display = uploadDirectories[original.operationId] ?: return
        val oldDirectory = display.directory
        val destination = when {
            directory == oldDirectory.handle -> oldDirectory
            directory == display.parents.lastOrNull()?.handle -> checkNotNull(display.parents.lastOrNull())
            else -> (display.entries as? SharedFolderListing.Ready<SharedFolderEntry>)?.entries?.singleOrNull {
                it.handle == directory && it.directory }?.let { SharedFolderDirectory(it.handle, it.name) } ?: return
        }
        val previousEntries = (display.entries as? SharedFolderListing.Ready<SharedFolderEntry>)?.entries.orEmpty()
        display.reading = true; publish()
        uploadAttempt({ uploads.list(original.operationId, context, directory, cursor, original.revision, REQUEST_MILLIS) }, { completed ->
            display.reading = false
            val result = completed.page
            if (completed.context != context || completed.phase != SafUploadProcessPhase.Browsing || result == null || result.parent != directory) {
                display.entries = SharedFolderListing.Failed(SharedFolderFailure.Unavailable); publish(); return@uploadAttempt
            }
            val entries = result.entries.map { SharedFolderEntry(it.handle, it.name, it.directory, if (it.directory) null else it.size) }
            val merged = if (cursor == null) entries else previousEntries + entries
            if (merged.size > 4096 || merged.map { it.handle }.toSet().size != merged.size) {
                display.entries = SharedFolderListing.Failed(SharedFolderFailure.Changed)
                uploadAttempt { uploads.cancel(original.operationId, original.owner, CLEANUP_MILLIS) }; return@uploadAttempt
            }
            if (destination.handle != oldDirectory.handle) {
                if (destination.handle == display.parents.lastOrNull()?.handle) display.parents.removeAt(display.parents.lastIndex)
                else display.parents += oldDirectory
            }
            display.directory = destination; display.entries = SharedFolderListing.Ready(merged); display.cursor = result.nextCursor
            publish()
        }, failed = { display.reading = false; publish() })
    }

    private fun chooseUploadSource(original: SafUploadProcessView, intent: SharedFoldersIntent.ChooseUploadSource) {
        val context = original.context ?: return
        val attached = picker?.takeIf { it.sourceLaunch != null } ?: return
        if (original.revision != intent.operationRevision || !original.canPrepareSource) return
        uploadAttempt({ uploads.prepareSource(original.operationId, context, intent.directory, intent.newName, original.revision, REQUEST_MILLIS) }) { prepared ->
            val request = prepared.pickerRequest ?: return@uploadAttempt
            if (prepared.context != context || prepared.phase != SafUploadProcessPhase.AwaitingSource || picker !== attached) {
                uploadAttempt { uploads.cancel(original.operationId, original.owner, CLEANUP_MILLIS) }; return@uploadAttempt
            }
            uploadAttempt({ uploads.claimPicker(original.operationId, request, REQUEST_MILLIS) }) { claimed ->
                val live = uploadView(original.operationId)
                if (claimed.pickerRequest !== request || live == null || live.pickerRequest !== request || live.context != context ||
                    !live.pickerLaunchClaimed || live.resultSubmitted || !live.admissionOpen || picker !== attached || !accountCurrent(original.owner)) {
                    uploadAttempt { uploads.cancel(original.operationId, original.owner, CLEANUP_MILLIS) }; return@uploadAttempt
                }
                try { checkNotNull(attached.sourceLaunch)(SharedFoldersSourceClaim(original.operationId, request)) }
                catch (_: Exception) { uploadAttempt { uploads.cancel(original.operationId, original.owner, CLEANUP_MILLIS) } }
            }
        }
    }

    private fun uploadAttempt(action: () -> CompletableFuture<SafUploadProcessView>) = uploadAttempt(action, {})
    private fun uploadAttempt(action: () -> CompletableFuture<SafUploadProcessView>, done: (SafUploadProcessView) -> Unit) =
        uploadAttempt(action, done, {})
    private fun uploadAttempt(action: () -> CompletableFuture<SafUploadProcessView>, done: (SafUploadProcessView) -> Unit,
        failed: () -> Unit) {
        checkMain()
        val future = try { action() } catch (_: Exception) {
            uploadSnapshot = uploads.snapshot(); failed(); publish(); return
        }
        uploadSnapshot = uploads.snapshot(); publish()
        future.whenComplete { result, _ -> main.post {
            uploadSnapshot = uploads.snapshot(); publish()
            if (result != null) {
                try { done(result) } catch (_: Exception) { failed(); uploadSnapshot = uploads.snapshot(); publish() }
            } else { failed(); publish() }
        } }
    }

    private fun originalDraft(id: String, context: SharedFoldersContext): SafExportDraftView? =
        drafts.currentView().drafts.singleOrNull { it.id == id && it.owner.sharedFoldersOwner() == context.owner }

    private fun selectFolder() {
        val attached = picker?.takeIf { it.treeLaunch != null } ?: return
        val current = account.snapshot()
        val identity = current.identity?.takeIf { it.authenticated } ?: return
        if (preparingFolder || !drafts.currentView().admissionOpen) return
        preparingFolder = true; publish()
        val future = try { drafts.preparePicker(identity.publicId, current.accountGeneration, "Shared folder") }
        catch (_: Exception) { preparingFolder = false; draftSnapshot = drafts.currentView(); publish(); return }
        future.whenComplete { claim, failure -> main.post {
            preparingFolder = false; draftSnapshot = drafts.currentView(); publish()
            if (failure == null && claim != null) {
                if (!accountCurrent(claim.owner) || picker !== attached) cleanupDraft(claim.id, claim.owner)
                else draftAction(claim.id, { drafts.claimPicker(claim) }) { intent ->
                    val live = drafts.currentView()
                    val row = live.drafts.singleOrNull { it.id == claim.id && it.owner == claim.owner }
                    if (intent == null || row?.phase != SafExportDraftPhase.PickerLaunched || !live.admissionOpen ||
                        !accountCurrent(claim.owner) || picker !== attached || claim.id in draftCleanupRequested) cleanupDraft(claim.id, claim.owner)
                    else try { checkNotNull(attached.treeLaunch)(claim, intent) }
                    catch (_: Exception) { cleanupDraft(claim.id, claim.owner) }
                }
            }
        } }
    }
    private fun cleanupDraft(id: String, owner: SafExportOwner) {
        if (!draftCleanupBusy.add(id)) return
        draftCleanupRequested.add(id); publish()
        // Cleanup closes original admission immediately, then joins an in-flight Review/Start.
        // It must not be blocked by the very action whose cleanup the user requested.
        val future = try { drafts.cleanupOriginal(id, owner) } catch (_: Exception) {
            draftCleanupBusy.remove(id); draftFailures.add(id); draftSnapshot = drafts.currentView(); publish(); return
        }
        future.whenComplete { _, failure -> main.post {
            draftCleanupBusy.remove(id)
            if (failure != null) draftFailures.add(id)
            draftSnapshot = drafts.currentView(); exportSnapshot = exports.currentView(); publish()
        } }
    }
    private fun <T> draftAction(id: String, action: () -> CompletableFuture<T>, done: (T?) -> Unit = {}) {
        if (id in draftCleanupRequested || !draftBusy.add(id)) return
        publish()
        val future = try { action() } catch (_: Exception) {
            draftBusy.remove(id); draftFailures.add(id); draftSnapshot = drafts.currentView(); publish(); return
        }
        future.whenComplete { value, failure -> main.post {
            draftBusy.remove(id); draftSnapshot = drafts.currentView(); exportSnapshot = exports.currentView()
            if (failure != null) draftFailures.add(id)
            publish()
            if (failure == null) try { done(value) } catch (_: Exception) {
                draftFailures.add(id); publish()
            }
        } }
    }

    private fun openBrowse(catalog: SafCopyProcessView, intent: SharedFoldersIntent.Browse) {
        val observed = catalog.catalog ?: return
        val row = observed.rows.singleOrNull { it.target.sharedFolderExport() == intent.export } ?: return
        if (capturing || !accountCurrent(catalog.owner)) return
        capturing = true
        val capture = try { process.captureOwner(catalog.owner.account, catalog.owner.accountGeneration) }
        catch (_: Exception) { capturing = false; return }
        capture.whenComplete { original, failure -> main.post {
            capturing = false
            val still = view(catalog.operationId)
            if (failure != null || original == null || still == null || !samePrincipal(original, catalog.owner) ||
                still.revision != catalog.revision || still.catalog != observed || !accountCurrent(original)) return@post
            val admissible: (SafExportOwner) -> Boolean = { checked ->
                accountCurrent(checked) && samePrincipal(checked, catalog.owner) && view(catalog.operationId)?.let {
                    !it.stopRequested && it.admissionOpen && it.phase == SafCopyProcessPhase.Browsing && it.catalog == observed &&
                        it.catalog?.rows?.any { candidate -> candidate.target == row.target } == true
                } == true
            }
            selectedOperation = original.nonce
            directories[original.nonce] = DirectoryState(
                SharedFolderRow(row.target.sharedFolderExport(), row.displayName, null, "Read-only access from this account", browseAllowed = true),
                SharedFolderDirectory("root", row.displayName))
            attempt({ process.openOriginal(original, row.target, admissible, REQUEST_MILLIS) }) { opened ->
                if (opened.phase == SafCopyProcessPhase.Browsing && opened.controllerTasksCompleted && opened.context != null)
                    list(opened, "root", null)
            }
        } }
    }

    private fun list(original: SafCopyProcessView, directory: String, cursor: String?) {
        val context = original.context ?: return
        val display = directories[original.operationId] ?: return
        val oldDirectory = display.directory
        val nextDirectory = when {
            directory == oldDirectory.handle -> oldDirectory
            directory == display.parents.lastOrNull()?.handle -> checkNotNull(display.parents.lastOrNull())
            else -> (display.entries as? SharedFolderListing.Ready<SharedFolderEntry>)?.entries?.singleOrNull {
                it.handle == directory && it.directory }?.let { SharedFolderDirectory(it.handle, it.name) } ?: return
        }
        val oldEntries = (display.entries as? SharedFolderListing.Ready<SharedFolderEntry>)?.entries.orEmpty()
        display.reading = true; publish()
        val operation = JSONObject().put("kind", "browse").put("operation", JSONObject().put("kind", "list")
            .put("directory", directory).put("cursor", cursor ?: JSONObject.NULL))
        attempt({ process.browse(original.operationId, context, operation, REQUEST_MILLIS) }) { completed ->
            val reply = completed.browseReply
            if (completed.context != context || reply == null || completed.phase != SafCopyProcessPhase.Browsing) {
                display.reading = false; publish(); return@attempt
            }
            val decoded = try { reply.sharedFolderPage(cursor) } catch (_: Exception) {
                display.reading = false
                attempt { process.cancel(original.operationId, original.owner, CLEANUP_MILLIS) }
                return@attempt
            }
            if (cursor != null && decoded.entries is SharedFolderListing.Ready) {
                val appended = oldEntries + decoded.entries.entries
                if (appended.map { it.handle }.toSet().size != appended.size || appended.size > 4096) {
                    display.reading = false; attempt { process.cancel(original.operationId, original.owner, CLEANUP_MILLIS) }; return@attempt
                }
                display.entries = SharedFolderListing.Ready(appended)
            } else display.entries = decoded.entries
            if (directory != oldDirectory.handle) {
                if (directory == display.parents.lastOrNull()?.handle) display.parents.removeAt(display.parents.lastIndex)
                else display.parents += oldDirectory
            }
            display.directory = nextDirectory; display.cursor = decoded.nextCursor
            publish() // The exact complete result is consumed before its original acknowledgement.
            attempt({ process.acknowledgeBrowse(original.operationId, context, reply.requestId, REQUEST_MILLIS) }) {
                display.reading = false; publish()
            }
        }
    }

    private fun chooseCopy(original: SafCopyProcessView, intent: SharedFoldersIntent.ChooseCopyDestination) {
        val attached = picker ?: return
        val context = original.context ?: return
        val display = directories[original.operationId] ?: return
        val file = (display.entries as? SharedFolderListing.Ready<SharedFolderEntry>)?.entries
            ?.singleOrNull { it.handle == intent.file && !it.directory } ?: return
        attempt({ process.prepareCopy(original.operationId, context, original.revision, intent.directory, file.handle,
            "application/octet-stream", file.name, REQUEST_MILLIS) }) { prepared ->
            val request = prepared.pickerRequest ?: return@attempt
            if (prepared.phase != SafCopyProcessPhase.AwaitingDestination || picker !== attached) {
                attempt { process.cancel(original.operationId, original.owner, CLEANUP_MILLIS) }; return@attempt
            }
            attempt({ process.claimPicker(original.operationId, request, REQUEST_MILLIS) }) { claimed ->
                val live = view(original.operationId)
                if (claimed.pickerRequest != request || live == null || live.owner != original.owner || live.context != context ||
                    live.pickerRequest != request || !live.pickerLaunchClaimed || live.resultSubmitted ||
                    !live.admissionOpen || live.stopRequested || !live.controllerTasksCompleted || !accountCurrent(original.owner) ||
                    live.phase != SafCopyProcessPhase.AwaitingDestination || picker !== attached) {
                    attempt { process.cancel(original.operationId, original.owner, CLEANUP_MILLIS) }
                } else {
                    try { attached.launch(SharedFoldersDestinationClaim(original.operationId, request)) }
                    catch (_: Exception) { attempt { process.cancel(original.operationId, original.owner, CLEANUP_MILLIS) } }
                }
            }
        }
    }

    private fun returnToCatalog(original: SafCopyProcessView) {
        if (!dismissOriginal(original)) return
        directories.remove(original.operationId)
        selectedOperation = process.snapshot().operations.firstOrNull { it.target == null }?.operationId
        snapshot = process.snapshot(); publish()
    }
    private fun finishCatalog(original: SafCopyProcessView) {
        if (!dismissOriginal(original)) return
        selectedOperation = null; snapshot = process.snapshot(); publish()
        // A subsequent Files entry may open a new catalog; cleanup itself never reopens one.
    }
    private fun dismissOriginal(original: SafCopyProcessView): Boolean {
        val live = view(original.operationId)?.takeIf { it.owner == original.owner } ?: return false
        if (!live.localOperationSettled()) return false
        return try { process.dismiss(live.operationId, live.owner, live.revision) }
        catch (_: Exception) { snapshot = process.snapshot(); publish(); false }
    }
    private fun attempt(action: () -> CompletableFuture<SafCopyProcessView>) = attempt(action, {})
    private fun attempt(action: () -> CompletableFuture<SafCopyProcessView>, done: (SafCopyProcessView) -> Unit) {
        checkMain()
        val future = try { action() } catch (_: Exception) { snapshot = process.snapshot(); publish(); return }
        future.whenComplete { result, _ -> main.post {
            snapshot = process.snapshot(); publish()
            if (result != null) {
                try { done(result) } catch (_: Exception) { snapshot = process.snapshot(); publish() }
            }
        } }
    }
    private fun checkMain() = check(Looper.myLooper() == Looper.getMainLooper())

    companion object {
        private const val REQUEST_MILLIS = 15_000L
        private const val CLEANUP_MILLIS = 15_000L
        private const val COPY_MILLIS = 120_000L
        private var instance: SharedFoldersController? = null
        private var filesPath: String? = null
        @Synchronized fun get(application: CenteralApplication): SharedFoldersController {
            check(Looper.myLooper() == Looper.getMainLooper())
            instance?.let { check(filesPath == application.filesDir.absolutePath); return it }
            return SharedFoldersController(application).also { instance = it; filesPath = application.filesDir.absolutePath }
        }
    }
}
