package com.smallthingz.centeralsync

import android.content.Context
import android.content.pm.PackageManager

internal data class ProviderAccessState(val installed: Boolean, val granted: Boolean) {
    val allowed: Boolean get() = installed && granted
    val explanation: String get() = if (!installed)
        "Install Centeral on this device, then open it and sign in. Return here and tap Retry."
    else "Grant Centeral access to discover and sync folders. Your local folders and settings are preserved."
}

internal object ProviderAccess {
    const val PERMISSION = "com.smallthingz.centeral.permission.USE_PROVIDER"
    const val PACKAGE = "com.smallthingz.centeral"
    const val AUTHORITY = "com.smallthingz.centeral.ipc"

    fun read(context: Context) = ProviderAccessState(
        context.packageManager.resolveContentProvider(AUTHORITY, 0) != null,
        context.checkSelfPermission(PERMISSION) == PackageManager.PERMISSION_GRANTED,
    )

    fun requireAllowed(context: Context) {
        val access = read(context)
        check(access.allowed) { access.explanation }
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
