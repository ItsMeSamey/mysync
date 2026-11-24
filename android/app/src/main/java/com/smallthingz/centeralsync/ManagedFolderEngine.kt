package com.smallthingz.centeralsync

import android.content.Context
import android.net.Uri
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.isActive
import kotlinx.coroutines.withContext
import java.nio.ByteBuffer
import java.security.MessageDigest

/** Immutable local attachment binding; the supplied native cycle independently enforces approval. */
data class ManagedFolderEngineBinding(
    val attachmentId: String,
    val appId: String,
    val account: String,
    val operationNamespace: String,
    val operationSequence: Long,
    val setId: String,
    val treeUri: String,
    val localName: String,
    val mode: SyncMode,
) {
    init {
        require(Regex("[0-9a-f]{32}").matches(attachmentId) && Regex("[0-9a-f]{32}").matches(setId) &&
            Regex("[0-9a-f]{32}").matches(operationNamespace) && Regex("[0-9a-f]{64}").matches(account) && operationSequence > 0)
        require(appId.isNotEmpty() && appId.toByteArray(Charsets.UTF_8).size <= 1024)
        require(syncSpaceNameError(localName) == null)
    }
}
/** Exact local bundle identity only; this value does not grant access. */
data class ManagedFolderRunBundle(val appId: String, val setId: String,
    val filesPublicKey: String, val manifestPublicKey: String, val entriesPublicKey: String)

/** One finalized local run, not current filesystem freshness or peer convergence. */
data class ManagedFolderRunCompletion(val bundle: ManagedFolderRunBundle, val mode: SyncMode,
    val checkpointHex: String, val logicalEntries: Long, val uploaded: Long, val downloaded: Long,
    val deletedLocal: Long, val deletedRemote: Long, val conflicts: Long, val preservedLocal: Long)

/** Upload actions for live files plus local downloads, replacements and removals in this plan.
 * Outgoing deletion records, metadata publication and final verification are outside the count.
 */
data class ManagedFolderRunProgress(val completedChanges: Int, val plannedChanges: Int) {
    init { require(plannedChanges > 0 && completedChanges in 0..plannedChanges) }
}

internal data class ManagedFolderSyncResult(val report: SyncReport, val completed: ManagedFolderRunCompletion?)
data class ManagedFolderEngineOutcome(val syncError: Throwable?, val cleanupError: Throwable?,
    val completed: ManagedFolderRunCompletion? = null)

internal fun finalizedManagedFolderOutcome(syncError: Throwable?, cleanupError: Throwable?, recoveryPending: Boolean, active: Boolean,
    completed: ManagedFolderRunCompletion?): ManagedFolderEngineOutcome {
    val cleanup = cleanupError ?: if (recoveryPending) {
        IllegalStateException("Application folder replacement recovery is still pending")
    } else null
    return ManagedFolderEngineOutcome(syncError, cleanup, completed.takeIf { active && syncError == null && cleanup == null })
}

/** Same versioned logical-view encoding as centeralsync-core/completed_run.rs. */
internal fun managedFolderCheckpoint(bundle: ManagedFolderRunBundle, entries: Map<String, Entry>): String {
    val digest = MessageDigest.getInstance("SHA-256")
    fun number(value: Long) { digest.update(ByteBuffer.allocate(8).putLong(value).array()) }
    fun field(value: String) { val bytes = value.toByteArray(Charsets.UTF_8); number(bytes.size.toLong()); digest.update(bytes) }
    digest.update("centeral.folder.completed-logical-view.v1\u0000".toByteArray(Charsets.UTF_8))
    field(bundle.appId); field(bundle.setId)
    field(bundle.filesPublicKey); field(bundle.manifestPublicKey); field(bundle.entriesPublicKey)
    number(entries.size.toLong())
    // Rust String order is unsigned UTF-8 byte order, not Kotlin's UTF-16 order.
    val ordered = entries.keys.map { it to it.toByteArray(Charsets.UTF_8) }.sortedWith { left, right ->
        var comparison = 0
        var index = 0
        while (comparison == 0 && index < minOf(left.second.size, right.second.size)) {
            comparison = (left.second[index].toInt() and 255).compareTo(right.second[index].toInt() and 255)
            index++
        }
        if (comparison == 0) left.second.size.compareTo(right.second.size) else comparison
    }
    for ((path, _) in ordered) {
        val entry = entries.getValue(path)
        field(path); field(entry.hash); number(entry.size); number(entry.modifiedMs)
        digest.update(if (entry.deleted) 1.toByte() else 0.toByte())
        field(entry.origin)
        digest.update(ByteBuffer.allocate(4).putInt(entry.chunks).array())
        entry.objectKey?.let { digest.update(1.toByte()); field(it) } ?: digest.update(0.toByte())
    }
    return digest.digest().joinToString("") { "%02x".format(it.toInt() and 255) }
}

