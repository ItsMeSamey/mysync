package com.smallthingz.centeral.managedsync

import android.content.Context
import com.smallthingz.centeral.AccountOperationOwner
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.DashboardPreparation
import com.smallthingz.centeral.DashboardPreparationNotStarted
import com.smallthingz.centeral.Identity
import com.smallthingz.centeral.PreparedDashboardOutcome
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.RustBridge
import com.smallthingz.centeral.preparedDashboardCleanupContext
import com.smallthingz.centeral.builtInIntegration
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.util.concurrent.CompletableFuture

internal fun interface ManagedRemovalLease { fun release() }
internal class ManagedRemovalRecoverySubmission(val completion: CompletableFuture<Unit>)

/** UI-owned load token only; cancelling it never cancels an already submitted removal. */
internal class AppRemovalReviewGate {
    private var current: Any? = null
    private var closed = false
    fun begin(): Any? = if (closed) null else Any().also { current = it }
    fun accepts(token: Any): Boolean = !closed && current === token
    fun complete(token: Any): Boolean {
        if (!accepts(token)) return false
        current = null
        return true
    }
    fun cancel(token: Any): Boolean = complete(token)
    fun invalidate() { closed = true; current = null }
}

/** Exact registration reviewed by the user; callers never receive the retained mutable JSON. */
internal class AppRemovalReview private constructor(
    val accountId: String,
    val accountGeneration: Long,
    val providerGeneration: String,
    val appId: String,
    val displayName: String,
    private val serializedBinding: String,
) {
    internal fun binding(): JSONObject = JSONObject(serializedBinding)
    companion object {
        internal fun fromBinding(accountId: String, accountGeneration: Long, providerGeneration: String,
            appId: String, value: JSONObject): AppRemovalReview {
            validateRemovalBinding(value, accountId, appId)
            require(accountGeneration >= 0 && Regex("[0-9a-f]{64}").matches(providerGeneration))
            return AppRemovalReview(accountId, accountGeneration, providerGeneration, appId,
                value.getJSONObject("app").getString("display_name"), value.toString())
        }
    }
}

internal class ManagedRemovalRuntime(
    val providerGeneration: String,
    private val stop: (String, (ManagedRemovalLease) -> Unit) -> Unit,
) {
    fun stopAppAndAwait(appId: String, onOwned: (ManagedRemovalLease) -> Unit) = stop(appId, onOwned)
}

