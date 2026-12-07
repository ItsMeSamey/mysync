package com.smallthingz.centeral

import android.content.Context
import android.os.Looper
import com.smallthingz.centeralsync.SyncProviderTransport
import com.smallthingz.centeralsync.SyncOwnerChangedException
import org.json.JSONObject

/** First-party modules use fixed namespaces; exported Binder caller checks stay separate. */
internal class BuiltinProviderRequests(context: Context) {
    private val application = context.applicationContext
    private val initialized by lazy {
        RustBridge.initialize(application)
        true
    }

    fun shell(
        requestJson: String,
        expectedAccount: String?,
        accountGeneration: Long,
        expectedProviderGeneration: String? = null,
    ): String = request(
        BuildConfig.BUILTIN_SSH_APP_ID, requestJson, expectedAccount, accountGeneration,
        expectedProviderGeneration,
    )

    fun tunnels(
        requestJson: String,
        expectedAccount: String?,
        accountGeneration: Long,
        expectedProviderGeneration: String? = null,
    ): String = request(
        BuildConfig.BUILTIN_TUNNELS_APP_ID, requestJson, expectedAccount, accountGeneration,
        expectedProviderGeneration,
    )

    fun syncTransport(): SyncProviderTransport = BuiltinSyncTransport(
        identityRequest = { requestJson ->
            execute(null, null) {
                builtinSyncNativeResponse { RustBridge.nativeRequest(BuildConfig.BUILTIN_SYNC_APP_ID, requestJson) }
            }
        },
        captureOwner = { accountId, expectedHostGeneration, expectedProviderGeneration ->
            executeSync(accountId, expectedHostGeneration, preparedCleanup = true) { admitted ->
                val identityRequest = JSONObject().put("operation", "get_identity").toString()
                val response = builtinSyncNativeResponse {
                    if (expectedProviderGeneration == null) {
                        RustBridge.nativeRequestForAccount(
                            BuildConfig.BUILTIN_SYNC_APP_ID, identityRequest, accountId,
                        )
                    } else {
                        RustBridge.nativeSyncRequestForOwner(
                            identityRequest, accountId, expectedProviderGeneration,
                        )
                    }
                }
                parseBuiltinSyncOwner(
                    accountId, admitted.accountGeneration, response, expectedProviderGeneration,
                )
            }
        },
        requestOwned = { requestJson, owner ->
            executeSync(owner.accountId, owner.accountGeneration) {
                builtinSyncNativeResponse {
                    RustBridge.nativeSyncRequestForOwner(
                        requestJson, owner.accountId, owner.providerGeneration,
                    )
                }
            }
        },
    )

    fun nativeFolderSession(binding: com.smallthingz.centeralsync.NativeFolderExecutionBinding, session: String, request: JSONObject): String =
        executeSync(binding.accountId, binding.accountGeneration) {
            RustBridge.nativeFolderSession(session, binding.accountId, binding.providerGeneration, null, request.toString())
        }

    fun <R> desktop(accountId: String, accountGeneration: Long, action: () -> R): R =
        execute(accountId, accountGeneration) { action() }

    private fun request(
        appId: String,
        requestJson: String,
        expectedAccount: String?,
        accountGeneration: Long?,
        expectedProviderGeneration: String? = null,
    ): String {
        val operation = JSONObject(requestJson).optString("operation")
        require(expectedAccount != null || operation == "get_identity") {
            "Choose the account before starting this operation"
        }
        require(expectedProviderGeneration == null ||
            (expectedAccount != null && expectedProviderGeneration.isNotBlank())) {
            "The Provider owner is invalid. Start this operation again."
        }
        return execute(expectedAccount, accountGeneration) {
            when {
                expectedProviderGeneration != null -> RustBridge.nativeRequestForOwner(
                    appId, requestJson, checkNotNull(expectedAccount), expectedProviderGeneration,
                )
                expectedAccount == null -> RustBridge.nativeRequest(appId, requestJson)
                else -> RustBridge.nativeRequestForAccount(appId, requestJson, expectedAccount)
            }
        }
    }

    private fun <R> executeSync(
        expectedAccount: String,
        accountGeneration: Long?,
        preparedCleanup: Boolean = false,
        action: (AccountOperationState<Identity>) -> R,
    ): R = try {
        execute(expectedAccount, accountGeneration, preparedCleanup, action)
    } catch (failure: IllegalStateException) {
        if (failure is SyncOwnerChangedException) throw failure
        val current = ProcessAccountOperations.get(application).snapshot()
        val changed = (accountGeneration != null && current.accountGeneration != accountGeneration) ||
            current.identity?.let { !it.authenticated || !it.publicId.equals(expectedAccount, ignoreCase = true) } == true
        if (changed) {
            // Clear obsolete discovery only; never retry this operation or lose its original failure.
            throw SyncOwnerChangedException("The Centeral account changed. Start a new sync operation.")
                .also { it.initCause(failure) }
        }
        throw failure
    }

    private fun <R> execute(
        expectedAccount: String?,
        accountGeneration: Long?,
        preparedCleanup: Boolean = false,
        action: (AccountOperationState<Identity>) -> R,
    ): R {
        check(Looper.myLooper() != Looper.getMainLooper()) {
            "Provider requests must run off the UI thread"
        }
        if (expectedAccount != null) {
            require(Regex("[0-9a-fA-F]{64}").matches(expectedAccount)) {
                "The account identity is invalid"
            }
        }
        check(initialized)
        val owner = ProcessAccountOperations.get(application)
        if (owner.snapshot().identity == null) owner.reconcile()
        var admittedState: AccountOperationState<Identity>? = null
        return owner.executeBuiltin(
            preparedCleanup = preparedCleanup,
            eligible = { state ->
                val eligible = state.identity?.let { identity ->
                    identity.authenticated &&
                        (expectedAccount == null || identity.publicId.equals(expectedAccount, ignoreCase = true)) &&
                        (accountGeneration == null || state.accountGeneration == accountGeneration)
                } == true
                if (eligible) admittedState = state
                eligible
            },
            action = { action(checkNotNull(admittedState)) },
        )
    }
}

