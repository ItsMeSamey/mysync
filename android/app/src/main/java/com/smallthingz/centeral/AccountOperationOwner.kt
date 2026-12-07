package com.smallthingz.centeral

import java.util.concurrent.CompletableFuture
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.asContextElement
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

internal enum class AccountOperation { Bootstrap, Create, Restore, Join, Logout }
internal enum class DashboardRequest { Mutation, Connect, DeviceInvite }

internal enum class IncomingRequestKind { Connection, DevicePairing }

internal data class IncomingRequestRows(
    val connections: Set<String> = emptySet(),
    val devices: Set<String> = emptySet(),
) {
    fun contains(kind: IncomingRequestKind, id: String): Boolean = id.isNotBlank() && when (kind) {
        IncomingRequestKind.Connection -> id in connections
        IncomingRequestKind.DevicePairing -> id in devices
    }
}

/** Rendered data and response admission always travel together. */
internal class DashboardSnapshot<out T> internal constructor(
    val value: T,
    internal val requests: IncomingRequestRows,
)

internal data class DashboardRequestState(
    val operation: DashboardRequest? = null,
    val error: String? = null,
    val connectionSent: Boolean = false,
    val inviteAvailable: Boolean = false,
    val inviteDiscarded: Boolean = false,
    val cleanupPending: Boolean = false,
    val cleanupRunning: Boolean = false,
    val canRetryCleanup: Boolean = false,
)

/** Retains any acquired cleanup owner even when prepare or release throws. */
internal interface DashboardPreparation {
    fun prepare()
    fun release()
    val canReconcile: Boolean get() = false
    fun reconcile(): PreparedDashboardOutcome = PreparedDashboardOutcome.Uncertain("The original removal receipt is unavailable")
}

/** Only read-only owner discovery may report this; an entered stop must retain cleanup ownership. */
internal class DashboardPreparationNotStarted(cause: Throwable) :
    IllegalStateException(cause.message ?: "The cleanup owner is unavailable", cause)

internal sealed interface PreparedDashboardOutcome {
    data class Completed(val error: String? = null) : PreparedDashboardOutcome
    data class Uncertain(val error: String) : PreparedDashboardOutcome
}

private val preparedDashboardCleanup = ThreadLocal<Any?>()
internal fun preparedDashboardCleanupContext() = preparedDashboardCleanup.asContextElement()

internal data class AccountOperationState<T>(
    val identity: T? = null,
    val error: String? = null,
    val operation: AccountOperation? = null,
    val revision: Long = 0,
    val accountGeneration: Long = 0,
    val dashboard: DashboardRequestState = DashboardRequestState(),
    // Saved UI state follows identity transitions, not failed account attempts.
    val sessionGeneration: Long = 0,
    val bootstrapError: String? = null,
)

internal data class ConnectDialogControls(
    val sending: Boolean,
    val draftEnabled: Boolean,
    val submitEnabled: Boolean,
)

// Bootstrap may block a new request without owning the user's local draft.
internal fun <T> AccountOperationState<T>.connectDialogControls(
    expectedIdentity: T,
    expectedAccountGeneration: Long,
): ConnectDialogControls {
    val currentAccount = identity == expectedIdentity && accountGeneration == expectedAccountGeneration
    val sending = currentAccount && dashboard.operation == DashboardRequest.Connect
    // Keep a completed request owned until the explicit new-dialog feedback reset.
    val requestOwned = sending || (currentAccount && dashboard.connectionSent)
    return ConnectDialogControls(
        sending = sending,
        draftEnabled = currentAccount && !requestOwned,
        submitEnabled = currentAccount && !requestOwned && operation == null && dashboard.operation == null,
    )
}

internal data class OnboardingDialogControls(
    val draftEnabled: Boolean,
    val submitEnabled: Boolean,
)

/** One rendered onboarding scope; queued callbacks must recheck the process owner. */
internal class OnboardingCallbacks<T>(
    private val owner: AccountOperationOwner<T>,
    private val expectedIdentity: T?,
    private val expectedAccountGeneration: Long,
) : AutoCloseable {
    private var closed = false

    fun controls(): OnboardingDialogControls {
        val current = owner.snapshot()
        val currentAccount = !closed && current.identity == expectedIdentity &&
            current.accountGeneration == expectedAccountGeneration
        // A lifecycle check does not own the draft or a returning scanner result.
        val draftEnabled = currentAccount && current.dashboard.operation == null &&
            (current.operation == null || current.operation == AccountOperation.Bootstrap)
        return OnboardingDialogControls(
            draftEnabled = draftEnabled,
            submitEnabled = draftEnabled && current.operation == null,
        )
    }

    fun acceptsResult(launchGeneration: Long?): Boolean =
        launchGeneration != null && launchGeneration == expectedAccountGeneration && controls().draftEnabled

    override fun close() {
        closed = true
    }
}

