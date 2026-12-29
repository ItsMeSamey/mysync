package com.smallthingz.centeral

import android.content.ContentProvider
import android.content.ContentValues
import android.database.Cursor
import android.net.Uri
import android.os.Bundle

/** Android IPC surface for local applications using Centeral. */
class CenteralProvider : ContentProvider() {
    override fun onCreate(): Boolean {
        val app = context?.applicationContext ?: return false
        RustBridge.initialize(app)
        runCatching { CenteralBackgroundService.start(app) }
        return true
    }

    override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
        if (method == OBSERVE_OWN_RESOURCE_METHOD) {
            require(arg == null && extras != null && extras.keySet() == setOf("resource", "receiver", "enabled", "expectedEpoch"))
            val app = context?.applicationContext ?: throw SecurityException("Application data access required")
            app.enforceCallingPermission(OWN_DATA_PERMISSION, "Application data access required")
            val installation = verifiedOrdinaryInstallation(app, callingPackage, android.os.Binder.getCallingUid())
                ?: throw SecurityException("Application data access required")
            val id = extras.get("resource") as? String ?: throw IllegalArgumentException("Invalid resource subscription")
            val receiver = extras.get("receiver") as? String ?: throw IllegalArgumentException("Invalid resource subscription")
            val enabled = extras.get("enabled") as? Boolean ?: throw IllegalArgumentException("Invalid resource subscription")
            val expectedEpoch = extras.get("expectedEpoch") as? String ?: throw IllegalArgumentException("Invalid resource subscription")
            val identity = android.os.Binder.clearCallingIdentity()
            try {
                val queued = ResourceWakeRuntime.observeOrdinary(app, installation, id, receiver, enabled, expectedEpoch)
                return Bundle().apply { putBoolean("queued", queued) }
            } finally { android.os.Binder.restoreCallingIdentity(identity) }
        }
        val folderSession = method == METHOD_NATIVE_FOLDER_SESSION
        val envelope = parseProviderCallEnvelope(if (folderSession) METHOD_REQUEST_FOR_OWNER else method, extras)
        val caller = callingPackage
            ?: throw SecurityException("Centeral IPC requires an identifiable Android package")
        if (caller != envelope.appId) {
            throw SecurityException("app_id must match the calling Android package")
        }
        if (caller == KEYBOARD_PACKAGE) throw SecurityException("Keyboard requires its dedicated broker")
        val app = context?.applicationContext
            ?: throw IllegalStateException("Centeral provider has no application context")
        return dispatchLocalIntegrationCaller(
            callingPackage = caller,
            claimedAppId = envelope.appId,
            callerUid = android.os.Binder.getCallingUid(),
            providerUid = android.os.Process.myUid(),
            providerPackage = app.packageName,
            enforceDangerousPermission = {
                try { app.enforceCallingPermission(PROVIDER_CALL_PERMISSION, "Centeral access is required") }
                catch (denied: SecurityException) {
                    NativeFolderProviderSessions.deniedCaller(caller, android.os.Binder.getCallingUid())
                    throw denied
                }
            },
            resolveInstalled = { packageName, uid -> installedLocalPackage(app, packageName, uid) },
            internalRequest = {
                check(!folderSession) { "Embedded folder execution uses its retained in-process controller." }
                val response = envelope.execute(
                    bootstrap = { RustBridge.nativeBootstrap(app.filesDir.absolutePath) },
                    request = RustBridge::nativeRequest,
                    requestForAccount = RustBridge::nativeRequestForAccount,
                    requestForOwner = RustBridge::nativeRequestForOwner,
                )
                Bundle().apply { putString(KEY_RESPONSE, response) }
            },
            externalRequest = external@ { principal ->
                if (folderSession) return@external NativeFolderProviderSessions.call(app, principal, checkNotNull(extras))
                // No policy, permission or principal field is accepted from the request extras.
                RustBridge.nativeBootstrap(app.filesDir.absolutePath)
                val expectedAccount = envelope.expectedAccount?.lowercase(java.util.Locale.ROOT)
                val owner = if (envelope.binding == ProviderRequestBinding.Owner) LocalProviderOwner(
                    checkNotNull(expectedAccount), checkNotNull(envelope.expectedProviderGeneration),
                ) else null
                val response = LocalIntegrationRuntime.access(app).dispatch(principal, owner, envelope.requestJson, expectedAccount)
                // The successful native response already closed admission. Do not delay or
                // replace that response with Android cleanup, and never repeat the mutation.
                runCatching {
                    val notice = managedCallerStopNotice(owner, principal.packageName, envelope.requestJson, response)
                    if (notice != null) (app as CenteralApplication).managedSync.callerStopped(
                        notice.owner.accountId, notice.owner.providerGeneration, notice.appId, notice.operationId,
                    ).whenComplete { _, failure ->
                        if (failure != null) android.util.Log.w("Centeral", "Application folder Stop needs cleanup review")
                    }
                }.onFailure { android.util.Log.w("Centeral", "Application folder Stop notification was not completed") }
                Bundle().apply { putString(KEY_RESPONSE, response) }
            },
        ).apply { putInt("native_folder_session_version", 1) }
    }

    override fun openFile(uri: Uri, mode: String): android.os.ParcelFileDescriptor {
        val app = context?.applicationContext ?: throw SecurityException("Resource exchange unavailable")
        return openResourceExchange(app, callingPackage, android.os.Binder.getCallingUid(), uri, mode)
    }

    override fun getType(uri: Uri): String = "application/vnd.smallthingz.centeral.alpha+json"
    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor? = null
    override fun insert(uri: Uri, values: ContentValues?): Uri? = null
    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0
    override fun update(
        uri: Uri,
        values: ContentValues?,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int = 0

    companion object {
        const val METHOD_NATIVE_FOLDER_SESSION = "native_folder_session"
        const val METHOD_REQUEST = "request"
        const val METHOD_REQUEST_FOR_ACCOUNT = "request_for_account"
        const val METHOD_REQUEST_FOR_OWNER = "request_for_owner"
        const val KEY_EXPECTED_ACCOUNT = "expected_account"
        const val KEY_EXPECTED_PROVIDER_GENERATION = "expected_provider_generation"
        const val KEY_APP_ID = "app_id"
        const val KEY_REQUEST = "request"
        const val KEY_RESPONSE = "response"
    }
}

