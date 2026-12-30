// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.os.Process
import android.os.UserHandle
import android.os.UserManager
import androidx.annotation.Keep

/** Installed MyFM identity for the common typed resource exchange. No
 * caller-supplied package, URI grant, profile, path or account is authority. */
internal fun verifiedMyFmFolderInstallation(app: Context, caller: String?, uid: Int): LocalPackageInstallation? = try {
    val pm = app.packageManager
    if (app.packageName != "com.smallthingz.centeral" || caller != MYFM_UPLOAD_PACKAGE ||
        uid < 0 || uid == Process.myUid() ||
        UserHandle.getUserHandleForUid(uid) != Process.myUserHandle() ||
        app.getSystemService(UserManager::class.java)?.isUserUnlocked != true ||
        pm.getPackagesForUid(uid)?.singleOrNull() != caller ||
        pm.checkPermission(MYFM_UPLOAD_PERMISSION, caller) != PackageManager.PERMISSION_GRANTED ||
        pm.checkPermission(OWN_DATA_PERMISSION, caller) != PackageManager.PERMISSION_GRANTED ||
        pm.checkSignatures(app.packageName, caller) != PackageManager.SIGNATURE_MATCH) null
    else installedLocalPackageSnapshot(app, caller, uid).takeIf {
        it.validEpoch() && it.principal.signerSha256 == setOf(MYFM_UPLOAD_SIGNER_SHA256)
    }
} catch (_: Exception) { null }

/** MyFM specialization of the common exact FGS/descriptor lifecycle.
 * Filesystem permission and retained owner grants are checked by the
 * native actor; this adapter only verifies the actual installed caller. */
internal object MyFmFolderResourceRuntime {
    val runtime = ResourceTypedRuntime(MYFM_UPLOAD_PACKAGE,
        listOf(MYFM_UPLOAD_PERMISSION, OWN_DATA_PERMISSION), 4,
        ::verifiedMyFmFolderInstallation,
        { account, generation, principal, token, socket, _ ->
            MyFmFolderNativeBridge.exchange(account, generation, principal, token, socket)
        },
        { token -> MyFmFolderNativeBridge.retire(token) })
    fun start(app: Context) = runtime.start(app)
    fun open(app: Context, caller: String?, uid: Int, uri: Uri, mode: String): ParcelFileDescriptor =
        runtime.open(app, caller, uid, uri, mode)
}

/** Dedicated native actor entry, loaded by actual CenteralProvider Runtime.
 * Native takes the original descriptor once from shared ResourceTypedSocket. */
@Keep
internal object MyFmFolderNativeBridge {
    external fun exchange(account: String, providerGeneration: String, principalJson: String,
        token: String, socket: ResourceTypedSocket): String
    external fun retire(token: String): String
}
