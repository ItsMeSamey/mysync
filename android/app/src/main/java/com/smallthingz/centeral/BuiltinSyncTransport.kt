package com.smallthingz.centeral

import com.smallthingz.centeralsync.SyncProviderTransport
import com.smallthingz.centeralsync.SyncOwnerChangedException
import java.util.Locale
import org.json.JSONObject
import org.json.JSONException
import java.util.concurrent.CancellationException

/** One user operation keeps both owners, even when the same account signs in again. */
internal data class BuiltinSyncOwner(
    val accountId: String,
    val accountGeneration: Long,
    val providerGeneration: String,
)

internal enum class BuiltinSyncFailureKind(val presentation: String) {
    Unavailable("Folder sync is unavailable. Use Refresh and sync to check again."),
    InvalidResponse("Folder sync couldn't verify its connection. Use Refresh and sync to check again."),
    Permission("Folder sync doesn't have access. Review its permissions before trying again."),
    Rejected("Centeral couldn't start folder sync. Use Refresh and sync to check again."),
}

/** Causes remain diagnostic-only; no native message or response payload is appended to UI text. */
internal class BuiltinSyncProviderFailure(val kind: BuiltinSyncFailureKind, cause: Throwable? = null) :
    IllegalStateException(kind.presentation, cause)

/** Wrap only the native call, after ordinary account admission and before parsing its response. */
internal fun builtinSyncNativeResponse(request: () -> String?): String = try {
    request() ?: throw BuiltinSyncProviderFailure(BuiltinSyncFailureKind.InvalidResponse)
} catch (cancelled: CancellationException) {
    throw cancelled
} catch (cancelled: android.os.OperationCanceledException) {
    throw cancelled
} catch (interrupted: InterruptedException) {
    throw interrupted
} catch (changed: SyncOwnerChangedException) {
    throw changed
} catch (known: BuiltinSyncProviderFailure) {
    throw known
} catch (denied: SecurityException) {
    throw BuiltinSyncProviderFailure(BuiltinSyncFailureKind.Permission, denied)
} catch (unexpected: Exception) {
    throw BuiltinSyncProviderFailure(BuiltinSyncFailureKind.Unavailable, unexpected)
}

/** Validate the owner response before local scanning or any mutating request. */
internal fun parseBuiltinSyncOwner(
    accountId: String,
    accountGeneration: Long,
    responseJson: String,
    expectedProviderGeneration: String? = null,
): BuiltinSyncOwner {
    val response = try { JSONObject(responseJson) } catch (malformed: JSONException) {
        throw BuiltinSyncProviderFailure(BuiltinSyncFailureKind.InvalidResponse, malformed)
    }
    if (response.optString("response") == "error" || response.optString("result") == "error") {
        val error = response.optJSONObject("data")
        // Rejection codes are protocol data; arbitrary response messages are not trusted UI copy.
        when (error?.opt("code") as? String) {
            "account_changed" -> throw SyncOwnerChangedException("The Centeral account changed. Start a new sync operation.")
            "provider_changed" -> throw SyncOwnerChangedException("The Centeral provider changed. Start a new sync operation.")
            "permission_denied" -> throw BuiltinSyncProviderFailure(BuiltinSyncFailureKind.Permission)
            "not_found" -> throw BuiltinSyncProviderFailure(BuiltinSyncFailureKind.Unavailable)
            else -> throw BuiltinSyncProviderFailure(BuiltinSyncFailureKind.Rejected)
        }
    }
    if (response.optJSONObject("data")?.optString("public_key")
        ?.equals(accountId, ignoreCase = true) != true) {
        throw SyncOwnerChangedException("The Centeral account changed. Start a new sync operation.")
    }
    val providerGeneration = response.opt("provider_generation") as? String
    check(!providerGeneration.isNullOrBlank()) {
        "Centeral could not verify the sync owner. Restart Centeral and try again."
    }
    if (expectedProviderGeneration != null && providerGeneration != expectedProviderGeneration) {
        throw SyncOwnerChangedException("The Centeral provider changed. Start a new sync operation.")
    }
    return BuiltinSyncOwner(accountId, accountGeneration, providerGeneration)
}

internal class BuiltinSyncTransport(
    private val identityRequest: (String) -> String,
    private val captureOwner: (String, Long?, String?) -> BuiltinSyncOwner,
    private val requestOwned: (String, BuiltinSyncOwner) -> String,
) : SyncProviderTransport {
    override fun request(requestJson: String, expectedAccount: String?): String {
        check(expectedAccount == null && JSONObject(requestJson).optString("operation") == "get_identity") {
            "Choose a Centeral sync owner before starting this operation."
        }
        return identityRequest(requestJson)
    }

    override fun forAccount(
        accountId: String,
        expectedHostGeneration: Long?,
        expectedProviderGeneration: String?,
    ): SyncProviderTransport {
        require(ACCOUNT.matches(accountId)) { "The sync account identity is invalid." }
        check(expectedProviderGeneration == null || expectedProviderGeneration.isNotBlank()) {
            "The Centeral provider owner is invalid. Start a new sync operation."
        }
        val normalized = accountId.lowercase(Locale.ROOT)
        val owner = captureOwner(normalized, expectedHostGeneration, expectedProviderGeneration)
        check(owner.accountId == normalized && owner.accountGeneration >= 0 && owner.providerGeneration.isNotBlank() &&
            (expectedHostGeneration == null || owner.accountGeneration == expectedHostGeneration) &&
            (expectedProviderGeneration == null || owner.providerGeneration == expectedProviderGeneration)) {
            "Centeral could not verify the sync owner. Start a new sync operation."
        }
        return object : SyncProviderTransport {
            override val providerGeneration: String get() = owner.providerGeneration

            override fun request(requestJson: String, expectedAccount: String?): String {
                check(expectedAccount?.equals(owner.accountId, ignoreCase = true) == true) {
                    "The Centeral account changed. Start a new sync operation."
                }
                return requestOwned(requestJson, owner)
            }

            override fun forAccount(
                accountId: String,
                expectedHostGeneration: Long?,
                expectedProviderGeneration: String?,
            ): SyncProviderTransport {
                check(accountId.equals(owner.accountId, ignoreCase = true) &&
                    (expectedHostGeneration == null || owner.accountGeneration == expectedHostGeneration) &&
                    (expectedProviderGeneration == null || owner.providerGeneration == expectedProviderGeneration)) {
                    "A sync operation cannot change its account. Start a new sync operation."
                }
                // Retain the exact provider instance; never refresh a rejected operation.
                return this
            }
        }
    }

    private companion object {
        val ACCOUNT = Regex("[0-9a-fA-F]{64}")
    }
}
