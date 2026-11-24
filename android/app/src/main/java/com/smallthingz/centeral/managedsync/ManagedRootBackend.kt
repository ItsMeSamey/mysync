package com.smallthingz.centeral.managedsync

import android.content.Context
import android.net.Uri
import com.smallthingz.centeral.livefolder.SafExportRecord
import com.smallthingz.centeral.livefolder.SafExportPhase
import com.smallthingz.centeral.livefolder.SafExportStore
import com.smallthingz.centeral.livefolder.SafExportSettlement
import com.smallthingz.centeralsync.NativeFolderRootSnapshot
import com.smallthingz.centeralsync.SyncReservedRoot
import com.smallthingz.centeralsync.SyncRootReservationBackend

/** Install this exact object on Application before native Files starts; unopened means fail closed. */
internal class ManagedRootBackend(context: Context) : SyncRootReservationBackend {
    private val context = context.applicationContext
    private val validator = ManagedSafRoots(this.context)
    private var store: ManagedAttachmentStore? = null
    private var uncertainty: Throwable? = null
    private val staged = mutableMapOf<String, ManagedAttachment>()
    private val settled = mutableMapOf<String, ManagedAttachment>()
    private var exports: SafExportStore? = null
    private val stagedExports = mutableMapOf<String, SafExportRecord>()
    private val exportUpdates = mutableMapOf<String, Pair<SafExportRecord, SafExportRecord>>()
    private val exportSettlements = mutableMapOf<String, SafExportSettlement>()
    private val exportObservations = mutableMapOf<String, ValidatedSafRoot>()

    @Synchronized fun stageExport(row: SafExportRecord) {
        ready(); exportStore()
        check(row.phase == SafExportPhase.Reserved && row.revision == 1L)
        val old = stagedExports.putIfAbsent(row.reservationId, row)
        check(old == null || old == row)
    }
    @Synchronized fun stageExportUpdate(expected: SafExportRecord, next: SafExportRecord) {
        check(exportStore().snapshot().singleOrNull { it.id == expected.id } == expected)
        check(expected.sameExport(next) && next.revision == expected.revision + 1)
        val old = exportUpdates[expected.reservationId]
        // A never-entered Active update may be superseded only by stopping that exact still-durable
        // row. Snapshot/owner checks above refuse all uncertain writes; no poison is cleared.
        check(old == null || old == (expected to next) ||
            old.first == expected && old.second.phase == SafExportPhase.Active && next.phase == SafExportPhase.Stopping)
        exportUpdates[expected.reservationId] = expected to next
    }
    @Synchronized fun stageExportSettlement(proof: SafExportSettlement) {
        val row = exportStore().snapshot().single { it.reservationId == proof.reservationId }
        proof.requireJoined(row)
        val old = exportSettlements.putIfAbsent(row.reservationId, proof)
        check(old == null || old === proof)
    }
    @Synchronized fun exportObservation(row: SafExportRecord): ValidatedSafRoot {
        check(exportStore().snapshot().singleOrNull { it.id == row.id } == row)
        return checkNotNull(exportObservations[row.reservationId]) { "A cold export has no live approval capability" }
    }
    /** Recheck provider-contract identity and current READ without reserving or changing grants.
     * The caller retains its original I/O operation until this query returns; Stop never claims
     * that a blocked provider query joined. Do not hold the shared root monitor across the query. */
    fun revalidateExportObservation(row: SafExportRecord): ValidatedSafRoot {
        check(android.os.Looper.myLooper() != android.os.Looper.getMainLooper())
        val original = exportObservation(row)
        val observed = validator.validateReadOnly(Uri.parse(row.tree), emptyList())
        check(observed.identity == original.identity) { "The selected folder changed; choose and review it again" }
        synchronized(this) { check(exportObservation(row) === original) }
        return observed
    }
    @Synchronized fun requireExport(row: SafExportRecord) {
        ready()
        check(row.phase == SafExportPhase.Active && exportStore().snapshot().singleOrNull { it.id == row.id } == row) {
            "Original export reservation is no longer active"
        }
    }
    @Synchronized fun exportSnapshot(): List<SafExportRecord> { ready(); return exportStore().snapshot() }
    @Synchronized fun discardUnreservedExport(row: SafExportRecord): Boolean {
        ready()
        if (exportStore().snapshot().any { it.id == row.id }) return false
        val staged = stagedExports[row.reservationId]
        check(staged == null || staged == row)
        stagedExports.remove(row.reservationId)
        return true
    }


    @Synchronized fun initialize(value: ManagedAttachmentStore) {
        check(store == null || store === value)
        value.snapshot()
        store = value
    }
    @Synchronized fun stage(row: ManagedAttachment) {
        ready()
        check(row.phase == ManagedLocalPhase.ApprovalPending && staged.putIfAbsent(row.attachmentId, row) == null)
    }
    @Synchronized fun discardUnreserved(id: String) {
        val current = ready().snapshot()
        if (current.none { it.attachmentId == id }) staged.remove(id)
    }
    /** Runtime calls only after its actual job and local configuration removal have joined. */
    @Synchronized fun stageJoinedRemoval(row: ManagedAttachment) {
        check((row.request.status == ManagedSyncStatus.Stopped || row.request.isUnapprovedTerminal()) &&
            ready().cycle(row.attachmentId) == null && ready().pendingAcknowledgement(row.attachmentId) == null)
        check(ready().snapshot().singleOrNull { it.attachmentId == row.attachmentId } == row)
        val previous = settled.putIfAbsent(row.attachmentId, row)
        check(previous == null || previous == row) { "A different joined removal is already staged" }
    }
    @Synchronized override fun retainedRoots(): List<SyncReservedRoot> = ready().snapshot().map {
        SyncReservedRoot(it.attachmentId, Uri.parse(it.treeUri))
    } + exportStore().snapshot().map { SyncReservedRoot(it.reservationId, Uri.parse(it.tree)) }

