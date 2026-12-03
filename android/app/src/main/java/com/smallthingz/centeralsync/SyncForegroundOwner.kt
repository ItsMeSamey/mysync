package com.smallthingz.centeralsync

import android.content.Context
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.util.UUID

internal sealed interface SyncForegroundAction {
    data object RefreshAndSync : SyncForegroundAction
    data object RefreshSharing : SyncForegroundAction
    data class SyncOne(val id: String) : SyncForegroundAction
    data class RefreshCompletedPeers(val set: SyncSet) : SyncForegroundAction
    data class CheckCompletedPeer(val set: SyncSet, val target: NativeFolderPeerTarget) : SyncForegroundAction
    data class SetMode(val expectedSet: SyncSet, val mode: SyncMode) : SyncForegroundAction
    data class SetEnabled(val expectedSet: SyncSet, val enabled: Boolean) : SyncForegroundAction
    data class ReviewSharing(val expectedSet: SyncSet, val groupId: String) : SyncForegroundAction
    data class ReviewGroupSharing(val expectedSet: SyncSet, val groupId: String, val isRevocation: Boolean) : SyncForegroundAction
    data class ApplySharing(val review: SyncSharingReview) : SyncForegroundAction
    data class Remove(val expectedSet: SyncSet) : SyncForegroundAction
    data class ConfirmAccount(val expectedSet: SyncSet, val accountId: String) : SyncForegroundAction
    data class PrepareFolderSelection(val operation: PendingFolderOperation, val preparationId: String) : SyncForegroundAction
    data class CancelPreparedFolderSelection(val preparationId: String) : SyncForegroundAction
}

internal enum class SyncLocalPhase {
    Preparing, CheckingChanges, Scanning, Comparing, Uploading, Downloading, Applying, Finalizing,
}

internal enum class SyncFileDirection { Sending, Receiving }

/** Sampled payload observation for one already-validated relative path, not a
 * durable result, remote acknowledgement, network byte counter or new authority. */
internal data class SyncCurrentFile(
    val relativePath: String,
    val direction: SyncFileDirection,
    val observedBytes: Long,
    val expectedSize: Long,
) {
    init { require(expectedSize >= 0 && observedBytes in 0..expectedSize) }

    fun fileLabel(): String = "${if (direction == SyncFileDirection.Sending) "Sending" else "Receiving"} $relativePath"
    fun payloadSummary(): String = "${payloadSize(observedBytes)} of ${payloadSize(expectedSize)} for this file"

    private fun payloadSize(bytes: Long): String {
        if (bytes < 1024) return "$bytes B"
        val units = arrayOf("KiB", "MiB", "GiB", "TiB")
        var value = bytes.toDouble() / 1024
        var unit = 0
        while (value >= 1024 && unit < units.lastIndex) { value /= 1024; unit++ }
        return String.format(java.util.Locale.ROOT, "%.1f %s", value, units[unit])
    }
}

internal data class SyncLocalProgress(
    val phase: SyncLocalPhase = SyncLocalPhase.Preparing,
    val completedChanges: Int = 0,
    val plannedChanges: Int? = null,
    val currentFile: SyncCurrentFile? = null,
) {
    init {
        require(completedChanges >= 0)
        require(plannedChanges == null || plannedChanges >= completedChanges)
    }

    fun summary(): String {
        val phaseLabel = when (phase) {
            SyncLocalPhase.Preparing -> "Preparing to sync"
            SyncLocalPhase.CheckingChanges -> "Checking shared changes"
            SyncLocalPhase.Scanning -> "Scanning this folder"
            SyncLocalPhase.Comparing -> "Comparing changes"
            SyncLocalPhase.Uploading -> "Sending changes"
            SyncLocalPhase.Downloading -> "Receiving changes"
            SyncLocalPhase.Applying -> "Applying changes"
            SyncLocalPhase.Finalizing -> "Finishing sync"
        }
        return plannedChanges?.let { "$phaseLabel · $completedChanges of $it local changes" }
            ?: "$phaseLabel on this device"
    }
}