// Group permissions follow the backend's unique case-equivalent membership lookup.
internal fun groupDeleteAllowed(
    localPublicKey: String,
    members: List<Pair<String, String>>,
): Boolean {
    if (localPublicKey.isBlank()) return false
    return members.singleOrNull { (publicKey, _) ->
        publicKey.equals(localPublicKey, ignoreCase = true)
    }?.second == "admin"
}

internal data class GroupDeleteTarget(
    val id: String,
    val name: String,
    val members: List<Pair<String, String>>,
)

internal data class GroupDeleteConfirmationState(
    val groupId: String,
    val groupName: String,
    val submitting: Boolean = false,
    val error: String? = null,
)

/** UI-owned confirmation; accepted work remains owned by AccountOperationOwner. */
internal class GroupDeleteConfirmationController(
    private val accountId: String,
    private val accountGeneration: Long,
    private val uiOwner: Any,
) {
    private var closed = false
    private var pending: GroupDeleteConfirmationState? = null

    fun snapshot(): GroupDeleteConfirmationState? = pending

    fun open(groupId: String, groupName: String): Boolean {
        if (closed || groupId.isBlank() || pending != null) return false
        pending = GroupDeleteConfirmationState(groupId, groupName)
        return true
    }

    fun dismiss(expected: GroupDeleteConfirmationState): Boolean {
        if (pending !== expected || expected.submitting) return false
        pending = null
        return true
    }

    fun invalidate() {
        closed = true
        pending = null
    }

    private fun owns(currentAccountId: String?, currentGeneration: Long, currentUiOwner: Any): Boolean =
        !closed && currentAccountId == accountId && currentGeneration == accountGeneration && currentUiOwner === uiOwner

    fun validationError(
        expected: GroupDeleteConfirmationState,
        currentGroup: GroupDeleteTarget?,
        localPublicKey: String,
    ): String? = when {
        closed || pending !== expected -> "This confirmation is no longer current."
        currentGroup == null || currentGroup.id != expected.groupId -> "This group is no longer available. Close this dialog and refresh."
        !groupDeleteAllowed(localPublicKey, currentGroup.members) -> "Group admin access could not be verified. Refresh and check your membership."
        else -> null
    }

    fun confirm(
        expected: GroupDeleteConfirmationState,
        currentAccountId: String?,
        currentGeneration: Long,
        currentUiOwner: Any,
        currentGroup: GroupDeleteTarget?,
        localPublicKey: String,
        operationsIdle: Boolean,
        submit: (String) -> Boolean,
    ): Boolean {
        if (!owns(currentAccountId, currentGeneration, currentUiOwner)) {
            invalidate()
            return false
        }
        if (pending !== expected || expected.submitting || !operationsIdle) return false
        validationError(expected, currentGroup, localPublicKey)?.let {
            pending = expected.copy(error = it)
            return false
        }
        val accepted = submit(expected.groupId)
        pending = if (accepted) expected.copy(submitting = true, error = null)
        else expected.copy(error = "Another operation started. Wait for it to finish, then retry.")
        return accepted
    }

    fun observe(
        currentAccountId: String?,
        currentGeneration: Long,
        currentUiOwner: Any,
        dashboardRunning: Boolean,
        error: String?,
    ) {
        if (!owns(currentAccountId, currentGeneration, currentUiOwner)) {
            invalidate()
            return
        }
        val current = pending ?: return
        if (current.submitting && !dashboardRunning) {
            pending = if (error == null) null else current.copy(submitting = false, error = error)
        }
    }
}

internal data class ConnectionRemoveTarget(
    val publicKey: String,
    val displayName: String,
    val outgoingRequestId: String? = null,
)

internal data class ConnectionRemoveConfirmationState(
    val target: ConnectionRemoveTarget,
    val submitting: Boolean = false,
    val error: String? = null,
)

