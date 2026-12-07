package com.smallthingz.centeral.managedsync

import android.content.Context
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.Identity
import com.smallthingz.centeral.ProcessAccountOperations
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch

internal data class ManagedRemovalRecoveryOwner(val accountId: String, val accountGeneration: Long)
internal data class ManagedRemovalRecoveryState(
    val owner: ManagedRemovalRecoveryOwner? = null,
    val scanning: Boolean = false,
    val rows: List<ManagedRemovalRecoveryRow> = emptyList(),
    val active: ManagedRemovalRecoveryRow? = null,
    val error: String? = null,
    val scanned: Boolean = false,
) {
    val allowsNewRemoval: Boolean get() = owner != null && scanned && !scanning && rows.isEmpty() && active == null && error == null
}

internal interface ManagedRemovalRecoveryGateway {
    suspend fun discover(owner: ManagedRemovalRecoveryOwner): List<ManagedRemovalRecoveryRow>
    fun recover(owner: ManagedRemovalRecoveryOwner, uiToken: Any, row: ManagedRemovalRecoveryRow): ManagedRemovalRecoverySubmission?
}

internal class ActualManagedRemovalRecoveryGateway(private val application: CenteralApplication) : ManagedRemovalRecoveryGateway {
    private val helper by lazy { ManagedAppRemoval.create(application) }
    private fun identity(expected: ManagedRemovalRecoveryOwner): Identity {
        val current = ProcessAccountOperations.get(application).snapshot()
        return checkNotNull(current.identity?.takeIf { it.authenticated && it.publicId == expected.accountId &&
            current.accountGeneration == expected.accountGeneration }) { "The account changed before saved removal recovery" }
    }
    override suspend fun discover(owner: ManagedRemovalRecoveryOwner): List<ManagedRemovalRecoveryRow> {
        identity(owner)
        val rows = ManagedRemovalJournal.discover(application, owner.accountId)
        identity(owner)
        return rows
    }
    override fun recover(owner: ManagedRemovalRecoveryOwner, uiToken: Any, row: ManagedRemovalRecoveryRow): ManagedRemovalRecoverySubmission? {
        val identity = identity(owner)
        return helper.recover(ProcessAccountOperations.get(application), identity, owner.accountGeneration, uiToken, row)
    }
}

/** Application lifetime state. UI disposal only unsubscribes; accepted AccountOwner work remains retained. */
internal class ManagedRemovalRecoveryModel(
    private val gateway: ManagedRemovalRecoveryGateway,
    private val scope: CoroutineScope = CoroutineScope(SupervisorJob() + Dispatchers.IO),
) {
    private val monitor = Any()
    private val mutable = MutableStateFlow(ManagedRemovalRecoveryState())
    val state: StateFlow<ManagedRemovalRecoveryState> get() = mutable
    private var scanToken: Any? = null
    private var accepted: Accepted? = null
    private class Accepted(val owner: ManagedRemovalRecoveryOwner, val row: ManagedRemovalRecoveryRow)

    fun canStartRemoval(accountId: String, generation: Long): Boolean = synchronized(monitor) {
        mutable.value.owner == ManagedRemovalRecoveryOwner(accountId, generation) && mutable.value.allowsNewRemoval
    }

    fun bind(identity: Identity?, accountGeneration: Long) {
        val owner = identity?.takeIf { it.authenticated }?.let { ManagedRemovalRecoveryOwner(it.publicId, accountGeneration) }
        val scan = synchronized(monitor) {
            if (mutable.value.owner == owner) return
            scanToken = null
            mutable.value = ManagedRemovalRecoveryState(owner = owner, active = accepted?.row)
            owner != null && accepted == null
        }
        if (scan) refresh()
    }

    fun refresh(): Boolean {
        val owner: ManagedRemovalRecoveryOwner
        val token = Any()
        synchronized(monitor) {
            owner = mutable.value.owner ?: return false
            if (accepted != null || mutable.value.scanning) return false
            scanToken = token
            mutable.value = mutable.value.copy(scanning = true, scanned = false, error = null)
        }
        scope.launch {
            val result = runCatching { gateway.discover(owner) }
            synchronized(monitor) {
                if (scanToken !== token || mutable.value.owner != owner) return@synchronized
                scanToken = null
                mutable.value = if (result.isSuccess) mutable.value.copy(scanning = false, scanned = true,
                    rows = result.getOrThrow().toList(), error = null)
                else mutable.value.copy(scanning = false, scanned = false,
                    error = result.exceptionOrNull()?.message ?: "Saved app removals could not be read. Their files were retained.")
            }
        }
        return true
    }

    fun recover(uiToken: Any, row: ManagedRemovalRecoveryRow): Boolean {
        val marker = synchronized(monitor) {
            val current = mutable.value
            val owner = current.owner ?: return false
            if (accepted != null || current.scanning || !current.scanned || current.error != null ||
                row.accountId != owner.accountId || current.rows.none { it === row }) return false
            Accepted(owner, row).also {
                accepted = it
                mutable.value = current.copy(active = row, error = null)
            }
        }
        val submission = try { gateway.recover(marker.owner, uiToken, marker.row) } catch (failure: Throwable) {
            rejected(marker, failure.message ?: "Saved removal recovery could not start")
            return false
        }
        if (submission == null) {
            rejected(marker, "Another operation is running. Retry saved removal cleanup when it finishes.")
            return false
        }
        submission.completion.whenComplete { _, failure ->
            val rescan = synchronized(monitor) {
                if (accepted !== marker) return@whenComplete
                accepted = null
                val current = mutable.value
                mutable.value = if (current.owner == marker.owner) current.copy(active = null,
                    rows = if (failure == null) current.rows.filterNot { it.id == marker.row.id } else current.rows,
                    error = failure?.message)
                else current.copy(active = null)
                mutable.value.owner != null && (failure == null || current.owner != marker.owner)
            }
            if (rescan) refresh()
        }
        return true
    }

    private fun rejected(marker: Accepted, error: String) {
        val rescan = synchronized(monitor) {
            if (accepted !== marker) return
            accepted = null
            val sameOwner = mutable.value.owner == marker.owner
            mutable.value = mutable.value.copy(active = null,
                error = if (sameOwner) error else mutable.value.error)
            !sameOwner && mutable.value.owner != null
        }
        if (rescan) refresh()
    }

    companion object {
        @Volatile private var instance: ManagedRemovalRecoveryModel? = null
        private var application: CenteralApplication? = null
        fun get(context: Context): ManagedRemovalRecoveryModel = synchronized(this) {
            val app = context.applicationContext as CenteralApplication
            check(application == null || application === app) { "The app removal recovery Application changed" }
            instance ?: ManagedRemovalRecoveryModel(ActualManagedRemovalRecoveryGateway(app)).also {
                application = app; instance = it
            }
        }
    }
}
