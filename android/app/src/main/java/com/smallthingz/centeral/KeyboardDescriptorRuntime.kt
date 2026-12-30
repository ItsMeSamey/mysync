// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import androidx.annotation.Keep

/** Adapter for the same common typed detached FD owner. The selected
 * original broker context, verified install and native callback jointly
 * authorize only the existing keyboard retained descriptor. */
internal class KeyboardDescriptorRuntime(
    nativeExchange:(KeyboardDescriptorContext,String,String,ResourceTypedSocket)->Unit,
    nativeRetire:(String)->Unit,
) {
    val runtime=ResourceTypedRuntime(
        packageName=KEYBOARD_PACKAGE,
        permissions=listOf(OWN_DATA_PERMISSION,KEYBOARD_PERMISSION),
        // Existing keyboard broker owns one operation/lease. Allow one
        // bounded short exchange while a retained stream occupies its slot;
        // the actual native owner independently decides if it can proceed.
        maxShort=1,
        verifyInstallation={app,caller,uid -> KeyboardDescriptorAdmission.verifiedInstallation(app,caller,uid)},
        nativeExchange={account,generation,principal,token,socket,guard ->
            val context=guard as? KeyboardDescriptorContext
                ?: throw SecurityException("Selected keyboard lease unavailable")
            if(context.owner.accountId!=account || context.owner.providerGeneration!=generation ||
                !context.current())throw SecurityException("Selected keyboard lease changed")
            nativeExchange(context,principal,token,socket)
        },
        nativeRetire=nativeRetire,
        captureGuard={app,caller,uid,installed ->
            val admission=KeyboardDescriptorAdmission.capture(app,caller,uid)
            if(admission.installation!=installed)null
            else KeyboardBrokerRuntime.captureDescriptor(admission)
        },
    )
}

/** Native agreed ORE2 mode4 owner, same installed-service descriptor. */
internal object KeyboardTypedResourceOwner {
    val runtime=KeyboardDescriptorRuntime(
        nativeExchange={context,principal,token,socket ->
            KeyboardDescriptorNativeBridge.exchange(context.owner.accountId,context.owner.providerGeneration,
                principal,token,context.revision,context.nativeLease,context.selectionEpoch,socket);Unit
        },
        nativeRetire={token->KeyboardDescriptorNativeBridge.retire(token);Unit}
    ).runtime
}

@Keep
internal object KeyboardDescriptorNativeBridge {
    external fun exchange(account:String,generation:String,principalJson:String,token:String,
        revision:Long,lease:Long,selectionEpoch:Long,socket:ResourceTypedSocket):String
    external fun retire(token:String):String
}
