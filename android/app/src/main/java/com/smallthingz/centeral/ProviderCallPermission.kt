package com.smallthingz.centeral

internal const val PROVIDER_CALL_PERMISSION = BuildConfig.APPLICATION_ID + ".permission.USE_PROVIDER"

/** Never cache foreign-caller grants; the Provider's own UID retains local access. */
internal inline fun <T> withProviderCallPermission(
    callerUid: Int,
    providerUid: Int,
    enforcePermission: () -> Unit,
    request: () -> T,
): T {
    if (callerUid != providerUid) enforcePermission()
    return request()
}