/** Session activity, never a completion/peer-progress record or an action capability. */
internal data class SyncFolderActivity(
    val token: String,
    val set: SyncSet,
    val providerGeneration: String,
    val accountGeneration: Long?,
    val progress: SyncLocalProgress = SyncLocalProgress(),
) {
    fun matches(saved: List<SyncSet>, account: String?, provider: String?): Boolean =
        token.isNotBlank() && providerGeneration.isNotBlank() && providerGeneration == provider &&
            set.enabled && !set.accountId.isNullOrBlank() && set.accountId == account &&
            saved.filter { it.id == set.id } == listOf(set)
}

internal data class SyncForegroundSnapshot(
    val sets: List<SyncSet> = emptyList(),
    val groups: List<Group> = emptyList(),
    val available: List<AvailableSet> = emptyList(),
    val errors: List<String> = emptyList(),
    val info: SyncInfoNotice? = null,
    val consumedPickerRevision: Long = 0,
    val accountId: String? = null,
    val reusedFolderSelection: SyncSet? = null,
    val providerGeneration: String? = null,
    val sharingReview: SyncSharingReview? = null,
    val sharingProjectionAvailable: Boolean = false,
    val availableAccessCurrent: Boolean = false,
    val localResults: Map<String, SyncLocalResultView> = emptyMap(),
    val folderActivity: SyncFolderActivity? = null,
    val detachedFolder: SyncSet? = null,
    val completedViews: Map<String, NativeCompletedDetails> = emptyMap(),
    val reviewIds: Set<String>? = null,
) {
    fun foldersNeedingReview(): List<SyncSet>? {
        val current = accountId?.takeIf { it.isNotBlank() } ?: return null
        val ids = reviewIds ?: return null
        return sets.filter { it.accountId != current || it.id in ids }
    }
}

internal data class SyncAccountConfirmation(val expectedSet: SyncSet, val accountId: String) {
    fun matches(snapshot: SyncForegroundSnapshot): Boolean =
        accountId.isNotBlank() && expectedSet.accountId == null &&
            snapshot.accountId == accountId && snapshot.sets.any { it == expectedSet }
}

internal data class SyncPickerLaunch(
    val token: String,
    val preparationId: String,
    val operation: PendingFolderOperation,
    val failure: String? = null,
)

internal data class SyncForegroundState(
    val snapshot: SyncForegroundSnapshot = SyncForegroundSnapshot(),
    val busy: Boolean = false,
    val completionRevision: Long = 0,
    val pickerCompletionToken: String? = null,
    val accountConfirmation: SyncAccountConfirmation? = null,
    val preparingFolderSelection: Boolean = false,
    val pickerLaunchRequest: SyncPickerLaunch? = null,
)

/** An in-memory UI admission only; never persisted into a picker or retry journal. */
internal data class SyncAccountAdmission(
    val accountId: String?,
    val accountGeneration: Long?,
    val providerGeneration: String? = null,
)

/** Full discovery alone can confirm the available catalog for an owner. */
internal class AvailableFolderAccessLifetime<Owner : Any> {
    private var confirmed: Owner? = null

    fun isCurrent(owner: Owner?): Boolean = owner != null && owner == confirmed
    fun invalidate() { confirmed = null }

    suspend fun discover(invalidateCurrent: Boolean = true, operation: suspend () -> Owner): Owner {
        if (invalidateCurrent) invalidate()
        return operation().also { confirmed = it }
    }

    suspend fun refreshGroups(operation: suspend () -> Owner): Owner = operation().also {
        if (it != confirmed) invalidate()
    }

    suspend fun applySharing(operation: suspend () -> Unit) {
        invalidate()
        operation()
    }
}

/** The owner retains application work and values, never an Activity or UI callback. */
internal interface SyncForegroundBackend {
    fun snapshot(): SyncForegroundSnapshot
    fun hasPendingPicker(): Boolean
    fun observe(changed: () -> Unit): AutoCloseable
    suspend fun execute(action: SyncForegroundAction)
    suspend fun execute(action: SyncForegroundAction, admission: SyncAccountAdmission?) = execute(action)
    fun dismissSharingReview(id: String) = Unit
    fun retireCompletedViews(close: Boolean = false) = Unit
}