/** Consent belongs to this account and UI; accepted work belongs to AccountOperationOwner. */
internal class ConnectionRemoveConfirmationController(
    private val accountId: String,
    private val accountGeneration: Long,
    private val uiOwner: Any,
) {
    private var closed = false
    private var pending: ConnectionRemoveConfirmationState? = null

    fun snapshot(): ConnectionRemoveConfirmationState? = pending

    fun open(target: ConnectionRemoveTarget): Boolean {
        if (closed || target.publicKey.isBlank() || target.outgoingRequestId?.isBlank() == true || pending != null) return false
        pending = ConnectionRemoveConfirmationState(target)
        return true
    }

    fun dismiss(expected: ConnectionRemoveConfirmationState): Boolean {
        if (pending !== expected || expected.submitting) return false
        pending = null
        return true
    }

    fun invalidate() {
        closed = true
        pending = null
    }

    private fun owns(currentAccountId: String?, currentGeneration: Long, currentUiOwner: Any): Boolean =
        !closed && currentAccountId == accountId && currentGeneration == accountGeneration && currentUiOwner === uiOwner

    fun validationError(
        expected: ConnectionRemoveConfirmationState,
        currentTarget: ConnectionRemoveTarget?,
    ): String? = when {
        closed || pending !== expected -> "This confirmation is no longer current."
        currentTarget?.publicKey != expected.target.publicKey ||
            currentTarget.outgoingRequestId != expected.target.outgoingRequestId ->
            if (expected.target.outgoingRequestId != null)
                "This request is no longer pending. Close this dialog and refresh."
            else "This connection is no longer available. Close this dialog and refresh."
        else -> null
    }

    fun confirm(
        expected: ConnectionRemoveConfirmationState,
        currentAccountId: String?,
        currentGeneration: Long,
        currentUiOwner: Any,
        currentTarget: ConnectionRemoveTarget?,
        operationsIdle: Boolean,
        submit: (String) -> Boolean,
    ): Boolean {
        if (!owns(currentAccountId, currentGeneration, currentUiOwner)) {
            invalidate()
            return false
        }
        if (pending !== expected || expected.submitting || !operationsIdle) return false
        validationError(expected, currentTarget)?.let {
            pending = expected.copy(error = it)
            return false
        }
        val accepted = submit(expected.target.publicKey)
        pending = if (accepted) expected.copy(submitting = true, error = null)
        else expected.copy(error = "Another operation started. Wait for it to finish, then retry.")
        return accepted
    }

    fun observe(
        currentAccountId: String?,
        currentGeneration: Long,
        currentUiOwner: Any,
        dashboardRunning: Boolean,
        error: String?,
    ) {
        if (!owns(currentAccountId, currentGeneration, currentUiOwner)) {
            invalidate()
            return
        }
        val current = pending ?: return
        if (current.submitting && !dashboardRunning) {
            pending = if (error == null) null else current.copy(submitting = false, error = error)
        }
    }
}

internal data class DeviceRevokeTarget(
    val id: String,
    val name: String,
    val revoked: Boolean,
    val current: Boolean,
)

internal data class DeviceRevokeConfirmationState(
    val target: DeviceRevokeTarget,
    val submitting: Boolean = false,
    val error: String? = null,
)

/** Consent belongs to this account and UI; accepted work belongs to AccountOperationOwner. */
internal class DeviceRevokeConfirmationController(
    private val accountId: String,
    private val accountGeneration: Long,
    private val uiOwner: Any,
) {
    private var closed = false
    private var pending: DeviceRevokeConfirmationState? = null

    fun snapshot(): DeviceRevokeConfirmationState? = pending

    fun open(target: DeviceRevokeTarget): Boolean {
        if (closed || target.id.isBlank() || target.revoked || target.current || pending != null) return false
        pending = DeviceRevokeConfirmationState(target)
        return true
    }

    fun dismiss(expected: DeviceRevokeConfirmationState): Boolean {
        if (pending !== expected || expected.submitting) return false
        pending = null
        return true
    }

    fun invalidate() {
        closed = true
        pending = null
    }

    private fun owns(currentAccountId: String?, currentGeneration: Long, currentUiOwner: Any): Boolean =
        !closed && currentAccountId == accountId && currentGeneration == accountGeneration && currentUiOwner === uiOwner

    fun validationError(
        expected: DeviceRevokeConfirmationState,
        currentTarget: DeviceRevokeTarget?,
    ): String? = when {
        closed || pending !== expected -> "This confirmation is no longer current."
        currentTarget == null || currentTarget.id != expected.target.id -> "This device is no longer available. Close this dialog and refresh."
        currentTarget.revoked -> "This device has already been removed. Close this dialog and refresh."
        currentTarget.current -> "This device cannot be removed from here."
        else -> null
    }

    fun confirm(
        expected: DeviceRevokeConfirmationState,
        currentAccountId: String?,
        currentGeneration: Long,
        currentUiOwner: Any,
        currentTarget: DeviceRevokeTarget?,
        operationsIdle: Boolean,
        submit: (String) -> Boolean,
    ): Boolean {
        if (!owns(currentAccountId, currentGeneration, currentUiOwner)) {
            invalidate()
            return false
        }
        if (pending !== expected || expected.submitting || !operationsIdle) return false
        validationError(expected, currentTarget)?.let {
            pending = expected.copy(error = it)
            return false
        }
        val accepted = submit(expected.target.id)
        pending = if (accepted) expected.copy(submitting = true, error = null)
        else expected.copy(error = "Another operation started. Wait for it to finish, then retry.")
        return accepted
    }

    fun observe(
        currentAccountId: String?,
        currentGeneration: Long,
        currentUiOwner: Any,
        dashboardRunning: Boolean,
        error: String?,
    ) {
        if (!owns(currentAccountId, currentGeneration, currentUiOwner)) {
            invalidate()
            return
        }
        val current = pending ?: return
        if (current.submitting && !dashboardRunning) {
            pending = if (error == null) null else current.copy(submitting = false, error = error)
        }
    }
}

internal data class AppRemoveTarget(val id: String, val displayName: String)

internal data class AppRemoveConfirmationState(
    val target: AppRemoveTarget,
    val submitting: Boolean = false,
    val error: String? = null,
)

