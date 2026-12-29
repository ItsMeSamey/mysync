// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.PermissionInfo
import android.os.Build
import java.security.MessageDigest

/** Trusted current release signer pin from the app/installer, never from the IPC or wake. */
class ProviderTrust(val packageName: String, val certificateSha256: String) {
    init {
        require(packageName == "com.smallthingz.centeral")
        require(canonical(certificateSha256))
    }

    internal fun verifyProvider(context: Context): Int? = try {
        val pm = context.packageManager
        @Suppress("DEPRECATION")
        val provider = pm.resolveContentProvider("com.smallthingz.centeral.ipc", 0)
        if (provider == null || provider.packageName != packageName) null else {
            @Suppress("DEPRECATION")
            val pkg = pm.getPackageInfo(packageName,
                if (Build.VERSION.SDK_INT >= 28) PackageManager.GET_SIGNING_CERTIFICATES
                else PackageManager.GET_SIGNATURES)
            @Suppress("DEPRECATION")
            val current = if (Build.VERSION.SDK_INT >= 28) pkg.signingInfo?.apkContentsSigners
                          else pkg.signatures
            val uid = pkg.applicationInfo?.uid
            val digest = current?.singleOrNull()?.toByteArray()?.let {
                MessageDigest.getInstance("SHA-256").digest(it).joinToString("") { byte ->
                    "%02x".format(byte.toInt() and 0xff)
                }
            }
            if (uid == null || uid != provider.applicationInfo.uid || digest != certificateSha256) null else uid
        }
    } catch (_: Exception) { null }

    /** Call from a component declared exported with android:permission=WAKE_PERMISSION.
     * On API 34+ the system must disclose the actual matching sender. On older APIs
     * the component's required signature permission is the framework sender gate.
     * A valid wake is just a reconciliation hint; never use its payload as data.
     */
    fun verifyWake(context: Context, receiver: BroadcastReceiver, intent: Intent): Boolean {
        if (intent.action != MySyncClient.WAKE_ACTION) return false
        val uid = verifyProvider(context) ?: return false
        return try {
            val pm = context.packageManager
            @Suppress("DEPRECATION")
            val info = pm.getReceiverInfo(android.content.ComponentName(context, receiver.javaClass), 0)
            if (!info.exported || info.permission != MySyncClient.WAKE_PERMISSION ||
                info.applicationInfo.uid != context.applicationInfo.uid) return false
            val permission = pm.getPermissionInfo(MySyncClient.WAKE_PERMISSION, 0)
            @Suppress("DEPRECATION")
            val base = permission.protectionLevel and PermissionInfo.PROTECTION_MASK_BASE
            if (permission.packageName != packageName || base != PermissionInfo.PROTECTION_SIGNATURE) return false
            if (Build.VERSION.SDK_INT >= 34)
                receiver.sentFromUid == uid && receiver.sentFromPackage == packageName
            else true
        } catch (_: Exception) { false }
    }
}