internal class RepositorySyncForegroundBackend(
    context: Context,
    private val repository: SyncRepository = SyncRepository(context.applicationContext, nativeCompletedOwner = true),
) : SyncForegroundBackend {
    private val application = context.applicationContext
    private val prefs = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
    private var groupCatalog: SyncGroupCatalog? = null
    private var available = emptyList<AvailableSet>()
    private var consumedPickerRevision = 0L
    private data class DiscoveryOwner(val accountId: String, val providerGeneration: String?)
    private var discoveryOwner: DiscoveryOwner? = null
    private val availableFolderAccess = AvailableFolderAccessLifetime<DiscoveryOwner>()
    private var reusedFolderSelection: SyncSet? = null
    private var detachedFolder: SyncSet? = null
    private var sharingReview: SyncSharingReview? = null

    override fun snapshot(): SyncForegroundSnapshot {
        val saved = repository.sets()
        val feedback = repository.savedFolderFeedback()
        val loadedGroups = groupCatalog as? SyncGroupCatalog.Loaded
        val groupWarning = (groupCatalog as? SyncGroupCatalog.Unavailable)?.warning
        return SyncForegroundSnapshot(
            saved, loadedGroups?.groups.orEmpty(), available, feedback.errors + listOfNotNull(groupWarning),
            null, consumedPickerRevision, discoveryOwner?.accountId, reusedFolderSelection,
            detachedFolder = detachedFolder,
            providerGeneration = discoveryOwner?.providerGeneration,
            sharingReview = sharingReview,
            sharingProjectionAvailable = loadedGroups != null,
            availableAccessCurrent = availableFolderAccess.isCurrent(discoveryOwner),
            localResults = repository.localResults(saved),
            folderActivity = repository.folderActivity(saved, discoveryOwner?.accountId, discoveryOwner?.providerGeneration),
            completedViews = repository.nativeCompletedViews(saved, discoveryOwner?.accountId, discoveryOwner?.providerGeneration),
            reviewIds = feedback.reviewIds,
        )
    }

    override fun hasPendingPicker() = PendingFolderPicker(prefs).hasPending()

    override fun retireCompletedViews(close: Boolean) = repository.retireNativeCompletedViews(close)

    override fun dismissSharingReview(id: String) {
        if (sharingReview?.id == id) sharingReview = null
    }

    override fun observe(changed: () -> Unit): AutoCloseable {
        // The initial snapshot reads the live keys; the first journal callback establishes this baseline.
        var recoveryPending: Boolean? = null
        val listener = android.content.SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
            if (key == FOLDER_REPLACEMENT_KEY || key == PENDING_FOLDER_RELEASE_KEY) {
                val pending = prefs.hasUnscopedFolderRecovery()
                if (pending != recoveryPending) {
                    recoveryPending = pending
                    changed()
                }
            } else if (key in setOf("sets", "last_error", DISCOVERY_ERROR_KEY, ProviderAccess.ACCESS_ERROR_KEY,
                    PICKER_ERROR_KEY, FOLDER_REMOVAL_ERROR_KEY, FOLDER_SYNC_NOTICE_KEY) || key?.startsWith(LOCAL_RESULT_PREFIX) == true) {
                changed()
            }
        }
        repository.observeChanges(listener)
        val activityScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
        activityScope.launch { repository.folderSyncChanges.collect { changed() } }
        activityScope.launch { repository.nativePeerChanges.collect { changed() } }
        return AutoCloseable {
            try { activityScope.cancel() } finally { repository.stopObserving(listener) }
        }
    }

    private suspend fun discover(expectedOwner: DiscoveryOwner?): DiscoveryOwner =
        availableFolderAccess.discover(invalidateCurrent = discoveryOwner === expectedOwner) {
            if (discoveryOwner === expectedOwner) {
                discoveryOwner = null
                available = emptyList()
                groupCatalog = null
            }
            val discovery = repository.discover()
            groupCatalog = discovery.groupCatalog
            available = discovery.available
            DiscoveryOwner(discovery.accountId, discovery.providerGeneration).also { discoveryOwner = it }
        }

    private suspend fun refreshSharing(): DiscoveryOwner = availableFolderAccess.refreshGroups {
        groupCatalog = null
        val discovery = repository.discoverSharing()
        val current = DiscoveryOwner(discovery.accountId, discovery.providerGeneration)
        if (discoveryOwner != current) available = emptyList()
        groupCatalog = discovery.groupCatalog
        discoveryOwner = current
        current
    }

    override suspend fun execute(action: SyncForegroundAction) = execute(action, null)

    override suspend fun execute(action: SyncForegroundAction, admission: SyncAccountAdmission?) {
        val confirmedSharing = if (action is SyncForegroundAction.ApplySharing) {
            check(sharingReview == action.review) { "This sharing review is no longer current" }
            // Consume before any Provider admission, including an uncertain or failed call.
            sharingReview = null
            action.review
        } else null
        if (action !is SyncForegroundAction.CancelPreparedFolderSelection) ProviderAccess.requireAllowed(application)
        check(admission != null || action is SyncForegroundAction.RefreshAndSync ||
            action is SyncForegroundAction.Remove || action is SyncForegroundAction.CancelPreparedFolderSelection) {
            "Refresh Files to verify the current Centeral session before continuing."
        }
        // Unbound refresh and removal rediscovery own the current cache. A captured
        // stale admission must not retire a later publication.
        val refreshesCurrentCache = admission == null &&
            (action == SyncForegroundAction.RefreshAndSync || action is SyncForegroundAction.Remove)
        var usedOwner = discoveryOwner?.takeIf { discovered ->
            refreshesCurrentCache || (admission != null && !admission.providerGeneration.isNullOrBlank() &&
                discovered.accountId.equals(admission.accountId, ignoreCase = true) &&
                discovered.providerGeneration == admission.providerGeneration)
        }
        try {
            repository.withAccountOperation(admission,
                captureBeforeQueue = action !is SyncForegroundAction.Remove &&
                    action !is SyncForegroundAction.CancelPreparedFolderSelection) {
                // Retain a completed duplicate selection across rotation and a later sync failure.
                // A new user operation supersedes this completion notice.
                if (action !is SyncForegroundAction.CancelPreparedFolderSelection) {
                    reusedFolderSelection = null
                    detachedFolder = null
                }
                if (action !is SyncForegroundAction.ApplySharing) sharingReview = null
                when (action) {
                    SyncForegroundAction.RefreshAndSync -> ProviderAccess.discoverThenSync(discover = {
                        usedOwner = discover(usedOwner)
                    }, sync = {
                        ProviderAccess.requireAllowed(application)
                        repository.consumePendingFolderSelection()?.let { outcome ->
                            consumedPickerRevision++
                            reusedFolderSelection = outcome.set.takeIf { outcome.reused }
                            available = available.filterNot { it.id == outcome.set.id }
                        }
                        ProviderAccess.requireAllowed(application)
                        repository.syncAll()
                    })
                    SyncForegroundAction.RefreshSharing -> usedOwner = refreshSharing()
                    is SyncForegroundAction.SyncOne -> {
                        val set = repository.sets().firstOrNull { it.id == action.id }
                            ?: error("Sync folder was removed")
                        repository.sync(set)
                    }
                    is SyncForegroundAction.RefreshCompletedPeers -> repository.refreshCompletedPeers(action.set)
                    is SyncForegroundAction.CheckCompletedPeer -> repository.checkCompletedPeer(action.set, action.target)
                    is SyncForegroundAction.Remove -> {
                        val removed = repository.removeReviewed(action.expectedSet)
                        // Confirm a completed local removal, independently of later discovery.
                        detachedFolder = removed
                        usedOwner = discover(usedOwner)
                    }
                    is SyncForegroundAction.ConfirmAccount ->
                        repository.confirmAccount(action.expectedSet, action.accountId)
                    is SyncForegroundAction.SetMode ->
                        repository.setMode(action.expectedSet, action.mode)
                    is SyncForegroundAction.SetEnabled ->
                        repository.setEnabled(action.expectedSet, action.enabled)
                    is SyncForegroundAction.ReviewSharing ->
                        sharingReview = repository.reviewSharing(action.expectedSet, action.groupId)
                    is SyncForegroundAction.ReviewGroupSharing ->
                        sharingReview = repository.reviewGroupSharing(action.expectedSet, action.groupId, action.isRevocation)
                    is SyncForegroundAction.ApplySharing -> availableFolderAccess.applySharing {
                        // An unknown reply must not leave old grants presented as current.
                        groupCatalog = null
                        val confirmed = checkNotNull(confirmedSharing)
                        repository.applySharing(confirmed)
                        if (confirmed.isActiveReview) usedOwner = refreshSharing()
                    }
                    is SyncForegroundAction.PrepareFolderSelection ->
                        repository.beginFolderSelection(action.operation, action.preparationId)
                    is SyncForegroundAction.CancelPreparedFolderSelection ->
                        repository.cancelPreparedFolderSelection(action.preparationId)
                }
            }
        } catch (failure: Exception) {
            val ownerChanged = failure is SyncOwnerChangedException ||
                (failure is CenteralRequestRejected && failure.code in setOf("account_changed", "provider_changed"))
            if (ownerChanged && discoveryOwner === usedOwner) {
                // Clear only the binding this action used or published. A later, distinct
                // refresh may admit a new owner; this failed action never rebinds itself.
                discoveryOwner = null
                groupCatalog = null
                availableFolderAccess.invalidate()
                available = emptyList()
            }
            throw failure
        }
    }

}

