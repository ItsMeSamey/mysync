package com.smallthingz.centeralsync

import android.content.Context
import android.net.Uri
import android.provider.DocumentsContract
import java.util.Collections

/** Every listed root still owns its access, including recovery and pending-release rows. */
enum class NativeFolderRootSource { Configuration, PickerResult, Replacement, SqlBackup, LegacyBackup, PendingRelease }

data class NativeFolderRoot(val key: String, val treeUri: Uri, val source: NativeFolderRootSource)

class NativeFolderRootSnapshot internal constructor(roots: List<NativeFolderRoot>, val pickerAwaitingResult: Boolean) {
    val roots: List<NativeFolderRoot> = Collections.unmodifiableList(roots.toList())
}

data class SyncReservedRoot(val reservationId: String, val treeUri: Uri)

/**
 * Installed once by the Application before creating any native repository or picker owner.
 * All calls run off main, under operationMutex then folderGrantLock. Do not reenter
 * SyncRepository, suspend, dispatch work and wait for it, or call the Provider here.
 *
 * A backend must fail until its durable table is loaded and validated. Every unresolved,
 * approval-pending, paused or stopping row retains its root. An uncertain save must keep
 * the candidate protected in memory and reject admissions/releases until reconciled.
 */
interface SyncRootReservationBackend {
    fun retainedRoots(): List<SyncReservedRoot>

    /** Real SAF identity/ancestry validation in both directions; unknown means refusal. */
    fun validateNativeRoot(treeUri: Uri, retainedRoots: List<SyncReservedRoot>)

    /** Match the exact staged request; validate roots and commit its reservation before returning. */
    fun reserve(reservationId: String, treeUri: Uri, nativeRoots: NativeFolderRootSnapshot)

    /** Persist a staged state-only transition on an existing reservation; no Provider call here. */
    fun update(reservationId: String, nativeRoots: NativeFolderRootSnapshot) {
        error("This installed root backend does not support state transitions")
    }

    /** Verify actual owned-worker closure before retiring a row or its acquired access. */
    fun settle(reservationId: String, nativeRoots: NativeFolderRootSnapshot)
}

/** Local root ownership only. It conveys no account, app-resource or Provider authority. */
class NativeSyncRootReservations(context: Context) {
    private val application = context.applicationContext
    private val binding = SyncRootReservationBinding(application).also { it.requireInstalled() }
    private val repository = SyncRepository(application)

    suspend fun reserve(reservationId: String, treeUri: Uri) {
        binding.requireInstalled()
        repository.reserveManagedRoot(reservationId, treeUri, binding)
    }

    suspend fun update(reservationId: String) {
        binding.requireInstalled()
        repository.updateReservedRoot(reservationId, binding)
    }

    suspend fun settle(reservationId: String) {
        binding.requireInstalled()
        repository.settleManagedRoot(reservationId, binding)
    }
}

internal class SyncRootReservationBinding(context: Context) {
    private val application = context.applicationContext
    private val packageName = application.packageName
    private val resolver = application.contentResolver
    private val host = application as? SyncFeatureHost
    private val backend = host?.syncRootReservations

    fun requireInstalled(): SyncRootReservationBackend {
        checkCurrent()
        return checkNotNull(backend) { "Managed folder reservations are not installed." }
    }

    private fun checkCurrent() {
        check(application.packageName == packageName && application.contentResolver === resolver &&
            host?.syncRootReservations === backend) { "The folder reservation owner changed. Reopen folder settings." }
    }

    private fun retained(): Pair<SyncRootReservationBackend, List<SyncReservedRoot>>? {
        check(Thread.holdsLock(folderGrantLock))
        checkCurrent()
        val owner = backend ?: return null
        val roots = owner.retainedRoots().toList()
        check(roots.map { it.reservationId }.distinct().size == roots.size) { "Duplicate managed root reservation." }
        roots.forEach { checkedReservationId(it.reservationId); reservationTreeIdentity(it.treeUri) }
        return owner to Collections.unmodifiableList(roots)
    }

    /** Before picker acquisition, check storage/owner and exact overlap without provider I/O.
     * Full ancestry validation still runs after the journaled grant is persisted. */
    fun prepareNative(treeUri: Uri) {
        val (_, roots) = retained() ?: return
        val identity = reservationTreeIdentity(treeUri)
        check(roots.none { reservationTreeIdentity(it.treeUri) == identity }) {
            "This folder overlaps an existing native or application folder. Resolve that ownership first."
        }
    }

    fun validateNative(treeUri: Uri) {
        val (owner, roots) = retained() ?: return
        reservationTreeIdentity(treeUri)
        owner.validateNativeRoot(treeUri, roots)
    }

    fun retains(treeUri: Uri): Boolean {
        val (_, roots) = retained() ?: return false
        val identity = reservationTreeIdentity(treeUri)
        return roots.any { reservationTreeIdentity(it.treeUri) == identity }
    }

    fun reserve(id: String, tree: Uri, snapshot: NativeFolderRootSnapshot) {
        check(Thread.holdsLock(folderGrantLock))
        checkedReservationId(id)
        reservationTreeIdentity(tree)
        requireInstalled()
        // Readiness/poison checks are mandatory even if the backend's reserve would otherwise reuse a row.
        val (owner, _) = checkNotNull(retained())
        owner.reserve(id, tree, snapshot)
        checkCurrent()
        check(owner.retainedRoots().any { it.reservationId == id && reservationTreeIdentity(it.treeUri) == reservationTreeIdentity(tree) }) {
            "Managed reservation did not retain the selected root."
        }
    }

    fun update(id: String, snapshot: NativeFolderRootSnapshot) {
        check(Thread.holdsLock(folderGrantLock))
        checkedReservationId(id)
        val (owner, before) = checkNotNull(retained())
        val original = before.single { it.reservationId == id }
        owner.update(id, snapshot)
        checkCurrent()
        val (_, after) = checkNotNull(retained())
        check(after.singleOrNull { it.reservationId == id } == original) { "A state update changed root ownership" }
    }

    fun settle(id: String, snapshot: NativeFolderRootSnapshot) {
        check(Thread.holdsLock(folderGrantLock))
        checkedReservationId(id)
        val (owner, _) = checkNotNull(retained()) { "Managed folder reservations are not installed." }
        owner.settle(id, snapshot)
        checkCurrent()
    }
}

internal fun checkedReservationId(value: String) {
    require(value.isNotBlank() && value.length <= 160) { "Invalid managed reservation identity." }
}

internal fun reservationTreeIdentity(uri: Uri): Pair<String, String> {
    require(uri.scheme == "content" && !uri.authority.isNullOrBlank() && '@' !in uri.authority!! &&
        uri.port == -1 && uri.query == null && uri.fragment == null) { "Invalid retained document-tree URI." }
    val path = uri.pathSegments
    require(path.size == 2 && path[0] == "tree" || path.size == 4 && path[0] == "tree" && path[2] == "document" && path[1] == path[3]) {
        "Retained URI is not an exact document-tree root."
    }
    val id = DocumentsContract.getTreeDocumentId(uri)
    require(id.isNotEmpty()) { "Retained document tree has no identity." }
    return uri.authority!! to id
}