/** The accepted preparation is retained by the process account owner, independently of the UI. */
internal class ManagedAppRemoval(
    private val acquire: (Identity, Long) -> ManagedRemovalRuntime,
) {
    internal var operations: ((AccountOperationOwner<Identity>, Identity, Long, String, String) -> ManagedRemovalOperation)? = null
    internal var reviews: ((AccountOperationOwner<Identity>, Identity, Long, String) -> AppRemovalReview)? = null
    internal var newRemovalAllowed: ((Identity, Long) -> Boolean)? = null

    /** Side-effect-free discovery; Main must still own the loading/confirmation token on return. */
    suspend fun review(owner: AccountOperationOwner<Identity>, identity: Identity, accountGeneration: Long,
        appId: String): AppRemovalReview = withContext(Dispatchers.IO) {
        require(identity.authenticated && appId.toByteArray().size in 1..1024)
        check(builtInIntegration(appId) == null) { "Manage this built-in service from Files or Network." }
        check(newRemovalAllowed?.invoke(identity, accountGeneration) != false) { "Review saved removal recovery before starting another removal." }
        val before = owner.snapshot()
        check(before.identity == identity && before.accountGeneration == accountGeneration &&
            before.operation == null && before.dashboard.operation == null) { "The account changed before app review" }
        val reviewed = checkNotNull(reviews)(owner, identity, accountGeneration, appId)
        val after = owner.snapshot()
        check(after.revision == before.revision && after.identity == identity && after.accountGeneration == accountGeneration &&
            after.operation == null && after.dashboard.operation == null) { "The account changed during app review" }
        reviewed
    }

    fun submit(owner: AccountOperationOwner<Identity>, identity: Identity, accountGeneration: Long,
        uiToken: Any, review: AppRemovalReview): Boolean =
        submitOwned(owner, identity, accountGeneration, uiToken, review.appId, null, review)

    /** Test seam; production dispatch is always installed by create and bound to the acquired Provider. */
    fun submit(
        owner: AccountOperationOwner<Identity>,
        identity: Identity,
        accountGeneration: Long,
        uiToken: Any,
        appId: String,
        unregister: () -> PreparedDashboardOutcome,
    ): Boolean = submitOwned(owner, identity, accountGeneration, uiToken, appId, unregister, null)

    private fun submitOwned(
        owner: AccountOperationOwner<Identity>, identity: Identity, accountGeneration: Long,
        uiToken: Any, appId: String, unregister: (() -> PreparedDashboardOutcome)?, review: AppRemovalReview?,
    ): Boolean {
        require(identity.authenticated && appId.toByteArray().size in 1..1024)
        if (builtInIntegration(appId) != null) return owner.rejectDashboardPreparation(identity, accountGeneration, uiToken,
            "Manage this built-in service from Files or Network.")
        if (newRemovalAllowed?.invoke(identity, accountGeneration) == false) return owner.rejectDashboardPreparation(
            identity, accountGeneration, uiToken, "Review saved removal recovery before starting another removal.")
        if (review != null && (review.accountId != identity.publicId || review.accountGeneration != accountGeneration)) {
            return owner.rejectDashboardPreparation(identity, accountGeneration, uiToken, "The reviewed account changed. Review this app again.")
        }
        var runtime: ManagedRemovalRuntime? = null
        var operation: ManagedRemovalOperation? = null
        val preparation = object : DashboardPreparation {
            private var lease: ManagedRemovalLease? = null
            private var leaseReleased = false
            private var recoveryOnly = false
            override fun prepare() {
                // A failed preparation never reacquires a replacement runtime or loses an issued lease.
                if (lease != null) return
                val retained = runtime ?: try {
                    acquire(identity, accountGeneration).also { runtime = it }
                } catch (failure: Throwable) { throw DashboardPreparationNotStarted(failure) }
                try {
                    check(review == null || retained.providerGeneration == review.providerGeneration) {
                        "The Provider changed after app review. Review this app again."
                    }
                    if (operation == null) operation = operations?.invoke(owner, identity, accountGeneration, appId, retained.providerGeneration)
                    recoveryOnly = operation?.prepare(checkNotNull(review).binding()) == false
                    check(operation != null || unregister != null) { "The durable app removal client is unavailable" }
                } catch (failure: Throwable) { throw DashboardPreparationNotStarted(failure) }
                if (recoveryOnly) return
                retained.stopAppAndAwait(appId) { owned ->
                    check(lease == null || lease === owned) { "The app removal lease changed" }
                    lease = owned
                }
                check(lease != null) { "Managed app cleanup returned without an owned lease" }
            }
            override val canReconcile get() = operation != null
            override fun reconcile() = checkNotNull(operation).reconcile()
            override fun release() {
                operation?.settleBeforeRelease()
                if (!recoveryOnly && !leaseReleased) { checkNotNull(lease).release(); leaseReleased = true }
                operation?.acknowledgeAndRetire()
            }
        }
        return owner.submitDashboardPrepared(identity, accountGeneration, uiToken, preparation) {
            unregister?.invoke() ?: checkNotNull(operation).execute()
        }
    }

    /** Reconciles only this saved intent; no current-registration review or managed stop is obtained. */
    fun recover(owner: AccountOperationOwner<Identity>, identity: Identity, generation: Long, uiToken: Any,
        row: ManagedRemovalRecoveryRow): ManagedRemovalRecoverySubmission? {
        if (!identity.authenticated || row.accountId != identity.publicId) return null
        val completion = CompletableFuture<Unit>()
        var operation: ManagedRemovalOperation? = null
        val preparation = object : DashboardPreparation {
            override fun prepare() {
                try {
                    check(operation == null)
                    val retained = checkNotNull(operations)(owner, identity, generation, row.appId, row.providerGeneration)
                    retained.restore(row)
                    operation = retained
                } catch (failure: Throwable) {
                    completion.completeExceptionally(failure)
                    throw DashboardPreparationNotStarted(failure)
                }
            }
            override val canReconcile get() = operation != null
            override fun reconcile() = checkNotNull(operation).reconcile()
            override fun release() {
                val retained = checkNotNull(operation)
                retained.settleBeforeRelease()
                retained.acknowledgeAndRetire()
                completion.complete(Unit)
            }
        }
        if (!owner.submitDashboardPrepared(identity, generation, uiToken, preparation) {
                checkNotNull(operation).reconcile()
            }) return null
        return ManagedRemovalRecoverySubmission(completion)
    }

    companion object {
        fun create(context: Context): ManagedAppRemoval {
            val application = context.applicationContext as CenteralApplication
            return ManagedAppRemoval { identity, generation ->
                // Capture the Provider inside admitted preparation, never from a rendered UI row.
                val captured = application.builtinRequests.syncTransport().forAccount(identity.publicId, generation)
                val provider = checkNotNull(captured.providerGeneration)
                runBlocking(preparedDashboardCleanupContext()) {
                    val binding = checkNotNull(application.managedSync.bindingForOwner(identity.publicId, generation, provider)) {
                        "The managed folders owner is unavailable. Refresh before removing this app."
                    }
                    val runtime = checkNotNull(application.managedSync.managedSyncRuntime(
                        binding.account, binding.accountGeneration, binding.providerGeneration, binding.nonce,
                    )) { "The managed folders owner changed before app cleanup" }
                    ManagedRemovalRuntime(binding.providerGeneration) { appId, onOwned ->
                        runBlocking(preparedDashboardCleanupContext()) {
                            var nativeLease: ManagedAppStopLease? = null
                            val returned = runtime.stopAppAndAwait(appId) { issued ->
                                nativeLease = issued
                                onOwned(ManagedRemovalLease { runBlocking(preparedDashboardCleanupContext()) { issued.release() } })
                            }
                            check(returned === nativeLease) { "The managed app removal lease changed" }
                        }
                    }
                }
            }.also { removal ->
                removal.newRemovalAllowed = { identity, generation ->
                    ManagedRemovalRecoveryModel.get(application).canStartRemoval(identity.publicId, generation)
                }
                removal.reviews = { accountOwner, identity, generation, appId ->
                    check(accountOwner === ProcessAccountOperations.get(application)) { "The process account owner changed" }
                    accountOwner.executeBuiltin(eligible = { it.identity == identity && it.accountGeneration == generation }) {
                        val identityResponse = JSONObject(RustBridge.nativeRequestForAccount(appId,
                            JSONObject().put("operation", "get_identity").toString(), identity.publicId))
                        check(identityResponse.getString("result") == "identity" &&
                            identityResponse.getJSONObject("data").getString("public_key") == identity.publicId)
                        val provider = identityResponse.getString("provider_generation")
                        val response = JSONObject(RustBridge.nativeRequestForOwner(appId,
                            JSONObject().put("operation", "get_app_registration_binding").toString(), identity.publicId, provider))
                        check(response.getString("result") == "app_registration_binding" && response.getString("provider_generation") == provider)
                        val binding = response.optJSONObject("data") ?: error("This app is no longer registered. Refresh the list.")
                        AppRemovalReview.fromBinding(identity.publicId, generation, provider, appId, binding)
                    }
                }
                removal.operations = { accountOwner, identity, generation, appId, provider ->
                check(accountOwner === ProcessAccountOperations.get(application)) { "The process account owner changed" }
                fun dispatchRequest(request: JSONObject, dispatch: RemovalDispatch, pinnedProvider: String?, joined: Boolean = false): JSONObject {
                    val invoke = {
                        val current = accountOwner.snapshot()
                        check(current.identity == identity && current.accountGeneration == generation && current.operation == null)
                        val expectedProvider = pinnedProvider ?: run {
                            val response = JSONObject(RustBridge.nativeRequestForAccount(appId,
                                JSONObject().put("operation", "get_identity").toString(), identity.publicId))
                            check(response.getString("result") == "identity" &&
                                response.getJSONObject("data").getString("public_key") == identity.publicId)
                            response.getString("provider_generation")
                        }
                        val raw = if (joined) RustBridge.nativeCancelAppUnregisterAfterJoin(appId,
                            request.getJSONObject("operation_id").toString(), request.getJSONObject("expected").toString(),
                            identity.publicId, expectedProvider)
                        else RustBridge.nativeRequestForOwner(appId, request.toString(), identity.publicId, expectedProvider)
                        val response = JSONObject(raw)
                        if (response.optString("result") != "error") check(response.getString("provider_generation") == expectedProvider)
                        response
                    }
                    return if (dispatch == RemovalDispatch.Action) invoke()
                    else accountOwner.executeBuiltin(eligible = { it.identity == identity && it.accountGeneration == generation },
                        preparedCleanup = true, action = invoke)
                }
                ManagedRemovalOperation(identity.publicId, appId, provider, ManagedRemovalJournal(application, identity.publicId, appId),
                    request = { request, dispatch, pinned -> dispatchRequest(request, dispatch, pinned) },
                    joinedFence = { operationId, expected, dispatch -> dispatchRequest(JSONObject().put("operation_id", operationId)
                        .put("expected", expected), dispatch, null, joined = true) })
            } }
        }
    }
}
