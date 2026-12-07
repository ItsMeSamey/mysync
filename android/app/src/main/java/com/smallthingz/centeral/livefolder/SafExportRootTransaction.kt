package com.smallthingz.centeral.livefolder

import android.content.Context
import android.net.Uri
import com.smallthingz.centeral.managedsync.ManagedRootBackend
import com.smallthingz.centeralsync.NativeSyncRootReservations

internal sealed interface SafExportRootCommand {
    data class Reserve(val requested: SafExportRecord) : SafExportRootCommand
    data class Update(val before: SafExportRecord, val after: SafExportRecord) : SafExportRootCommand
    data class Settle(val requested: SafExportRecord) : SafExportRootCommand
}
internal data class SafExportRootReconciliation(val command: SafExportRootCommand, val actual: SafExportRecord?)

/** Retains the exact local command across a coroutine's lost return. The caller serializes this
 * owner, applies its local state, then acknowledges; a healthy disk read is required to reconcile.
 * No unknown database commit is cleared and no Provider operation occurs under the root lock. */
internal class SafExportRootTransaction(context: Context, private val roots: ManagedRootBackend) {
    private val actual = NativeSyncRootReservations(context)
    @Volatile var pending: SafExportRootCommand? = null
        private set
    internal var beforeDispatchForTest: (suspend () -> Unit)? = null
    internal var afterDispatchForTest: (suspend () -> Unit)? = null
    suspend fun reserve(row: SafExportRecord) {
        check(pending == null);pending = SafExportRootCommand.Reserve(row)
        roots.stageExport(row);beforeDispatchForTest?.invoke()
        actual.reserve(row.reservationId, Uri.parse(row.tree));afterDispatchForTest?.invoke()
    }
    suspend fun update(before: SafExportRecord, after: SafExportRecord) {
        check(pending == null);pending = SafExportRootCommand.Update(before, after)
        roots.stageExportUpdate(before, after);beforeDispatchForTest?.invoke()
        actual.update(before.reservationId);afterDispatchForTest?.invoke()
    }
    suspend fun settle(row: SafExportRecord, proof: SafExportSettlement) {
        check(pending == null);pending = SafExportRootCommand.Settle(row)
        roots.stageExportSettlement(proof);beforeDispatchForTest?.invoke()
        actual.settle(row.reservationId);afterDispatchForTest?.invoke()
    }
    fun acknowledge(expected: SafExportRootCommand) { check(pending === expected);pending = null }
    fun reconciliation(): SafExportRootReconciliation? {
        val command = pending ?: return null
        val requested = when (command) {
            is SafExportRootCommand.Reserve -> command.requested
            is SafExportRootCommand.Update -> command.before
            is SafExportRootCommand.Settle -> command.requested
        }
        val observed = roots.exportSnapshot().singleOrNull { it.id == requested.id }
        when (command) {
            is SafExportRootCommand.Reserve -> check(observed == null || observed == command.requested)
            is SafExportRootCommand.Update -> check(observed == command.before || observed == command.after)
            is SafExportRootCommand.Settle -> check(observed == null || observed == command.requested)
        }
        return SafExportRootReconciliation(command, observed)
    }
}