/** All admission and state publication runs on the Activity's main thread. */
internal class SyncForegroundOwner(private val backend: SyncForegroundBackend) : ViewModel() {
    private val ownerIdentity = UUID.randomUUID().toString()
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val mutableState = MutableStateFlow(SyncForegroundState())
    val state = mutableState.asStateFlow()
    private var cleared = false
    private var accessAllowed: Boolean? = null
    private var embeddedAccount: Pair<String?, Long>? = null
    private var embeddedEnabled = true
    private var embeddedVisible = false
    private var embeddedResumed = true
    private var pendingAccessRefresh = false
    private var pendingPickerRefresh = false
    private var additionalError: String? = null
    private var pickerGeneration = 0L
    private var activePickerPreparationId: String? = null
    private var pendingPickerCancellation: String? = null
    private val observer = backend.observe { scope.launch { publishSnapshot() } }

    init { publishSnapshot() }

    class Factory(context: Context) : ViewModelProvider.Factory {
        private val application = context.applicationContext
        override fun <T : ViewModel> create(modelClass: Class<T>): T {
            require(modelClass == SyncForegroundOwner::class.java)
            @Suppress("UNCHECKED_CAST")
            return SyncForegroundOwner(RepositorySyncForegroundBackend(application)) as T
        }
    }

