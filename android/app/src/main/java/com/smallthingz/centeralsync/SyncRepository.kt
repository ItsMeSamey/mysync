package com.smallthingz.centeralsync

import android.content.Context
import android.database.Cursor
import android.net.Uri
import android.os.Bundle
import android.provider.DocumentsContract
import android.util.JsonReader
import android.util.JsonToken
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.isActive
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject
import org.json.JSONStringer
import java.security.MessageDigest
import java.nio.ByteBuffer
import java.nio.charset.CodingErrorAction
import java.io.File
import java.io.InputStream
import java.io.OutputStream
import java.io.IOException
import java.io.DataInputStream
import java.io.InputStreamReader
import java.io.Reader
import java.io.StringReader
import java.util.UUID
import java.util.Locale
import com.ibm.icu.lang.UCharacter
import com.ibm.icu.text.Normalizer2
import com.ibm.icu.util.VersionInfo
import kotlin.coroutines.AbstractCoroutineContextElement
import kotlin.coroutines.CoroutineContext

data class SyncSet(
    val id: String,
    val name: String,
    val treeUri: String,
    val groupIds: Set<String>,
    val lastSyncMs: Long = 0,
    val accountId: String? = null,
    val lastConflictCount: Int = 0,
    val lastConflictMs: Long = 0,
    val mode: SyncMode = SyncMode.SendReceive,
    val resourceCreationPending: Boolean = false,
    val enabled: Boolean = true,
)

/** Completed-sync reporting is not part of the folder configuration being authorized. */
internal fun SyncSet.sameSharingConfiguration(other: SyncSet): Boolean =
    copy(lastSyncMs = other.lastSyncMs, lastConflictCount = other.lastConflictCount,
        lastConflictMs = other.lastConflictMs) == other

/** Removal permits reporting progress and completion of a reviewed initialization. */
private fun SyncSet.matchesRemovalReview(expected: SyncSet): Boolean =
    id == expected.id && name == expected.name && treeUri == expected.treeUri &&
        groupIds == expected.groupIds && accountId == expected.accountId &&
        mode == expected.mode && enabled == expected.enabled &&
        (!resourceCreationPending || expected.resourceCreationPending)

internal data class FolderSelectionOutcome(val set: SyncSet, val reused: Boolean)

internal fun syncSpaceNameError(name: String): String? =
    if (name.toByteArray(Charsets.UTF_8).size > 240) "Name is too long. Use a shorter name." else null

data class Group(val id: String, val name: String, val canShareNewSpace: Boolean = false,
    val grantedResourceIds: Set<String>? = null)

data class AvailableSet(val id: String, val name: String, val accountId: String? = null, val canWrite: Boolean? = null)
internal sealed interface SyncGroupCatalog {
    data class Loaded(val groups: List<Group>) : SyncGroupCatalog
    data class Unavailable(val warning: String) : SyncGroupCatalog
}
internal data class SyncDiscovery(val groupCatalog: SyncGroupCatalog, val available: List<AvailableSet>,
    val accountId: String, val providerGeneration: String?) {
    val groups get() = (groupCatalog as? SyncGroupCatalog.Loaded)?.groups.orEmpty()
}
internal data class SyncMutation(val setId: String, val baseline: Entry?, val applied: Entry)

internal const val DISCOVERY_ERROR_KEY = "last_discovery_error"
internal const val PICKER_ERROR_KEY = "last_picker_error"
internal const val FOLDER_REMOVAL_ERROR_KEY = "failed_folder_removal_ids"
internal const val FOLDER_REPLACEMENT_KEY = "replacement"
internal const val PENDING_FOLDER_RELEASE_KEY = "pending_folder_grant_releases"
internal data class SavedFolderFeedback(val errors: List<String>, val reviewIds: Set<String>?)
internal fun android.content.SharedPreferences.hasUnscopedFolderRecovery() =
    contains(FOLDER_REPLACEMENT_KEY) || contains(PENDING_FOLDER_RELEASE_KEY)
data class SyncReport(var uploaded: Int = 0, var downloaded: Int = 0, var conflicts: Int = 0)

internal data class Entry(
    val hash: String,
    val size: Long,
    val modifiedMs: Long,
    val deleted: Boolean,
    val origin: String,
    val chunks: Int,
    val objectKey: String? = null,
)

internal const val CHUNK_SIZE = 32 * 1024

internal data class Document(val uri: Uri, val path: String, val modifiedMs: Long)

internal fun indexDocumentUris(documents: Iterable<Document>): Map<String, Uri> {
    val index = linkedMapOf<String, Uri>()
    for (document in documents) {
        check(index.put(document.path, document.uri) == null) { "Folder contains duplicate document names" }
    }
    return index
}
internal data class Fingerprint(val hash: String, val size: Long)

internal data class SyncInfoNotice(val text: String, val backupCount: Int? = null, val catalogRevision: Long? = null)
internal data class SyncBackupDetails(val revision: Long, val count: Int, val text: String)

internal fun folderRootLabel(tree: String): String {
    val uri = Uri.parse(tree)
    require(uri.scheme == "content" && !uri.authority.isNullOrBlank() && DocumentsContract.isTreeUri(uri))
    val documentId = DocumentsContract.getTreeDocumentId(uri)
    require(documentId.isNotEmpty())
    if (uri.authority == "com.android.externalstorage.documents" && ':' in documentId) {
        val volume = documentId.substringBefore(':')
        val path = documentId.substringAfter(':')
        if (volume.isNotEmpty()) {
            val storage = if (volume == "primary") "Internal storage" else "Storage $volume"
            return if (path.isEmpty()) storage else "$storage / $path"
        }
    }
    // Opaque document IDs need their provider to distinguish equal IDs from different roots.
    return "$documentId (${uri.authority})"
}

private const val FOLDER_REMOVAL_SAVE_ERROR = "Cannot remove sync folder; folder access was retained"
private class FolderRemovalSaveFailure(val setId: String, cause: Exception) :
    IllegalStateException(FOLDER_REMOVAL_SAVE_ERROR, cause)

private const val FOLDER_RELEASE_ERROR = "Sync space removed, but Android folder access could not be released. Retry Sync to finish cleanup."
private const val FOLDER_RELEASE_STATE_ERROR = "Folder access was released, but cleanup state could not be saved. Retry Sync to finish cleanup."

internal interface FolderGrantAccess {
    fun persisted(): List<Pair<Uri, Int>>
    fun take(uri: Uri, modes: Int)
    fun release(uri: Uri, modes: Int)
}

private class AndroidFolderGrantAccess(private val resolver: android.content.ContentResolver) : FolderGrantAccess {
    override fun persisted() = resolver.persistedUriPermissions.map { permission ->
        permission.uri to ((if (permission.isReadPermission) android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION else 0) or
            (if (permission.isWritePermission) android.content.Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0))
    }
    override fun take(uri: Uri, modes: Int) = resolver.takePersistableUriPermission(uri, modes)
    override fun release(uri: Uri, modes: Int) = resolver.releasePersistableUriPermission(uri, modes)
}

