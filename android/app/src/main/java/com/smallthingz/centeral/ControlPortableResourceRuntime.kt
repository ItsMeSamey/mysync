// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import android.content.Context
import android.content.pm.PackageManager
import android.os.Process
import android.os.UserHandle
import android.os.UserManager
import androidx.annotation.Keep

internal const val CONTROL_PACKAGE = "app.smallthingz.control"
// Current installed Control43 v3.1 public cert, independently matched to
// Android Package Manager's current signing identity. Prior lineage is not
// a current signer; exact package and installation epoch remain required.
internal const val CONTROL_SIGNER_SHA256 = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe"
internal fun pinnedControlPortableInstallation(installation:LocalPackageInstallation):Boolean =
    installation.validEpoch() && installation.principal.packageName==CONTROL_PACKAGE &&
        installation.principal.signerSha256==setOf(CONTROL_SIGNER_SHA256)
internal fun verifiedControlPortableInstallation(app: Context, caller: String?, uid: Int): LocalPackageInstallation? = try {
    val pm = app.packageManager
    if (app.packageName != "com.smallthingz.centeral" || caller != CONTROL_PACKAGE ||
        uid < 0 || uid == Process.myUid() ||
        UserHandle.getUserHandleForUid(uid) != Process.myUserHandle() ||
        app.getSystemService(UserManager::class.java)?.isUserUnlocked != true ||
        pm.getPackagesForUid(uid)?.singleOrNull() != caller ||
        pm.checkPermission(OWN_DATA_PERMISSION, caller) != PackageManager.PERMISSION_GRANTED) null
    else installedLocalPackageSnapshot(app, caller, uid).takeIf(::pinnedControlPortableInstallation)
} catch (_: Exception) { null }

/** Fixed historical Control portable resource. It never enters ordinary mode2
 * admission, does not ask a permission dialog and has no separate native code
 * package. The FGS owner and exact installed principal are shared infrastructure. */
internal object ControlPortableResourceRuntime {
    internal val runtime = ResourceTypedRuntime(CONTROL_PACKAGE,listOf(OWN_DATA_PERMISSION),2,
        ::verifiedControlPortableInstallation,
        { account,epoch,principal,token,socket,_ -> ControlPortableNativeBridge.exchange(account,epoch,principal,token,socket); Unit },
        { token -> ControlPortableNativeBridge.retire(token); Unit })
}

@Keep
internal object ControlPortableNativeBridge {
    external fun exchange(account:String,providerGeneration:String,principalJson:String,token:String,socket:ResourceTypedSocket):String
    external fun retire(token:String):String
}