    fun accessChanged(allowed: Boolean) {
        if (cleared || accessAllowed == allowed) return
        accessAllowed = allowed
        if (!allowed) {
            backend.retireCompletedViews()
            clearFolderActivity()
        }
        if (allowed) {
            // A held sync may emit no new activity after the view returns.
            publishSnapshot()
            pendingAccessRefresh = true
            drainRefresh()
        }
    }

    /** A recreated Activity must report its own pane before reusing retained discovery admission. */
    fun embeddedPresentationAttached() {
        if (cleared) return
        embeddedVisible = false
        embeddedResumed = false
        accessAllowed = false
        clearFolderActivity()
        pendingAccessRefresh = false
    }

    /** Foreground visibility is independent of the retained route and picker journal. */
    fun embeddedLifecycleChanged(resumed: Boolean) {
        if (cleared || embeddedResumed == resumed) return
        embeddedResumed = resumed
        val account = embeddedAccount ?: return
        embeddedContextChanged(account.first, account.second, embeddedVisible, embeddedEnabled)
    }

    fun embeddedContextChanged(accountId: String?, accountGeneration: Long, visible: Boolean, enabled: Boolean = true) {
        if (cleared) return
        val account = accountId to accountGeneration
        val changed = embeddedAccount != account
        val disabled = embeddedEnabled && !enabled
        embeddedAccount = account
        embeddedEnabled = enabled
        embeddedVisible = visible
        val allowed = visible && embeddedResumed && enabled && accountId != null
        val becameEnabled = allowed && accessAllowed != true
        if (changed || disabled) {
            backend.retireCompletedViews()
            clearFolderActivity()
            accessAllowed = false
            pendingAccessRefresh = false
            // A launched chooser keeps its durable account-bound journal. Only
            // a preparation that has not been launched belongs to this cleanup.
            if (mutableState.value.preparingFolderSelection || mutableState.value.pickerLaunchRequest != null) {
                cancelPreparedPicker()
            }
            mutableState.value = mutableState.value.copy(accountConfirmation = null)
        }
        accessAllowed = allowed
        if (!allowed) {
            clearFolderActivity()
            pendingAccessRefresh = false
        }
        else if (changed || becameEnabled) {
            publishSnapshot()
            pendingAccessRefresh = true
        }
        drainRefresh()
    }

