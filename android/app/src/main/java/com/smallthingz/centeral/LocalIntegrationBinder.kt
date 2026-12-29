package com.smallthingz.centeral

import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import java.security.MessageDigest

internal enum class LocalPackageVerificationIssue(val message: String) {
    AppUnavailable("App is not available to MySync."),
    IdentityUnavailable("App identity could not be verified."),
    SigningIdentityUnavailable("App signing identity could not be verified."),
    VerificationUnavailable("App verification is unavailable."),
}

internal class LocalPackageVerificationException(val issue: LocalPackageVerificationIssue) : SecurityException(issue.message)

internal sealed interface LocalPackageVerification {
    data class Verified(val principal: LocalPackagePrincipal) : LocalPackageVerification
    data class Unavailable(val issue: LocalPackageVerificationIssue) : LocalPackageVerification
}

/** The asynchronous review boundary must not turn cancellation or fatal failure into UI data. */
internal inline fun <T> localPackageReviewResult(block: () -> T): Result<T> = try {
    Result.success(block())
} catch (cancelled: java.util.concurrent.CancellationException) {
    throw cancelled
} catch (failure: Exception) {
    Result.failure(failure)
}

/** Presentation result only; saved principals never substitute for a failed lookup. */
internal fun observeLocalPackage(resolve: () -> LocalPackagePrincipal): LocalPackageVerification = try {
    LocalPackageVerification.Verified(resolve())
} catch (cancelled: java.util.concurrent.CancellationException) {
    throw cancelled
} catch (_: PackageManager.NameNotFoundException) {
    LocalPackageVerification.Unavailable(LocalPackageVerificationIssue.AppUnavailable)
} catch (failure: LocalPackageVerificationException) {
    LocalPackageVerification.Unavailable(failure.issue)
} catch (_: Exception) {
    LocalPackageVerification.Unavailable(LocalPackageVerificationIssue.VerificationUnavailable)
}

/** The stages match the actual PackageManager checks, without interpreting exception text. */
internal fun resolveLocalPackageIdentity(
    packageName: String,
    expectedUid: Int?,
    uid: Int?,
    packagesForUid: (Int) -> Array<String>?,
    readSigners: () -> Set<String>,
): LocalPackagePrincipal {
    if (packageName.isBlank() || packageName.length > 255 || packageName.any(Char::isISOControl) ||
        uid == null || uid < 0 || (expectedUid != null && uid != expectedUid) ||
        packagesForUid(uid)?.contains(packageName) != true
    ) throw LocalPackageVerificationException(LocalPackageVerificationIssue.IdentityUnavailable)
    val signers = readSigners()
    if (signers.isEmpty() || signers.size > 8 || signers.any { !localPermissionHex(it, 64) }) {
        throw LocalPackageVerificationException(LocalPackageVerificationIssue.SigningIdentityUnavailable)
    }
    return LocalPackagePrincipal(packageName, uid, signers)
}

/** Resolve on the original Binder thread, before any clearCallingIdentity or asynchronous dispatch. */
internal data class LocalPackageInstallation(
    val principal: LocalPackagePrincipal, val firstInstallTime: Long,
    val lastUpdateTime: Long, val versionCode: Long, val sharedUserId: String?,
) {
    fun validEpoch(): Boolean = firstInstallTime > 0 && lastUpdateTime >= firstInstallTime &&
        versionCode > 0 && sharedUserId == null
}

internal fun installedLocalPackage(context: Context, packageName: String, expectedUid: Int? = null): LocalPackagePrincipal =
    installedLocalPackageSnapshot(context, packageName, expectedUid).principal

internal fun installedLocalPackageSnapshot(context: Context, packageName: String, expectedUid: Int? = null): LocalPackageInstallation = try {
    if (packageName.isBlank() || packageName.length > 255 || packageName.any(Char::isISOControl)) {
        throw LocalPackageVerificationException(LocalPackageVerificationIssue.IdentityUnavailable)
    }
    val manager = context.packageManager
    @Suppress("DEPRECATION")
    val info = manager.getPackageInfo(packageName,
        if (Build.VERSION.SDK_INT >= 28) PackageManager.GET_SIGNING_CERTIFICATES else PackageManager.GET_SIGNATURES)
    val principal = resolveLocalPackageIdentity(packageName, expectedUid, info?.applicationInfo?.uid, manager::getPackagesForUid) {
        @Suppress("DEPRECATION")
        val signatures = if (Build.VERSION.SDK_INT >= 28) info.signingInfo?.apkContentsSigners else info.signatures
        signatures?.map { signature ->
            MessageDigest.getInstance("SHA-256").digest(signature.toByteArray()).joinToString("") { byte ->
                (byte.toInt() and 0xff).toString(16).padStart(2, '0')
            }
        }?.toSet().orEmpty()
    }
    @Suppress("DEPRECATION")
    val version = if (Build.VERSION.SDK_INT >= 28) info.longVersionCode else info.versionCode.toLong()
    @Suppress("DEPRECATION")
    LocalPackageInstallation(principal, info.firstInstallTime, info.lastUpdateTime, version, info.sharedUserId)
} catch (cancelled: java.util.concurrent.CancellationException) {
    throw cancelled
} catch (missing: PackageManager.NameNotFoundException) {
    throw missing
} catch (classified: LocalPackageVerificationException) {
    throw classified
} catch (_: Exception) {
    throw LocalPackageVerificationException(LocalPackageVerificationIssue.VerificationUnavailable)
}

/** Injected boundary for tests; OS callingPackage/UID are supplied only by ContentProvider.call. */
internal fun <T> dispatchLocalIntegrationCaller(
    callingPackage: String?,
    claimedAppId: String,
    callerUid: Int,
    providerUid: Int,
    providerPackage: String,
    enforceDangerousPermission: () -> Unit,
    resolveInstalled: (String, Int) -> LocalPackagePrincipal,
    internalRequest: () -> T,
    externalRequest: (LocalPackagePrincipal) -> T,
): T {
    val packageName = callingPackage ?: throw SecurityException("Centeral requires an identifiable Android package")
    if (packageName != claimedAppId) throw SecurityException("app_id must match the calling Android package")
    if (callerUid == providerUid && packageName == providerPackage) return internalRequest()
    enforceDangerousPermission()
    val principal = resolveInstalled(packageName, callerUid)
    if (principal.packageName != packageName || principal.uid != callerUid) throw SecurityException("The installed caller identity changed")
    return externalRequest(principal)
}