/** Runs the existing SAF/reconciliation engine against an approved existing bundle only. */
object ManagedFolderEngine {
    /** Saved local metadata only; no document opening, network request, recovery or initialization. */
    suspend fun preservedCopies(context: Context, binding: ManagedFolderEngineBinding): ManagedPreservedCopies =
        SyncRepository.readManagedCopies(context, binding)

    /** Recovery has no data transport. The native cleanup-only owner validates each synchronous batch. */
    suspend fun recoverLocal(context: Context, binding: ManagedFolderEngineBinding, admit: () -> Unit,
        onClosed: (ManagedFolderEngineOutcome) -> Unit): ManagedFolderEngineOutcome = withContext(Dispatchers.IO) {
        val observation = ManagedCleanupObservation()
        var failure: Throwable? = null
        try { withContext(observation.context()) {
            admit()
            val store = ManagedSyncEngineStore.open(context, binding.attachmentId, binding.appId, binding.account,
                binding.operationNamespace, binding.operationSequence)
            val repository = SyncRepository(store.context, folderGrants = CallerRetainedFolderGrants(store.context),
                requireStoreBinding = store::requireCurrentBinding)
            val saved = repository.sets()
            check(saved.size <= 1 && saved.all { it.id == binding.setId && it.accountId == binding.account &&
                it.treeUri == binding.treeUri && it.mode == binding.mode && it.groupIds.isEmpty() &&
                !it.resourceCreationPending }) { "Application folder recovery binding changed" }
            repository.recoverManagedLocal(admit)
        } } catch (caught: Throwable) { failure = caught }
        // A failure in a cleanup-only operation is real unresolved journal/closure debt.
        ManagedFolderEngineOutcome(null, observation.failure() ?: failure).also(onClosed)
    }

    /** Local configuration only, after the main owner has stopped the native request and joined its worker. */
    suspend fun removeLocal(context: Context, binding: ManagedFolderEngineBinding,
        onClosed: (ManagedFolderEngineOutcome) -> Unit): ManagedFolderEngineOutcome = withContext(Dispatchers.IO) {
        val observation = ManagedCleanupObservation()
        var failure: Throwable? = null
        try { withContext(observation.context()) {
            val store = ManagedSyncEngineStore.open(context, binding.attachmentId, binding.appId, binding.account,
                binding.operationNamespace, binding.operationSequence)
            check(!store.context.getSharedPreferences("sync", Context.MODE_PRIVATE).contains("replacement")) {
                "Finish application folder recovery before removing its configuration"
            }
            val repository = SyncRepository(store.context, folderGrants = CallerRetainedFolderGrants(store.context),
                requireStoreBinding = store::requireCurrentBinding)
            val saved = repository.sets()
            check(saved.size <= 1 && saved.all { it.id == binding.setId && it.accountId == binding.account &&
                it.treeUri == binding.treeUri && it.groupIds.isEmpty() && it.mode == binding.mode &&
                !it.resourceCreationPending }) { "Application folder binding changed" }
            val current = saved.singleOrNull()
            if (current == null) repository.remove(binding.setId) else repository.removeChecked(current.id, current)
        } } catch (caught: Throwable) { failure = caught }
        ManagedFolderEngineOutcome(failure, observation.failure()).also(onClosed)
    }