    fun pickerReady() {
        if (cleared) return
        pendingPickerRefresh = true
        drainRefresh()
    }

    fun reportLocalFailure(failure: Exception) {
        if (cleared) return
        additionalError = failure.message ?: failure.toString()
        publishSnapshot()
    }

    fun dismissSharingReview(id: String) {
        if (cleared || mutableState.value.busy) return
        backend.dismissSharingReview(id)
        publishSnapshot()
    }

    fun prepareFolderSelection(operation: PendingFolderOperation): Boolean {
        if (cleared || mutableState.value.busy || accessAllowed != true) return false
        try {
            if (activePickerPreparationId != null || backend.hasPendingPicker()) return false
        } catch (failure: Exception) {
            reportLocalFailure(failure)
            return false
        }
        val id = "$ownerIdentity:prepare:${++pickerGeneration}"
        activePickerPreparationId = id
        if (submit(SyncForegroundAction.PrepareFolderSelection(operation, id))) return true
        activePickerPreparationId = null
        return false
    }

    /** Launch acknowledgment is synchronous on main, immediately after launch returns. */
    fun pickerLaunched(token: String): Boolean {
        val request = mutableState.value.pickerLaunchRequest ?: return false
        if (cleared || request.token != token || request.failure != null) return false
        mutableState.value = mutableState.value.copy(pickerLaunchRequest = null)
        return true
    }

    fun pickerLaunchFailed(token: String, failure: Exception) {
        val request = mutableState.value.pickerLaunchRequest ?: return
        if (cleared || request.token != token) return
        mutableState.value = mutableState.value.copy(
            pickerLaunchRequest = request.copy(failure = failure.message ?: failure.toString()))
        reportLocalFailure(failure)
    }

    fun retryPickerLaunch(): Boolean {
        val request = mutableState.value.pickerLaunchRequest ?: return false
        if (cleared || mutableState.value.busy || accessAllowed != true || request.failure == null) return false
        additionalError = null
        // A retry changes only delivery ownership; journal ownership stays exact.
        mutableState.value = mutableState.value.copy(pickerLaunchRequest = request.copy(
            token = "$ownerIdentity:launch:${++pickerGeneration}", failure = null))
        publishSnapshot()
        return true
    }

    /** Returns false only when ordinary/legacy journal cancellation must own the request. */
    fun cancelPreparedPicker(): Boolean {
        val id = activePickerPreparationId ?: return false
        if (cleared) return false
        pickerGeneration++
        pendingPickerCancellation = id
        mutableState.value = mutableState.value.copy(pickerLaunchRequest = null)
        drainRefresh()
        return true
    }

    fun requestAccountConfirmation(expectedSet: SyncSet): Boolean {
        if (cleared || mutableState.value.busy || accessAllowed != true) return false
        val snapshot = mutableState.value.snapshot
        val account = snapshot.accountId?.takeIf { it.isNotBlank() }
        if (account == null) {
            reportLocalFailure(IllegalStateException("Retry discovery before confirming this folder's account"))
            return false
        }
        val confirmation = SyncAccountConfirmation(expectedSet, account)
        if (!confirmation.matches(snapshot)) {
            reportLocalFailure(IllegalStateException("This folder changed. Review its current account before continuing."))
            return false
        }
        additionalError = null
        publishSnapshot()
        mutableState.value = mutableState.value.copy(accountConfirmation = confirmation)
        return true
    }

