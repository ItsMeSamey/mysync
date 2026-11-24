package com.smallthingz.centeral

import android.content.Context
import org.json.JSONArray
import org.json.JSONObject

/** The only exported route into this object is the verified ContentProvider Binder adapter. */
internal object LocalIntegrationRuntime {
    private var processAccess: LocalIntegrationAccess? = null

    @Synchronized
    fun access(context: Context): LocalIntegrationAccess = processAccess ?: run {
        val app = context.applicationContext
        LocalIntegrationAccess(LocalIntegrationStore(app), NativeLocalPackagePermissions(app)).also { processAccess = it }
    }

    fun owner(): LocalProviderOwner? = readLocalPermissionOwner()
}

private class NativeLocalPackagePermissions(private val app: Context) : LocalPackagePermissionNative {
    override fun currentOwner(): LocalProviderOwner? = readLocalPermissionOwner()
    override fun currentPrincipal(packageName: String): LocalPackagePrincipal = installedLocalPackage(app, packageName)

    override fun bootstrap(principal: LocalPackagePrincipal, request: String, expectedAccount: String?, expectedProviderGeneration: String?): String =
        RustBridge.nativePackageBootstrap(principal.packageName, request, expectedAccount, expectedProviderGeneration)

    override fun apply(owner: LocalProviderOwner, policy: LocalIntegrationGrant): Long {
        val result = JSONObject(RustBridge.nativeApplyPackagePolicy(owner.accountId, owner.providerGeneration,
            LocalPermissionCodec.policy(policy).toString()))
        if (result.optString("result") == "error") throw IllegalStateException(result.optJSONObject("data")?.optString("message") ?: "Permission change failed")
        check(result.getString("result") == "local_integration_policy" && result.getString("provider_generation") == owner.providerGeneration) {
            "The permission acknowledgment belongs to a different Provider."
        }
        val revision = result.getJSONObject("data").get("revision")
        check(revision is Int || revision is Long) { "Invalid permission acknowledgment revision" }
        return (revision as Number).toLong()
    }

    override fun request(principal: LocalPackagePrincipal, owner: LocalProviderOwner, request: String, policy: LocalIntegrationGrant?): String {
        val identity = JSONObject().put("package_name", principal.packageName).put("uid", principal.uid)
            .put("signer_sha256", JSONArray(principal.signerSha256.sorted()))
        val authorization = JSONObject().put("principal", identity)
            .put("policy", policy?.let(LocalPermissionCodec::policy) ?: JSONObject.NULL)
        return RustBridge.nativeRequestForPackage(request, owner.accountId, owner.providerGeneration, authorization.toString())
    }
}

private fun readLocalPermissionOwner(): LocalProviderOwner? {
    // This is the trusted in-process identity read, not an external package request.
    val response = JSONObject(RustBridge.nativeRequest(BuildConfig.APPLICATION_ID, "{\"operation\":\"get_identity\"}"))
    if (response.optString("result") == "error") return null
    check(response.getString("result") == "identity") { "Provider identity is unavailable." }
    return LocalProviderOwner(response.getJSONObject("data").getString("public_key"), response.getString("provider_generation"))
}