    suspend fun run(context: Context, binding: ManagedFolderEngineBinding,
        transport: SyncProviderTransport, onClosed: (ManagedFolderEngineOutcome) -> Unit): ManagedFolderEngineOutcome =
        run(context, binding, transport, {}, onClosed)

    /** The observer runs on the original engine operation and must not block. */
    suspend fun run(context: Context, binding: ManagedFolderEngineBinding,
        transport: SyncProviderTransport, onProgress: (ManagedFolderRunProgress?) -> Unit,
        onClosed: (ManagedFolderEngineOutcome) -> Unit): ManagedFolderEngineOutcome = withContext(Dispatchers.IO) {
        val observation = ManagedCleanupObservation()
        var failure: Throwable? = null
        var recoveryPending = false
        var completed: ManagedFolderRunCompletion? = null
        try { withContext(observation.context()) {
            try {
                val store = ManagedSyncEngineStore.open(context, binding.attachmentId, binding.appId, binding.account,
                    binding.operationNamespace, binding.operationSequence)
                val client = CenteralClient.existingBundle(transport, binding.appId)
                val repository = SyncRepository(store.context, folderGrants = CallerRetainedFolderGrants(store.context),
                    accountClient = client, requireStoreBinding = store::requireCurrentBinding)
                try {
                    repository.withAccountOperation(captureBeforeQueue = true) {
                        val saved = repository.sets()
                        check(saved.size <= 1 && saved.all { it.id == binding.setId && it.accountId == binding.account &&
                            it.treeUri == binding.treeUri && it.groupIds.isEmpty() && it.mode == binding.mode &&
                            !it.resourceCreationPending }) { "The managed folder configuration changed" }
                        // The typed transport checks the complete fresh native bundle even on reuse.
                        client.forAccount(binding.account, expectedProviderGeneration = checkNotNull(transport.providerGeneration))
                            .listResources()
                        val set = saved.singleOrNull() ?: run {
                            val selected = repository.discoverApplication().available.singleOrNull {
                                it.id == binding.setId && it.accountId == binding.account && it.appId == binding.appId
                            } ?: error("The approved application folder is no longer available")
                            repository.addApplication(Uri.parse(binding.treeUri), binding.localName, emptySet(),
                                binding.account, binding.mode, selected)
                        }
                        check(set.treeUri == binding.treeUri && set.mode == binding.mode && set.groupIds.isEmpty() &&
                            !set.resourceCreationPending)
                        var previous: ManagedFolderRunProgress? = null
                        try {
                            completed = repository.syncManagedChecked(set) { progress ->
                                val total = progress.plannedChanges
                                val last = previous
                                if (total == null || total == 0 || progress.phase == SyncLocalPhase.Finalizing) {
                                    if (last != null) {
                                        previous = null
                                        onProgress(null)
                                    }
                                } else if (last == null || last.plannedChanges != total ||
                                    last.completedChanges != progress.completedChanges) {
                                    val counts = ManagedFolderRunProgress(progress.completedChanges, total)
                                    previous = counts
                                    onProgress(counts)
                                }
                            }.completed
                        } finally {
                            if (previous != null) onProgress(null)
                        }
                    }
                } finally {
                    // Pending replacement is real local recovery debt, even when all streams closed.
                    recoveryPending = store.context.getSharedPreferences("sync", Context.MODE_PRIVATE).contains("replacement")
                }
            } catch (caught: Throwable) { failure = caught }
        } } catch (caught: Throwable) { if (failure == null) failure = caught }
        finalizedManagedFolderOutcome(failure, observation.failure(), recoveryPending,
            currentCoroutineContext().isActive, completed).also(onClosed)
    }
}