    fun dismissAccountConfirmation() {
        if (!cleared && !mutableState.value.busy) {
            mutableState.value = mutableState.value.copy(accountConfirmation = null)
        }
    }

    fun submit(action: SyncForegroundAction): Boolean {
        if (cleared || mutableState.value.busy ||
            (action !is SyncForegroundAction.CancelPreparedFolderSelection && accessAllowed != true)) return false
        if (action is SyncForegroundAction.ConfirmAccount) {
            val confirmation = mutableState.value.accountConfirmation
            if (confirmation == null || confirmation != SyncAccountConfirmation(action.expectedSet, action.accountId) ||
                !confirmation.matches(mutableState.value.snapshot)) {
                reportLocalFailure(IllegalStateException(
                    "The folder or current account changed. Close this confirmation and review the current folder."))
                return false
            }
        }
        additionalError = null
        if (action == SyncForegroundAction.RefreshAndSync) {
            pendingAccessRefresh = false
            pendingPickerRefresh = false
        }
        // Reserve before launch, including when the new coroutine has not started yet.
        val preparationGeneration = pickerGeneration
        val discovered = mutableState.value.snapshot
        val accountAdmission = embeddedAccount?.let { (account, generation) ->
            SyncAccountAdmission(account, generation,
                discovered.providerGeneration.takeIf { discovered.accountId == account })
        } ?: discovered.accountId?.let { account ->
            SyncAccountAdmission(account, null, discovered.providerGeneration)
        }
        mutableState.value = mutableState.value.copy(busy = true,
            preparingFolderSelection = action is SyncForegroundAction.PrepareFolderSelection)
        scope.launch {
            var succeeded = false
            try {
                if (action is SyncForegroundAction.CancelPreparedFolderSelection) {
                    withContext(NonCancellable) { backend.execute(action) }
                } else backend.execute(action, accountAdmission)
                succeeded = true
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                additionalError = failure.message ?: failure.toString()
            } finally {
                // Cancel can arrive before durable begin. Keep this owner reserved
                // until the late intent is settled by its exact preparation identity.
                if (action is SyncForegroundAction.PrepareFolderSelection &&
                    (cleared || preparationGeneration != pickerGeneration)) {
                    if (pendingPickerCancellation == action.preparationId) pendingPickerCancellation = null
                    try {
                        withContext(NonCancellable) {
                            backend.execute(SyncForegroundAction.CancelPreparedFolderSelection(action.preparationId))
                        }
                        if (activePickerPreparationId == action.preparationId) activePickerPreparationId = null
                    } catch (failure: Exception) {
                        additionalError = failure.message ?: failure.toString()
                    }
                } else if (succeeded && action is SyncForegroundAction.CancelPreparedFolderSelection &&
                    activePickerPreparationId == action.preparationId) {
                    activePickerPreparationId = null
                }
                val prepared = if (!cleared && succeeded && action is SyncForegroundAction.PrepareFolderSelection &&
                    preparationGeneration == pickerGeneration) {
                    SyncPickerLaunch("$ownerIdentity:launch:${++pickerGeneration}",
                        action.preparationId, action.operation)
                } else null
                // The preparation has settled. A failure before persistence must
                // release its in-memory admission as well as the busy flag.
                mutableState.value = mutableState.value.copy(preparingFolderSelection = false)
                publishSnapshot()
                mutableState.value = mutableState.value.copy(
                    busy = false, completionRevision = mutableState.value.completionRevision + 1,
                    preparingFolderSelection = false,
                    pickerLaunchRequest = prepared ?: mutableState.value.pickerLaunchRequest,
                    accountConfirmation = if (succeeded && action is SyncForegroundAction.ConfirmAccount) null
                        else mutableState.value.accountConfirmation,
                )
                if (!cleared) drainRefresh()
            }
        }
        return true
    }