class SyncRepository internal constructor(
    private val context: Context,
    private val folderGrants: FolderGrantAccess = AndroidFolderGrantAccess(context.contentResolver),
    private val observationTimeMs: () -> Long = System::currentTimeMillis,
    private val operationLeases: SyncOperationLeaseFactory = AndroidSyncOperationLeases,
    private val accountClient: CenteralClient = CenteralClient(context),
    private val requireStoreBinding: () -> Unit = {},
    private val nativeCompletedOwner: Boolean = false,
) {
    companion object {
        // Activity and WorkManager share this owner, including newly created instances.
        private val operationMutex = Mutex()
        private val operationBusy = MutableStateFlow(false)
        // Weak references to actual retained foreground repositories, never reporting leases.
        private val nativeBackends = mutableListOf<java.lang.ref.WeakReference<SyncRepository>>()
        private val nativePeerRevision = MutableStateFlow(0L)
        /** Existing host connection observations invalidate receipts; this starts no network work. */
        fun invalidateNativePeerComparisons(accountId: String) {
            val owners = synchronized(nativeBackends) { nativeBackends.mapNotNull { it.get() } }
            owners.forEach { owner -> synchronized(owner) {
                owner.nativeOwners.forEach { (id, executionOwner) ->
                    if (executionOwner.identity.accountId == accountId) {
                        executionOwner.peerObservation = Any()
                        owner.nativeCompleted[id]?.let { owner.nativeCompleted[id] = it.copy(peers = emptyList(), targets = emptyList()) }
                    }
                }
            } }
            synchronized(nativePeerRevision) { nativePeerRevision.value += 1 }
        }
        private fun retireOtherNativeBackends(current: SyncRepository) {
            val retained = synchronized(nativeBackends) {
                nativeBackends.removeAll { it.get() == null }
                nativeBackends.mapNotNull { it.get() }.filter { it !== current }
            }
            retained.forEach { it.retireNativeCompletedViews() }
        }
        private data class ActiveFolderSync(
            val preferences: android.content.SharedPreferences,
            val observation: SyncFolderActivity,
        )
        private val activeFolderSync = MutableStateFlow<ActiveFolderSync?>(null)
        private val recoveryRevision = MutableStateFlow(0L)
        internal suspend fun readManagedCopies(context: Context, binding: ManagedFolderEngineBinding): ManagedPreservedCopies =
            withContext(Dispatchers.IO) { operationMutex.withLock {
                // Include preference cold-load admission in the same local writer ordering lock.
                val store = ManagedSyncEngineStore.existing(context, binding)
                    ?: return@withLock ManagedPreservedCopies(binding, false, null, null, false, emptyList())
                SyncRepository(store.context, folderGrants = CallerRetainedFolderGrants(store.context),
                    requireStoreBinding = store::requireCurrentBinding).inspectManagedCopies(binding)
            } }
    }

    private data class NativeOwner(val identity: NativeAttachmentIdentity,
        val bundle: ManagedFolderRunBundle,
        val providerGeneration: String, val accountGeneration: Long?,
        val execution: NativeFolderExecution?) {
        // The repository monitor guards admission, invalidation and publication.
        var peerObservation = Any()
    }
    private data class PendingNativeRun(val set: SyncSet, val owner: NativeOwner,
        val completion: ManagedCompletion, val run: NativeFolderRun?)
    internal val nativePeerChanges = nativePeerRevision.asStateFlow()
    private val nativeOwners = linkedMapOf<String, NativeOwner>()
    private val nativeCompleted = linkedMapOf<String, NativeCompletedDetails>()
    private val nativePending = mutableListOf<PendingNativeRun>()
    private var nativeClosed = false
    private val nativeFactory = (context.applicationContext as? SyncFeatureHost)?.nativeFolderExecutions
    init { if (nativeCompletedOwner) synchronized(nativeBackends) { nativeBackends += java.lang.ref.WeakReference(this) } }

    /** Backend destruction/account replacement retires its actual engine, never a query lease. */
    @Synchronized internal fun retireNativeCompletedViews(close: Boolean = false) {
        nativeClosed = nativeClosed || close
        nativeCompleted.clear()
        nativeOwners.values.forEach { owner -> try { owner.execution?.close() } catch (_: Exception) { } }
        nativeOwners.clear()
    }

    @Synchronized internal fun nativeCompletedViews(saved: List<SyncSet>, account: String?, provider: String?): Map<String, NativeCompletedDetails> {
        val current = saved.groupBy { it.id }
        val invalid = nativeOwners.filter { (id, owner) ->
            val set = current[id]?.singleOrNull()
            set == null || NativeAttachmentIdentity.of(set) != owner.identity || set.accountId != account ||
                provider != owner.providerGeneration || !set.enabled
        }.keys.toList()
        invalid.forEach { id ->
            nativeOwners.remove(id)?.let { try { it.execution?.close() } catch (_: Exception) { } }
            nativeCompleted.remove(id)
        }
        return nativeCompleted.toMap()
    }

    @Synchronized private fun beginNativeRun(set: SyncSet, resources: List<SyncResourceIdentity>, completion: ManagedCompletion) {
        if (!nativeCompletedOwner || client.existingOnly || client.appId != CenteralClient.APP_ID || nativeClosed) return
        val provider = client.providerGeneration?.takeIf { it.isNotBlank() } ?: return
        val identity = NativeAttachmentIdentity.of(set)
        val generation = activeNativeAccountGeneration
        val byId = resources.associateBy { it.id }
        val bundle = ManagedFolderRunBundle(client.appId, set.id,
            byId.getValue("sync/${set.id}/files").publicKey,
            byId.getValue("sync/${set.id}/manifest").publicKey,
            byId.getValue("sync/${set.id}/entries").publicKey)
        val previous = nativeOwners[set.id]
        if (previous != null && (previous.identity != identity || previous.bundle != bundle ||
                previous.providerGeneration != provider || previous.accountGeneration != generation)) {
            try { previous.execution?.close() } catch (_: Exception) { }
            nativePending.filter { it.owner === previous }.forEach { try { it.run?.cancel() } catch (_: Exception) { } }
            nativePending.removeAll { it.owner === previous }
            nativeOwners.remove(set.id)
        }
        nativeCompleted.remove(set.id)
        val owner = nativeOwners[set.id] ?: run {
            val execution = (nativeFactory ?: client.nativeFolderExecutions)?.open(NativeFolderExecutionBinding(
                checkNotNull(set.accountId), generation, provider, UUID.randomUUID().toString().replace("-", ""),
                bundle, set.treeUri, set.mode))
            NativeOwner(identity, bundle, provider, generation, execution).also { nativeOwners[set.id] = it }
        }
        nativePending.singleOrNull { it.owner === owner }?.let { client.nativeRun = it.run; return }
        val run = try { owner.execution?.begin() } catch (_: Exception) {
            try { owner.execution?.close() } catch (_: Exception) { }
            nativeOwners.remove(set.id)
            throw IllegalStateException("The original folder execution session ended. Retry only after this run closes.")
        }
        nativePending += PendingNativeRun(set, owner, completion, run)
        client.nativeRun = run
    }

    internal suspend fun refreshCompletedPeers(set: SyncSet) = owned {
        forAccount(setAccount(set)) {
            val original = synchronized(this@SyncRepository) { nativeOwners[set.id] }
            check(original != null && original.execution != null) {
                if (set.enabled) "Use Sync now for this folder, then refresh devices."
                else "Use Resume, then Sync now, then Refresh devices for this folder."
            }
            check(sets().singleOrNull { it.id == set.id } == set && NativeAttachmentIdentity.of(set) == original.identity &&
                client.providerGeneration == original.providerGeneration) { "The folder execution owner changed. Refresh this folder." }
            val observation = synchronized(this@SyncRepository) {
                check(nativeOwners[set.id] === original)
                nativeCompleted[set.id]?.let { nativeCompleted[set.id] = it.copy(peers = emptyList(), targets = emptyList()) }
                original.peerObservation
            }
            val targets = original.execution.targets()
            client.currentAccount()
            synchronized(this@SyncRepository) {
                check(nativeOwners[set.id] === original && sets().singleOrNull { it.id == set.id } == set)
                check(original.peerObservation === observation) { "Device connections changed. Refresh devices and choose again." }
                val previous = nativeCompleted[set.id] ?: NativeCompletedDetails.Unavailable
                nativeCompleted[set.id] = previous.copy(peers = emptyList(), targets = targets)
            }
        }
    }

    internal suspend fun checkCompletedPeer(set: SyncSet, target: NativeFolderPeerTarget) = owned {
        forAccount(setAccount(set)) {
            val original = synchronized(this@SyncRepository) { nativeOwners[set.id] }
            check(original != null && original.execution != null && sets().singleOrNull { it.id == set.id } == set &&
                NativeAttachmentIdentity.of(set) == original.identity && client.providerGeneration == original.providerGeneration)
            val (targets, observation) = synchronized(this@SyncRepository) {
                check(nativeOwners[set.id] === original)
                val current = nativeCompleted[set.id]
                val targets = current?.targets.orEmpty()
                check(target in targets) { "Refresh devices and choose the current connection." }
                if (current != null) nativeCompleted[set.id] = current.copy(peers = emptyList())
                targets to original.peerObservation
            }
            val checked = original.execution.check(target)
            client.currentAccount()
            synchronized(this@SyncRepository) {
                check(nativeOwners[set.id] === original && sets().singleOrNull { it.id == set.id } == set)
                check(original.peerObservation === observation) { "Device connections changed. Refresh devices and choose again." }
                nativeCompleted[set.id] = checked.copy(targets = targets)
            }
        }
    }

    // Set only while the real operationMutex owner is executing this repository.
    private var activeNativeAccountGeneration: Long? = null

    @Synchronized private fun finishNativeRuns(success: Boolean, cancelled: Boolean) {
        val pending = nativePending.toList()
        nativePending.clear()
        for (item in pending) {
            val current = try { !nativeClosed && nativeOwners[item.set.id] === item.owner &&
                sets().singleOrNull { it.id == item.set.id }?.let { NativeAttachmentIdentity.of(it) } == item.owner.identity
            } catch (_: Exception) { false }
            val completed = item.completion.completed.takeIf { success && current }
            val observed = try {
                if (cancelled) { item.run?.cancel(); false }
                else item.run?.finish(completed) ?: false
            } catch (_: Exception) {
                // Reporting failure cannot turn already committed data into a failed run.
                try { item.owner.execution?.close() } catch (_: Exception) { }
                if (nativeOwners[item.set.id] === item.owner) nativeOwners.remove(item.set.id)
                false
            }
            if (cancelled || item.run == null) {
                // A later admitted run may create a fresh session. This does not
                // retry this attempt or clear uncertain-work inventory in the Provider.
                if (nativeOwners[item.set.id] === item.owner) nativeOwners.remove(item.set.id)
                try { item.owner.execution?.close() } catch (_: Exception) { }
            }
            if (observed && completed != null) NativeCompletedView.from(completed)?.let { view ->
                nativeCompleted[item.set.id] = NativeCompletedDetails(view, android.os.SystemClock.elapsedRealtime())
            }
        }
    }

    private val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
    private val rootReservations = SyncRootReservationBinding(context)
    private fun folderPicker() = PendingFolderPicker(prefs,
        validateRoot = rootReservations::validateNative, prepareRoot = rootReservations::prepareNative)

    internal suspend fun reserveManagedRoot(id: String, tree: Uri, expected: SyncRootReservationBinding) = owned {
        synchronized(folderGrantLock) {
            check(expected.requireInstalled() === rootReservations.requireInstalled()) { "The folder reservation owner changed." }
            rootReservations.reserve(id, tree, nativeRootSnapshot())
        }
    }

    internal suspend fun updateReservedRoot(id: String, expected: SyncRootReservationBinding) = owned {
        synchronized(folderGrantLock) {
            check(expected.requireInstalled() === rootReservations.requireInstalled()) { "The folder reservation owner changed." }
            rootReservations.update(id, nativeRootSnapshot())
        }
    }

    internal suspend fun settleManagedRoot(id: String, expected: SyncRootReservationBinding) = owned {
        synchronized(folderGrantLock) {
            check(expected.requireInstalled() === rootReservations.requireInstalled()) { "The folder reservation owner changed." }
            rootReservations.settle(id, nativeRootSnapshot())
        }
    }

    private fun nativeRootSnapshot(): NativeFolderRootSnapshot {
        check(Thread.holdsLock(folderGrantLock) && retrySessions != null)
        val roots = mutableListOf<NativeFolderRoot>()
        fun add(key: String, value: String, source: NativeFolderRootSource) {
            val uri = Uri.parse(value)
            reservationTreeIdentity(uri)
            roots += NativeFolderRoot(key, uri, source)
        }
        sets().forEachIndexed { index, set -> add("set:$index:${set.id}", set.treeUri, NativeFolderRootSource.Configuration) }
        val picker = folderPicker()
        val selected = picker.retainedRoot()
        selected?.let { add("picker", it.toString(), NativeFolderRootSource.PickerResult) }
        prefs.getString("replacement", null)?.let {
            add("replacement", JSONObject(it).getString("tree"), NativeFolderRootSource.Replacement)
        }
        BackupCatalog.snapshot(context, prefs)?.records?.forEachIndexed { index, raw ->
            add("sql-backup:$index", JSONObject(raw).getString("tree"), NativeFolderRootSource.SqlBackup)
        }
        BackupCatalog.legacyRecords(prefs).objects().forEachIndexed { index, raw ->
            add("legacy-backup:$index", raw.getString("tree"), NativeFolderRootSource.LegacyBackup)
        }
        pendingFolderGrantReleases().forEachIndexed { index, tree ->
            add("pending-release:$index", tree, NativeFolderRootSource.PendingRelease)
        }
        return NativeFolderRootSnapshot(roots, picker.hasPending() && selected == null)
    }
    private data class AccountBinding(val accountId: String, val client: CenteralClient)
    private class AccountOperation(val repository: SyncRepository, val admission: SyncAccountAdmission?) : AbstractCoroutineContextElement(Key) {
        companion object Key : CoroutineContext.Key<AccountOperation>
        var binding: AccountBinding? = null
    }
    private var operationClient: CenteralClient? = null
    private val client: CenteralClient get() = checkNotNull(operationClient) { "Sync account was not admitted" }

    /** One foreground action may contain several independently cleaned-up repository stages. */
    internal suspend fun <T> withAccountOperation(
        admission: SyncAccountAdmission? = null,
        captureBeforeQueue: Boolean = false,
        block: suspend () -> T,
    ): T {
        val inherited = currentCoroutineContext()[AccountOperation]
        if (inherited?.repository === this) {
            check(admission == null || inherited.admission == admission) { "The sync account operation changed. Retry from the intended account." }
            return block()
        }
        val operation = AccountOperation(this, admission)
        return try {
            withContext(operation) {
                if (captureBeforeQueue) withContext(Dispatchers.IO) {
                    // Provider-dependent UI actions pin the native owner before waiting
                    // for another repository operation. The submit-time host generation
                    // is checked atomically by the host while capturing that owner.
                    val account = admission?.let { checkedAccountId(it.accountId) } ?: accountClient.currentAccount()
                    bindAccount(operation, account).currentAccount()
                }
                block()
            }
        } finally {
            // No binding survives action completion, cancellation, or failed owned cleanup.
            operation.binding = null
        }
    }

    private suspend fun accountOperation(): AccountOperation =
        checkNotNull(currentCoroutineContext()[AccountOperation]?.takeIf { it.repository === this })

    private suspend fun currentAccount(): String {
        val operation = accountOperation()
        val scoped = operation.binding?.client ?: operation.admission?.let {
            bindAccount(operation, checkedAccountId(it.accountId))
        } ?: accountClient
        return scoped.currentAccount()
    }

    private fun bindAccount(operation: AccountOperation, account: String): CenteralClient {
        operation.admission?.let { admitted ->
            check(admitted.accountGeneration != null || !admitted.providerGeneration.isNullOrBlank()) {
                "Refresh Files to verify the current Centeral session before continuing."
            }
            check(checkedAccountId(admitted.accountId) == account) {
                "The Centeral account changed. Return to the intended account and retry."
            }
        }
        val binding = operation.binding ?: AccountBinding(account,
            accountClient.forAccount(account, operation.admission?.accountGeneration,
                operation.admission?.providerGeneration)).also {
            operation.binding = it
        }
        check(binding.accountId == account) { "The Centeral account changed. Return to the intended account and retry." }
        return binding.client
    }

    private suspend fun <T> forAccount(accountId: String, block: suspend () -> T): T {
        check(retrySessions != null && operationClient == null)
        val scoped = bindAccount(accountOperation(), checkedAccountId(accountId))
        // Every stage and folder retains the first atomic account/Provider-generation admission.
        scoped.currentAccount()
        operationClient = scoped
        return try { block() } finally { scoped.nativeRun = null; operationClient = null }
    }

    private fun pendingAccount(operation: PendingFolderOperation): String = operation.accountId?.let(::checkedAccountId)
        ?: error("This saved folder selection has no account identity. Cancel folder selection, then choose the folder again.")

    private fun setAccount(set: SyncSet): String = set.accountId?.let(::checkedAccountId)
        ?: error("Confirm the Centeral account for ${set.name} before syncing. Your local folder is kept.")
    private data class RetrySession(
        val identity: RetryProgressIdentity,
        val store: RetryProgressStore,
        var rawManifest: String?,
        var storedBase: Map<String, Entry>,
        val effectiveBase: MutableMap<String, Entry>,
    )
    // Only operationMutex's owner may retain these maps. A new operation/recreated
    // repository reloads SQLite once and resolves any unfinished manifest handoff.
    private var retrySessions: MutableMap<String, RetrySession>? = null
    private var backupCatalog: BackupCatalog? = null
    private var recoveryWriteFailed = false

    val recoveryChanges = recoveryRevision.asStateFlow()

    private fun checkRecoveryWrites() {
        check(!recoveryWriteFailed) { "Backup recovery must be reopened before continuing" }
    }

    private fun openBackupCatalog(): BackupCatalog = BackupCatalog.open(context, prefs) { keys ->
        val editor = prefs.edit()
        keys.forEach(editor::remove)
        commitChecked(editor, keys, "Cannot finish saved backup migration; all recovery data has been kept")
    }

    private fun <T> withBackupCatalog(block: (BackupCatalog) -> T): T {
        checkRecoveryWrites()
        val owned = retrySessions != null
        try {
            val result = if (owned) {
                val catalog = backupCatalog ?: openBackupCatalog().also { backupCatalog = it }
                block(catalog)
            } else openBackupCatalog().trackedUse(block)
            // Notification is only a wake-up hint. Startup reads durable catalog state independently.
            synchronized(recoveryRevision) { recoveryRevision.value += 1 }
            return result
        } catch (failure: Throwable) {
            if (owned) recoveryWriteFailed = true
            synchronized(recoveryRevision) { recoveryRevision.value += 1 }
            throw failure
        }
    }

    private fun closeRetrySessions() {
        val sessions = retrySessions
        retrySessions = null
        var failure: Throwable? = null
        sessions?.values?.forEach { session ->
            try { session.store.close() } catch (problem: Throwable) {
                if (failure == null) failure = problem else if (failure !== problem) failure.addSuppressed(problem)
            }
        }
        try { backupCatalog?.close() } catch (problem: Throwable) {
            if (failure == null) failure = problem else if (failure !== problem) failure.addSuppressed(problem)
        } finally { backupCatalog = null; recoveryWriteFailed = false }
        failure?.let { throw it }
    }

    private fun rejectLegacyProgress(id: String) {
        check(!prefs.contains("reconcile.$id")) {
            "Unsupported sync retry state is retained; folder recovery cannot continue"
        }
    }

    private fun retrySession(set: SyncSet): RetrySession {
        rejectLegacyProgress(set.id)
        val (authority, treeId) = folderGrantIdentity(set.treeUri)
        val identity = RetryProgressIdentity(set.id, authority, treeId)
        val sessions = checkNotNull(retrySessions)
        sessions[set.id]?.let {
            check(it.identity == identity) { "Sync retry state belongs to a different folder" }
            return it
        }
        val raw = prefs.getString("manifest.${set.id}", null)
        val store = RetryProgressStore.open(context, identity, raw)
        try {
            val base = parseStoredManifest(raw ?: "{}")
            val effective = base.toMutableMap()
            store.applied.forEach { (path, revision) ->
                check(effective[path] == revision.before || effective[path] == revision.entry) {
                    "Sync retry baseline changed: $path"
                }
                effective[path] = revision.entry
            }
            validateManifest(effective)
            return RetrySession(identity, store, raw, base, effective).also { sessions[set.id] = it }
        } catch (failure: Throwable) {
            try { store.close() } catch (close: Throwable) {
                ManagedCleanupObservation.closedWithFailure(close)
                if (close !== failure) failure.addSuppressed(close)
            }
            throw failure
        }
    }
    // Called only by a sync holding operationMutex, before any resource publication.
    // A constructor must remain usable when the first durable identity write fails.
    private fun deviceOrigin(): String {
        check(retrySessions != null)
        return prefs.getString("origin", null) ?: UUID.randomUUID().toString().also {
            commitChecked(prefs.edit().putString("origin", it), listOf("origin"), "Cannot save device identity")
        }
    }

    fun sets(): List<SyncSet> {
        requireStoreBinding()
        return parseSets(prefs.getString("sets", "[]") ?: "[]")
    }
    internal fun localResults(saved: List<SyncSet> = sets()): Map<String, SyncLocalResultView> {
        requireStoreBinding()
        val values = prefs.all
        return saved.associate { set ->
            val decoded = SyncLocalResultCodec.decode(values[LOCAL_RESULT_PREFIX + set.id], set)
            set.id to if (decoded is SyncLocalResultView.Recorded && decoded.result.completedAtMs != set.lastSyncMs)
                SyncLocalResultView.Unavailable else decoded
        }
    }
    val busy = operationBusy.asStateFlow()

    // Events only: observers use the same saved rows and admitted discovery as their snapshot.
    internal val folderSyncChanges: Flow<Unit> get() = activeFolderSync.map { }
    internal fun folderActivity(saved: List<SyncSet>, account: String?, provider: String?): SyncFolderActivity? {
        requireStoreBinding()
        return activeFolderSync.value?.takeIf { it.preferences === prefs }?.observation
            ?.takeIf { it.matches(saved, account, provider) }
    }

    internal fun savedFolderFeedback(additional: String? = null): SavedFolderFeedback {
        val unscopedErrors = listOfNotNull(
            prefs.getString("last_error", null), prefs.getString(DISCOVERY_ERROR_KEY, null),
            prefs.getString(ProviderAccess.ACCESS_ERROR_KEY, null), prefs.getString(PICKER_ERROR_KEY, null),
        )
        val removalFailed = prefs.contains(FOLDER_REMOVAL_ERROR_KEY)
        val notice: Result<FolderSyncNotice?> = try {
            Result.success(prefs.getString(FOLDER_SYNC_NOTICE_KEY, null)?.let(FolderSyncNotice::parse))
        } catch (failure: Exception) {
            Result.failure(failure)
        }
        val noticeError = notice.fold({ it?.text() }, {
            "Saved folder sync status is unavailable. Its recovery information has been kept."
        })
        val errors = (unscopedErrors + listOfNotNull(
            if (removalFailed) FOLDER_REMOVAL_SAVE_ERROR else null, noticeError, additional,
        )).distinct()
        val reviewIds = if (unscopedErrors.isNotEmpty() || additional != null || notice.isFailure ||
            prefs.hasUnscopedFolderRecovery()) null
        else try {
            buildSet<String> {
                if (removalFailed) addAll(failedFolderRemovalIds())
                // The current saved account determines account confirmation and mismatch.
                for (issue in notice.getOrNull()?.issues.orEmpty()) {
                    if (issue.kind == "local_read" || issue.kind == "remote_unavailable") add(issue.setId)
                }
            }
        } catch (_: Exception) {
            null
        }
        return SavedFolderFeedback(errors, reviewIds)
    }

    internal fun lastErrors(additional: String? = null): List<String> = savedFolderFeedback(additional).errors

    // Only this dedicated record grants authority over a folder's notice. Legacy
    // and concurrently replaced last_error strings are never inspected or cleared.
    private fun settleFolderSyncNotice(id: String, editor: android.content.SharedPreferences.Editor,
        keys: MutableList<String>) {
        val notice = try {
            prefs.getString(FOLDER_SYNC_NOTICE_KEY, null)?.let(FolderSyncNotice::parse)
        } catch (_: Exception) { null } ?: return
        val remaining = notice.issues.filterNot { it.setId == id }
        if (remaining.size == notice.issues.size) return
        if (remaining.isEmpty()) editor.remove(FOLDER_SYNC_NOTICE_KEY)
        else editor.putString(FOLDER_SYNC_NOTICE_KEY, notice.copy(issues = remaining).json())
        keys += FOLDER_SYNC_NOTICE_KEY
    }

    fun lastError(additional: String? = null): String? =
        lastErrors(additional).takeIf { it.isNotEmpty() }?.joinToString("\n")
    fun lastInfo(): String? {
        val snapshot = BackupCatalog.snapshot(context, prefs) ?: return prefs.getString("last_info", null)
        if (!snapshot.notice.visible) return null
        val listing = retainedInfo(JSONArray(snapshot.records.map(::JSONObject)))
        return snapshot.notice.warning ?: ((snapshot.notice.restored ?: "") + listing)
    }

    internal fun retainedBackupRecords(): JSONArray = BackupCatalog.snapshot(context, prefs)?.let {
        JSONArray(it.records.map(::JSONObject))
    } ?: BackupCatalog.legacyRecords(prefs)

    /** Read-only snapshot under the same mutex as reconciliation. Never invokes owned(), which can save errors. */
    private fun inspectManagedCopies(binding: ManagedFolderEngineBinding): ManagedPreservedCopies {
            requireStoreBinding()
            val saved = sets()
            check(saved.size <= 1 && saved.all { it.id == binding.setId && it.accountId == binding.account &&
                it.treeUri == binding.treeUri && it.mode == binding.mode && it.groupIds.isEmpty() &&
                !it.resourceCreationPending }) { "The saved application folder binding changed" }
            val current = saved.singleOrNull()
            val records = retainedBackupRecords()
            val copies = (0 until records.length()).map { index ->
                ManagedPreservedCopy.fromSaved(records.getJSONObject(index), binding.treeUri)
            }
            requireStoreBinding()
            return ManagedPreservedCopies(binding, true, current?.lastConflictCount, current?.lastConflictMs,
                prefs.contains("replacement"), java.util.Collections.unmodifiableList(copies))
    }

    internal suspend fun backupDetails(): SyncBackupDetails = withContext(Dispatchers.IO) {
        val snapshot = BackupCatalog.snapshot(context, prefs)
            ?: error("Saved backup details changed; refresh the backup notice")
        SyncBackupDetails(snapshot.notice.revision, snapshot.notice.count,
            retainedDisplayInfo(JSONArray(snapshot.records.map(::JSONObject))))
    }

    internal fun lastInfoNotice(): SyncInfoNotice? {
        val catalog = try { BackupCatalog.readNotice(context, prefs) } catch (failure: Exception) {
            return backupReadFailure(failure)
        }
        if (catalog != null) {
            if (!catalog.visible) return null
            if (catalog.warning != null || catalog.restored != null) {
                // Restoration warnings stay expanded; normal progress reads only bounded metadata.
                return try {
                    val snapshot = BackupCatalog.snapshot(context, prefs) ?: error("Saved backup listing disappeared")
                    val details = retainedDisplayInfo(JSONArray(snapshot.records.map(::JSONObject)))
                    SyncInfoNotice(snapshot.notice.warning?.let { "$it\n$details" }
                        ?: ((snapshot.notice.restored ?: "") + details))
                } catch (failure: Exception) { backupReadFailure(failure) }
            }
            return SyncInfoNotice(if (catalog.count == 1) "1 sync backup retained." else "${catalog.count} sync backups retained.",
                catalog.count, catalog.revision)
        }
        val text = prefs.getString("last_info", null)
        // Read both historical arrays without creating a database or completing migration.
        // Preserve warnings while exposing unique records that the old fallback could hide.
        return try {
            val backups = BackupCatalog.legacyRecords(prefs)
            if (backups.length() == 0) return text?.let(::SyncInfoNotice)
            val previous = JSONArray(prefs.getString("retained_backups", prefs.getString("directory_backups", "[]")) ?: "[]")
            val canonical = retainedInfo(previous)
            val details = retainedDisplayInfo(backups)
            when {
                text == null || text == canonical -> SyncInfoNotice(details, backups.length())
                text.startsWith("Original restored at ") && text.endsWith("\n$canonical") ->
                    SyncInfoNotice(text.removeSuffix(canonical) + details)
                else -> SyncInfoNotice("$text\n$details")
            }
        } catch (failure: Exception) {
            android.util.Log.e("CenteralSync", "Cannot read saved legacy backup information", failure)
            SyncInfoNotice(listOfNotNull(text,
                "Saved backup information is unavailable. Recovery data has been kept.").joinToString("\n"))
        }
    }

    private fun backupReadFailure(failure: Exception): SyncInfoNotice {
        val message = if (failure is android.database.sqlite.SQLiteException || failure is org.json.JSONException) {
            android.util.Log.e("CenteralSync", "Cannot read saved backup information", failure)
            "Recovery data has been kept."
        } else failure.message ?: "Recovery data has been kept."
        return SyncInfoNotice("Saved backup information is unavailable. $message")
    }

    fun observeChanges(listener: android.content.SharedPreferences.OnSharedPreferenceChangeListener) {
        prefs.registerOnSharedPreferenceChangeListener(listener)
    }

    fun stopObserving(listener: android.content.SharedPreferences.OnSharedPreferenceChangeListener) {
        prefs.unregisterOnSharedPreferenceChangeListener(listener)
    }

    private suspend fun <T> owned(
        errorKey: String = "last_error",
        coordinateProcesses: () -> Boolean = { false },
        block: suspend () -> T,
    ): T = withAccountOperation { withContext(Dispatchers.IO) {
        operationMutex.withLock {
            requireStoreBinding()
            operationBusy.value = true
            check(retrySessions == null)
            retrySessions = linkedMapOf()
            try {
                val result = withSyncOperationOwnership(
                    acquire = { if (coordinateProcesses()) operationLeases.acquire() else null },
                    finishOwned = ::closeRetrySessions,
                    operation = block,
                )
                currentCoroutineContext().ensureActive()
                // Session close and the kernel owner close both succeeded before observation.
                val currentProvider = try {
                    accountOperation().binding?.client?.currentAccount()
                    true
                } catch (_: Exception) { false }
                finishNativeRuns(success = currentProvider, cancelled = false)
                result
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (cancelled: android.os.OperationCanceledException) {
                // Platform cancellation must follow the same owner/worker cleanup path.
                throw CancellationException("Sync operation was cancelled").apply { initCause(cancelled) }
            } catch (failure: Exception) {
                var reportedFailure = failure
                try {
                    val notice = when (failure) {
                        is FolderReadFailure -> {
                            val previous = prefs.getString(FOLDER_SYNC_NOTICE_KEY, null)?.let(FolderSyncNotice::parse)
                            FolderSyncNotice(null, previous?.issues.orEmpty().filterNot { it.setId == failure.issue.setId } + failure.issue)
                        }
                        is FolderSyncNoticeFailure -> failure.notice
                        else -> null
                    }
                    if (notice != null && errorKey == "last_error") {
                        // Do not replace malformed/future status that we cannot safely interpret.
                        prefs.getString(FOLDER_SYNC_NOTICE_KEY, null)?.let(FolderSyncNotice::parse)
                        commitChecked(prefs.edit().putString(FOLDER_SYNC_NOTICE_KEY, notice.json()),
                            listOf(FOLDER_SYNC_NOTICE_KEY), "Cannot save folder sync status")
                        // Match the exact persisted display item so foreground ownership
                        // can transfer even when an earlier folder remains unresolved.
                        if (failure is FolderReadFailure) reportedFailure = IOException(notice.text(), failure)
                    } else {
                        // Generic errors may also be written outside operationMutex.
                        val key = if (failure is FolderRemovalSaveFailure) FOLDER_REMOVAL_ERROR_KEY else errorKey
                        val value = if (failure is FolderRemovalSaveFailure) {
                            JSONArray((failedFolderRemovalIds() + failure.setId).distinct()).toString()
                        } else failure.message ?: failure.toString()
                        commitChecked(prefs.edit().putString(key, value), listOf(key), "Cannot save sync error")
                    }
                } catch (persistenceFailure: Exception) { failure.addSuppressed(persistenceFailure) }
                throw reportedFailure
            } finally {
                // Failure/cancellation/owned-close uncertainty has no completed view.
                finishNativeRuns(success = false, cancelled = !currentCoroutineContext().isActive)
                operationBusy.value = false
            }
        }
    } }

    private fun discoveryGroupCatalog(accountId: String): SyncGroupCatalog {
        if (client.existingOnly) return SyncGroupCatalog.Unavailable("Group sharing is unavailable in this session.")
        val rows = try {
            client.groups()
        } catch (denied: SecurityException) {
            if (denied.message != "This operation is outside the app's approved permissions.") throw denied
            return SyncGroupCatalog.Unavailable("Group sharing is unavailable. ${denied.message}")
        } catch (rejected: CenteralRequestRejected) {
            if (rejected.operation != "list_groups" || rejected.code != "permission_denied") throw rejected
            return SyncGroupCatalog.Unavailable("Group sharing is unavailable. ${rejected.message}")
        }
        return SyncGroupCatalog.Loaded(rows.objects().map { it.syncGroup(accountId, client.appId) })
    }

    internal suspend fun discover(): SyncDiscovery = owned(errorKey = DISCOVERY_ERROR_KEY) {
        val accountId = currentAccount()
        forAccount(accountId) {
            if (!client.existingOnly) client.registerApp()
            val groupCatalog = discoveryGroupCatalog(accountId)
            currentCoroutineContext().ensureActive()
            val attached = sets().map { it.id }.toSet()
            val resources = client.listResources().objects()
            val gateway = client.syncBundleGateway()
            val available = resources.mapNotNull { resource ->
                val key = resource.getJSONObject("key")
                if (key.getString("app_id") != client.appId) return@mapNotNull null
                val id = syncBundleMemberId(key.getString("resource_id")) ?: return@mapNotNull null
                if (id in attached) null else AvailableSet(
                    id,
                    resource.optJSONObject("metadata")?.optString("centeralsync.name", "Shared folder") ?: "Shared folder",
                    accountId,
                )
            }.distinctBy { it.id }.mapNotNull { candidate ->
                currentCoroutineContext().ensureActive()
                val identities = syncBundleIdentities(candidate.id, resources, client.appId)
                if (identities.size != syncResourceKinds(candidate.id).size) return@mapNotNull null
                val access = try {
                    identities.values.map { identity ->
                        currentCoroutineContext().ensureActive()
                        gateway.access(identity).also { check(it.identity == identity) { "The sync resource identity changed" } }
                    }
                } catch (_: CenteralResourceReviewRequired) {
                    currentCoroutineContext().ensureActive()
                    return@mapNotNull null
                }
                if (access.any { !it.canRead }) null else candidate.copy(canWrite = access.all { it.canWrite })
            }
            currentCoroutineContext().ensureActive()
            // The folder catalog is current. Any group warning travels with this discovery.
            if (prefs.contains(DISCOVERY_ERROR_KEY)) {
                commitChecked(prefs.edit().remove(DISCOVERY_ERROR_KEY), listOf(DISCOVERY_ERROR_KEY),
                    "Cannot save discovery result")
            }
            SyncDiscovery(groupCatalog, available, accountId, client.providerGeneration)
        }
    }

    /** Read remote grants without starting a sync or changing local scheduling requirements. */
    internal suspend fun discoverSharing(): SyncDiscovery = owned {
        check(!accountClient.existingOnly) { "Managed execution cannot inspect unrelated group grants" }
        val account = currentAccount()
        forAccount(account) {
            val groups = client.groups().objects().map { it.syncGroup(account, client.appId) }
            SyncDiscovery(SyncGroupCatalog.Loaded(groups), emptyList(), account, client.providerGeneration)
        }
    }

    internal suspend fun discoverApplication(includeGroups: Boolean = true): ApplicationSyncDiscovery = owned(errorKey = DISCOVERY_ERROR_KEY) {
        val account = currentAccount()
        forAccount(account) {
            if (!client.existingOnly) client.registerApp()
            val resources = client.listResources().objects()
            val gateway = client.syncBundleGateway()
            val attached = sets().map { it.id }.toSet()
            val folders = resources.mapNotNull { resource ->
                val key = resource.getJSONObject("key")
                if (key.getString("app_id") != client.appId) return@mapNotNull null
                val id = syncBundleMemberId(key.getString("resource_id")) ?: return@mapNotNull null
                val name = resource.optJSONObject("metadata")?.optString("centeralsync.name", "Shared folder") ?: "Shared folder"
                if (id in attached) null else id to name
            }.distinctBy { it.first }.mapNotNull { (id, name) ->
                currentCoroutineContext().ensureActive()
                val bundle = syncBundleIdentities(id, resources, client.appId)
                if (bundle.keys != syncResourceKinds(id).keys) return@mapNotNull null
                val access = bundle.values.map { identity ->
                    currentCoroutineContext().ensureActive()
                    gateway.access(identity).also { check(it.identity == identity) }
                }
                if (access.any { !it.canRead }) null else ApplicationAvailableFolder(
                    client.appId, account, checkNotNull(client.providerGeneration),
                    AvailableSet(id, name, account, access.all { it.canWrite }), syncResourceKinds(id).keys.map(bundle::getValue),
                )
            }
            ApplicationSyncDiscovery(account, if (!includeGroups || client.existingOnly) emptyList() else client.groups().objects().map { it.syncGroup(account, client.appId) }, folders)
        }
    }

    internal suspend fun addApplication(tree: Uri, name: String, groups: Set<String>, account: String,
        mode: SyncMode, selection: ApplicationAvailableFolder?): SyncSet = owned {
        forAccount(account) {
            if (selection != null) {
                check(selection.appId == client.appId && selection.accountId == account &&
                    selection.providerGeneration == client.providerGeneration) {
                    "The selected app, account, or Provider changed. Discover the folder again."
                }
                // Revalidate before addOwned can reuse a saved tree or ID; no grant or config write precedes this.
                val gateway = client.syncBundleGateway()
                val current = syncBundleIdentities(selection.id, gateway.resources(), client.appId)
                check(current == selection.bundle.associateBy { it.id } && current.keys == syncResourceKinds(selection.id).keys) {
                    "The selected folder resources changed. Discover the folder again."
                }
                current.values.forEach { identity ->
                    currentCoroutineContext().ensureActive()
                    checkSyncAccess(mode, identity, gateway.access(identity))
                }
            }
            synchronized(folderGrantLock) {
                val treeIdentity = folderGrantIdentity(tree.toString())
                check(sets().none { folderGrantIdentity(it.treeUri) == treeIdentity || it.id == selection?.id }) {
                    "This folder is already configured. Refresh saved folders before continuing."
                }
                addOwned(tree, name, groups.toSet(), selection?.available, account, mode).set
            }
        }
    }

    suspend fun add(tree: Uri, name: String, groups: Set<String>, available: AvailableSet? = null,
        accountId: String, mode: SyncMode = SyncMode.SendReceive): SyncSet = owned {
        forAccount(accountId) { synchronized(folderGrantLock) { addOwned(tree, name, groups, available, accountId, mode).set } }
    }

    /** A preference change joins the existing local writer/physical-folder ownership order. */
    suspend fun setEnabled(expectedSet: SyncSet, enabled: Boolean): SyncSet =
        owned(coordinateProcesses = { true }) {
            forAccount(setAccount(expectedSet)) {
                val saved = sets()
                val current = saved.singleOrNull { it.id == expectedSet.id }
                check(current == expectedSet) {
                    "This folder changed. Refresh before changing automatic sync."
                }
                // forAccount revalidates the captured account/Provider after waiting for the
                // writer. No work is cancelled and no tree grant or recovery data is removed.
                val changed = expectedSet.copy(enabled = enabled)
                saveSets(saved.map { if (it.id == expectedSet.id) changed else it })
                changed
            }
        }

    suspend fun setMode(expectedSet: SyncSet, mode: SyncMode): SyncSet = owned(coordinateProcesses = { true }) {
        forAccount(setAccount(expectedSet)) {
            val current = sets()
            check(current.firstOrNull { it.id == expectedSet.id } == expectedSet) {
                "This folder changed. Reopen its settings before changing sync mode."
            }
            check(!prefs.contains("replacement")) {
                "Finish the pending folder recovery before changing sync mode. All recovery data has been kept."
            }
            rejectLegacyProgress(expectedSet.id)
            val changed = expectedSet.copy(mode = mode)
            saveSets(current.map { if (it.id == expectedSet.id) changed else it })
            changed
        }
    }

    internal suspend fun reviewSharing(expectedSet: SyncSet, groupId: String): SyncSharingReview =
        reviewSharingForOwner(expectedSet, groupId, active = false, isRevocation = false)

    internal suspend fun reviewGroupSharing(expectedSet: SyncSet, groupId: String,
        isRevocation: Boolean): SyncSharingReview =
        reviewSharingForOwner(expectedSet, groupId, active = true, isRevocation = isRevocation)

    private suspend fun reviewSharingForOwner(expectedSet: SyncSet, groupId: String,
        active: Boolean, isRevocation: Boolean): SyncSharingReview = owned {
        check(!accountClient.existingOnly) { "Managed execution cannot change remote sharing grants" }
        forAccount(setAccount(expectedSet)) {
            check(sets().firstOrNull { it.id == expectedSet.id }?.sameSharingConfiguration(expectedSet) == true) {
                "This folder changed. Reopen sharing before continuing."
            }
            check((expectedSet.mode.publishes || (active && isRevocation)) &&
                (active || groupId in expectedSet.groupIds))
            val operationContext = currentCoroutineContext()
            val bundle = ensureSyncBundle(expectedSet.copy(mode = SyncMode.ReceiveOnly, resourceCreationPending = false),
                client.syncBundleGateway()) { operationContext.ensureActive() }
            val snapshot = client.request(JSONObject().put("operation", "get_group_access_snapshot").put("group_id", groupId))
            if (active) parseActiveSyncSharingReview(expectedSet, accountOperation().admission?.accountGeneration,
                checkNotNull(client.providerGeneration), groupId, snapshot, bundle, isRevocation, client.appId)
            else parseSyncSharingReview(expectedSet, accountOperation().admission?.accountGeneration,
                checkNotNull(client.providerGeneration), groupId, snapshot, bundle, client.appId)
        }
    }

    internal suspend fun applySharing(review: SyncSharingReview) = owned {
        check(!accountClient.existingOnly) { "Managed execution cannot change remote sharing grants" }
        forAccount(setAccount(review.expectedSet)) {
            check(sets().firstOrNull { it.id == review.expectedSet.id }?.sameSharingConfiguration(review.expectedSet) == true &&
                client.appId == review.appId && client.providerGeneration == review.providerGeneration &&
                accountOperation().admission?.accountGeneration == review.accountGeneration) {
                "The folder, account, or Provider changed. Review sharing again."
            }
            val operationContext = currentCoroutineContext()
            val current = ensureSyncBundle(review.expectedSet.copy(mode = SyncMode.ReceiveOnly, resourceCreationPending = false),
                client.syncBundleGateway()) { operationContext.ensureActive() }
            check(current == review.bundle) { "The folder resources changed. Review sharing again." }
            val response = client.request(syncSharingRequest(review))
            check(response.getString("result") == "applied") { "The sharing outcome is unconfirmed. Review current access before retrying." }
        }
    }

    internal suspend fun beginFolderSelection(operation: PendingFolderOperation,
        preparationId: String = UUID.randomUUID().toString()) = owned(errorKey = PICKER_ERROR_KEY) {
        forAccount(pendingAccount(operation)) {
            synchronized(folderGrantLock) {
                folderPicker().begin(operation, preparationId)
                clearPickerError()
            }
        }
    }

    internal suspend fun cancelPreparedFolderSelection(preparationId: String) = owned(errorKey = PICKER_ERROR_KEY) {
        synchronized(folderGrantLock) {
            val picker = folderPicker()
            if (picker.ownsPreparation(preparationId)) {
                // A canceled prepare may finish after its UI disappeared. It owns only
                // this exact journal, never a later attempt with identical form values.
                picker.requestCancel()
                picker.cancel(folderGrants, ::folderTreeOwned)
                clearPickerError()
            }
        }
    }

    internal suspend fun confirmAccount(expectedSet: SyncSet, accountId: String) = owned {
        check(expectedSet.accountId == null) { "This folder already has an account. Reopen its details." }
        check(sets().firstOrNull { it.id == expectedSet.id } == expectedSet) {
            "The saved folder changed. Close this confirmation and review it again."
        }
        forAccount(accountId) {
            val current = sets()
            check(current.firstOrNull { it.id == expectedSet.id } == expectedSet) {
                "The saved folder changed. Close this confirmation and review it again."
            }
            saveSets(current.map { if (it.id == expectedSet.id) it.copy(accountId = checkedAccountId(accountId)) else it })
        }
    }

    private fun addOwned(tree: Uri, name: String, groups: Set<String>, available: AvailableSet?, accountId: String,
        mode: SyncMode = SyncMode.SendReceive): FolderSelectionOutcome {
        rootReservations.validateNative(tree)
        check(!client.existingOnly || (available != null && groups.isEmpty())) {
            "Managed execution attaches only an approved existing bundle and cannot select remote grants"
        }
        require(available != null || mode != SyncMode.ReceiveOnly) {
            "Receive-only folders must attach an existing sync space."
        }
        available?.let {
            require(validSetId(it.id)) { "Invalid sync folder identity" }
            check(it.accountId == accountId) { "The selected sync space belongs to another account. Refresh and choose it again." }
        }
        val treeIdentity = folderGrantIdentity(tree.toString())
        sets().firstOrNull { folderGrantIdentity(it.treeUri) == treeIdentity || it.id == available?.id }?.let {
            require(available == null || it.id == available.id) { "This folder belongs to another sync space" }
            check(it.accountId == accountId) { "This folder belongs to another or unconfirmed account. Review its account before syncing." }
            return FolderSelectionOutcome(it, reused = true)
        }
        val effectiveName = name.trim().ifBlank { available?.name ?: "Sync ${UUID.randomUUID().toString().take(6)}" }
        syncSpaceNameError(effectiveName)?.let {
            throw IllegalArgumentException(if (available != null) {
                "This sync space's name is too long to attach. Cancel this folder selection and choose another sync space."
            } else it)
        }
        if (available == null && groups.isNotEmpty()) {
            val shareableGroups = client.groups().objects().map { it.syncGroup(accountId, client.appId) }
                .filter { it.canShareNewSpace }.map { it.id }.toSet()
            check(groups.all { it in shareableGroups }) {
                "Sharing a new sync space requires group admin access. Cancel this folder selection, refresh groups, and choose supported groups."
            }
        }
        val set = SyncSet(
            available?.id ?: UUID.randomUUID().toString().replace("-", ""),
            effectiveName,
            tree.toString(),
            groups,
            accountId = checkedAccountId(accountId),
            mode = mode,
            resourceCreationPending = available == null,
        )
        rejectLegacyProgress(set.id)
        // A successful earlier removal may have outlived SQL cleanup. Do not bind
        // its rows to a new folder, even when the same set/tree is attached again.
        RetryProgressStore.clearRemoved(context, set.id, sets().map { it.id }.toSet())
        folderGrants.take(tree, android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION or
            android.content.Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
        saveSets(sets() + set)
        return FolderSelectionOutcome(set, reused = false)
    }

    internal suspend fun recordFolderSelection(tree: Uri?) = owned(errorKey = PICKER_ERROR_KEY) {
        synchronized(folderGrantLock) {
            val picker = folderPicker()
            if (tree == null) picker.cancel(folderGrants, ::folderTreeOwned)
            else picker.recordResult(tree, folderGrants)
            clearPickerError()
        }
    }

    internal suspend fun resumePendingFolderSelection(): Boolean = owned(errorKey = PICKER_ERROR_KEY) {
        synchronized(folderGrantLock) {
            val picker = folderPicker()
            val selection = picker.resume(folderGrants, ::folderTreeOwned)
            selection?.let { pendingAccount(it.operation) }
            val ready = selection != null
            if (ready || !picker.hasPending()) clearPickerError()
            ready
        }
    }

    internal suspend fun cancelPendingFolderSelection() = owned(errorKey = PICKER_ERROR_KEY) {
        synchronized(folderGrantLock) {
            folderPicker().cancel(folderGrants, ::folderTreeOwned)
            clearPickerError()
        }
    }

    internal suspend fun consumePendingFolderSelection(): FolderSelectionOutcome? = owned(errorKey = PICKER_ERROR_KEY) {
        val picker = folderPicker()
        val selection = synchronized(folderGrantLock) { picker.resume(folderGrants, ::folderTreeOwned) }
        if (selection == null) {
            if (!picker.hasPending()) clearPickerError()
            return@owned null
        }
        val accountId = pendingAccount(selection.operation)
        forAccount(accountId) {
            synchronized(folderGrantLock) {
                // Cancel may be requested while the scoped Provider admission is in flight.
                val current = picker.resume(folderGrants, ::folderTreeOwned)
                if (current == null) {
                    if (!picker.hasPending()) clearPickerError()
                    null
                } else {
                    check(current == selection) { "The folder selection changed. Review it before retrying." }
                    val operation = current.operation
                    val outcome = addOwned(current.tree, operation.name, operation.groups, operation.attach, accountId, operation.mode)
                    picker.adopt(folderGrants, ::folderTreeOwned)
                    clearPickerError()
                    outcome
                }
            }
        }
    }

    private fun clearPickerError() {
        if (prefs.contains(PICKER_ERROR_KEY)) {
            commitChecked(prefs.edit().remove(PICKER_ERROR_KEY), listOf(PICKER_ERROR_KEY),
                "Cannot save folder selection recovery")
        }
    }

    // Call only with operationMutex and folderGrantLock held. Recovery can transfer
    // ownership between replacement and backup records while it owns operationMutex.
    private fun folderTreeOwned(tree: Uri): Boolean {
        if (rootReservations.retains(tree)) return true
        val identity = folderGrantIdentity(tree.toString())
        fun sameTree(value: String) = folderGrantIdentity(value) == identity
        if (sets().any { sameTree(it.treeUri) }) return true
        if (pendingFolderGrantReleases().any(::sameTree)) return true
        if (backupsOwnTree(identity)) return true
        return prefs.getString("replacement", null)?.let { sameTree(JSONObject(it).getString("tree")) } ?: false
    }

    suspend fun remove(id: String) { removeChecked(id, null) }

    /** Cleanup-only native admission remains held across this synchronous local journal batch. */
    internal suspend fun recoverManagedLocal(admit: () -> Unit) = owned(coordinateProcesses = { true }) {
        admit()
        recoverReplacement()
        check(!prefs.contains("replacement")) { "Application folder replacement recovery remains pending" }
        admit()
    }

    internal suspend fun removeChecked(id: String, expected: SyncSet?) {
        removeOwned(id, expected, allowProgress = false)
    }

    internal suspend fun removeReviewed(expected: SyncSet): SyncSet? =
        removeOwned(expected.id, expected, allowProgress = true)

    private suspend fun removeOwned(
        id: String,
        expected: SyncSet?,
        allowProgress: Boolean,
    ): SyncSet? = owned(coordinateProcesses = { true }) {
        if (expected != null) {
            val current = sets().filter { it.id == id }
            val matches = current.singleOrNull()?.let { saved ->
                if (allowProgress) saved.matchesRemovalReview(expected) else saved == expected
            }
            // The config commit can precede retry-database cleanup. Keep local removal retryable
            // when the row is gone, while refusing a changed/rebound row with the same ID.
            check(expected.id == id && (current.isEmpty() || matches == true)) {
                "The folder changed. Refresh before removing its configuration."
            }
        }
        require(validSetId(id)) { "Invalid sync folder identity" }
        rejectLegacyProgress(id)
        recoverReplacement()
        synchronized(folderGrantLock) {
            val current = sets()
            val removed = current.singleOrNull { it.id == id }
            val pending = pendingFolderGrantReleases().toMutableSet()
            current.filter { it.id == id }.forEach { pending += it.treeUri }
            val failedIds = failedFolderRemovalIds()
            val keys = mutableListOf("sets", "manifest.$id", "pending_folder_grant_releases")
            val editor = prefs.edit().putString("sets", setsJson(current.filterNot { it.id == id }))
                .remove("manifest.$id")
                .putString("pending_folder_grant_releases", JSONArray(pending.toList()).toString())
            current.singleOrNull { it.id == id }?.let { removed ->
                val resultKey = LOCAL_RESULT_PREFIX + id
                if (SyncLocalResultCodec.decode(prefs.all[resultKey], removed) is SyncLocalResultView.Recorded) {
                    editor.remove(resultKey)
                    keys += resultKey
                }
            }
            if (id in failedIds) {
                val remaining = failedIds.filterNot { it == id }
                if (remaining.isEmpty()) editor.remove(FOLDER_REMOVAL_ERROR_KEY)
                else editor.putString(FOLDER_REMOVAL_ERROR_KEY, JSONArray(remaining).toString())
                keys += FOLDER_REMOVAL_ERROR_KEY
            }
            settleFolderSyncNotice(id, editor, keys)
            try {
                // Configuration and the warnings for this exact removal recover together.
                commitChecked(editor, keys, FOLDER_REMOVAL_SAVE_ERROR)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                throw FolderRemovalSaveFailure(id, failure)
            }
            // The checked configuration removal is the authority. SQL failure
            // retains orphan rows; retry/remove or reattach must finish this first.
            try { retrySessions?.remove(id)?.store?.close() } catch (close: Throwable) {
                ManagedCleanupObservation.closedWithFailure(close)
                throw close
            }
            RetryProgressStore.clearRemoved(context, id, sets().map { it.id }.toSet())
            releasePendingFolderGrants()
            removed
        }
    }

    private class FolderReadFailure(val issue: FolderSyncIssue, cause: Exception) :
        IOException(issue.detail, cause)
    private class FolderSyncNoticeFailure(val notice: FolderSyncNotice) : IllegalStateException(notice.text())

    suspend fun syncAll(): SyncReport = owned(coordinateProcesses = { sets().isNotEmpty() }) {
        val saved = sets().filter { it.enabled }
        val currentAccount = if (saved.isEmpty()) null else currentAccount()
        val skipped = saved.filter { it.accountId != currentAccount }
        val report = SyncReport()
        var completed = 0
        val folderReadFailures = mutableListOf<FolderSyncIssue>()
        for (set in saved.filter { it.accountId != null && it.accountId == currentAccount }) {
            // Each folder and each remote request still admits this exact account.
            // Only classified initial folder reads are isolated. Other Provider,
            // recovery, persistence, and later filesystem failures still abort.
            val current = try {
                syncOwned(set)
            } catch (failure: FolderReadFailure) {
                currentCoroutineContext().ensureActive()
                folderReadFailures += failure.issue
                continue
            }
            report.uploaded += current.uploaded
            report.downloaded += current.downloaded
            report.conflicts += current.conflicts
            completed++
        }
        synchronized(folderGrantLock) { releasePendingFolderGrants() }
        if (skipped.isNotEmpty() || folderReadFailures.isNotEmpty()) {
            val issues = skipped.map { set ->
                val kind = if (set.accountId == null) "account_required" else "other_account"
                val action = if (set.accountId == null) "Confirm account before syncing this folder."
                    else "Return to Centeral account ${set.accountId} to sync this folder."
                FolderSyncIssue(set.id, kind, set.name, action)
            } + folderReadFailures
            throw FolderSyncNoticeFailure(FolderSyncNotice(completed, issues))
        }
        report
    }

    suspend fun sync(set: SyncSet): SyncReport = syncChecked(set, false)

    internal suspend fun syncChecked(set: SyncSet, requireExact: Boolean): SyncReport =
        syncCheckedObserved(set, requireExact, null)

    /** Opt-in first-party observation; ordinary folder sync does not compute a completion digest. */
    internal suspend fun syncManagedChecked(set: SyncSet,
        onProgress: (SyncLocalProgress) -> Unit): ManagedFolderSyncResult {
        check(accountClient.existingOnly) { "Managed run observations require an existing approved bundle" }
        val completion = ManagedCompletion()
        val report = syncCheckedObserved(set, true, completion, onProgress)
        return ManagedFolderSyncResult(report, completion.completed)
    }

    private class ManagedCompletion {
        var uploaded = 0L
        var downloaded = 0L
        var deletedLocal = 0L
        var deletedRemote = 0L
        var preservedLocal = 0L
        var completed: ManagedFolderRunCompletion? = null

        fun finish(appId: String, set: SyncSet, resources: List<SyncResourceIdentity>,
            merged: Map<String, Entry>, report: SyncReport) {
            // Optional reporting cannot turn already committed local data into a failed sync.
            completed = try {
                val kinds = syncResourceKinds(set.id)
                check(resources.size == 3 && resources.map { it.id }.toSet() == kinds.keys)
                check(resources.all { it.kind == kinds.getValue(it.id) && Regex("[0-9a-f]{64}").matches(it.publicKey) })
                val keys = resources.associateBy { it.id }
                val bundle = ManagedFolderRunBundle(appId, set.id,
                    keys.getValue("sync/${set.id}/files").publicKey,
                    keys.getValue("sync/${set.id}/manifest").publicKey,
                    keys.getValue("sync/${set.id}/entries").publicKey)
                ManagedFolderRunCompletion(bundle, set.mode, managedFolderCheckpoint(bundle, merged),
                    merged.size.toLong(), uploaded, downloaded, deletedLocal, deletedRemote,
                    report.conflicts.toLong(), preservedLocal)
            } catch (_: Exception) { null }
        }
    }

    private suspend fun syncCheckedObserved(set: SyncSet, requireExact: Boolean,
        completion: ManagedCompletion?, onProgress: ((SyncLocalProgress) -> Unit)? = null): SyncReport = owned(coordinateProcesses = { true }) {
        val current = sets().firstOrNull { it.id == set.id } ?: error("Sync folder was removed")
        check(!requireExact || sets().filter { it.id == set.id } == listOf(set)) {
            "The folder changed or its saved identity is ambiguous. Refresh before syncing."
        }
        check(current.enabled) { "Automatic sync is paused. Resume this folder before syncing." }
        val report = syncOwned(current, completion, onProgress)
        synchronized(folderGrantLock) { releasePendingFolderGrants() }
        report
    }

    private fun failedFolderRemovalIds(): List<String> {
        val values = JSONArray(prefs.getString(FOLDER_REMOVAL_ERROR_KEY, "[]") ?: "[]")
        return (0 until values.length()).map { index ->
            val value = values.get(index)
            require(value is String && validSetId(value)) { "Cannot read failed sync folder removals" }
            value
        }.distinct()
    }

    private fun pendingFolderGrantReleases(): List<String> {
        val values = JSONArray(prefs.getString("pending_folder_grant_releases", "[]") ?: "[]")
        return (0 until values.length()).map { index ->
            val value = values.get(index)
            require(value is String) { "Cannot read pending folder access cleanup" }
            folderGrantIdentity(value)
            value
        }.distinct()
    }

    private fun folderGrantIdentity(value: String): Pair<String, String> {
        val uri = Uri.parse(value)
        require(uri.scheme == "content" && !uri.authority.isNullOrBlank() && DocumentsContract.isTreeUri(uri)) {
            "Cannot verify saved folder access ownership"
        }
        val id = DocumentsContract.getTreeDocumentId(uri)
        require(id.isNotEmpty()) { "Cannot verify saved folder access ownership" }
        return uri.authority!! to id
    }

    private fun backupsOwnTree(identity: Pair<String, String>): Boolean {
        BackupCatalog.owns(context, prefs, identity.first, identity.second)?.let { return it }
        return listOf("retained_backups", "directory_backups").any { key ->
            JSONArray(prefs.getString(key, "[]") ?: "[]").objects().any {
                // Invalid historical roots retain grants until exact-record recovery resolves them.
                val owner = runCatching { folderGrantIdentity(it.getString("tree")) }.getOrNull()
                owner == null || owner == identity
            }
        }
    }

    // Called only while the repository operation and picker/grant ownership locks are held.
    private fun releasePendingFolderGrants() {
        for (tree in pendingFolderGrantReleases()) {
            if (rootReservations.retains(Uri.parse(tree))) continue
            val identity = folderGrantIdentity(tree)
            fun sameTree(value: String) = folderGrantIdentity(value) == identity
            // Even an intent without a result may be about to acquire this tree. Keep it until settled.
            if (prefs.contains("pending_folder_picker")) continue
            if (sets().any { sameTree(it.treeUri) }) continue
            // Keep both legacy and current records: migration never licenses dropping recovery access.
            if (backupsOwnTree(identity)) continue
            val replacement = prefs.getString("replacement", null)
            if (replacement != null && sameTree(JSONObject(replacement).getString("tree"))) continue
            try {
                // Only this removed tree is eligible. Never sweep other apparently unused grants.
                folderGrants.persisted().filter { (uri, _) ->
                    // Other persisted document grants are not tree roots and are never cleanup candidates.
                    runCatching { folderGrantIdentity(uri.toString()) }.getOrNull() == identity
                }.forEach { (uri, modes) ->
                    if (modes != 0) folderGrants.release(uri, modes)
                }
            } catch (failure: Exception) {
                throw IllegalStateException(FOLDER_RELEASE_ERROR, failure)
            }
            val remaining = pendingFolderGrantReleases().filterNot { it == tree }
            val editor = prefs.edit()
            if (remaining.isEmpty()) editor.remove("pending_folder_grant_releases")
            else editor.putString("pending_folder_grant_releases", JSONArray(remaining).toString())
            val keys = mutableListOf("pending_folder_grant_releases")
            if (remaining.isEmpty() && prefs.getString("last_error", null) in listOf(FOLDER_RELEASE_ERROR, FOLDER_RELEASE_STATE_ERROR)) {
                editor.remove("last_error")
                keys += "last_error"
            }
            commitChecked(editor, keys, FOLDER_RELEASE_STATE_ERROR)
        }
    }

    private suspend fun syncOwned(set: SyncSet, completion: ManagedCompletion? = null,
        onProgress: ((SyncLocalProgress) -> Unit)? = null): SyncReport = forAccount(setAccount(set)) {
        // All callers already own operationMutex and the physical-folder lease. Re-read
        // at execution, so a saved or queued request cannot bypass a completed pause.
        check(set.enabled && sets().singleOrNull { it.id == set.id } == set) {
            "This folder is paused or changed. Refresh before syncing."
        }
        check(!client.existingOnly || set.groupIds.isEmpty()) {
            "Managed execution cannot use group-grant configuration"
        }
        val activity = client.providerGeneration?.takeIf { it.isNotBlank() }?.let { generation ->
            ActiveFolderSync(prefs, SyncFolderActivity(UUID.randomUUID().toString(), set,
                generation, accountOperation().admission?.accountGeneration))
        }
        if (activity != null) activeFolderSync.value = activity
        val observedCompletion = completion ?: ManagedCompletion()
        try {
            activeNativeAccountGeneration = accountOperation().admission?.accountGeneration
            if (!client.existingOnly && client.appId == CenteralClient.APP_ID) {
                // WorkManager and other native repositories invalidate a prior foreground view.
                // They do not borrow that retained backend or manufacture an idle worker owner.
                retireOtherNativeBackends(this)
                synchronized(this) {
                    nativeCompleted.remove(set.id)
                    nativeOwners[set.id]?.let { previous ->
                        if (previous.identity == NativeAttachmentIdentity.of(set) &&
                            previous.providerGeneration == client.providerGeneration &&
                            previous.accountGeneration == activeNativeAccountGeneration) {
                            val run = try { previous.execution?.begin() } catch (failure: Exception) {
                                try { previous.execution?.close() } catch (_: Exception) { }
                                nativeOwners.remove(set.id)
                                throw failure
                            }
                            nativePending += PendingNativeRun(set, previous, observedCompletion, run)
                            client.nativeRun = run
                        } else {
                            try { previous.execution?.close() } catch (_: Exception) { }
                            nativeOwners.remove(set.id)
                        }
                    }
                }
            }
            syncAdmitted(set, observedCompletion) { progress ->
                if (activity != null) updateFolderActivity(activity, progress)
                onProgress?.invoke(progress)
            }
        } finally {
            activeNativeAccountGeneration = null
            // Late cleanup may retire only its original observation, never a successor.
            if (activity != null) updateFolderActivity(activity, null)
        }
    }

    private fun updateFolderActivity(original: ActiveFolderSync, progress: SyncLocalProgress?) {
        while (true) {
            val current = activeFolderSync.value ?: return
            if (current.preferences != original.preferences || current.observation.token != original.observation.token) return
            val next = progress?.let { current.copy(observation = current.observation.copy(progress = it)) }
            if (activeFolderSync.compareAndSet(current, next)) return
        }
    }

    private suspend fun syncAdmitted(set: SyncSet, completion: ManagedCompletion?, observe: (SyncLocalProgress) -> Unit): SyncReport {
        val operationContext = currentCoroutineContext()
        require(validSetId(set.id)) { "Invalid sync folder identity" }
        val origin = deviceOrigin()
        recoverReplacement()
        val session = retrySession(set)
        val base = session.effectiveBase.toMap()
        val observedRevisions = session.store.observed.toMutableMap()
        observedRevisions.entries.removeAll { (path, revision) -> revision.before != base[path] }
        if (!client.existingOnly) client.registerApp()
        val filesId = "sync/${set.id}/files"
        val manifestId = "sync/${set.id}/manifest"
        val entriesId = "sync/${set.id}/entries"
        val resources = ensureSyncBundle(set, client.syncBundleGateway()) { operationContext.ensureActive() }
        // Optional observation is admitted only after the real exact bundle/access check.
        if (completion != null) beginNativeRun(set, resources, completion)
        if (set.resourceCreationPending) {
            saveSets(sets().map { if (it.id == set.id) it.copy(resourceCreationPending = false) else it })
        }
        observe(SyncLocalProgress(SyncLocalPhase.CheckingChanges))
        val remote = try {
            readRemoteEntries(manifestId, entriesId)
        } catch (failure: CenteralRequestRejected) {
            operationContext.ensureActive()
            val initialResourceRead = when (failure.operation) {
                "kv_get_snapshot_range" -> failure.resourceId == manifestId
                "log_read" -> failure.resourceId == entriesId
                else -> false
            }
            if (!initialResourceRead || failure.code != "permission_denied" ||
                failure.message != "resource is not owned by or currently shared with this account") throw failure
            throw FolderReadFailure(FolderSyncIssue(set.id, "remote_unavailable", set.name,
                "This sync space is no longer shared with this account. Restore its share in Centeral or remove this folder from this device; local files are kept."), failure)
        }
        val recoveryDocuments = linkedSetOf<RecoveryDocument>()
        observe(SyncLocalProgress(SyncLocalPhase.Scanning))
        val (documents, local) = try {
            val documents = scanTree(Uri.parse(set.treeUri)) { id, name, directory ->
                recoveryDocuments += RecoveryDocument(id, name, directory)
            }
            var fingerprintBuffer: ByteArray? = null
            val local = documents.associate { document ->
                currentCoroutineContext().ensureActive()
                val buffer = fingerprintBuffer ?: ByteArray(CHUNK_SIZE).also { fingerprintBuffer = it }
                val fingerprint = fingerprintScannedDocument(document, buffer)
                val hash = fingerprint.hash
                val previous = base[document.path]
                val observed = observedRevisions[document.path]?.entry
                val remoteEntry = remote[document.path]
                val sameObserved = observed != null && !observed.deleted && observed.hash == hash && observed.size == fingerprint.size
                val unchanged = observed == null && previous != null && !previous.deleted && previous.hash == hash && previous.size == fingerprint.size
                val scanned = Entry(
                    hash,
                    fingerprint.size,
                    when {
                        sameObserved -> observed.modifiedMs
                        unchanged -> previous.modifiedMs
                        else -> maxOf(document.modifiedMs, previous?.let { nextTimestamp(it.modifiedMs) } ?: 0,
                            observed?.let { nextTimestamp(it.modifiedMs) } ?: 0)
                    },
                    false,
                    origin,
                    chunkCount(fingerprint.size, CHUNK_SIZE),
                    "$hash-$CHUNK_SIZE",
                )
                validateEntry(scanned)
                val current = when {
                    sameObserved -> observed
                    unchanged -> previous
                    // A fresh attachment can already contain the remote bytes. Adopt
                    // that revision only when no baseline or durable local edit exists.
                    previous == null && observed == null && remoteEntry != null &&
                        sameContent(scanned, remoteEntry) -> remoteEntry
                    else -> scanned
                }
                // Persist new files and edits before publication can partly succeed. A
                // later deletion or return to the old bytes is then a new local revision.
                if (observed != null || current != previous) {
                    observedRevisions[document.path] = RetryRevision(previous, current)
                }
                document.path to current
            }
            documents to local
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (cancelled: android.os.OperationCanceledException) {
            throw cancelled
        } catch (failure: IOException) {
            currentCoroutineContext().ensureActive()
            throw FolderReadFailure(FolderSyncIssue(set.id, "local_read", set.name,
                failure.message ?: "Could not read this folder"), failure)
        }
        // An empty scan may make no further remote requests. Recheck the original
        // Provider owner before saving observations or reporting this folder synced.
        client.currentAccount()
        // A catalog entry records ownership, not commit. The recovery above must
        // finish first; another installation's retained files remain ambiguous.
        val ownedRecovery = if (recoveryDocuments.isEmpty()) emptySet()
            else ownedRecoveryDocuments(Uri.parse(set.treeUri))
        val hasUnownedRecovery = recoveryDocuments.any { it !in ownedRecovery }
        val documentUris = indexDocumentUris(documents)
        observe(SyncLocalProgress(SyncLocalPhase.Comparing))
        val report = SyncReport()
        val merged = linkedMapOf<String, Entry>()
        val paths = reconciliationPaths(base.keys, local.keys, remote.keys, observedRevisions.keys)
        val now = observationTimeMs()
        val localCandidates = paths.associateWith { path ->
            val candidate = local[path] ?: run {
                val previous = base[path]
                val observed = observedRevisions[path]?.entry
                when {
                    observed?.deleted == true -> observed
                    previous?.deleted == true && observed == null -> previous
                    previous != null || observed != null -> {
                        val deletion = Entry("", 0,
                            maxOf(now, previous?.let { nextTimestamp(it.modifiedMs) } ?: 0,
                                observed?.let { nextTimestamp(it.modifiedMs) } ?: 0),
                            true, origin, 0)
                        observedRevisions[path] = RetryRevision(previous, deletion)
                        deletion
                    }
                    else -> null
                }
            }
            check(!hasUnownedRecovery || candidate?.deleted != true || candidate == base[path]) {
                "${set.name} (Space ID: ${set.id}): Cannot confirm deletion of '$path' while this folder " +
                    "contains Sync recovery files whose state this app cannot confirm. Keep using the original app " +
                    "for this folder. To sync here, choose Remove from this device, then Attach this " +
                    "sync space to a different local folder. Your local files and remote sync space are kept."
            }
            candidate
        }
        // Observation is durable before any later transfer/publication can fail. It
        // neither advances the reconciliation base nor claims remote publication.
        session.store.saveObserved(observedRevisions)
        for (path in paths) {
            currentCoroutineContext().ensureActive()
            val baseline = base[path]
            val localEntry = localCandidates[path]
            val remoteEntry = remote[path]
            val (selected, conflict) = mergeEntryForMode(set.mode, path, baseline, localEntry, remoteEntry)
            if (conflict) report.conflicts++
            var winner = selected ?: continue
            if (set.mode.publishes && !winner.deleted && winner != remoteEntry && objectChunkSize(winner.objectKey) != CHUNK_SIZE) {
                winner = winner.copy(chunks = chunkCount(winner.size, CHUNK_SIZE), objectKey = "${winner.hash}-$CHUNK_SIZE")
            }
            validateEntry(winner)
            merged[path] = winner
        }
        validateLivePathLengths(merged)
        val outgoingRecords = if (set.mode.publishes) outgoingLogRecords(merged, remote) else emptyList()
        val manifestJson = manifestText(merged)
        // This denominator describes only this reconciliation plan, not another
        // device's backlog or a count of bytes sent over the network.
        val plannedChanges = merged.entries.sumOf { (path, winner) ->
            (if (set.mode.publishes && !winner.deleted && winner != remote[path]) 1 else 0) +
                (if (set.mode.receives && !sameContent(winner, localCandidates[path])) 1 else 0)
        }
        var completedChanges = 0
        fun progress(phase: SyncLocalPhase, file: SyncCurrentFile? = null) =
            observe(SyncLocalProgress(phase, completedChanges, plannedChanges, file))
        progress(SyncLocalPhase.Comparing)
        if (set.mode.publishes) reconcileGroups(set, listOf(filesId, manifestId, entriesId))
        forEachDeletionFirst(merged.entries) { (path, winner) ->
            currentCoroutineContext().ensureActive()
            val remoteEntry = remote[path]
            val localEntry = localCandidates[path]
            if (set.mode.publishes && winner != remoteEntry) {
                // Published manifests can still reference older objects; retain their bytes.
                if (!winner.deleted) {
                    progress(SyncLocalPhase.Uploading)
                    val file = SyncCurrentFile(path, SyncFileDirection.Sending, 0, winner.size)
                    try {
                        uploadFile(filesId, path, documentUris, winner) { bytes ->
                            progress(SyncLocalPhase.Uploading, file.copy(observedBytes = bytes))
                        }
                    } finally { progress(SyncLocalPhase.Uploading) }
                    completion?.let { it.uploaded++ }
                    completedChanges++
                    progress(SyncLocalPhase.Uploading)
                } else completion?.let { it.deletedRemote++ }
                report.uploaded++
            }
            if (set.mode.receives && !sameContent(winner, localEntry)) {
                progress(if (winner.deleted) SyncLocalPhase.Applying else SyncLocalPhase.Downloading)
                if (winner.deleted) {
                    val preserved = deleteDocumentObserved(Uri.parse(set.treeUri), path, localEntry,
                        SyncMutation(set.id, base[path], winner))
                    if (preserved) completion?.let { it.deletedLocal++; it.preservedLocal++ }
                }
                else {
                    val file = SyncCurrentFile(path, SyncFileDirection.Receiving, 0, winner.size)
                    var filePhase = SyncLocalPhase.Downloading
                    try {
                        val snapshot = downloadFile(filesId, path, winner,
                            onPayload = { bytes -> progress(filePhase, file.copy(observedBytes = bytes)) },
                            onStaged = {
                                // Full staged payload still needs hash validation and safe publication.
                                filePhase = SyncLocalPhase.Applying
                                progress(filePhase)
                            })
                        try {
                            val preserved = writeDocumentObserved(Uri.parse(set.treeUri), path, snapshot, winner, localEntry,
                                SyncMutation(set.id, base[path], winner)) { operationContext.ensureActive() }
                            completion?.let { it.downloaded++; if (preserved) it.preservedLocal++ }
                        } finally { snapshot.delete() }
                    } finally { progress(filePhase) }
                }
                report.downloaded++
                completedChanges++
                progress(SyncLocalPhase.Applying)
            }
        }
        progress(SyncLocalPhase.Finalizing)
        // Publish one immutable operation per path; a stale peer cannot replace
        // unrelated updates by writing its whole snapshot over another peer's.
        for (record in outgoingRecords) {
            currentCoroutineContext().ensureActive()
            val (path, entry) = parseLogRecord(record)
            if (entry.deleted) {
                // A late local restore must be noticed before publishing a tombstone.
                ensureLocalUnchanged(Uri.parse(set.treeUri), path, entry) { operationContext.ensureActive() }
            }
            client.logAppend(entriesId, record)
        }
        // Network publication can outlast a local edit. Recheck the exact bytes
        // before recording their winning metadata as the next reconciliation base.
        verifyFinalLocalState(Uri.parse(set.treeUri), merged)
        // Final SAF verification can outlast the Provider owner too. Keep the
        // original binding and reject retirement before committing success.
        client.currentAccount()
        operationContext.ensureActive()
        // SQLite retains exact prior/target strings across the checked preference
        // commit. Recovery resolves that phase before accepting another mutation.
        session.store.beginFinish(manifestJson)
        commitChecked(prefs.edit().putString("manifest.${set.id}", manifestJson),
            listOf("manifest.${set.id}"), "Cannot save manifest")
        session.store.retireAfterManifestCommit(manifestJson)
        session.rawManifest = manifestJson
        session.storedBase = merged
        session.effectiveBase.clear()
        session.effectiveBase.putAll(merged)
        val completedAt = System.currentTimeMillis()
        val updated = sets().map {
            if (it.id == set.id) it.copy(
                lastSyncMs = completedAt,
                // Keep the latest conflict history across later clean/background syncs.
                lastConflictCount = if (report.conflicts > 0) report.conflicts else it.lastConflictCount,
                lastConflictMs = if (report.conflicts > 0) completedAt else it.lastConflictMs,
            ) else it
        }
        // Timestamp and optional counts describe the same completed local data work.
        // Unknown metadata stays untouched; it cannot become authority over sync.
        val resultKeys = mutableListOf("sets", "last_error")
        val resultEditor = prefs.edit().putString("sets", setsJson(updated)).remove("last_error")
        val resultKey = LOCAL_RESULT_PREFIX + set.id
        if (SyncLocalResultCodec.decode(prefs.all[resultKey], set) !is SyncLocalResultView.Unavailable) {
            resultEditor.putString(resultKey, SyncLocalResultCodec.encode(set, report, completedAt, client.providerGeneration))
            resultKeys += resultKey
        }
        settleFolderSyncNotice(set.id, resultEditor, resultKeys)
        operationContext.ensureActive()
        commitChecked(resultEditor, resultKeys, "Cannot save sync result")
        completion?.finish(client.appId, set, resources, merged, report)
        return report
    }

    private suspend fun readRemoteEntries(manifestId: String, entriesId: String): Map<String, Entry> {
        val legacy = readLegacyManifest(manifestId)
        val started = System.nanoTime()
        return readRemoteEntryLog(legacy, { offset -> client.logRead(entriesId, offset) },
            { System.nanoTime() - started })
    }

    internal suspend fun readLegacyManifest(manifestId: String): Map<String, Entry> {
        val operationContext = currentCoroutineContext()
        val snapshot = File.createTempFile("sync-manifest-", ".snapshot", context.cacheDir)
        try {
            var expectedHash: String? = null
            var totalSize: Long? = null
            snapshot.outputStream().trackedUse { output ->
                var offset = 0L
                while (true) {
                    currentCoroutineContext().ensureActive()
                    val range = client.kvGetSnapshotRange(manifestId, "manifest", offset, expectedHash)
                    val bytes = range.bytes
                    if (bytes == null) {
                        check(expectedHash == null && offset == 0L) { "Legacy manifest disappeared during reading" }
                        return emptyMap()
                    }
                    if (expectedHash == null) { expectedHash = range.contentHash; totalSize = range.totalSize }
                    check(range.contentHash == expectedHash && range.totalSize == totalSize && offset <= range.totalSize) {
                        "Legacy manifest snapshot changed during reading"
                    }
                    val expectedLength = minOf(CHUNK_SIZE.toLong(), range.totalSize - offset).toInt()
                    check(bytes.size == expectedLength) { "Manifest range does not match snapshot size" }
                    output.write(bytes)
                    check(offset <= Long.MAX_VALUE - bytes.size) { "Legacy manifest is too large" }
                    offset += bytes.size
                    if (offset == totalSize) break
                }
            }
            check(snapshot.inputStream().trackedUse { fingerprint(it) { operationContext.ensureActive() } } == Fingerprint(expectedHash!!, totalSize!!)) {
                "Legacy manifest snapshot verification failed"
            }
            return readLegacyManifestSnapshot({
                val decoder = Charsets.UTF_8.newDecoder().onMalformedInput(CodingErrorAction.REPORT)
                    .onUnmappableCharacter(CodingErrorAction.REPORT)
                InputStreamReader(snapshot.inputStream(), decoder)
            }, { operationContext.ensureActive() })
        } finally {
            snapshot.delete()
        }
    }

    private fun reconcileGroups(set: SyncSet, resourceIds: List<String>) {
        if (set.groupIds.isNotEmpty()) requireConfiguredSyncGrants(set, resourceIds, client.groups().objects(), client.appId)
    }

    private data class RecoveryDocument(val id: String, val name: String, val directory: Boolean)

    private fun ownedRecoveryDocuments(tree: Uri): Set<RecoveryDocument> {
        val identity = folderGrantIdentity(tree.toString())
        return retainedBackupRecords().objects().mapNotNull { record ->
            val savedTree = record.opt("tree") as? String ?: return@mapNotNull null
            if (runCatching { folderGrantIdentity(savedTree) }.getOrNull() != identity) return@mapNotNull null
            val id = record.opt("id") as? String ?: return@mapNotNull null
            val name = record.opt("name") as? String ?: return@mapNotNull null
            val directory = record.opt("directory") as? Boolean ?: return@mapNotNull null
            RecoveryDocument(id, name, directory)
        }.toSet()
    }

    internal suspend fun scanTree(
        tree: Uri,
        onRecoveryDocument: ((id: String, name: String, directory: Boolean) -> Unit)? = null,
    ): List<Document> {
        val rootId = DocumentsContract.getTreeDocumentId(tree)
        val output = mutableListOf<Document>()
        val paths = hashSetOf<String>()
        val ancestors = hashSetOf(rootId)
        val folders = ArrayDeque<ScanFolder>()
        folders.addLast(ScanFolder(rootId, scanChildren(tree, rootId, "", onRecoveryDocument)))
        // Retain only unvisited child descriptors. Each listing is closed before
        // descending, and files enter the result once rather than being copied
        // and checked again at every ancestor on the way back up the tree.
        while (folders.isNotEmpty()) {
            currentCoroutineContext().ensureActive()
            val folder = folders.last()
            if (folder.children.isEmpty()) {
                folders.removeLast()
                ancestors.remove(folder.id)
                continue
            }
            val child = folder.children.removeFirst()
            if (child.directory) {
                check(child.id !in ancestors && folders.size < 256) {
                    "Provider returned a cyclic or excessively deep folder"
                }
                ancestors.add(child.id)
                folders.addLast(ScanFolder(child.id, scanChildren(tree, child.id, child.path, onRecoveryDocument)))
            } else {
                check(paths.add(child.path)) { "Folder contains duplicate document names" }
                output += Document(DocumentsContract.buildDocumentUriUsingTree(tree, child.id), child.path, child.modifiedMs)
            }
        }
        return output
    }

    private data class ScanChild(val id: String, val path: String, val modifiedMs: Long, val directory: Boolean)
    private data class ScanFolder(val id: String, val children: ArrayDeque<ScanChild>)

    private suspend fun scanChildren(tree: Uri, parentId: String, prefix: String,
        onRecoveryDocument: ((String, String, Boolean) -> Unit)?): ArrayDeque<ScanChild> {
        currentCoroutineContext().ensureActive()
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, parentId)
        val output = ArrayDeque<ScanChild>()
        val cursor = scanAccess("enumerate folder", prefix) {
            context.contentResolver.query(
                children,
                arrayOf(
                    DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                    DocumentsContract.Document.COLUMN_DISPLAY_NAME,
                    DocumentsContract.Document.COLUMN_MIME_TYPE,
                    DocumentsContract.Document.COLUMN_LAST_MODIFIED,
                ),
                null,
                null,
                null,
            )
        } ?: throw IOException("Cannot enumerate folder '${prefix.ifEmpty { "." }}'")
        // Keep use()'s suppression rules while giving a provider close failure context.
        val scanningCursor = object : Cursor by cursor {
            override fun close() = scanAccess("close folder listing", prefix) { cursor.close() }
        }
        scanningCursor.trackedUse {
            val childNames = mutableSetOf<String>()
            requireCompleteChildListing(scanAccess("read folder status", prefix) { it.extras })
            var visitedRows = 0
            while (scanAccess("read folder listing", prefix) { it.moveToNext() }) {
                visitedRows++
                currentCoroutineContext().ensureActive()
                val id = scanAccess("read folder entry", prefix) { it.getString(0) }
                val name = scanAccess("read folder entry", prefix) { it.getString(1) }
                    ?: error("Provider returned an unnamed document")
                require('/' !in name) { "Provider returned a display name containing a path separator" }
                if (reservedSegment(name)) {
                    val lowerName = name.lowercase()
                    if (onRecoveryDocument != null && (lowerName.startsWith(".centeralsync-backup-") ||
                            lowerName.startsWith(".centeralsync-stage-") || lowerName.startsWith(".centeralsync-recovery-"))) {
                        val directory = scanAccess("read recovery entry", prefix) { it.getString(2) } ==
                            DocumentsContract.Document.MIME_TYPE_DIR
                        onRecoveryDocument(id, name, directory)
                    }
                    continue
                }
                check(childNames.add(name)) { "Folder contains duplicate document names" }
                val path = if (prefix.isEmpty()) name else "$prefix/$name"
                val mime = scanAccess("read folder entry", path) { it.getString(2) }
                val modified = scanAccess("read folder entry", path) { it.getLong(3) }
                validatePath(path)
                output.addLast(ScanChild(id, path, modified, mime == DocumentsContract.Document.MIME_TYPE_DIR))
            }
            requireCompleteChildListing(scanAccess("read folder status", prefix) { it.extras })
            requireCompleteChildListing(scanAccess("read folder listing", prefix) { it.count }, visitedRows)
        }
        return output
    }

    // Only platform access is contextualized; scan validation and recovery keep their errors.
    private inline fun <T> scanAccess(operation: String, path: String, block: () -> T): T = try {
        block()
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (cancelled: android.os.OperationCanceledException) {
        throw cancelled
    } catch (failure: Exception) {
        // Provider messages can contain opaque URIs or absolute roots. Keep them in the cause.
        throw IOException("Cannot $operation '${path.ifEmpty { "." }}'", failure)
    }

    private suspend fun fingerprintScannedDocument(document: Document, buffer: ByteArray): Fingerprint {
        val operationContext = currentCoroutineContext()
        operationContext.ensureActive()
        val input = scanAccess("open document", document.path) {
            context.contentResolver.openInputStream(document.uri)
        } ?: throw IOException("Cannot open document '${document.path}'")
        return scanAccess("read document", document.path) {
            input.trackedUse { fingerprint(it, buffer) { operationContext.ensureActive() } }
        }
    }

    private fun fingerprintDocument(uri: Uri, checkActive: () -> Unit = {}): Fingerprint {
        checkActive()
        return context.contentResolver.openInputStream(uri)?.trackedUse { fingerprint(it, checkActive) }
            ?: error("Cannot read document: $uri")
    }

    private suspend fun uploadFile(resourceId: String, path: String, documentUris: Map<String, Uri>, entry: Entry,
        onPayload: (Long) -> Unit) {
        val operationContext = currentCoroutineContext()
        val uri = documentUris[path] ?: error("Local file disappeared: $path")
        val chunkSize = objectChunkSize(entry.objectKey) ?: error("Missing immutable object identity")
        check(chunkSize == CHUNK_SIZE) { "Cannot upload another device's chunk layout" }
        val snapshot = File.createTempFile("sync-upload-", ".snapshot", context.cacheDir)
        try {
            context.contentResolver.openInputStream(uri)?.trackedUse { input ->
                snapshot.outputStream().trackedUse { output ->
                    copySnapshot(input, output) { operationContext.ensureActive() }
                }
            } ?: error("Cannot read local file: $path")
            check(snapshot.inputStream().trackedUse { fingerprint(it) { operationContext.ensureActive() } } == Fingerprint(entry.hash, entry.size)) {
                "Local file changed during sync: $path"
            }
            // Snapshot preparation has no inferred transfer count. Each sample
            // below represents successful calls in this attempt only.
            var observedBytes = 0L
            var publishedBytes = 0L
            onPayload(0)
            DataInputStream(snapshot.inputStream().buffered(CHUNK_SIZE)).trackedUse { input ->
                // filePut serializes the bytes before returning, so full chunks can reuse storage.
                var chunkBuffer: ByteArray? = null
                for (index in 0 until entry.chunks) {
                    currentCoroutineContext().ensureActive()
                    val length = minOf(CHUNK_SIZE.toLong(), entry.size - index.toLong() * CHUNK_SIZE).toInt()
                    val bytes = if (length == CHUNK_SIZE) {
                        chunkBuffer ?: ByteArray(length).also { chunkBuffer = it }
                    } else {
                        ByteArray(length)
                    }
                    input.readFully(bytes)
                    client.filePut(resourceId, chunkPath(path, entry, index), bytes)
                    observedBytes += bytes.size
                    if (observedBytes - publishedBytes >= 256 * 1024 || observedBytes == entry.size) {
                        onPayload(observedBytes)
                        publishedBytes = observedBytes
                    }
                }
                check(input.read() == -1) { "Upload snapshot changed: $path" }
            }
        } finally {
            snapshot.delete()
        }
    }

    private class FolderContentUnavailable(path: String) :
        IllegalStateException("The folder lists $path, but its contents aren't available on this device. Sync again later.")

    private suspend fun downloadFile(resourceId: String, path: String, entry: Entry,
        onPayload: (Long) -> Unit, onStaged: () -> Unit): File {
        val operationContext = currentCoroutineContext()
        val snapshot = File.createTempFile("sync-download-", ".snapshot", context.cacheDir)
        val chunkSize = objectChunkSize(entry.objectKey) ?: 512 * 1024
        try {
            var observedBytes = 0L
            var publishedBytes = 0L
            onPayload(0)
            snapshot.outputStream().trackedUse { output ->
                for (index in 0 until entry.chunks) {
                    val expected = minOf(chunkSize.toLong(), entry.size - index.toLong() * chunkSize).toInt()
                    var objectPath: String? = null
                    var offset = 0
                    do {
                        currentCoroutineContext().ensureActive()
                        val length = minOf(CHUNK_SIZE, expected - offset)
                        val bytes = client.fileGetRange(resourceId,
                            objectPath ?: chunkPath(path, entry, index).also { objectPath = it },
                            offset, maxOf(1, length))
                            ?: throw FolderContentUnavailable(path)
                        check(bytes.size == length) { "Remote file chunk size does not match manifest: $path" }
                        output.write(bytes)
                        observedBytes += bytes.size
                        if (observedBytes - publishedBytes >= 256 * 1024 || observedBytes == entry.size) {
                            onPayload(observedBytes)
                            publishedBytes = observedBytes
                        }
                        offset += length
                    } while (offset < expected)
                }
            }
            onStaged()
            check(snapshot.inputStream().trackedUse { fingerprint(it) { operationContext.ensureActive() } } == Fingerprint(entry.hash, entry.size)) {
                "Download verification failed: $path"
            }
            return snapshot
        } catch (failure: Exception) {
            snapshot.delete()
            throw failure
        }
    }

    private data class FinalPathBinding(val ancestors: List<Child>, val child: Child?) {
        val file: Uri? get() = child?.takeUnless { it.directory }?.uri
    }

    // Resolve only required paths, sharing each complete parent listing within this
    // read-only pass. Missing/type-mismatched prefixes remain explicit bindings.
    private suspend fun finalPathBindings(tree: Uri, paths: Set<String>): Map<String, FinalPathBinding> {
        val operationContext = currentCoroutineContext()
        operationContext.ensureActive()
        val required = linkedMapOf<String, MutableSet<String>>()
        for (path in paths) {
            operationContext.ensureActive()
            validatePath(path)
            var prefix = ""
            for (part in path.split('/')) {
                operationContext.ensureActive()
                required.getOrPut(prefix) { linkedSetOf() }.add(part)
                prefix = if (prefix.isEmpty()) part else "$prefix/$part"
            }
        }
        val rootId = DocumentsContract.getTreeDocumentId(tree)
        val bindings = mutableMapOf("" to FinalPathBinding(emptyList(),
            Child(rootId, DocumentsContract.buildDocumentUriUsingTree(tree, rootId), true)))
        // A prefix is inserted before its descendants when required is constructed.
        for ((prefix, names) in required) {
            operationContext.ensureActive()
            val parent = bindings.getValue(prefix)
            val ancestors = parent.ancestors + listOfNotNull(parent.child)
            val children = if (parent.child?.directory == true)
                finalChildren(tree, parent.child.id, names, prefix) else emptyMap()
            for (name in names) {
                operationContext.ensureActive()
                val path = if (prefix.isEmpty()) name else "$prefix/$name"
                val child = children[name]
                if (child != null && child.directory) {
                    check(ancestors.none { it.id == child.id }) { "Provider returned a cyclic folder: $path" }
                }
                bindings[path] = FinalPathBinding(ancestors, child)
            }
        }
        return paths.associateWith { path ->
            operationContext.ensureActive()
            bindings.getValue(path)
        }
    }

    private suspend fun finalChildren(tree: Uri, parentId: String, names: Set<String>,
        prefix: String): Map<String, Child> {
        val operationContext = currentCoroutineContext()
        operationContext.ensureActive()
        val uri = DocumentsContract.buildChildDocumentsUriUsingTree(tree, parentId)
        val cursor = scanAccess("enumerate folder", prefix) {
            context.contentResolver.query(uri, arrayOf(
                DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME,
                DocumentsContract.Document.COLUMN_MIME_TYPE,
            ), null, null, null)
        } ?: error("Cannot enumerate folder '" + prefix.ifEmpty { "." } + "'")
        val found = mutableMapOf<String, Child>()
        cursor.trackedUse {
            requireCompleteChildListing(scanAccess("read folder status", prefix) { it.extras })
            var visitedRows = 0
            while (true) {
                operationContext.ensureActive()
                val more = scanAccess("read folder listing", prefix) { it.moveToNext() }
                operationContext.ensureActive()
                if (!more) break
                visitedRows++
                val name = scanAccess("read folder entry", prefix) { it.getString(1) }
                    ?: error("Provider returned an unnamed document")
                if (name !in names) continue
                check(name !in found) { "Provider returned duplicate document names: $name" }
                val id = scanAccess("read folder entry", prefix) { it.getString(0) }
                val directory = scanAccess("read folder entry", prefix) {
                    it.getString(2) == DocumentsContract.Document.MIME_TYPE_DIR
                }
                found[name] = Child(id, DocumentsContract.buildDocumentUriUsingTree(tree, id), directory)
            }
            requireCompleteChildListing(scanAccess("read folder status", prefix) { it.extras })
            requireCompleteChildListing(scanAccess("read folder listing", prefix) { it.count }, visitedRows)
        }
        operationContext.ensureActive()
        return found
    }

    private suspend fun verifyFinalLocalState(tree: Uri, expected: Map<String, Entry>) {
        currentCoroutineContext().ensureActive()
        val before = finalPathBindings(tree, expected.keys)
        var fingerprintBuffer: ByteArray? = null
        for ((path, entry) in expected) {
            currentCoroutineContext().ensureActive()
            val uri = before.getValue(path).file
            if (entry.deleted) {
                check(uri == null) { "Local file appeared during sync: $path" }
            } else {
                check(uri != null) { "Local file disappeared during sync: $path" }
                val buffer = fingerprintBuffer ?: ByteArray(CHUNK_SIZE).also { fingerprintBuffer = it }
                val actual = fingerprintScannedDocument(Document(uri, path, 0), buffer)
                check(actual == Fingerprint(entry.hash, entry.size)) { "Local file changed during sync: $path" }
            }
        }
        // A cached URI alone could still hash the old file after a rename/rebind.
        // Freshly resolve names and every ancestor after hashing, before the
        // checkpoint. This is a bracketed verification, not an atomic SAF snapshot.
        val after = finalPathBindings(tree, expected.keys)
        for (path in expected.keys) {
            currentCoroutineContext().ensureActive()
            check(after.getValue(path) == before.getValue(path)) { "Local path changed during sync: $path" }
        }
        currentCoroutineContext().ensureActive()
    }

    private fun ensureLocalUnchanged(tree: Uri, path: String, expected: Entry?, checkActive: () -> Unit = {}) {
        checkActive()
        val current = findDocument(tree, path, checkActive)
        if (expected == null || expected.deleted) {
            check(current == null) { "Local file appeared during sync: $path" }
        } else {
            val fingerprint = current?.let { fingerprintDocument(it, checkActive) }
                ?: error("Local file disappeared during sync: $path")
            check(fingerprint == Fingerprint(expected.hash, expected.size)) {
                "Local file changed during sync: $path"
            }
        }
    }

    internal fun writeDocument(tree: Uri, path: String, snapshot: File, incoming: Entry, expected: Entry?,
        syncMutation: SyncMutation? = null, checkActive: () -> Unit = {}) {
        writeDocumentObserved(tree, path, snapshot, incoming, expected, syncMutation, checkActive)
    }

    private fun writeDocumentObserved(tree: Uri, path: String, snapshot: File, incoming: Entry, expected: Entry?,
        syncMutation: SyncMutation? = null, checkActive: () -> Unit = {}): Boolean {
        checkActive()
        validatePath(path)
        val parts = path.split('/')
        var parent = DocumentsContract.getTreeDocumentId(tree)
        for (part in parts.dropLast(1)) {
            val existing = findChild(tree, parent, part)
            checkActive()
            if (existing != null) {
                check(existing.directory) { "A file blocks the folder: $part" }
                parent = existing.id
            } else {
                val previousIds = childIds(tree, parent)
                checkActive()
                val creationFailure = "Folder \"$part\" could not be created with this name. " +
                    "Rename any conflicting folder in your file manager, then sync again."
                val created = try {
                    DocumentsContract.createDocument(
                        context.contentResolver,
                        DocumentsContract.buildDocumentUriUsingTree(tree, parent),
                        DocumentsContract.Document.MIME_TYPE_DIR,
                        part,
                    )
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (failure: Exception) {
                    throw IllegalStateException(creationFailure, failure)
                } ?: error(creationFailure)
                check(created.authority == tree.authority) { creationFailure }
                val createdId = DocumentsContract.getDocumentId(created)
                val confirmed = findChild(tree, parent, part)
                check(createdId != parent && createdId !in previousIds &&
                    confirmed != null && confirmed.id == createdId && confirmed.directory) { creationFailure }
                parent = createdId
            }
            // Confirm any created directory before stopping or entering another ancestor.
            checkActive()
        }
        val name = parts.last()
        val existing = findChild(tree, parent, name)
        checkActive()
        existing?.takeIf { it.directory }?.let { ensureLogicallyEmpty(tree, it.id, emptySet(), checkActive) }
        val previousIds = childIds(tree, parent)
        checkActive()
        val transaction = UUID.randomUUID().toString()
        val stageName = ".centeralsync-stage-$transaction"
        val backupName = ".centeralsync-backup-$transaction"
        val journal = JSONObject().apply {
            put("tree", tree.toString())
            put("operation", "replace")
            put("parent", parent)
            put("name", name)
            put("stage", stageName)
            put("backup", backupName)
            put("had_original", existing != null)
            put("original_directory", existing?.directory == true)
            put("path", path)
            put("committed", false)
            put("hash", incoming.hash)
            put("size", incoming.size)
            existing?.let { put("original_id", it.id) }
            expected?.takeIf { !it.deleted }?.let {
                put("original_hash", it.hash)
                put("original_size", it.size)
            }
        }
        syncMutation?.let { attachSyncMutation(journal, it) }
        saveReplacement(journal)
        var publishedCommitted = false
        try {
            val createdStage = DocumentsContract.createDocument(
                context.contentResolver,
                DocumentsContract.buildDocumentUriUsingTree(tree, parent),
                "application/octet-stream",
                stageName,
            ) ?: error("Cannot stage file: $path")
            check(createdStage.authority == tree.authority) { "Provider returned a staging document outside the selected provider" }
            val stageId = DocumentsContract.getDocumentId(createdStage)
            val stage = DocumentsContract.buildDocumentUriUsingTree(tree, stageId)
            check(stageId !in previousIds && findChild(tree, parent, stageName)?.id == stageId) {
                "Provider changed the staging name: $path"
            }
            check(fingerprintDocument(stage) == Fingerprint(sha256(ByteArray(0)), 0)) {
                "Provider did not create a new empty staging document: $path"
            }
            journal.put("stage_id", stageId).put("destination_id", stageId)
            saveReplacement(journal)
            // The empty-stage admission above stays uninterrupted until recovery
            // has a durable identity. Large pre-claim I/O can now honor cancellation.
            checkActive()
            context.contentResolver.openOutputStream(stage, "wt")?.trackedUse { output ->
                snapshot.inputStream().trackedUse { copySnapshot(it, output, checkActive) }
            }
                ?: error("Cannot write staged file: $path")
            check(fingerprintDocument(stage, checkActive) == Fingerprint(incoming.hash, incoming.size)) {
                "Staged file verification failed: $path"
            }
            ensureLocalUnchanged(tree, path, expected, checkActive)
            checkActive()
            // Once claiming/publication begins, finish or recover that transaction
            // without another cooperative cancellation point.
            existing?.let {
                val backup = DocumentsContract.renameDocument(context.contentResolver, it.uri, backupName)
                    ?: error("Provider cannot preserve original file: $path")
                check(backup.authority == tree.authority) { "Provider changed the backup authority" }
                val backupId = DocumentsContract.getDocumentId(backup)
                val savedBackup = findChild(tree, parent, backupName)
                check(savedBackup != null && savedBackup.id == backupId && savedBackup.directory == it.directory) {
                    "Provider changed the original backup identity: $path"
                }
                journal.put("backup_id", backupId)
                saveReplacement(journal)
                check(it.directory || fingerprintDocument(savedBackup.uri) ==
                    Fingerprint(journal.getString("original_hash"), journal.getLong("original_size"))) {
                    "Original changed while it was claimed; publication stopped"
                }
                retainBackup(journal, savedBackup)
            }
            val destination = DocumentsContract.renameDocument(context.contentResolver, stage, name)
                ?: error("Provider cannot publish staged file: $path")
            check(destination.authority == tree.authority) { "Provider changed the published document authority" }
            val published = findChild(tree, parent, name) ?: error("Published file disappeared: $path")
            check(published.id == DocumentsContract.getDocumentId(destination)) { "Provider changed the published document identity: $path" }
            check(fingerprintDocument(published.uri) == Fingerprint(incoming.hash, incoming.size)) {
                "Published file verification failed: $path"
            }
            journal.put("destination_id", published.id).put("committed", true)
            saveReplacement(journal)
            publishedCommitted = true
            recoverReplacement()
        } catch (failure: Exception) {
            try {
                recoverReplacement(forceRollback = !publishedCommitted, journalOverride = journal)
            } catch (recoveryFailure: Exception) {
                failure.addSuppressed(recoveryFailure)
                throw IllegalStateException("${failure.message}; ${recoveryFailure.message}", failure)
            }
            // Preserve cancellation only after recovery has genuinely succeeded.
            if (failure is CancellationException || failure is android.os.OperationCanceledException) throw failure
            if (!publishedCommitted && journal.getBoolean("had_original")) {
                throw IllegalStateException("${failure.message}; original preserved at $path", failure)
            }
            throw failure
        }
        return existing != null
    }

    // A provider may not offer atomic replacement. Keep the old document and a
    // durable journal until the staged document has been published and verified.
    internal fun recoverReplacement(forceRollback: Boolean = false, journalOverride: JSONObject? = null) {
        // Internal recovery is also exercised independently of a full sync. Keep
        // that session short-lived while ordinary owned operations reuse maps.
        if (retrySessions == null) {
            retrySessions = linkedMapOf()
            try { recoverReplacement(forceRollback, journalOverride) } finally { closeRetrySessions() }
            return
        }
        val journal = journalOverride ?: prefs.getString("replacement", null)?.let(::JSONObject) ?: return
        val tree = Uri.parse(journal.getString("tree"))
        val syncMutation = if (journal.has("sync")) readSyncMutation(journal) else null
        val syncSet = syncMutation?.let { mutation ->
            val selected = sets().singleOrNull { it.id == mutation.setId }
                ?: error("Sync folder changed during replacement recovery")
            check(folderGrantIdentity(selected.treeUri) == folderGrantIdentity(tree.toString())) {
                "Sync folder location changed during replacement recovery"
            }
            selected
        }
        val session = syncSet?.let(::retrySession)
        val receipt = syncMutation?.let { mutation ->
            val stage = journal.getString("stage")
            val transaction = stage.removePrefix(".centeralsync-stage-")
            check(stage == ".centeralsync-stage-$transaction" &&
                UUID.fromString(transaction).toString() == transaction &&
                journal.getString("backup") == ".centeralsync-backup-$transaction") {
                "Invalid sync replacement transaction"
            }
            RetryAppliedReceipt(stage, journal.getString("path"), mutation.baseline, mutation.applied)
        }
        if (receipt != null && checkNotNull(session).store.hasReceipt(receipt)) {
            check(journal.getBoolean("committed") && !forceRollback) {
                "An applied sync replacement cannot be rolled back"
            }
            checkRecoveryWrites()
            // The SQL receipt was committed only after all owned SAF recovery and
            // backup retention succeeded. Do not replay against a later user edit.
            commitChecked(prefs.edit().remove("replacement"), listOf("replacement"),
                "Cannot clear replacement recovery state")
            return
        }
        if (forceRollback && journal.getBoolean("committed")) {
            journal.put("committed", false)
            saveReplacement(journal)
        }
        val parent = journal.getString("parent")
        val name = journal.getString("name")
        val backup = findChild(tree, parent, journal.getString("backup"))
        val stage = findChild(tree, parent, journal.getString("stage"))
        val destination = findChild(tree, parent, name)
        val rollback = journal.optString("rollback_name").takeIf { it.isNotEmpty() }?.let { findChild(tree, parent, it) }
        val identities = listOfNotNull(backup, stage, destination, rollback).map { it.id }
        check(identities.toSet().size == identities.size) { "Provider reused document identities; recovery documents are retained" }
        val incoming = Fingerprint(journal.getString("hash"), journal.getLong("size"))
        val originalDirectory = journal.getBoolean("original_directory")
        val deleting = journal.optString("operation", "replace") == "delete"
        backup?.let {
            val expectedId = journal.optString("backup_id", journal.optString("original_id"))
            check(it.id == expectedId && it.directory == originalDirectory) {
                "Original backup identity changed; preserved as ${journal.getString("backup")}"
            }
        }
        var deleteStage = false
        stage?.let {
            check(it.id == journal.optString("stage_id") && !it.directory) {
                "Staging identity changed; document is retained for recovery"
            }
            // An interrupted write can leave a nonempty prefix. Preserve it in place,
            // including any later editor writes, rather than blocking every sync folder.
            val preserve = journal.optBoolean("stage_preserved") || fingerprintDocument(it.uri).let { staged ->
                staged != incoming && staged != Fingerprint(sha256(ByteArray(0)), 0)
            }
            if (preserve) {
                if (!journal.optBoolean("stage_preserved")) {
                    journal.put("stage_preserved", true)
                    saveReplacement(journal)
                }
                // Commit retention before clearing recovery; keep original-backup fields intact.
                retainBackup(JSONObject(journal.toString()).put("backup", journal.getString("stage"))
                    .put("operation", "interrupted staging"), it)
            } else deleteStage = true
        }
        rollback?.let {
            check(!it.directory && it.id == journal.optString("rollback_id", journal.optString("destination_id"))) {
                "Interrupted replacement identity changed; retained as ${journal.getString("rollback_name")}"
            }
            retainBackup(JSONObject(journal.toString()).put("backup", journal.getString("rollback_name"))
                .put("operation", "interrupted replacement"), it)
        }
        if (journal.getBoolean("committed") && !forceRollback) {
            check(!journal.getBoolean("had_original") || backup != null) {
                "Claimed original is missing; recovery record for ${journal.getString("backup")} is retained"
            }
            // A committed sync journal already witnessed the verified mutation.
            // A later editor change/deletion must be reconciled against that revision,
            // never replayed or discarded to make the old post-state match again.
            check(syncMutation != null || deleting || (destination != null && destination.id == journal.getString("destination_id") && !destination.directory &&
                fingerprintDocument(destination.uri) == incoming)) {
                "Committed replacement changed or disappeared; original is retained"
            }
            backup?.let { retainBackup(journal, it) }
        } else if (backup != null) {
            destination?.let {
                check(!deleting && it.id == journal.getString("destination_id") && !it.directory) {
                    "Destination changed during recovery; original is retained as ${journal.getString("backup")}" }
                retainRollbackDestination(tree, parent, journal, it)
            }
            val restored = DocumentsContract.renameDocument(context.contentResolver, backup.uri, name)
                ?: error("Cannot restore original $name; preserved as ${journal.getString("backup")}")
            check(restored.authority == tree.authority) { "Provider changed the restored document authority" }
            val restoredDocument = findChild(tree, parent, name)
            check(restoredDocument != null && restoredDocument.id == DocumentsContract.getDocumentId(restored) &&
                restoredDocument.directory == originalDirectory) {
                "Provider changed the restored file identity: $name"
            }
            journal.put("original_id", restoredDocument.id)
            saveReplacement(journal)
            forgetRestoredBackup(journal, backup.id)
        } else if (journal.getBoolean("had_original")) {
            check(destination != null && destination.id == journal.getString("original_id") && destination.directory == originalDirectory) {
                "Original file disappeared or changed identity during replacement: $name"
            }
            // The original rename and its saved identity may have succeeded before
            // catalog cleanup failed. Finish only that recorded backup's bookkeeping.
            journal.optString("backup_id").takeIf { it.isNotEmpty() }?.let {
                forgetRestoredBackup(journal, it)
            }
        } else if (destination != null && stage == null) {
            // A still-present, verified stage is not the independent late destination;
            // leave that file alone and finish the existing owned-stage cleanup.
            // A first download may have been published before the committed journal
            // reached disk. Only its persisted staging identity permits rollback;
            // changed provider identities remain ambiguous and retain this journal.
            check(!deleting && !destination.directory && destination.id == journal.getString("destination_id")) {
                "Interrupted new file changed identity; its bytes and recovery record are retained"
            }
            retainRollbackDestination(tree, parent, journal, destination)
        } else if (syncMutation != null && stage == null && rollback == null && journal.has("stage_id")) {
            // Absence cannot distinguish an unpublished stage from our publication
            // followed by a real user deletion. Keep the evidence instead of guessing.
            error("Interrupted new file disappeared before completion; recovery record is retained")
        }
        if (deleteStage) stage?.let { deleteChecked(it.uri) }
        checkRecoveryWrites()
        if (journal.getBoolean("committed") && !forceRollback && receipt != null) {
            val current = checkNotNull(session)
            current.store.recordApplied(receipt, current.storedBase[receipt.path])
            current.effectiveBase[receipt.path] = receipt.applied
        }
        // Cross-store order matters: durable revision+receipt first, checked prefs
        // removal second. A failed clear keeps the receipt and never replays SAF.
        commitChecked(prefs.edit().remove("replacement"), listOf("replacement"),
            "Cannot clear replacement recovery state")
    }

    private fun revisionJson(path: String, revision: RetryRevision) = JSONObject().apply {
        put("before", manifestJson(revision.before?.let { mapOf(path to it) }.orEmpty()))
        put("entry", manifestJson(mapOf(path to revision.entry)))
    }

    private fun readRevision(path: String, value: JSONObject): RetryRevision {
        validatePath(path)
        val before = parseManifest(value.getJSONObject("before").toString())
        val entry = parseManifest(value.getJSONObject("entry").toString())
        check(before.keys.all { it == path } && entry.keys == setOf(path)) { "Invalid sync retry path" }
        return RetryRevision(before[path], entry.getValue(path))
    }

    private fun attachSyncMutation(journal: JSONObject, mutation: SyncMutation) {
        require(validSetId(mutation.setId)) { "Invalid sync mutation identity" }
        val path = journal.getString("path")
        check(mutation.applied.deleted == (journal.optString("operation") == "delete") &&
            mutation.applied.hash == journal.getString("hash") && mutation.applied.size == journal.getLong("size")) {
            "Sync mutation does not match replacement"
        }
        journal.put("sync", revisionJson(path, RetryRevision(mutation.baseline, mutation.applied))
            .put("set_id", mutation.setId))
    }

    private fun readSyncMutation(journal: JSONObject): SyncMutation {
        val value = journal.getJSONObject("sync")
        val id = value.getString("set_id")
        require(validSetId(id)) { "Invalid sync mutation identity" }
        val revision = readRevision(journal.getString("path"), value)
        val mutation = SyncMutation(id, revision.before, revision.entry)
        check(mutation.applied.deleted == (journal.optString("operation") == "delete") &&
            mutation.applied.hash == journal.getString("hash") && mutation.applied.size == journal.getLong("size")) {
            "Sync mutation does not match replacement"
        }
        return mutation
    }

    private fun saveReplacement(journal: JSONObject) {
        commitChecked(prefs.edit().putString("replacement", journal.toString()), listOf("replacement"),
            "Cannot save replacement recovery state")
    }

    private fun retainBackup(journal: JSONObject, backup: Child) {
        val record = JSONObject().put("tree", journal.getString("tree")).put("id", backup.id)
            .put("name", journal.getString("backup")).put("path", journal.getString("path"))
            .put("directory", backup.directory).put("reason", journal.optString("operation", "replace"))
        try { withBackupCatalog { it.retain(record.toString()) } }
        catch (failure: android.database.sqlite.SQLiteException) {
            throw IllegalStateException("Cannot save original backup record; preserved as ${journal.getString("backup")}", failure)
        }
    }

    private fun forgetRestoredBackup(journal: JSONObject, backupId: String) {
        val tree = journal.getString("tree")
        val restoredRoot = try { folderRootLabel(tree) } catch (_: Exception) { tree }
        val restored = "Original restored at ${journal.getString("path")}.\nRestored folder: $restoredRoot\n"
        try { withBackupCatalog { it.forget(tree, backupId, restored) } }
        catch (failure: android.database.sqlite.SQLiteException) {
            throw IllegalStateException("Cannot update restored original record; recovery data has been kept", failure)
        }
    }

    private fun retainedInfo(backups: JSONArray): String = "${backups.length()} sync backup(s) retained.\n" +
        backups.objects().joinToString("\n") { "${it.getString("path")} -> ${it.getString("name")}" }

    /** Full details are built only for an explicit snapshot or an expanded recovery warning. */
    private fun retainedDisplayInfo(backups: JSONArray): String {
        val owners = sets().associateBy { it.treeUri }
        return "${backups.length()} sync backup(s) retained.\n" +
            backups.objects().joinToString("\n\n") { backup ->
                val tree = backup.getString("tree")
                val owner = owners[tree]?.name?.takeIf { it.isNotBlank() } ?: "No longer attached"
                val path = backup.getString("path")
                // Retaining an ancestor can move this document without changing its saved name.
                "Sync space: $owner\nFolder: ${runCatching { folderRootLabel(tree) }.getOrDefault(tree)}\nOriginal location: $path\nRetained backup name: ${backup.getString("name")}"
            }
    }

    private fun retainRollbackDestination(tree: Uri, parent: String, journal: JSONObject, destination: Child) {
        val name = journal.optString("rollback_name").ifEmpty { ".centeralsync-recovery-${UUID.randomUUID()}" }
        journal.put("rollback_name", name)
        saveReplacement(journal)
        val renamed = DocumentsContract.renameDocument(context.contentResolver, destination.uri, name)
            ?: error("Cannot preserve interrupted replacement; original remains in its backup")
        check(renamed.authority == tree.authority) { "Provider changed recovery authority" }
        val claimed = findChild(tree, parent, name)
        check(claimed != null && claimed.id == DocumentsContract.getDocumentId(renamed) && !claimed.directory) {
            "Provider changed the interrupted replacement identity"
        }
        journal.put("rollback_id", claimed.id)
        saveReplacement(journal)
        retainBackup(JSONObject(journal.toString()).put("backup", name).put("operation", "interrupted replacement"), claimed)
    }

    private fun ensureLogicallyEmpty(tree: Uri, id: String, ancestors: Set<String>, checkActive: () -> Unit) {
        checkActive()
        check(id !in ancestors && ancestors.size < 256) { "Provider returned a cyclic folder" }
        val uri = DocumentsContract.buildChildDocumentsUriUsingTree(tree, id)
        context.contentResolver.query(uri, arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
            DocumentsContract.Document.COLUMN_MIME_TYPE, DocumentsContract.Document.COLUMN_DISPLAY_NAME), null, null, null)
            .let { it ?: error("Cannot verify the folder is empty") }.trackedUse { cursor ->
                checkActive()
                requireCompleteChildListing(cursor)
                var visitedRows = 0
                while (cursor.moveToNext()) {
                    visitedRows++
                    checkActive()
                    val name = cursor.getString(2) ?: error("Provider returned an unnamed document")
                    // The entire directory is retained on replacement, including internal recovery bytes.
                    if (reservedSegment(name)) continue
                    check(cursor.getString(1) == DocumentsContract.Document.MIME_TYPE_DIR) {
                        "Folder still contains a file; replacement is stopped"
                    }
                    ensureLogicallyEmpty(tree, cursor.getString(0), ancestors + id, checkActive)
                }
                checkActive()
                requireCompleteChildListing(cursor, visitedRows)
            }
        checkActive()
    }

    internal fun commitChecked(editor: android.content.SharedPreferences.Editor, keys: List<String>, message: String) {
        val previous = prefs.all.filterKeys { it in keys }
        if (editor.commit()) return
        // Android updates its in-memory map even when disk persistence fails.
        // Restore both values and their types before throwing or recovering.
        val restore = prefs.edit()
        for (key in keys) {
            when (val value = previous[key]) {
                null -> restore.remove(key)
                is String -> restore.putString(key, value)
                is Boolean -> restore.putBoolean(key, value)
                is Int -> restore.putInt(key, value)
                is Long -> restore.putLong(key, value)
                is Float -> restore.putFloat(key, value)
                is Set<*> -> restore.putStringSet(key, value.map { it as String }.toSet())
                else -> error("Cannot restore preference type: $key")
            }
        }
        restore.commit()
        error(message)
    }

    private fun deleteChecked(uri: Uri) {
        check(DocumentsContract.deleteDocument(context.contentResolver, uri)) { "Provider rejected document deletion" }
    }

    internal fun deleteDocument(tree: Uri, path: String, expected: Entry?, syncMutation: SyncMutation? = null) {
        deleteDocumentObserved(tree, path, expected, syncMutation)
    }

    private fun deleteDocumentObserved(tree: Uri, path: String, expected: Entry?, syncMutation: SyncMutation? = null): Boolean {
        ensureLocalUnchanged(tree, path, expected)
        val original = findDocument(tree, path) ?: run {
            check(expected == null || expected.deleted) { "Local file disappeared during sync: $path" }
            return false
        }
        val scanned = expected?.takeIf { !it.deleted } ?: error("Deletion has no scanned original")
        val parts = path.split('/')
        var parent = DocumentsContract.getTreeDocumentId(tree)
        for (part in parts.dropLast(1)) {
            val child = findChild(tree, parent, part) ?: error("Deletion parent disappeared: $path")
            check(child.directory) { "Deletion parent changed type: $path" }
            parent = child.id
        }
        val name = parts.last()
        val child = findChild(tree, parent, name) ?: error("Deletion target disappeared: $path")
        check(!child.directory && child.id == DocumentsContract.getDocumentId(original)) {
            "Deletion target changed identity: $path"
        }
        val transaction = UUID.randomUUID().toString()
        val backupName = ".centeralsync-backup-$transaction"
        check(findChild(tree, parent, backupName) == null) { "Deletion backup already exists" }
        val journal = JSONObject().apply {
            put("operation", "delete")
            put("tree", tree.toString())
            put("parent", parent)
            put("name", name)
            put("stage", ".centeralsync-stage-$transaction")
            put("backup", backupName)
            put("path", path)
            put("had_original", true)
            put("original_directory", false)
            put("original_id", child.id)
            put("original_hash", scanned.hash)
            put("original_size", scanned.size)
            put("hash", "")
            put("size", 0)
            put("committed", false)
        }
        syncMutation?.let { attachSyncMutation(journal, it) }
        saveReplacement(journal)
        var committed = false
        try {
            val claimed = DocumentsContract.renameDocument(context.contentResolver, child.uri, backupName)
                ?: error("Provider cannot preserve deletion target: $path")
            check(claimed.authority == tree.authority) { "Provider changed deletion backup authority" }
            val backup = findChild(tree, parent, backupName)
            check(backup != null && !backup.directory && backup.id == DocumentsContract.getDocumentId(claimed)) {
                "Provider changed deletion backup identity: $path"
            }
            journal.put("backup_id", backup.id)
            saveReplacement(journal)
            check(fingerprintDocument(backup.uri) == Fingerprint(scanned.hash, scanned.size)) {
                "Original changed while deletion was claimed; deletion stopped"
            }
            retainBackup(journal, backup)
            check(findChild(tree, parent, name) == null) { "Local file appeared during deletion: $path" }
            journal.put("committed", true)
            saveReplacement(journal)
            committed = true
            recoverReplacement()
        } catch (failure: Exception) {
            try {
                recoverReplacement(forceRollback = !committed, journalOverride = journal)
            } catch (recoveryFailure: Exception) {
                failure.addSuppressed(recoveryFailure)
                throw IllegalStateException("${failure.message}; ${recoveryFailure.message}", failure)
            }
            // Preserve cancellation only after recovery has genuinely succeeded.
            if (failure is CancellationException || failure is android.os.OperationCanceledException) throw failure
            if (!committed) throw IllegalStateException("${failure.message}; original preserved at $path", failure)
            throw failure
        }
        return true
    }

    private fun findDocument(tree: Uri, path: String, checkActive: () -> Unit = {}): Uri? {
        validatePath(path)
        var parent = DocumentsContract.getTreeDocumentId(tree)
        var uri: Uri? = null
        val parts = path.split('/')
        for ((index, part) in parts.withIndex()) {
            checkActive()
            val child = findChild(tree, parent, part)
            checkActive()
            if (child == null) return null
            if (child.directory != (index < parts.lastIndex)) return null
            parent = child.id
            uri = child.uri
        }
        return uri
    }

    private data class Child(val id: String, val uri: Uri, val directory: Boolean)

    private fun requireCompleteChildListing(cursor: Cursor, visitedRows: Int? = null) {
        requireCompleteChildListing(cursor.extras)
        if (visitedRows != null) requireCompleteChildListing(cursor.count, visitedRows)
    }

    private fun requireCompleteChildListing(reportedRows: Int, visitedRows: Int) {
        // A failed move to an in-range row is not proof that the listing is empty or complete.
        check(visitedRows == reportedRows) { "Folder contents could not be read completely. Try sync again." }
    }

    private fun requireCompleteChildListing(extras: Bundle) {
        // Cloud providers may return cached children before enumeration completes.
        // Check again after iteration because cursor extras can change while reading.
        check(!extras.getBoolean(DocumentsContract.EXTRA_LOADING, false)) {
            "Folder contents are still loading. Wait and sync again."
        }
        check(extras.getString(DocumentsContract.EXTRA_ERROR) == null) {
            "The folder provider could not list its contents. Try sync again."
        }
    }

    private fun childIds(tree: Uri, parentId: String): Set<String> {
        val uri = DocumentsContract.buildChildDocumentsUriUsingTree(tree, parentId)
        return context.contentResolver.query(uri, arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID), null, null, null)
            .let { it ?: error("Cannot enumerate document identities") }.trackedUse { cursor ->
                requireCompleteChildListing(cursor)
                val ids = mutableSetOf<String>()
                var visitedRows = 0
                while (cursor.moveToNext()) {
                    visitedRows++
                    check(ids.add(cursor.getString(0))) { "Provider returned duplicate document identities" }
                }
                requireCompleteChildListing(cursor, visitedRows)
                ids
            }
    }

    private fun findChild(tree: Uri, parentId: String, name: String): Child? {
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, parentId)
        context.contentResolver.query(
            children,
            arrayOf(
                DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME,
                DocumentsContract.Document.COLUMN_MIME_TYPE,
            ),
            null,
            null,
            null,
        ).let { it ?: error("Cannot enumerate document children") }.trackedUse { cursor ->
            requireCompleteChildListing(cursor)
            var found: Child? = null
            var visitedRows = 0
            while (cursor.moveToNext()) {
                visitedRows++
                val childName = cursor.getString(1) ?: error("Provider returned an unnamed document")
                if (childName == name) {
                    check(found == null) { "Provider returned duplicate document names: $name" }
                    val id = cursor.getString(0)
                    found = Child(id, DocumentsContract.buildDocumentUriUsingTree(tree, id),
                        cursor.getString(2) == DocumentsContract.Document.MIME_TYPE_DIR)
                }
            }
            requireCompleteChildListing(cursor, visitedRows)
            return found
        }
    }

    private fun saveSets(sets: List<SyncSet>) {
        // Retire the original real controller before a binding/mode/pause/remove
        // mutation, including writes performed by another repository instance.
        val retained = synchronized(nativeBackends) { nativeBackends.mapNotNull { it.get() }.filter { it.prefs == prefs } }
        for (repository in retained) synchronized(repository) {
            val changed = repository.nativeOwners.filter { (id, owner) ->
                sets.singleOrNull { it.id == id }?.let { NativeAttachmentIdentity.of(it) } != owner.identity
            }.keys.toList()
            changed.forEach { id ->
                repository.nativeCompleted.remove(id)
                repository.nativeOwners.remove(id)?.let { try { it.execution?.close() } catch (_: Exception) { } }
            }
        }
        commitChecked(prefs.edit().putString("sets", setsJson(sets)), listOf("sets"), "Cannot save sync folders")
    }

    private fun setsJson(sets: List<SyncSet>): String {
        val array = JSONArray()
        sets.forEach { set ->
            array.put(JSONObject().apply {
                put("id", set.id)
                put("name", set.name)
                put("tree_uri", set.treeUri)
                put("group_ids", JSONArray(set.groupIds.toList()))
                put("last_sync_ms", set.lastSyncMs)
                put("last_conflict_count", set.lastConflictCount)
                put("last_conflict_ms", set.lastConflictMs)
                put("mode", set.mode.wireName)
                put("enabled", set.enabled)
                put("resource_creation_pending", set.resourceCreationPending)
                set.accountId?.let { put("account_id", it) }
            })
        }
        return array.toString()
    }

    private fun parseSets(json: String) = JSONArray(json).objects().map { item ->
        require(validSetId(item.getString("id"))) { "Invalid saved sync folder identity" }
        SyncSet(
            item.getString("id"),
            item.getString("name"),
            item.getString("tree_uri"),
            if (item.has("group_ids")) item.getJSONArray("group_ids").let { groups ->
                (0 until groups.length()).map { index ->
                    val group = groups.get(index)
                    if (group !is String) throw JSONException("Invalid saved group_ids[$index]: expected a string")
                    group
                }.toSet()
            } else emptySet(),
            item.optLong("last_sync_ms"),
            if (item.has("account_id")) checkedAccountId(item.getString("account_id")) else null,
            item.optInt("last_conflict_count"),
            item.optLong("last_conflict_ms"),
            SyncMode.fromJson(item),
            if (item.has("resource_creation_pending")) item.get("resource_creation_pending").let {
                require(it is Boolean) { "Invalid saved sync creation intent" }; it
            } else false,
            if (item.has("enabled")) item.get("enabled").let {
                require(it is Boolean) { "Invalid saved automatic sync preference" }; it
            } else true,
        )
    }
}

internal const val REMOTE_LOG_READ_BUDGET_NANOS = 60_000_000_000L

internal suspend fun readRemoteEntryLog(
    legacy: Map<String, Entry>,
    readRecord: (Long) -> List<ByteArray>,
    elapsedNanos: () -> Long,
): Map<String, Entry> {
    // A synchronous Binder call already entered may outlast the budget. Check
    // its returned response, including EOF, before accepting a complete view.
    fun checkBudget() {
        check(elapsedNanos() < REMOTE_LOG_READ_BUDGET_NANOS) {
            "Sync history did not finish within 60 seconds. Retry when updates have slowed; a large history may also exceed this limit."
        }
    }
    val remote = legacy.toMutableMap()
    var offset = 0L
    while (true) {
        currentCoroutineContext().ensureActive()
        checkBudget()
        val records = readRecord(offset)
        currentCoroutineContext().ensureActive()
        checkBudget()
        if (records.isEmpty()) break
        for (record in records) {
            val (path, entry) = parseLogRecord(record)
            remote[path] = newest(entry, remote[path])!!
        }
        check(offset < Long.MAX_VALUE) { "Sync log is too large" }
        offset += records.size
    }
    validateManifest(remote)
    return remote
}

// Stored text already belongs to the journal/preferences ABI. On a miss, parse that
// exact String directly instead of copying it through Reader.readText().
internal fun parseStoredManifest(raw: String): Map<String, Entry> =
    readCanonicalLegacyManifest({ StringReader(raw) }, {}) ?: parseManifest(raw)

/** A miss closes and discards the speculative parse before reopening the verified snapshot. */
internal fun readLegacyManifestSnapshot(
    openReader: () -> Reader,
    checkActive: () -> Unit = {},
): Map<String, Entry> {
    checkActive()
    val entries = readCanonicalLegacyManifest(openReader, checkActive)
    checkActive()
    if (entries != null) return entries
    val text = openReader().trackedUse { it.readText() }
    checkActive()
    return parseManifest(text)
}

/** Only delegate I/O is recorded: parser EOF and malformed JSON are not source failures. */
private class LegacyManifestSourceReader(
    private val delegate: Reader,
    private val checkActive: () -> Unit,
) : Reader() {
    var ioFailure: IOException? = null
        private set

    override fun read(buffer: CharArray, offset: Int, length: Int): Int {
        checkActive()
        return try {
            delegate.read(buffer, offset, length)
        } catch (failure: IOException) {
            if (ioFailure == null) ioFailure = failure
            throw failure
        }
    }

    override fun close() {
        try {
            delegate.close()
        } catch (failure: IOException) {
            if (ioFailure == null) ioFailure = failure
            throw failure
        }
    }
}

private fun readCanonicalLegacyManifest(
    openReader: () -> Reader,
    checkActive: () -> Unit,
): Map<String, Entry>? {
    val source = LegacyManifestSourceReader(openReader(), checkActive)
    return JsonReader(source).trackedUse { reader ->
        reader.isLenient = false
        // Catch only inside trackedUse: close failure after a MISS must prevent reopening.
        try {
            val entries = parseCanonicalLegacyManifest(reader, checkActive)
            source.ioFailure?.let { throw it }
            entries
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (failure: IOException) {
            source.ioFailure?.let { throw it }
            null
        } catch (failure: JSONException) {
            source.ioFailure?.let { throw it }
            null
        } catch (failure: IllegalArgumentException) {
            source.ioFailure?.let { throw it }
            null
        } catch (failure: IllegalStateException) {
            source.ioFailure?.let { throw it }
            null
        }
    }
}

private fun parseCanonicalLegacyManifest(
    reader: JsonReader,
    checkActive: () -> Unit,
): Map<String, Entry>? {
    if (reader.peek() != JsonToken.BEGIN_OBJECT) return null
    reader.beginObject()
    if (!reader.hasNext() || reader.nextName() != "entries" || reader.peek() != JsonToken.BEGIN_OBJECT) return null
    reader.beginObject()
    val entries = linkedMapOf<String, Entry>()
    while (reader.hasNext()) {
        checkActive()
        val path = reader.nextName()
        if (entries.containsKey(path)) return null
        validatePath(path)
        if (reader.peek() != JsonToken.BEGIN_OBJECT) return null
        val entry = readCanonicalLegacyManifestEntry(reader) ?: return null
        entries[path] = entry
    }
    reader.endObject()
    if (reader.hasNext()) return null
    reader.endObject()
    if (reader.peek() != JsonToken.END_DOCUMENT) return null
    validateManifest(entries)
    return entries
}

private fun readCanonicalLegacyManifestEntry(reader: JsonReader): Entry? {
    var seen = 0
    var hash: String? = null
    var size = 0L
    var modifiedMs = 0L
    var deleted = false
    var origin: String? = null
    var chunks = 1
    var objectKey: String? = null
    reader.beginObject()
    while (reader.hasNext()) {
        val bit = when (reader.nextName()) {
            "content_hash" -> 1
            "size" -> 2
            "modified_ms" -> 4
            "deleted" -> 8
            "origin" -> 16
            "chunks" -> 32
            "object_key" -> 64
            else -> return null
        }
        if ((seen and bit) != 0) return null
        seen = seen or bit
        when (bit) {
            1, 16 -> {
                if (reader.peek() != JsonToken.STRING) return null
                val value = reader.nextString()
                if (bit == 1) hash = value else origin = value
            }
            2, 4, 32 -> {
                if (reader.peek() != JsonToken.NUMBER) return null
                val literal = reader.nextString()
                val value = literal.toLongOrNull() ?: return null
                if (value.toString() != literal) return null
                when (bit) {
                    2 -> size = value
                    4 -> modifiedMs = value
                    else -> {
                        if (value !in 0..Int.MAX_VALUE.toLong()) return null
                        chunks = value.toInt()
                    }
                }
            }
            8 -> {
                if (reader.peek() != JsonToken.BOOLEAN) return null
                deleted = reader.nextBoolean()
            }
            64 -> when (reader.peek()) {
                JsonToken.STRING -> objectKey = reader.nextString()
                JsonToken.NULL -> reader.nextNull()
                else -> return null
            }
        }
    }
    reader.endObject()
    // The low five bits require presence independently of zero, false or an empty hash.
    if ((seen and 31) != 31) return null
    return Entry(hash ?: return null, size, modifiedMs, deleted, origin ?: return null,
        chunks, objectKey).also(::validateEntry)
}

internal fun parseManifest(json: String): Map<String, Entry> {
    val document = JSONObject(json)
    require(document.has("entries") || document.length() == 0) { "Manifest entries are missing" }
    val root = if (document.has("entries")) document.getJSONObject("entries") else JSONObject()
    return root.keys().asSequence().associateWith { path ->
        validatePath(path)
        parseManifestEntry(root.getJSONObject(path))
    }.also { validateManifest(it) }
}

private fun parseManifestEntry(entry: JSONObject): Entry = Entry(
    strictString(entry, "content_hash"),
    strictLong(entry, "size"),
    strictLong(entry, "modified_ms"),
    entry.get("deleted").let { require(it is Boolean) { "Invalid manifest deleted flag" }; it },
    strictString(entry, "origin"),
    (if (entry.has("chunks")) strictLong(entry, "chunks") else 1L).let {
        require(it in 0..Int.MAX_VALUE.toLong()) { "Invalid manifest chunk count" }; it.toInt()
    },
    if (entry.has("object_key") && !entry.isNull("object_key")) strictString(entry, "object_key") else null,
).also(::validateEntry)

internal fun manifestJson(entries: Map<String, Entry>) = JSONObject().apply {
    validateManifest(entries)
    put("entries", JSONObject().apply {
        entries.forEach { (path, entry) ->
            validatePath(path)
            validateEntry(entry)
            put(path, JSONObject().apply {
                manifestFields(entry) { name, value -> put(name, value) }
            })
        }
    })
}

internal fun manifestText(entries: Map<String, Entry>): String {
    validateManifest(entries)
    val text = JSONStringer().`object`().key("entries").`object`()
    entries.forEach { (path, entry) ->
        validatePath(path)
        validateEntry(entry)
        text.key(path).`object`()
        manifestFields(entry) { name, value -> text.key(name).value(value) }
        text.endObject()
    }
    return text.endObject().endObject().toString()
}

// Inline both sinks: preserve field order/types without a field collection or closure objects.
private inline fun manifestFields(entry: Entry, write: (String, Any) -> Unit) {
    write("content_hash", entry.hash)
    write("size", entry.size)
    write("modified_ms", entry.modifiedMs)
    write("deleted", entry.deleted)
    write("origin", entry.origin)
    write("chunks", entry.chunks)
    entry.objectKey?.let { write("object_key", it) }
}

internal fun mergeEntry(baseline: Entry?, local: Entry?, remote: Entry?): Pair<Entry?, Boolean> {
    val localChanged = local != baseline
    // Reuse the full revision order; an older remote view cannot undo the baseline.
    // The caller retains the actual remote entry for outgoing repair records.
    val remoteChanged = remote != null && newest(remote, baseline) != baseline
    val conflict = localChanged && remoteChanged && local != remote
    val winner = when {
        localChanged && remoteChanged -> newest(local, remote)
        localChanged -> local
        remoteChanged -> remote
        else -> local ?: remote
    }
    return winner to conflict
}

internal fun reconciliationPaths(
    base: Set<String>, local: Set<String>, remote: Set<String>, observed: Set<String>,
): List<String> {
    val inputCount = base.size.toLong() + local.size + remote.size + observed.size
    // Reserve for the default 0.75 load factor without overflowing the input-size sum.
    val capacity = (inputCount * 4 / 3 + 1).coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
    // Keep source traversal runs for the snapshot sort, without allocating a second tree of nodes.
    val paths = java.util.LinkedHashSet<String>(capacity).apply {
        addAll(base)
        addAll(local)
        addAll(remote)
        addAll(observed)
    }
    return paths.sorted()
}

internal fun newest(left: Entry?, right: Entry?): Entry? {
    if (left == null) return right
    if (right == null) return left
    if (left === right) return left
    var order = left.modifiedMs.compareTo(right.modifiedMs)
    if (order == 0) order = left.origin.compareTo(right.origin)
    if (order == 0) order = left.hash.compareTo(right.hash)
    if (order == 0) order = left.deleted.compareTo(right.deleted)
    if (order == 0) order = left.size.compareTo(right.size)
    if (order == 0) order = left.chunks.compareTo(right.chunks)
    if (order == 0) order = compareValues(left.objectKey, right.objectKey)
    return if (order >= 0) left else right
}

internal fun sameContent(left: Entry, right: Entry?): Boolean = right != null &&
    left.deleted == right.deleted && (left.deleted || (left.hash == right.hash && left.size == right.size))

internal fun sha256(bytes: ByteArray): String = MessageDigest.getInstance("SHA-256")
    .digest(bytes)
    .joinToString("") { "%02x".format(it) }

// Only read-only preparation opts in; mutation and recovery fingerprints stay atomic.
internal fun fingerprint(input: InputStream, checkActive: () -> Unit = {}): Fingerprint =
    fingerprint(input, ByteArray(CHUNK_SIZE), checkActive)

// The caller owns this scratch buffer for one sequential pass; digest state stays per-file.
internal fun fingerprint(input: InputStream, buffer: ByteArray, checkActive: () -> Unit = {}): Fingerprint {
    require(buffer.size == CHUNK_SIZE) { "Fingerprint scratch must preserve the read size" }
    val digest = MessageDigest.getInstance("SHA-256")
    var size = 0L
    while (true) {
        checkActive()
        val count = input.read(buffer)
        checkActive()
        if (count < 0) break
        if (count == 0) {
            checkActive()
            val byte = input.read()
            checkActive()
            if (byte < 0) break
            digest.update(byte.toByte())
            size++
        } else {
            digest.update(buffer, 0, count)
            size += count
        }
    }
    return Fingerprint(fingerprintHex(digest.digest()), size)
}

private fun fingerprintHex(bytes: ByteArray): String {
    val digits = "0123456789abcdef"
    val chars = CharArray(bytes.size * 2)
    for (index in bytes.indices) {
        val byte = bytes[index].toInt() and 255
        chars[index * 2] = digits[byte ushr 4]
        chars[index * 2 + 1] = digits[byte and 15]
    }
    return String(chars)
}

private fun copySnapshot(input: InputStream, output: OutputStream, checkActive: () -> Unit) {
    val buffer = ByteArray(CHUNK_SIZE)
    while (true) {
        checkActive()
        val count = input.read(buffer)
        checkActive()
        if (count < 0) return
        if (count == 0) {
            checkActive()
            val byte = input.read()
            checkActive()
            if (byte < 0) return
            output.write(byte)
        } else {
            output.write(buffer, 0, count)
        }
    }
}

// Stable deletion-first traversal keeps interrupted case-only renames valid.
// Callers retain the entry collection unchanged for both passes.
internal inline fun forEachDeletionFirst(
    entries: Collection<Map.Entry<String, Entry>>,
    action: (Map.Entry<String, Entry>) -> Unit,
) {
    for (entry in entries) if (entry.value.deleted) action(entry)
    for (entry in entries) if (!entry.value.deleted) action(entry)
}

internal fun outgoingLogRecords(entries: Map<String, Entry>, remote: Map<String, Entry>): List<ByteArray> =
    entries.entries.filter { (path, entry) -> entry != remote[path] }
        // Publish deletions first so interrupted case-only renames remain valid.
        .sortedBy { !it.value.deleted }
        .map { (path, entry) -> logRecord(path, entry) }

// Apply the materialization limit only after merge. Historical names and tombstones
// must remain readable so a rename or deletion on the originating device can repair them.
internal fun validateLivePathLengths(entries: Map<String, Entry>) {
    fun fits(path: String): Boolean {
        val maxBytes = 255
        var start = 0
        // At most three UTF-8 bytes per UTF-16 unit, even if the tail has several components.
        while (path.length - start > maxBytes / 3) {
            val slash = if (path.length - start <= maxBytes) {
                path.indexOf('/', start)
            } else {
                // With 256 units available, a slash must occur in this window.
                val last = start + maxBytes
                var i = start
                while (i <= last && path[i] != '/') i++
                if (i > last) return false
                i
            }
            val end = if (slash < 0) path.length else slash
            if (end - start > maxBytes / 3) {
                val component = if (start == 0 && slash < 0) path else path.substring(start, end)
                if (component.toByteArray(Charsets.UTF_8).size > maxBytes) return false
            }
            if (slash < 0) return true
            start = slash + 1
        }
        return true
    }

    for ((path, entry) in entries) {
        if (entry.deleted) continue
        require(fits(path)) {
            "This file or folder name is too long to sync across devices: $path. " +
                "Shorten the name on the device where it was created, then retry."
        }
    }
}

// Bundled data must match Rust's Unicode 17 filename identity. Lazy initialization
// keeps ASCII filenames independent of ICU data loading and normalization.
private object PortableFilenameUnicode17 {
    init {
        check(UCharacter.getUnicodeVersion() == VersionInfo.getInstance(17, 0, 0, 0)) {
            "Portable filename identity requires Unicode 17.0.0"
        }
    }
    private val nfc = Normalizer2.getNFCInstance()

    fun canonical(path: String): String {
        val normalized = nfc.normalize(path)
        var lowercase: StringBuilder? = null
        var offset = 0
        while (offset < normalized.length) {
            val codePoint = Character.codePointAt(normalized, offset)
            val lower = when (codePoint) {
                in 0x41..0x5A -> codePoint + 0x20
                in 0..0x7F -> codePoint
                else -> UCharacter.toLowerCase(codePoint)
            }
            // Unicode 17 simple lowercase differs from unconditional full lowercase
            // only for dotted I. Simple sigma lowercase already avoids final-sigma context.
            if (lowercase == null && lower != codePoint) {
                // Reuse already-canonical Unicode strings; copy the unchanged prefix once.
                lowercase = StringBuilder(normalized.length).append(normalized, 0, offset)
            }
            val output = lowercase
            if (output != null) {
                if (codePoint == 0x0130) output.append("i\u0307")
                else output.appendCodePoint(lower)
            }
            offset += Character.charCount(codePoint)
        }
        return lowercase?.toString() ?: normalized
    }
}

internal fun validateManifest(entries: Map<String, Entry>) {
    fun canonical(path: String): String {
        if (path.all { it <= '\u007F' }) return path.lowercase(Locale.ROOT)
        return PortableFilenameUnicode17.canonical(path)
    }
    val live = LinkedHashMap<String, String>()
    var liveCount = 0
    for (item in entries) {
        if (item.value.deleted) continue
        val path = item.key
        live[canonical(path)] = path
        liveCount++
    }
    if (liveCount == 0) return
    require(live.size == liveCount) { "Manifest contains paths that alias on another platform" }
    val firstChildByParent = HashMap<String, String>()
    for ((identity, path) in live) {
        var rawSlash = path.indexOf('/')
        var identitySlash = -1
        while (rawSlash >= 0) {
            // '/' is NFC-inert in Unicode 17. Scalar lowercase preserves slash
            // boundaries, but normalization and expansion can change their offsets.
            identitySlash = identity.indexOf('/', identitySlash + 1)
            val parent = identity.substring(0, identitySlash)
            require(parent !in live) { "Manifest contains a file and its descendant: $path" }
            // The first child's spelling through this slash is the raw parent spelling.
            val previous = firstChildByParent.putIfAbsent(parent, path)
            require(previous == null || path.regionMatches(0, previous, 0, rawSlash + 1)) {
                "Manifest contains aliased parent folders: ${path.substring(0, rawSlash)}"
            }
            rawSlash = path.indexOf('/', rawSlash + 1)
        }
    }
}

internal fun chunkPath(path: String, entry: Entry, index: Int): String {
    validatePath(path)
    validateEntry(entry)
    require(index >= 0 && index < entry.chunks) { "Invalid chunk index" }
    return ".centeralsync/objects/${entry.objectKey ?: sha256(path.toByteArray(Charsets.UTF_8))}/${index.toString().padStart(8, '0')}"
}

internal fun validSetId(id: String) = Regex("[0-9a-f]{32}").matches(id)

internal fun reservedSegment(segment: String) =
    segment.lowercase().let { it == ".centeralsync" || it.startsWith(".centeralsync-") }

private val reservedFileNamePattern =
    Regex("(?i)(CON|PRN|AUX|NUL|COM[1-9\u00B9\u00B2\u00B3]|LPT[1-9\u00B9\u00B2\u00B3])")

internal fun validatePath(path: String) {
    require(path.isNotEmpty() && path.toByteArray(Charsets.UTF_8).size <= 4096 &&
        path.none { it in "\\:<>\"|?*" } && '\u0000' !in path &&
        path.withIndex().all { (index, char) ->
            when {
                char.isHighSurrogate() -> index + 1 < path.length && path[index + 1].isLowSurrogate()
                char.isLowSurrogate() -> index > 0 && path[index - 1].isHighSurrogate()
                else -> true
            }
        } &&
        path.none { Character.isISOControl(it) } && path.split('/').all { segment ->
            segment.isNotEmpty() && segment != "." && segment != ".." && !reservedSegment(segment) &&
                !segment.endsWith('.') && !segment.endsWith(' ') &&
                !reservedFileNamePattern.matches(segment.substringBefore('.'))
        }) {
        "Unsafe sync path: $path"
    }
}

internal fun objectChunkSize(key: String?): Int? = key?.substringAfterLast('-')?.toIntOrNull()

internal fun chunkCount(size: Long, chunkSize: Int): Int {
    require(size >= 0 && chunkSize > 0) { "Invalid file size" }
    val count = if (size == 0L) 1 else (size - 1) / chunkSize + 1
    require(count <= Int.MAX_VALUE) { "File requires too many chunks" }
    return count.toInt()
}

internal fun validateEntry(entry: Entry) {
    require(entry.size >= 0 && entry.modifiedMs >= 0) { "Invalid manifest entry size or timestamp" }
    require(entry.origin.length in 1..128) { "Invalid manifest origin" }
    for (char in entry.origin) {
        require(char in '0'..'9' || char in 'a'..'f' || char in 'A'..'F' || char == '-') {
            "Invalid manifest origin"
        }
    }
    if (entry.deleted) {
        require(entry.hash.isEmpty() && entry.size == 0L && entry.chunks == 0 && entry.objectKey == null) {
            "Invalid deleted manifest entry"
        }
    } else {
        require(entry.hash.length == 64) { "Invalid manifest content hash" }
        for (char in entry.hash) {
            require(char in '0'..'9' || char in 'a'..'f') { "Invalid manifest content hash" }
        }
        val key = entry.objectKey
        val size = if (key == null) 512 * 1024 else {
            // The validated hash has 64 characters. Length and suffix fix the boundary.
            val chunkSize = when {
                key.length == 70 && key.endsWith("-32768") -> 32768
                key.length == 71 && key.endsWith("-524288") -> 524288
                else -> 0
            }
            require(chunkSize != 0 && key.startsWith(entry.hash)) {
                "Invalid immutable object identity"
            }
            chunkSize
        }
        require(entry.chunks == chunkCount(entry.size, size)) { "Manifest chunk count does not match size" }
    }
}

private fun strictString(json: JSONObject, name: String): String = json.get(name).let {
    require(it is String) { "Invalid manifest string: $name" }
    it
}

private fun strictLong(json: JSONObject, name: String): Long = json.get(name).let {
    require(it is Long || it is Int) { "Invalid manifest integer: $name" }
    (it as Number).toLong()
}

internal fun nextTimestamp(previous: Long): Long {
    require(previous < Long.MAX_VALUE) { "Manifest timestamp cannot be advanced" }
    return previous + 1
}

internal fun logRecord(path: String, entry: Entry): ByteArray {
    val encoded = JSONObject().put("path", path)
        .put("entry", manifestJson(mapOf(path to entry)).getJSONObject("entries").getJSONObject(path))
        .toString().toByteArray(Charsets.UTF_8)
    require(encoded.size <= 16 * 1024) { "Sync entry exceeds the log record limit" }
    return encoded
}

internal fun parseLogRecord(record: ByteArray): Pair<String, Entry> {
    require(record.size <= 16 * 1024) { "Sync log record exceeds the transfer limit" }
    val json = JSONObject(decodeUtf8(record))
    val path = strictString(json, "path")
    val entry = json.getJSONObject("entry")
    // Historical decoding serialized a synthetic manifest before reading it. Keep
    // that normalization for decimal numbers and structured extension fields.
    // Ordinary records contain only scalar fields that survive it unchanged.
    for (name in entry.keys()) {
        val value = entry.get(name)
        if (value is JSONObject || value is JSONArray ||
            (value is Number && value !is Int && value !is Long)) {
            val entries = parseManifest(JSONObject().put("entries", JSONObject().put(path, entry)).toString())
            return path to entries.getValue(path)
        }
    }
    validatePath(path)
    // A single validated path cannot alias another live path or its parents.
    // readRemoteEntryLog still validates the complete merged manifest.
    return path to parseManifestEntry(entry)
}

private fun decodeUtf8(bytes: ByteArray): String = Charsets.UTF_8.newDecoder()
    .onMalformedInput(CodingErrorAction.REPORT).onUnmappableCharacter(CodingErrorAction.REPORT)
    .decode(ByteBuffer.wrap(bytes)).toString()

private fun JSONArray.objects() = (0 until length()).map { getJSONObject(it) }
private fun JSONArray.strings() = (0 until length()).map { getString(it) }
