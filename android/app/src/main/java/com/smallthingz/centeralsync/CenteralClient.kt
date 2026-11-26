package com.smallthingz.centeralsync

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import android.os.Bundle
import org.json.JSONArray
import org.json.JSONObject

internal data class ValueRange(val bytes: ByteArray?, val contentHash: String?, val totalSize: Long)

internal class CenteralRequestRejected(
    val code: String?,
    message: String,
    val operation: String?,
    val resourceId: String?,
) : IllegalStateException(message)

internal class CenteralResourceReviewRequired(message: String, cause: SecurityException) :
    SecurityException(message, cause)

internal fun checkedAccountId(value: String?): String {
    check(value != null && Regex("[0-9a-fA-F]{64}").matches(value)) {
        "Centeral did not provide a valid account identity. Open ${BuildConfig.CENTERAL_PROVIDER_NAME} and retry."
    }
    return value.lowercase(java.util.Locale.ROOT)
}

class CenteralClient private constructor(
    private val transport: SyncProviderTransport,
    private val expectedAccount: String?,
    internal val appId: String = APP_ID,
    private val displayName: String = BuildConfig.APP_DISPLAY_NAME,
    internal val existingOnly: Boolean = false,
) {
    constructor(resolver: ContentResolver) : this(resolverTransport(resolver), null)
    constructor(context: Context) : this(
        (context.applicationContext as? SyncFeatureHost)?.syncProviderTransport
            ?: resolverTransport(context.contentResolver), null,
    )

    internal constructor(transport: SyncProviderTransport) : this(transport, null)

    internal val providerGeneration: String? get() = transport.providerGeneration
    internal val nativeFolderExecutions: NativeFolderExecutionFactory? get() = transport.nativeFolderExecutions
    internal var nativeRun: NativeFolderRun? = null

    internal fun forAccount(
        accountId: String,
        expectedHostGeneration: Long? = null,
        expectedProviderGeneration: String? = null,
    ): CenteralClient {
        val account = checkedAccountId(accountId)
        return CenteralClient(transport.forAccount(account, expectedHostGeneration, expectedProviderGeneration), account, appId, displayName, existingOnly)
    }

    internal fun currentAccount(): String {
        val account = checkedAccountId(request(JSONObject().put("operation", "get_identity"))
            .getJSONObject("data").getString("public_key"))
        check(expectedAccount == null || account == expectedAccount) {
            "The Centeral account changed. Return to the intended account and retry."
        }
        return account
    }
    fun request(operation: JSONObject): JSONObject {
        if (existingOnly) check(operation.optString("operation") in EXISTING_OPERATIONS) {
            "Managed folder execution does not permit this operation"
        }
        check(expectedAccount != null || operation.optString("operation") == "get_identity") {
            "Choose a Centeral account before starting sync."
        }
        val requestJson = operation.toString()
        require(requestJson.length <= 192 * 1024) { "Sync request exceeds Android's transfer limit" }
        val response = try {
            // Identity rechecks remain the existing pinned Provider read. All actual
            // engine File/Kv/Log requests after Begin use the retained execution.
            val run = nativeRun
            val metadata = operation.getString("operation") in setOf("get_identity", "register_app", "register_resource",
                "list_resources", "get_resource_access", "list_groups")
            if (run != null && !metadata) run.request(requestJson)
            else transport.request(requestJson, expectedAccount)
        } catch (failure: IllegalArgumentException) {
            if (expectedAccount == null) throw failure
            throw IllegalStateException("Update ${BuildConfig.CENTERAL_PROVIDER_NAME}, then retry. This version cannot verify the sync account.", failure)
        } ?: error("Centeral is not installed, open, or signed in")
        val json = JSONObject(response)
        if (json.optString("response") == "error" || json.optString("result") == "error") {
            val data = json.optJSONObject("data")
            throw CenteralRequestRejected(data?.opt("code") as? String,
                data?.optString("message") ?: "Centeral rejected the request",
                operation.opt("operation") as? String, operation.opt("resource_id") as? String)
        }
        return json
    }

    fun registerApp() {
        check(!existingOnly) { "Managed folder execution cannot register an application" }
        request(JSONObject().apply {
            put("operation", "register_app")
            put("display_name", displayName)
            put("protocols", JSONArray())
        })
    }

    fun registerResource(id: String, name: String, kind: String, metadata: JSONObject) {
        check(!existingOnly) { "Managed folder execution cannot create or replace resources" }
        request(JSONObject().apply {
            put("operation", "register_resource")
            put("id", id)
            put("display_name", name)
            put("kind", kind)
            put("metadata", metadata)
        })
    }

    fun listResources(): JSONArray = request(JSONObject().put("operation", "list_resources"))
        .getJSONArray("data")

    fun groups(): JSONArray = request(JSONObject().put("operation", "list_groups"))
        .getJSONArray("data")

    fun share(groupId: String, resourceId: String, enabled: Boolean) {
        request(JSONObject().apply {
            put("operation", if (enabled) "share_resource" else "unshare_resource")
            put("group_id", groupId)
            put("resource_id", resourceId)
        })
    }

    internal fun kvGetSnapshotRange(resourceId: String, key: String, offset: Long, expectedHash: String?): ValueRange {
        require(offset >= 0) { "Invalid manifest read offset" }
        val data = request(JSONObject().apply {
            put("operation", "kv_get_snapshot_range")
            put("resource_id", resourceId)
            put("key", key)
            put("offset", offset)
            put("length", CHUNK_SIZE)
            expectedHash?.let { put("expected_hash", it) }
        }).getJSONObject("data")
        val value = data.get("value")
        val bytes = if (value == JSONObject.NULL) null else (value as JSONArray).bytes()
        val hashValue = data.get("content_hash")
        val hash = if (hashValue == JSONObject.NULL) null else hashValue.let {
            require(it is String && Regex("[0-9a-f]{64}").matches(it)) { "Invalid manifest snapshot hash" }; it
        }
        val sizeValue = data.get("total_size")
        require(sizeValue is Int || sizeValue is Long) { "Invalid manifest snapshot size" }
        val size = (sizeValue as Number).toLong()
        require(size >= 0 && (bytes != null || (hash == null && size == 0L))) { "Invalid missing manifest snapshot" }
        require(bytes == null || (hash != null && bytes.size <= CHUNK_SIZE)) { "Invalid manifest snapshot range" }
        return ValueRange(bytes, hash, size)
    }

    fun kvPut(resourceId: String, key: String, bytes: ByteArray) {
        request(JSONObject().apply {
            put("operation", "kv_put")
            put("resource_id", resourceId)
            put("key", key)
            put("value", bytes.json())
        })
    }

    fun logRead(resourceId: String, start: Long): List<ByteArray> {
        val blocks = request(JSONObject().apply {
            put("operation", "log_read")
            put("resource_id", resourceId)
            put("start", start)
            put("limit", 1)
        }).getJSONArray("data")
        check(blocks.length() <= 1) { "Centeral returned too many log records" }
        return (0 until blocks.length()).map { blocks.getJSONArray(it).bytes() }
    }

    fun logAppend(resourceId: String, record: ByteArray) {
        require(record.size <= 16 * 1024) { "Sync entry exceeds Android's transfer limit" }
        request(JSONObject().apply {
            put("operation", "log_append")
            put("resource_id", resourceId)
            put("block", record.json())
        })
    }

    fun fileGetRange(resourceId: String, path: String, offset: Int, length: Int): ByteArray? {
        require(offset >= 0 && length in 1..CHUNK_SIZE) { "Invalid file read range" }
        val data = request(JSONObject().apply {
            put("operation", "file_get_range")
            put("resource_id", resourceId)
            put("path", path)
            put("offset", offset)
            put("length", length)
        }).get("data")
        return if (data == JSONObject.NULL) null else (data as JSONArray).bytes()
    }

    fun filePut(resourceId: String, path: String, bytes: ByteArray) {
        request(JSONObject().apply {
            put("operation", "file_put")
            put("resource_id", resourceId)
            put("path", path)
            put("bytes", bytes.json())
        })
    }

    fun fileDelete(resourceId: String, path: String) {
        request(JSONObject().apply {
            put("operation", "file_delete")
            put("resource_id", resourceId)
            put("path", path)
        })
    }

    companion object {
        const val APP_ID = BuildConfig.APPLICATION_ID
        private val URI = Uri.parse("content://${ProviderAccess.AUTHORITY}")
        private val EXISTING_OPERATIONS = setOf("get_identity", "list_resources", "get_resource_access",
            "kv_get_snapshot_range", "log_read", "file_get_range", "file_put", "log_append")

        // The transport is an internal approved-cycle adapter, not Binder impersonation or authority.
        // Its native typed executor independently verifies the exact attachment, revision, mode and bundle.
        internal fun existingBundle(transport: SyncProviderTransport, appId: String): CenteralClient {
            require(appId.isNotEmpty() && appId.toByteArray(Charsets.UTF_8).size <= 1024)
            return CenteralClient(transport, null, appId, "Managed folder sync", existingOnly = true)
        }

        internal fun forApplication(context: Context, displayName: String): CenteralClient {
            val appId = context.applicationContext.packageName
            require(appId.isNotBlank() && appId == context.packageName)
            require(appId !in setOf("com.smallthingz.centeralsync", "com.smallthingz.centeralsync.qa"))
            require(displayName.isNotBlank() && displayName.toByteArray(Charsets.UTF_8).size <= 240)
            return CenteralClient(resolverTransport(context.contentResolver, appId), null, appId, displayName)
        }

        private fun resolverTransport(resolver: ContentResolver, appId: String = APP_ID) = object : SyncProviderTransport {
            override fun request(requestJson: String, expectedAccount: String?): String? =
                resolverRequest(resolver, requestJson, expectedAccount, appId = appId)

            override fun forAccount(
                accountId: String,
                expectedHostGeneration: Long?,
                expectedProviderGeneration: String?,
            ): SyncProviderTransport {
                val account = checkedAccountId(accountId)
                check(expectedHostGeneration == null) { "The embedded Provider session cannot be used through standalone IPC. Reopen Files and retry." }
                val generation = expectedProviderGeneration?.let(::checkedProviderGeneration) ?: run {
                    // This is the only account-only request in a new standalone operation.
                    // Its read-only response supplies the native owner before any mutation.
                    val identity = CenteralClient(this, account, appId).request(JSONObject().put("operation", "get_identity"))
                    check(identity.optString("result") == "identity") { ownerUpdateMessage() }
                    check(checkedAccountId(identity.getJSONObject("data").getString("public_key")) == account) {
                        "The Centeral account changed. Return to the intended account and retry."
                    }
                    checkedProviderGeneration(identity.opt("provider_generation"))
                }
                return object : SyncProviderTransport {
                    override val providerGeneration: String = generation
                    private var sessionSupported = false
                    private val tokens = java.util.concurrent.ConcurrentHashMap<String, android.os.IBinder>()
                    private val executionFactory by lazy { NativeFolderSessionFactory(
                        invoke = { binding, session, command ->
                            check(binding.accountId == account && binding.providerGeneration == generation && binding.bundle.appId == appId)
                            val token = if (command.getString("action") == "reserve") android.os.Binder().also {
                                check(tokens.putIfAbsent(session, it) == null)
                            } else checkNotNull(tokens[session])
                            val response = resolver.call(URI, "native_folder_session", null, Bundle().apply {
                                putString("app_id", appId); putString("expected_account", account)
                                putString("expected_provider_generation", generation); putString("session", session)
                                putBinder("lifetime", token); putString("request", command.toString())
                            })?.getString("response") ?: error("The retained folder execution response is unavailable.")
                            if (command.getString("action") == "reserve" && JSONObject(response).has("reporting_unavailable")) tokens.remove(session, token)
                            response
                        },
                        retire = { session, reservation ->
                            tokens[session]?.let { token ->
                                val response = resolver.call(URI, "native_folder_session", null, Bundle().apply {
                                    putString("app_id", appId); putString("expected_account", account)
                                    putString("expected_provider_generation", generation); putString("session", session)
                                    putBinder("lifetime", token); putString("request", JSONObject().put("action", "close")
                                        .put("reservation", reservation ?: JSONObject.NULL).toString())
                                })?.getString("response") ?: error("Folder admission retirement is unconfirmed.")
                                check(JSONObject(response).getBoolean("admission_retired"))
                                tokens.remove(session, token)
                            }
                        }) }
                    override val nativeFolderExecutions: NativeFolderExecutionFactory? get() =
                        if (sessionSupported && appId == APP_ID) executionFactory else null

                    override fun forAccount(
                        accountId: String,
                        expectedHostGeneration: Long?,
                        expectedProviderGeneration: String?,
                    ): SyncProviderTransport {
                        check(checkedAccountId(accountId) == account && expectedHostGeneration == null &&
                            (expectedProviderGeneration == null || expectedProviderGeneration == generation)) {
                            "The Provider session changed. Retry this sync operation."
                        }
                        return this
                    }

                    override fun request(requestJson: String, expectedAccount: String?): String {
                        check(expectedAccount == account) { "The Centeral account changed. Return to the intended account and retry." }
                        val response = try {
                            resolverRequest(resolver, requestJson, account, generation, appId) { reply ->
                                // Missing optional capability on an older Provider permits only the
                                // original unreported pre-Begin path. No session failure retries it.
                                sessionSupported = reply.getInt("native_folder_session_version", 0) == 1
                            }
                        } catch (denied: SecurityException) {
                            if (appId != APP_ID || denied.message != "This operation is outside the app's approved permissions.") {
                                throw denied
                            }
                            val operation = JSONObject(requestJson).getString("operation")
                            val action = when (operation) {
                                "register_resource" -> "Review permission to create this app's resources."
                                "get_resource_access" -> "Under Resource access, review Read contents for this sync folder."
                                else -> throw denied
                            }
                            val guidance = "In ${BuildConfig.CENTERAL_PROVIDER_NAME}, open Apps and choose Review permissions " +
                                "for ${BuildConfig.APP_DISPLAY_NAME}. $action Then return here and refresh."
                            if (operation == "get_resource_access") throw CenteralResourceReviewRequired(guidance, denied)
                            throw SecurityException(guidance, denied)
                        } catch (unsupported: IllegalArgumentException) {
                            throw IllegalStateException(ownerUpdateMessage(), unsupported)
                        } catch (unsupported: UnsupportedOperationException) {
                            throw IllegalStateException(ownerUpdateMessage(), unsupported)
                        }
                        return response ?: error(ownerUpdateMessage())
                    }
                }
            }
        }

        private fun checkedProviderGeneration(value: Any?): String {
            val generation = value as? String
            check(generation != null && generation.isNotBlank()) { ownerUpdateMessage() }
            // Opaque native identity: no trimming, normalization, or format conversion.
            return generation
        }

        private fun ownerUpdateMessage() =
            "Update ${BuildConfig.CENTERAL_PROVIDER_NAME}, open it, then retry. This Provider could not verify the sync session."

        private fun resolverRequest(
            resolver: ContentResolver,
            requestJson: String,
            expectedAccount: String?,
            expectedProviderGeneration: String? = null,
            appId: String = APP_ID,
            observeReply: ((Bundle) -> Unit)? = null,
        ): String? {
            val extras = Bundle().apply {
                putString("app_id", appId)
                putString("request", requestJson)
                expectedAccount?.let { putString("expected_account", it) }
                expectedProviderGeneration?.let { putString("expected_provider_generation", it) }
            }
            val method = when {
                expectedProviderGeneration != null -> "request_for_owner"
                expectedAccount != null -> "request_for_account"
                else -> "request"
            }
            return resolver.call(URI, method, null, extras)?.also { observeReply?.invoke(it) }?.getString("response")
        }
    }
}

fun ByteArray.json() = JSONArray().also { array -> forEach { array.put(it.toInt() and 0xff) } }
fun JSONArray.bytes() = ByteArray(length()) { index ->
    val value = get(index)
    require(value is Int && value in 0..255) { "Centeral returned an invalid byte" }
    value.toByte()
}