internal data class ManagedCallerStopNotice(val owner: LocalProviderOwner, val appId: String,
    val operationId: com.smallthingz.centeral.managedsync.ManagedSyncOperationId)

/** A hint from the verified native result; the runtime still reads/CASes the original attachment. */
internal fun managedCallerStopNotice(owner: LocalProviderOwner?, appId: String, requestJson: String,
    responseJson: String): ManagedCallerStopNotice? {
    if (owner == null) return null
    val request = org.json.JSONObject(requestJson)
    if (request.optString("operation") != "cancel_managed_folder_sync") return null
    val response = org.json.JSONObject(responseJson)
    if (response.optString("result") != "managed_folder_sync") return null
    check(response.getString("provider_generation") == owner.providerGeneration)
    val record = com.smallthingz.centeral.managedsync.ManagedSyncRequestRecord.fromJson(response.getJSONObject("data"))
    val operation = com.smallthingz.centeral.managedsync.ManagedSyncOperationId.fromJson(request.getJSONObject("operation_id"))
    check(record.appId == appId && record.operationId == operation && record.intent.expectedAccount == owner.accountId)
    return if (record.status == com.smallthingz.centeral.managedsync.ManagedSyncStatus.Stopping)
        ManagedCallerStopNotice(owner, appId, operation) else null
}

internal enum class ProviderRequestBinding { Unbound, Account, Owner }

/** Parsing is separate from native entry; Binder package and permission admission stay in call(). */
internal data class ProviderCallEnvelope(
    val binding: ProviderRequestBinding,
    val appId: String,
    val requestJson: String,
    val expectedAccount: String?,
    val expectedProviderGeneration: String?,
) {
    fun execute(
        bootstrap: () -> Unit,
        request: (String, String) -> String,
        requestForAccount: (String, String, String) -> String,
        requestForOwner: (String, String, String, String) -> String,
    ): String {
        bootstrap()
        return when (binding) {
            ProviderRequestBinding.Unbound -> request(appId, requestJson)
            ProviderRequestBinding.Account -> requestForAccount(appId, requestJson, checkNotNull(expectedAccount))
            ProviderRequestBinding.Owner -> requestForOwner(
                appId, requestJson, checkNotNull(expectedAccount), checkNotNull(expectedProviderGeneration),
            )
        }
    }
}

internal fun parseProviderCallEnvelope(method: String, extras: Bundle?): ProviderCallEnvelope {
    val binding = when (method) {
        CenteralProvider.METHOD_REQUEST -> ProviderRequestBinding.Unbound
        CenteralProvider.METHOD_REQUEST_FOR_ACCOUNT -> ProviderRequestBinding.Account
        CenteralProvider.METHOD_REQUEST_FOR_OWNER -> ProviderRequestBinding.Owner
        else -> throw IllegalArgumentException("unknown Centeral IPC method")
    }
    val appId = extras?.getString(CenteralProvider.KEY_APP_ID)
        ?: throw IllegalArgumentException("missing app_id")
    val request = extras.getString(CenteralProvider.KEY_REQUEST)
        ?: throw IllegalArgumentException("missing request")
    val expectedAccount = if (binding != ProviderRequestBinding.Unbound) {
        extras.getString(CenteralProvider.KEY_EXPECTED_ACCOUNT)
            ?: throw IllegalArgumentException("missing expected_account")
    } else null
    val expectedProviderGeneration = if (binding == ProviderRequestBinding.Owner) {
        extras.getString(CenteralProvider.KEY_EXPECTED_PROVIDER_GENERATION)?.takeUnless { it.isBlank() }
            ?: throw IllegalArgumentException("missing expected_provider_generation")
    } else null
    return ProviderCallEnvelope(binding, appId, request, expectedAccount, expectedProviderGeneration)
}
