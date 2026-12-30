// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import android.content.ComponentName
import android.content.Context

/** Capture the exact selected installed IME before the shared .ipc Binder
 * entry clears identity. ResourceTypedRuntime must separately retain the
 * exact current KeyboardBrokerSession lease/epoch and retire its own token.
 * This snapshot alone is not a stream lease or a native authorization. */
internal class KeyboardDescriptorAdmission private constructor(
    val selected:SelectedKeyboard,val installation:LocalPackageInstallation,
) {
    companion object {
        private val component=ComponentName(KEYBOARD_PACKAGE,"dev.mykb.Keyboard")
        private fun exact(selected:SelectedKeyboard,installed:LocalPackageInstallation):Boolean =
            selected.component==component &&
                isPinnedKeyboardPrincipal(selected.principal,KEYBOARD_SIGNER_SHA256) &&
                installed.validEpoch() && installed.principal==selected.principal

        fun capture(
            caller:String?,uid:Int, enforcePermission:()->Unit,
            observe:()->SelectedKeyboard?, installed:()->LocalPackageInstallation?,
        ):KeyboardDescriptorAdmission {
            if(caller!=KEYBOARD_PACKAGE || uid<0)throw SecurityException("Selected keyboard only")
            enforcePermission()
            val before=observe() ?: throw SecurityException("Selected keyboard only")
            val snapshot=installed() ?: throw SecurityException("Selected keyboard only")
            if(before.principal.uid!=uid || !exact(before,snapshot) ||
                before!=observe() || snapshot!=installed())
                throw SecurityException("Selected keyboard owner changed")
            return KeyboardDescriptorAdmission(before,snapshot)
        }

        /** Shared runtime asks on the original Binder thread and later from
         * checkLive without calling Binder permission APIs on its own worker.
         * Actual Binder permission is still enforced separately at capture. */
        fun verifiedInstallation(app:Context,caller:String?,uid:Int):LocalPackageInstallation? = try {
            if(caller==KEYBOARD_PACKAGE && uid>=0) {
                val observed=verifiedSelectedKeyboard(app)
                val installed=installedLocalPackageSnapshot(app,KEYBOARD_PACKAGE,uid)
                installed.takeIf {observed!=null && observed.principal.uid==uid && exact(observed,it)}
            } else null
        }catch(_:Exception){null}

        /** Only the actual Binder entry may supply caller package/UID. */
        fun capture(app:Context,caller:String?,uid:Int):KeyboardDescriptorAdmission =
            capture(caller,uid,{app.enforceCallingPermission(KEYBOARD_PERMISSION,"Selected keyboard only")},
                {verifiedSelectedKeyboard(app)},
                {try {installedLocalPackageSnapshot(app,KEYBOARD_PACKAGE,uid)} catch(_:Exception){null}})
    }

    fun current(observe:()->SelectedKeyboard?,installed:()->LocalPackageInstallation?):Boolean =
        observe()==selected && installed()==installation && observe()==selected && installed()==installation

    fun current(app:Context):Boolean = current({verifiedSelectedKeyboard(app)},
        {try {installedLocalPackageSnapshot(app,KEYBOARD_PACKAGE,installation.principal.uid)} catch(_:Exception){null}})
}
