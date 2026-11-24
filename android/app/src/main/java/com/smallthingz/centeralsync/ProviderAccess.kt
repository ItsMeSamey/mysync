package com.smallthingz.centeralsync

import android.content.Context
import android.content.pm.PackageManager

internal data class ProviderAccessState(val installed: Boolean, val granted: Boolean) {
    val allowed: Boolean get() = installed && granted
    val explanation: String get() = if (!installed)
        "Install ${BuildConfig.CENTERAL_PROVIDER_NAME} on this device, then open it and sign in. Return here and tap Retry."
    else "Grant ${BuildConfig.CENTERAL_PROVIDER_NAME} access to discover and sync folders. Your local folders and settings are preserved."
}

internal class ProviderAccessException(message: String) : IllegalStateException(message)

internal object ProviderAccess {
    const val PACKAGE = BuildConfig.CENTERAL_PROVIDER_PACKAGE
    const val PERMISSION = "$PACKAGE.permission.USE_PROVIDER"
    const val AUTHORITY = "$PACKAGE.ipc"
    const val ACCESS_ERROR_KEY = "last_access_error"
    private val accessErrorLock = Any()

    fun read(context: Context): ProviderAccessState {
        // Only the host Application can supply an in-process feature. External
        // callers still use the permission-checked, package-bound provider.
        if (context.applicationContext is SyncFeatureHost) return ProviderAccessState(true, true)
        return ProviderAccessState(
            context.packageManager.resolveContentProvider(AUTHORITY, 0) != null,
            context.checkSelfPermission(PERMISSION) == PackageManager.PERMISSION_GRANTED,
        )
    }

    fun requireAllowed(context: Context) = synchronized(accessErrorLock) {
        val access = read(context)
        if (!access.allowed) {
            // Record the observation before throwing, so a delayed worker cannot replay it after recovery.
            updateAccessError(context, access.explanation)
            throw ProviderAccessException(access.explanation)
        }
        if (context.getSharedPreferences("sync", Context.MODE_PRIVATE).contains(ACCESS_ERROR_KEY)) {
            updateAccessError(context, null)
        }
    }

    private fun updateAccessError(context: Context, message: String?) {
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val previous = prefs.getString(ACCESS_ERROR_KEY, null)
        if (previous == message) return
        val editor = prefs.edit()
        if (message == null) editor.remove(ACCESS_ERROR_KEY) else editor.putString(ACCESS_ERROR_KEY, message)
        if (editor.commit()) return
        val restore = prefs.edit()
        if (previous == null) restore.remove(ACCESS_ERROR_KEY) else restore.putString(ACCESS_ERROR_KEY, previous)
        restore.commit()
        error("Cannot save Centeral access status")
    }

    fun persistWorkerError(context: Context, failure: Exception) {
        if (failure !is ProviderAccessException) {
            persistError(context, failure.message ?: failure.toString())
        }
    }

    suspend fun <T> withAccess(context: Context, action: suspend () -> T): T {
        requireAllowed(context)
        return action()
    }

    fun persistError(context: Context, message: String) {
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val previous = prefs.getString("last_error", null)
        if (prefs.edit().putString("last_error", message).commit()) return
        val restore = prefs.edit()
        if (previous == null) restore.remove("last_error") else restore.putString("last_error", previous)
        restore.commit()
        error("Cannot persist background access error: $message")
    }

    suspend fun discoverThenSync(discover: suspend () -> Unit, sync: suspend () -> Unit) {
        discover()
        sync()
    }
}
