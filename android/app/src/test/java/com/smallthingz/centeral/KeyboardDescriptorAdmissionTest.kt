// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import android.app.Application
import android.content.ComponentName
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk=[28,35],manifest=Config.NONE,application=Application::class)
class KeyboardDescriptorAdmissionTest {
    private val principal=LocalPackagePrincipal(KEYBOARD_PACKAGE,11069,setOf(KEYBOARD_SIGNER_SHA256))
    private val selected=SelectedKeyboard(principal,ComponentName(KEYBOARD_PACKAGE,"dev.mykb.Keyboard"))
    private val installed=LocalPackageInstallation(principal,100,200,36,null)
    private fun denied(block:()->Unit) { try {block();fail("Expected denial")}catch(_:SecurityException){} }

    @Test fun capturesActualCallerBeforeReadAndRechecksTwice() {
        val order=mutableListOf<String>()
        val admission=KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,11069,
            {order+="permission"},{order+="selection";selected},{order+="installation";installed})
        assertEquals(listOf("permission","selection","installation","selection","installation"),order)
        assertEquals(installed,admission.installation);assertEquals(selected,admission.selected)
        assertTrue(admission.current({selected},{installed}))
    }
    @Test fun wrongPackageUidSignerAndComponentDenied() {
        denied {KeyboardDescriptorAdmission.capture("other",11069,{fail("foreign permission")},{selected},{installed})}
        denied {KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,11070,{}, {selected},{installed})}
        val foreign=principal.copy(signerSha256=setOf("0".repeat(64)))
        denied {KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,11069,{},
            {selected.copy(principal=foreign)},{installed.copy(principal=foreign)})}
        denied {KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,11069,{},
            {selected.copy(component=ComponentName(KEYBOARD_PACKAGE,"dev.mykb.Other"))},{installed})}
        denied {KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,11069,{},
            {null},{installed})}
        denied {KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,11069,{throw SecurityException()},
            {fail("selection before permission");selected},{installed})}
    }
    @Test fun sharedUidSameUidReinstallOrMidObservationChangeDenied() {
        denied {KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,11069,{},
            {selected},{installed.copy(sharedUserId="legacy")})}
        var n=0
        denied {KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,11069,{},{selected},
            {if(n++==0)installed else installed.copy(lastUpdateTime=201)})}
        var reads=0
        denied {KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,11069,{},
            {if(reads++==0)selected else null},{installed})}
        val captured=KeyboardDescriptorAdmission.capture(KEYBOARD_PACKAGE,11069,{},{selected},{installed})
        assertFalse(captured.current({selected},{installed.copy(firstInstallTime=101)}))
        assertFalse(captured.current({null},{installed}))
    }
}
