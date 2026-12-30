// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import android.content.Context
import android.os.Process
import androidx.annotation.Keep

internal const val MAIL_OWNER_PACKAGE = "app.smallthingz.bettermail"
// Actual installed MyMail12 APK v3 current leaf independently identified
// against PackageManager's current signer (not historical signing lineage).
internal const val MAIL_OWNER_SIGNER_SHA256 = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe"
internal fun pinnedMailOwnerInstallation(installation:LocalPackageInstallation):Boolean =
    installation.validEpoch() && installation.principal.packageName==MAIL_OWNER_PACKAGE &&
        installation.principal.signerSha256==setOf(MAIL_OWNER_SIGNER_SHA256)

/** Reuse the normal installed-caller identity check only; never its mode2
 * transport. Native mode11 independently reserves exact historical mail owner
 * resources and checks the same principal and original provider epoch. */
internal fun verifiedMailOwnerInstallation(app:Context,caller:String?,uid:Int):LocalPackageInstallation? =
    if(caller!=MAIL_OWNER_PACKAGE || uid==Process.myUid())null
    else verifiedOrdinaryInstallation(app,caller,uid)?.takeIf(::pinnedMailOwnerInstallation)

internal object MailOwnerResourceRuntime {
    val runtime=ResourceTypedRuntime(MAIL_OWNER_PACKAGE,listOf(OWN_DATA_PERMISSION),4,
        ::verifiedMailOwnerInstallation,
        {account,generation,principal,token,socket,_->
            MailOwnerNativeBridge.exchange(account,generation,principal,token,socket);Unit
        },
        {token->MailOwnerNativeBridge.retire(token);Unit})
}

@Keep
internal object MailOwnerNativeBridge {
    external fun exchange(account:String,providerGeneration:String,principalJson:String,
        token:String,socket:ResourceTypedSocket):String
    external fun retire(token:String):String
}