    @Synchronized override fun validateNativeRoot(treeUri: Uri, retainedRoots: List<SyncReservedRoot>) {
        ready()
        check(retainedRoots == this.retainedRoots()) { "Original root snapshot changed" }
        val readOnly = exportStore().snapshot().associateBy { it.reservationId }
        for (retained in retainedRoots) {
            val known = listOf(KnownSafRoot("native-candidate", treeUri))
            if (retained.reservationId in readOnly) validator.validateReadOnly(retained.treeUri, known)
            else validator.validate(retained.treeUri, known)
        }
    }
    @Synchronized override fun reserve(reservationId: String, treeUri: Uri, nativeRoots: NativeFolderRootSnapshot) {
        val store = ready()
        if (reservationId.startsWith("live-folder:")) {
            val export = checkNotNull(stagedExports[reservationId]) { "Original export review is no longer staged" }
            check(Uri.parse(export.tree) == treeUri && !nativeRoots.pickerAwaitingResult)
            val known = nativeRoots.roots.map { KnownSafRoot("native:${it.key}", it.treeUri) } +
                store.snapshot().map { KnownSafRoot("managed:${it.attachmentId}", Uri.parse(it.treeUri)) } +
                exportStore().snapshot().map { KnownSafRoot(it.reservationId, Uri.parse(it.tree)) }
            val observed = validator.validateReadOnly(treeUri, known)
            try { exportStore().reserve(export) } catch (failure: Throwable) { uncertainty = failure; throw failure }
            exportObservations[reservationId] = observed
            stagedExports.remove(reservationId)
            return
        }
        val row = checkNotNull(staged[reservationId]) { "The folder approval draft is no longer owned" }
        check(Uri.parse(row.treeUri) == treeUri && !nativeRoots.pickerAwaitingResult) {
            "Finish the native folder picker before approving an application folder"
        }
        val known = nativeRoots.roots.map { KnownSafRoot("native:${it.key}", it.treeUri) } +
            store.snapshot().map { KnownSafRoot("managed:${it.attachmentId}", Uri.parse(it.treeUri)) } +
            exportStore().snapshot().map { KnownSafRoot(it.reservationId, Uri.parse(it.tree)) }
        validator.validate(treeUri, known)
        try { store.reserve(row) } catch (failure: Throwable) {
            // The write could have committed before returning failure. Keep the candidate and
            // block both native admissions and grant release until explicit disk reconciliation.
            uncertainty = failure
            throw failure
        }
        staged.remove(reservationId)
    }
    @Synchronized override fun update(reservationId: String, nativeRoots: NativeFolderRootSnapshot) {
        ready()
        val (expected, next) = checkNotNull(exportUpdates[reservationId])
        check(!nativeRoots.pickerAwaitingResult && expected.reservationId == reservationId)
        // Stopping remains possible after a revoked READ grant; it starts no filesystem work.
        if (next.phase == SafExportPhase.Active) {
            val known = nativeRoots.roots.map { KnownSafRoot("native:${it.key}", it.treeUri) } +
                ready().snapshot().map { KnownSafRoot("managed:${it.attachmentId}", Uri.parse(it.treeUri)) } +
                exportStore().snapshot().filter { it.id != expected.id }.map { KnownSafRoot(it.reservationId, Uri.parse(it.tree)) }
            validator.validateReadOnly(Uri.parse(next.tree), known)
        }
        try { exportStore().update(expected, next) } catch (failure: Throwable) { uncertainty = failure; throw failure }
        exportUpdates.remove(reservationId)
    }
    @Synchronized override fun settle(reservationId: String, nativeRoots: NativeFolderRootSnapshot) {
        val store = ready()
        if (reservationId.startsWith("live-folder:")) {
            check(!nativeRoots.pickerAwaitingResult)
            val row = exportStore().snapshot().single { it.reservationId == reservationId }
            checkNotNull(exportSettlements[reservationId]).requireJoined(row)
            try { exportStore().removeStopped(row) } catch (failure: Throwable) { uncertainty = failure; throw failure }
            exportSettlements.remove(reservationId)
            exportObservations.remove(reservationId)
            // An independently retained same-package READ grant is never swept or revoked here.
            return
        }
        val row = checkNotNull(settled[reservationId]) { "Application folder cleanup has not joined" }
        check(!nativeRoots.pickerAwaitingResult) { "Finish the native folder picker before removing the reservation" }
        // This removes only configuration. Persisted SAF access is intentionally retained, never
        // swept/revoked: Android's grant is package-wide and may have been acquired independently.
        try { store.removeStopped(row) } catch (failure: Throwable) { uncertainty = failure; throw failure }
        settled.remove(reservationId)
    }
    @Synchronized private fun exportStore(): SafExportStore {
        check(uncertainty == null) { "Root transaction outcome is uncertain; all ownership is retained" }
        return (exports ?: run {
            check(android.os.Looper.myLooper() != android.os.Looper.getMainLooper())
            SafExportStore.open(context).also { exports = it }
        }).also { it.requireCurrentOwner() }
    }
    @Synchronized private fun ready(): ManagedAttachmentStore {
        check(uncertainty == null) { "Application folder storage needs recovery; all root ownership is retained" }
        val current = store ?: run {
            check(android.os.Looper.myLooper() != android.os.Looper.getMainLooper()) {
                "Application folder ownership must load off the UI thread"
            }
            // Root ownership is local and remains readable while signed out or without a Service.
            ManagedAttachmentStore.open(context).also { loaded ->
                loaded.snapshot()
                store = loaded
            }
        }
        return current.also { it.requireCurrentOwner() }
    }
}