/** Consent belongs to this account and UI; accepted work belongs to AccountOperationOwner. */
internal class AppRemoveConfirmationController(
    private val accountId: String,
    private val accountGeneration: Long,
    private val uiOwner: Any,
) {
    private var closed = false
    private var pending: AppRemoveConfirmationState? = null

    fun snapshot(): AppRemoveConfirmationState? = pending

    fun open(target: AppRemoveTarget): Boolean {
        if (closed || target.id.isBlank() || pending != null) return false
        pending = AppRemoveConfirmationState(target)
        return true
    }

    fun dismiss(expected: AppRemoveConfirmationState): Boolean {
        if (pending !== expected || expected.submitting) return false
        pending = null
        return true
    }

    /** Hides only this dialog; the process owner retains accepted removal and cleanup. */
    fun dismissOwnedFeedback(expected: AppRemoveConfirmationState): Boolean {
        if (closed || pending !== expected) return false
        pending = null
        return true
    }

    fun invalidate() {
        closed = true
        pending = null
    }

    private fun owns(currentAccountId: String?, currentGeneration: Long, currentUiOwner: Any): Boolean =
        !closed && currentAccountId == accountId && currentGeneration == accountGeneration && currentUiOwner === uiOwner

    fun validationError(
        expected: AppRemoveConfirmationState,
        currentTarget: AppRemoveTarget?,
    ): String? = when {
        closed || pending !== expected -> "This confirmation is no longer current."
        currentTarget?.id != expected.target.id -> "This app is no longer registered. Close this dialog and refresh."
        else -> null
    }

    fun confirm(
        expected: AppRemoveConfirmationState,
        currentAccountId: String?,
        currentGeneration: Long,
        currentUiOwner: Any,
        currentTarget: AppRemoveTarget?,
        operationsIdle: Boolean,
        submit: (String) -> Boolean,
    ): Boolean {
        if (!owns(currentAccountId, currentGeneration, currentUiOwner)) {
            invalidate()
            return false
        }
        if (pending !== expected || expected.submitting || !operationsIdle) return false
        validationError(expected, currentTarget)?.let {
            pending = expected.copy(error = it)
            return false
        }
        val accepted = submit(expected.target.id)
        pending = if (accepted) expected.copy(submitting = true, error = null)
        else expected.copy(error = "Another operation started. Wait for it to finish, then retry.")
        return accepted
    }

    fun observe(
        currentAccountId: String?,
        currentGeneration: Long,
        currentUiOwner: Any,
        dashboardRunning: Boolean,
        error: String?,
    ) {
        if (!owns(currentAccountId, currentGeneration, currentUiOwner)) {
            invalidate()
            return
        }
        val current = pending ?: return
        if (current.submitting && !dashboardRunning) {
            pending = if (error == null) null else current.copy(submitting = false, error = error)
        }
    }
}