    private fun drainRefresh() {
        if (cleared || mutableState.value.busy) return
        pendingPickerCancellation?.let { id ->
            pendingPickerCancellation = null
            submit(SyncForegroundAction.CancelPreparedFolderSelection(id))
            return
        }
        if (accessAllowed != true) return
        try {
            if (pendingAccessRefresh || (pendingPickerRefresh && backend.hasPendingPicker())) {
                submit(SyncForegroundAction.RefreshAndSync)
            } else {
                pendingPickerRefresh = false
            }
        } catch (failure: Exception) {
            pendingAccessRefresh = false
            pendingPickerRefresh = false
            reportLocalFailure(failure)
        }
    }

    private fun clearFolderActivity() {
        mutableState.value = mutableState.value.copy(
            snapshot = mutableState.value.snapshot.copy(folderActivity = null, completedViews = emptyMap()))
    }

    private fun currentFolderActivity(snapshot: SyncForegroundSnapshot): SyncFolderActivity? =
        snapshot.folderActivity?.takeIf { activity ->
            !cleared && accessAllowed == true && embeddedEnabled &&
                activity.matches(snapshot.sets, snapshot.accountId, snapshot.providerGeneration) &&
                (embeddedAccount?.let { (account, generation) ->
                    account == activity.set.accountId && generation == activity.accountGeneration
                } ?: (activity.accountGeneration == null))
        }

    private fun publishSnapshot() {
        try {
            val snapshot = backend.snapshot()
            if (!mutableState.value.preparingFolderSelection && mutableState.value.pickerLaunchRequest == null &&
                pendingPickerCancellation == null && !backend.hasPendingPicker()) activePickerPreparationId = null
            // Once the repository owns an error, let its later recovery clear it.
            // Keep only failures that could not be represented in persistent state.
            if (additionalError in snapshot.errors) additionalError = null
            mutableState.value = mutableState.value.copy(
                snapshot = snapshot.copy(errors = (snapshot.errors + listOfNotNull(additionalError)).distinct(),
                    folderActivity = currentFolderActivity(snapshot), reviewIds = snapshot.reviewIds.takeIf { additionalError == null }),
                // A saved UI acknowledgment can outlive a process. Never reuse its token
                // when a fresh owner later consumes its own first folder selection.
                pickerCompletionToken = snapshot.consumedPickerRevision.takeIf { it > 0 }
                    ?.let { "$ownerIdentity:$it" },
            )
        } catch (failure: Exception) {
            mutableState.value = mutableState.value.copy(snapshot = mutableState.value.snapshot.copy(
                folderActivity = null,
                reviewIds = null,
                errors = (mutableState.value.snapshot.errors + (failure.message ?: failure.toString())).distinct(),
            ))
        }
    }

    override fun onCleared() {
        // An in-flight preparation owns its cleanup in finally. Otherwise retain
        // a queued explicit cancel as well as a not-yet-delivered launch.
        val unlaunched = if (mutableState.value.preparingFolderSelection) null else
            pendingPickerCancellation ?: mutableState.value.pickerLaunchRequest?.preparationId
        cleared = true
        backend.retireCompletedViews(close = true)
        clearFolderActivity()
        pickerGeneration++
        pendingPickerCancellation = null
        mutableState.value = mutableState.value.copy(pickerLaunchRequest = null)
        pendingAccessRefresh = false
        pendingPickerRefresh = false
        try { observer.close() } finally {
            try {
                // Enter cleanup before cancellation while retaining the original scope's child.
                // The parent remains incomplete until this exact local journal cleanup returns.
                if (unlaunched != null) scope.launch(start = CoroutineStart.UNDISPATCHED) {
                    withContext(NonCancellable) {
                        try {
                            backend.execute(SyncForegroundAction.CancelPreparedFolderSelection(unlaunched))
                        } catch (failure: Exception) {
                            // The repository records the local cleanup failure for the next owner.
                            android.util.Log.e("CenteralSync", "Could not cancel an unlaunched folder selection", failure)
                        }
                    }
                }
            } finally {
                scope.cancel()
            }
        }
    }
}
