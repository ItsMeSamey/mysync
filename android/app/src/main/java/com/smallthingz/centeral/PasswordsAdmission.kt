package com.smallthingz.centeral

import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Process
import android.os.UserHandle
import android.os.UserManager
import org.json.JSONArray
import org.json.JSONObject

internal const val PASSWORDS_PACKAGE = "app.itsmesamey.mypass"
internal const val OWN_DATA_PERMISSION = "app.itsmesamey.mysync.permission.OWN_DATA"
internal const val PASSWORDS_PERMISSION = "app.itsmesamey.mysync.permission.SYNC"
internal const val PASSWORDS_RESOURCE = "account-only-v1:mypass.logins.v1"
internal const val PASSWORDS_REVIEW = "mypass.logins.v1"
// Public signing-certificate SHA-256, from retained signed MyPass Android3 APK.
// This does not authorize an automatic grant; reviewer still binds exact principal.
internal const val PASSWORDS_SIGNER_SHA256 = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe"
internal fun isPinnedPasswordsPrincipal(principal: LocalPackagePrincipal): Boolean =
    principal.packageName == PASSWORDS_PACKAGE && principal.signerSha256 == setOf(PASSWORDS_SIGNER_SHA256)
private const val PASSWORDS_PROVIDER = "app.itsmesamey.mysync"

internal fun isExactPasswordsGrant(grant: LocalIntegrationGrant): Boolean {
    if (grant.principal.packageName != PASSWORDS_PACKAGE || grant.revoked ||
        grant.schemaVersion != 3 || grant.scopes != setOf(LocalIntegrationScope.PasswordsSync) ||
        grant.publicationRules.isNotEmpty() || grant.sharingApprovals.isNotEmpty()) return false
    val resource = grant.resources.singleOrNull() ?: return false
    if (resource.resourceId != PASSWORDS_RESOURCE || !resource.read || !resource.write || resource.share) return false
    return grant.connectionRules.size < 128 &&
        grant.connectionRules.map { it.target.deviceId }.distinct().size == grant.connectionRules.size &&
        grant.connectionRules.all {
            it.target.type == "device" && localPermissionHex(it.target.deviceId ?: "", 64) &&
            it.protocols == setOf(PASSWORDS_REVIEW) && it.tunnelIds.isEmpty() && it.allowOutgoing && !it.allowIncoming
        }
}

/** Legacy signature permission plus exact installed package, UID, user,
 * single-package membership and current signer identity. Do not trust extras. */
internal fun verifiedPasswordsPrincipal(app: Context, caller: String?, uid: Int): LocalPackagePrincipal? =
    verifiedPasswordsPackage(app, caller, uid)?.principal

internal fun verifiedPasswordsInstallation(app: Context, caller: String?, uid: Int): LocalPackageInstallation? =
    verifiedPasswordsPackage(app, caller, uid)?.takeIf(LocalPackageInstallation::validEpoch)

private fun verifiedPasswordsPackage(app: Context, caller: String?, uid: Int): LocalPackageInstallation? = try {
    val pm = app.packageManager
    if (app.packageName != PASSWORDS_PROVIDER || caller != PASSWORDS_PACKAGE ||
        uid < 0 || UserHandle.getUserHandleForUid(uid) != Process.myUserHandle() ||
        app.getSystemService(UserManager::class.java)?.isUserUnlocked != true ||
        pm.getPackagesForUid(uid)?.singleOrNull() != caller ||
        pm.checkPermission(PASSWORDS_PERMISSION, caller) != PackageManager.PERMISSION_GRANTED ||
        pm.checkSignatures(app.packageName, caller) != PackageManager.SIGNATURE_MATCH) null
    else installedLocalPackageSnapshot(app, caller, uid).takeIf { isPinnedPasswordsPrincipal(it.principal) }
} catch (_: Exception) { null }

/** No dangerous Provider permission is required for this narrow endpoint.
 * The normal permission grants no foreign namespace or privileged descriptor. */
internal fun verifiedOrdinaryInstallation(app: Context, caller: String?, uid: Int): LocalPackageInstallation? = try {
    val pm = app.packageManager
    if (app.packageName != PASSWORDS_PROVIDER || caller == null || caller == app.packageName ||
        requiresTypedPasswords(caller) || caller == KEYBOARD_PACKAGE ||
        uid < 0 || UserHandle.getUserHandleForUid(uid) != Process.myUserHandle() ||
        app.getSystemService(UserManager::class.java)?.isUserUnlocked != true ||
        pm.getPackagesForUid(uid)?.singleOrNull() != caller ||
        pm.checkPermission(OWN_DATA_PERMISSION, caller) != PackageManager.PERMISSION_GRANTED) null
    else installedLocalPackageSnapshot(app, caller, uid).takeIf(LocalPackageInstallation::validEpoch)
} catch (_: Exception) { null }

internal enum class PasswordsCallKind { Identity, ResumeUnavailable, ProbeUnavailable }
internal fun passwordsCallKind(method: String, arg: String?, hasExtras: Boolean): PasswordsCallKind? {
    if (arg != null || hasExtras) return null
    return when (method) {
        "identity" -> PasswordsCallKind.Identity
        "unlockedSession" -> PasswordsCallKind.ResumeUnavailable
        "probeArm", "probeClear" -> PasswordsCallKind.ProbeUnavailable
        else -> null
    }
}
internal fun checkedPasswordsCall(method: String, arg: String?, hasExtras: Boolean): Boolean =
    passwordsCallKind(method, arg, hasExtras) != null

internal fun passwordsSyncAccount(uri: Uri, mode: String): String? {
    if (mode != "rw") return null
    val account = uri.lastPathSegment ?: return null
    if (!localPermissionHex(account, 64)) return null
    return account.takeIf { uri.toString() == "content://$PASSWORDS_PROVIDER.passwords/sync/$it" }
}

internal fun resourceExchangeUri(uri: Uri, mode: String): Boolean =
    mode == "rw" && uri.toString() == "content://$PASSWORDS_PROVIDER.ipc/resource-exchange/v1"

internal fun passwordsPrincipalJson(principal: LocalPackagePrincipal) = JSONObject()
    .put("package_name", principal.packageName).put("uid", principal.uid)
    .put("signer_sha256", JSONArray(principal.signerSha256.sorted()))

/** Exact owner revision floor for a current FGS account generation.
 * Called only under the broker ownerLock. The permission journal assigns
 * immutable increasing revisions before the native Apply callback.
 * A same-revision restore/reconcile is therefore not a newer policy.
 * Distinct Provider generations are never retired by predecessor events.
 */
internal class PasswordsAdmissionFence {
    private data class Entry(val revision: Long, val ready: Boolean)
    private val floors = HashMap<LocalProviderOwner, Entry>()

    fun retire(owner: LocalProviderOwner, revision: Long) {
        require(revision > 0)
        val old = floors[owner]
        // A duplicate of an acknowledged immutable revision cannot reopen
        // Pending. A new Provider generation has a separate key and barrier.
        if (old == null || revision > old.revision) floors[owner] = Entry(revision, false)
    }

    fun acknowledged(owner: LocalProviderOwner, revision: Long) {
        require(revision > 0)
        val old = floors[owner]
        if (old == null || revision >= old.revision) floors[owner] = Entry(revision, true)
    }

    // A later ready grant can be observed in the journal by a fresh
    // session; an older pending notification must never block it.
    fun allows(owner: LocalProviderOwner, revision: Long): Boolean {
        val entry = floors[owner]
        return revision > 0 && (entry == null || revision > entry.revision ||
            (revision == entry.revision && entry.ready))
    }

    fun reset() = floors.clear()
}