/** Process-owned account and Dashboard work survives the Activity that accepted it. */
internal class AccountOperationOwner<T>(
    private val bootstrap: () -> T,
    private val signedOut: T,
    private val dispatch: (() -> Unit) -> Unit,
) : AutoCloseable {
    private val lock = Any()
    // Waiting readers cancel before JNI entry; an entered blocking read retains admission until it returns.
    private val readAdmission = Mutex()
    @Volatile private var workerThread: Thread? = null
    private val worker = Executors.newSingleThreadExecutor { job ->
        Executors.defaultThreadFactory().newThread(job).also { workerThread = it }
    }
    private val listeners = mutableMapOf<Long, (AccountOperationState<T>) -> Unit>()
    private var nextListener = 0L
    private var closed = false
    private var state = AccountOperationState<T>()
    private var accountError: String? = null
    private var bootstrapError: String? = null
    private val dashboardViews = mutableMapOf<Any, Long>()
    private var inviteOwner: Pair<Any, Long>? = null
    private var inviteIdentity: T? = null
    private var inviteAccountGeneration = 0L
    // Pairing capability never enters saved state or an observer's queued snapshot.
    private var invitePayload: String? = null
    private val dashboardSnapshots = mutableMapOf<Any, DashboardSnapshot<*>>()
    private val preparationWorker = Executors.newSingleThreadExecutor()
    private var prepared: Prepared? = null
    private inner class Prepared(
        val identity: T,
        val generation: Long,
        val preparation: DashboardPreparation,
        var action: (() -> PreparedDashboardOutcome)?,
    ) {
        var ready = false
        var running = false
        var actionRunning = false
        var terminalError: String? = null
        var actionDiscarded = false
        var actionUncertain = false
    }

    fun snapshot(): AccountOperationState<T> = synchronized(lock) { state }

    /**
     * Runs an internal feature request in account-operation order. Call only from a worker thread.
     * The caller retains the result of admitted work even when its waiting thread is interrupted.
     */
    fun <R> executeBuiltin(
        eligible: (AccountOperationState<T>) -> Boolean,
        preparedCleanup: Boolean = false,
        action: () -> R,
    ): R {
        check(Thread.currentThread() !== workerThread && !Thread.holdsLock(lock)) {
            "Built-in requests cannot block the account worker or an account callback"
        }
        val completed = CompletableFuture<R>()
        val cleanupOwner = preparedDashboardCleanup.get()
        synchronized(lock) {
            check(!closed) { "Account owner is closed" }
            worker.execute {
                val result = runCatching {
                    synchronized(lock) {
                        val cleanup = prepared?.let {
                            preparedCleanup && it === cleanupOwner && it.running && !it.actionRunning &&
                                state.identity == it.identity && state.accountGeneration == it.generation
                        } == true
                        check(!closed && state.operation == null && (state.dashboard.operation == null || cleanup) &&
                            eligible(state)) {
                            "The Centeral account changed or is busy. Refresh and try again."
                        }
                    }
                    // A later account action queues behind this entered request, never alongside it.
                    action()
                }
                result.fold(completed::complete, completed::completeExceptionally)
            }
        }
        var interrupted = false
        try {
            while (true) {
                try {
                    return completed.get()
                } catch (_: InterruptedException) {
                    // Losing a successful result can orphan a newly opened forward.
                    interrupted = true
                } catch (failure: ExecutionException) {
                    throw failure.cause ?: failure
                }
            }
        } finally {
            if (interrupted) Thread.currentThread().interrupt()
        }
    }

    fun subscribe(listener: (AccountOperationState<T>) -> Unit): AutoCloseable = observe(listener).also {
        // Reconciliation cannot overlap an accepted account or Dashboard request.
        reconcile()
    }

    fun observe(listener: (AccountOperationState<T>) -> Unit): AutoCloseable {
        val id = synchronized(lock) {
            check(!closed) { "Account owner is closed" }
            (++nextListener).also { listeners[it] = listener; deliver(it, state) }
        }
        return AutoCloseable { synchronized(lock) { listeners.remove(id) } }
    }

    fun submit(operation: AccountOperation, action: () -> T): Boolean = synchronized(lock) {
        if (closed || state.operation != null || state.dashboard.operation != null) return@synchronized false
        val accountChange = operation != AccountOperation.Bootstrap
        if (accountChange) {
            accountError = null
            bootstrapError = null
            clearInvite()
            dashboardViews.clear()
            dashboardSnapshots.clear()
        }
        state = state.copy(
            error = currentError(),
            bootstrapError = bootstrapError,
            operation = operation,
            revision = state.revision + 1,
            accountGeneration = state.accountGeneration + if (accountChange) 1 else 0,
            dashboard = if (accountChange) DashboardRequestState() else state.dashboard,
        )
        publish()
        worker.execute {
            val result = runCatching(action)
            synchronized(lock) {
                val failure = if (result.isFailure) {
                    result.exceptionOrNull()?.message ?: "Account operation failed"
                } else null
                if (operation == AccountOperation.Bootstrap) {
                    bootstrapError = failure
                } else {
                    accountError = failure
                }
                val identity = result.getOrNull() ?: state.identity ?: signedOut
                val changedIdentity = identity != state.identity
                if (changedIdentity) {
                    clearInvite()
                    dashboardViews.clear()
                    dashboardSnapshots.clear()
                }
                state = state.copy(
                    identity = identity,
                    error = currentError(),
                    bootstrapError = bootstrapError,
                    operation = null,
                    revision = state.revision + 1,
                    accountGeneration = state.accountGeneration + if (changedIdentity) 1 else 0,
                    sessionGeneration = state.sessionGeneration + if (changedIdentity) 1 else 0,
                    dashboard = if (changedIdentity) DashboardRequestState() else state.dashboard,
                )
                if (!closed) publish()
            }
        }
        true
    }

    fun attachDashboardUi(token: Any, expectedIdentity: T, accountGeneration: Long) = synchronized(lock) {
        if (!closed && state.identity == expectedIdentity && state.accountGeneration == accountGeneration) {
            dashboardViews.putIfAbsent(token, 0L)
        }
        Unit
    }

    fun detachDashboardUi(token: Any) = synchronized(lock) {
        dashboardViews.remove(token)
        dashboardSnapshots.remove(token)
        if (inviteOwner?.first === token) {
            clearInvite()
            updateDashboard(state.dashboard.copy(inviteAvailable = false))
        }
    }

    fun discardDashboardInvite(token: Any) = synchronized(lock) {
        dashboardViews[token]?.let { dashboardViews[token] = it + 1 }
        if (inviteOwner?.first === token) clearInvite()
        // Invalidates queued availability snapshots as well as an in-flight capability.
        updateDashboard(state.dashboard.copy(inviteAvailable = invitePayload != null))
    }

    fun dashboardInvite(token: Any): String? = synchronized(lock) {
        val owner = inviteOwner ?: return@synchronized null
        if (closed || owner.first !== token || dashboardViews[token] != owner.second ||
            state.identity != inviteIdentity || state.accountGeneration != inviteAccountGeneration ||
            state.dashboard.operation != null || !state.dashboard.inviteAvailable) null else invitePayload
    }

    fun submitDashboard(expectedIdentity: T, token: Any, operation: DashboardRequest, action: () -> String?): Boolean = synchronized(lock) {
        val capabilityGeneration = dashboardViews[token] ?: return@synchronized false
        if (closed || state.identity != expectedIdentity || state.operation != null || state.dashboard.operation != null) return@synchronized false
        // A completed invite owns Add-device until Done, Back, or its UI detaches.
        if (operation == DashboardRequest.DeviceInvite && invitePayload != null) return@synchronized false
        val accountGeneration = state.accountGeneration
        clearInvite()
        // Mutations may consume request rows even when their reply fails.
        dashboardSnapshots.clear()
        updateDashboard(state.dashboard.copy(operation = operation, error = null, connectionSent = false, inviteAvailable = false, inviteDiscarded = false))
        worker.execute {
            val result = runCatching {
                action().also { if (operation == DashboardRequest.DeviceInvite) check(!it.isNullOrBlank()) { "Centeral returned an empty device invitation" } }
            }
            synchronized(lock) completion@{
                if (closed || state.identity != expectedIdentity || state.accountGeneration != accountGeneration) return@completion
                val error = result.exceptionOrNull()?.message ?: if (result.isFailure) {
                    if (operation == DashboardRequest.DeviceInvite) "Could not create invite" else "Request failed"
                } else null
                var next = state.dashboard.copy(operation = null, error = error)
                if (result.isSuccess && operation == DashboardRequest.Connect) next = next.copy(connectionSent = true)
                if (result.isSuccess && operation == DashboardRequest.DeviceInvite) {
                    if (dashboardViews[token] == capabilityGeneration) {
                        inviteOwner = token to capabilityGeneration
                        inviteIdentity = expectedIdentity
                        inviteAccountGeneration = accountGeneration
                        invitePayload = result.getOrThrow()
                        next = next.copy(inviteAvailable = true)
                    } else next = next.copy(inviteDiscarded = true)
                }
                updateDashboard(next)
            }
        }
        true
    }

    /** Publishes a safe pre-admission rejection without disturbing accepted work. */
    fun rejectDashboardPreparation(expectedIdentity: T, expectedAccountGeneration: Long, token: Any, error: String): Boolean = synchronized(lock) {
        if (!closed && token in dashboardViews && state.identity == expectedIdentity &&
            state.accountGeneration == expectedAccountGeneration && state.operation == null && state.dashboard.operation == null) {
            updateDashboard(state.dashboard.copy(error = error))
        }
        false
    }

    /** Reserves user admission now; preparation/release must not block the account worker. */
    fun submitDashboardPrepared(
        expectedIdentity: T,
        expectedAccountGeneration: Long,
        token: Any,
        preparation: DashboardPreparation,
        action: () -> PreparedDashboardOutcome,
    ): Boolean = synchronized(lock) {
        if (closed || token !in dashboardViews || state.identity != expectedIdentity ||
            state.accountGeneration != expectedAccountGeneration || state.operation != null ||
            state.dashboard.operation != null || prepared != null) return@synchronized false
        clearInvite()
        dashboardSnapshots.clear()
        val admitted = Prepared(expectedIdentity, expectedAccountGeneration, preparation, action)
        prepared = admitted
        runPreparation(admitted)
        true
    }

    /** Retries only retained cleanup; an action discarded or entered once is never replayed. */
    fun retryDashboardCleanup(expectedIdentity: T, expectedAccountGeneration: Long): Boolean = synchronized(lock) {
        val admitted = prepared ?: return@synchronized false
        if (closed || admitted.running || admitted.actionRunning || admitted.action != null ||
            admitted.identity != expectedIdentity || admitted.generation != expectedAccountGeneration ||
            state.identity != expectedIdentity || state.accountGeneration != expectedAccountGeneration) return@synchronized false
        if (admitted.actionUncertain) {
            if (!admitted.preparation.canReconcile) return@synchronized false
            runPreparedAction(admitted) { admitted.preparation.reconcile() }
        } else runPreparation(admitted)
        true
    }

    private fun runPreparation(admitted: Prepared) {
        check(prepared === admitted && !admitted.running && !admitted.actionRunning)
        admitted.running = true
        updatePrepared(admitted, null)
        try {
            preparationWorker.execute {
                val result = runCatching {
                    preparedDashboardCleanup.set(admitted)
                    try {
                        if (!admitted.ready) admitted.preparation.prepare()
                        else admitted.preparation.release()
                    } finally { preparedDashboardCleanup.remove() }
                }
                synchronized(lock) {
                    if (prepared !== admitted) return@synchronized
                    admitted.running = false
                    if (!admitted.ready && result.exceptionOrNull() is DashboardPreparationNotStarted) {
                        admitted.action = null
                        prepared = null
                        updateDashboard(DashboardRequestState(error =
                            "${result.exceptionOrNull()?.message}\nApp removal was not sent."))
                    } else if (result.isFailure) {
                        admitted.actionDiscarded = admitted.actionDiscarded || admitted.action != null
                        admitted.action = null
                        updatePrepared(admitted, result.exceptionOrNull()?.message ?: "Managed cleanup failed")
                    } else if (!admitted.ready) {
                        admitted.ready = true
                        val once = admitted.action
                        admitted.action = null
                        if (once == null || closed || state.identity != admitted.identity || state.accountGeneration != admitted.generation) {
                            admitted.actionDiscarded = true
                            runPreparation(admitted)
                        } else {
                            runPreparedAction(admitted, once)
                        }
                    } else {
                        prepared = null
                        val error = listOfNotNull(admitted.terminalError,
                            if (admitted.actionDiscarded) "Cleanup finished. App removal was not sent. Choose Remove again to continue." else null)
                            .takeIf { it.isNotEmpty() }?.joinToString("\n")
                        updateDashboard(DashboardRequestState(error = error))
                    }
                }
            }
        } catch (failure: Throwable) {
            admitted.running = false
            admitted.actionDiscarded = admitted.actionDiscarded || admitted.action != null
            admitted.action = null
            updatePrepared(admitted, failure.message ?: "Managed cleanup could not start")
        }
    }

    private fun runPreparedAction(admitted: Prepared, action: () -> PreparedDashboardOutcome) {
        admitted.actionRunning = true
        updatePrepared(admitted, null)
        try {
            worker.execute {
                val result = runCatching {
                    synchronized(lock) {
                        check(!closed && prepared === admitted && state.identity == admitted.identity &&
                            state.accountGeneration == admitted.generation && state.operation == null)
                    }
                    action()
                }
                synchronized(lock) {
                    admitted.actionRunning = false
                    when (val outcome = result.getOrElse {
                        PreparedDashboardOutcome.Uncertain(it.message ?: "App removal reply was lost")
                    }) {
                        is PreparedDashboardOutcome.Completed -> {
                            admitted.actionUncertain = false
                            admitted.terminalError = outcome.error
                            runPreparation(admitted)
                        }
                        is PreparedDashboardOutcome.Uncertain -> {
                            admitted.actionUncertain = true
                            admitted.terminalError = outcome.error +
                                "\nApp removal outcome is unresolved. Its cleanup owner is retained; removal will not be sent again."
                            updatePrepared(admitted, null)
                        }
                    }
                }
            }
        } catch (failure: Throwable) {
            admitted.actionRunning = false
            admitted.actionUncertain = true
            admitted.terminalError = failure.message ?: "App removal dispatch is unresolved"
            updatePrepared(admitted, null)
        }
    }

    private fun updatePrepared(admitted: Prepared, failure: String?) {
        updateDashboard(DashboardRequestState(
            operation = DashboardRequest.Mutation,
            error = listOfNotNull(admitted.terminalError, failure).distinct().takeIf { it.isNotEmpty() }?.joinToString("\n"),
            cleanupPending = true,
            cleanupRunning = admitted.running || admitted.actionRunning,
            canRetryCleanup = !admitted.running && !admitted.actionRunning && admitted.action == null &&
                (!admitted.actionUncertain || admitted.preparation.canReconcile),
        ))
    }

    fun requestResponsesReady(
        expectedIdentity: T,
        token: Any,
        displayed: DashboardSnapshot<*>?,
    ): Boolean = synchronized(lock) {
        !closed && state.identity == expectedIdentity && token in dashboardViews &&
            state.operation == null && state.dashboard.operation == null &&
            displayed != null && dashboardSnapshots[token] === displayed
    }

    fun submitRequestResponse(
        expectedIdentity: T,
        token: Any,
        displayed: DashboardSnapshot<*>?,
        kind: IncomingRequestKind,
        requestId: String,
        action: () -> String?,
    ): Boolean = synchronized(lock) {
        if (!requestResponsesReady(expectedIdentity, token, displayed) ||
            displayed?.requests?.contains(kind, requestId) != true) return@synchronized false
        submitDashboard(expectedIdentity, token, DashboardRequest.Mutation, action)
    }

    /** Only a successful current read can release response admission after a mutation. */
    suspend fun <R> readDashboardSnapshot(
        expectedIdentity: T,
        token: Any,
        requestRows: (R) -> IncomingRequestRows,
        action: () -> R,
    ): Result<DashboardSnapshot<R>>? = readCurrent(
        expectedIdentity,
        requireDashboardIdle = true,
        eligible = { token in dashboardViews },
        accepted = { result ->
            val current = result.getOrNull()
            if (current == null) dashboardSnapshots.remove(token) else dashboardSnapshots[token] = current
        },
    ) {
        val value = action()
        val rows = requestRows(value)
        DashboardSnapshot(value, IncomingRequestRows(rows.connections.toSet(), rows.devices.toSet()))
    }

    /** Admit the field edit and retire only the failure that its rendered draft owns. */
    fun acceptConnectDraftEdit(
        expectedIdentity: T,
        token: Any,
        expectedAccountGeneration: Long,
        expectedFeedback: DashboardRequestState,
        previousDraft: String,
        proposedDraft: String,
    ): Boolean = synchronized(lock) {
        if (closed || token !in dashboardViews ||
            !state.connectDialogControls(expectedIdentity, expectedAccountGeneration).draftEnabled) {
            return@synchronized false
        }
        val changed = !previousDraft.trim().equals(proposedDraft.trim(), ignoreCase = true)
        if (changed && state.dashboard.error != null) {
            // Account generations do not change for successive Connect requests.
            // A queued edit must not clear a newer request's failure, even with identical text.
            if (state.dashboard !== expectedFeedback) return@synchronized false
            updateDashboard(state.dashboard.copy(error = null))
        }
        // Further queued edits remain valid after the owned error has been cleared.
        true
    }

    fun clearDashboardError() = synchronized(lock) {
        updateDashboard(state.dashboard.copy(error = null))
    }

    fun clearDashboardFeedback() = synchronized(lock) {
        updateDashboard(state.dashboard.copy(error = null, connectionSent = false, inviteDiscarded = false))
    }

    private fun clearInvite() {
        invitePayload = null
        inviteOwner = null
        inviteIdentity = null
    }

    private fun updateDashboard(value: DashboardRequestState) {
        state = state.copy(dashboard = value, revision = state.revision + 1)
        if (!closed) publish()
    }

    /** Read transient account data off the caller thread without outliving its account revision. */
    suspend fun <R> readIfCurrent(expectedIdentity: T, requireDashboardIdle: Boolean = false, action: () -> R): Result<R>? =
        readCurrent(expectedIdentity, requireDashboardIdle, eligible = { true }, accepted = {}, action = action)

    /** Only the immutable account state seen at Reveal may read. transferReady must be safe on the IO worker. */
    suspend fun readExportIfCurrent(
        expectedIdentity: T,
        token: Any,
        captured: AccountOperationState<T>,
        transferReady: () -> Boolean,
        action: () -> String,
    ): Result<String>? = readCurrent(expectedIdentity, requireDashboardIdle = false, eligible = {
        state === captured && token in dashboardViews && !state.dashboard.cleanupPending && transferReady()
    }, accepted = {}, action = action)

    private suspend fun <R> readCurrent(
        expectedIdentity: T,
        requireDashboardIdle: Boolean,
        eligible: () -> Boolean,
        accepted: (Result<R>) -> Unit,
        action: () -> R,
    ): Result<R>? {
        val revision = synchronized(lock) {
            if (closed || state.operation != null || state.identity != expectedIdentity ||
                !eligible() || (requireDashboardIdle && state.dashboard.operation != null)) return null
            state.revision
        }
        return readAdmission.withLock {
            val result: Result<R>? = try {
                withContext(Dispatchers.IO) {
                    // A queued read keeps its original revision and must still be eligible.
                    val mayRead = synchronized(lock) {
                        !closed && state.operation == null && state.identity == expectedIdentity &&
                            state.revision == revision && eligible() &&
                            (!requireDashboardIdle || state.dashboard.operation == null)
                    }
                    if (mayRead) Result.success(action()) else null
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                Result.failure(failure)
            }
            currentCoroutineContext().ensureActive()
            synchronized(lock) {
                result?.takeIf {
                    !closed && state.operation == null && state.identity == expectedIdentity &&
                        state.revision == revision && eligible() &&
                        (!requireDashboardIdle || state.dashboard.operation == null)
                }?.also(accepted)
            }
        }
    }

    fun reconcile(): Boolean = submit(AccountOperation.Bootstrap, bootstrap)

    fun clearError() = synchronized(lock) {
        accountError = null
        bootstrapError = null
        state = state.copy(error = null, bootstrapError = null, revision = state.revision + 1)
        if (!closed) publish()
    }

    // A successful lifecycle retry resolves only the startup failure it owns.
    private fun currentError(): String? = listOfNotNull(accountError, bootstrapError)
        .distinct().takeIf { it.isNotEmpty() }?.joinToString("\n")

    private fun publish() {
        listeners.keys.toList().forEach { deliver(it, state) }
    }

    private fun deliver(id: Long, snapshot: AccountOperationState<T>) {
        dispatch {
            synchronized(lock) {
                if (!closed && snapshot.revision == state.revision) listeners[id]?.invoke(snapshot)
            }
        }
    }

    override fun close() = synchronized(lock) {
        if (!closed) {
            check(prepared == null) { "Prepared dashboard cleanup must finish before closing the account owner" }
            closed = true
            clearInvite()
            dashboardViews.clear()
            dashboardSnapshots.clear()
            listeners.clear()
            worker.shutdown()
            preparationWorker.shutdown()
        }
    }
}
