// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import org.junit.Assert.*
import org.junit.Test

/** Pure exact installed-principal policy; current signer actual CM receipt is
 * independently verified. This fixture never asserts synthetic installation
 * metadata is a real Binder admission or grants any real app permission. */
class ControlPortableAdmissionTest {
    private val historical="7ec1120aabe42899d857c04fe90e24d4586cf3c4201b8a05b5dbcfb4ce49ffea"
    private fun installation(pkg:String=CONTROL_PACKAGE,signers:Set<String> = setOf(CONTROL_SIGNER_SHA256),
        first:Long=1,last:Long=2,version:Long=43,shared:String?=null)=LocalPackageInstallation(
            LocalPackagePrincipal(pkg,10001,signers),first,last,version,shared)
    @Test fun onlyExactCurrentControlLeafAndInstallationEpoch(){
        assertTrue(pinnedControlPortableInstallation(installation()))
        assertFalse(pinnedControlPortableInstallation(installation(signers=setOf(historical))))
        assertFalse(pinnedControlPortableInstallation(installation(signers=setOf(CONTROL_SIGNER_SHA256,historical))))
        assertFalse(pinnedControlPortableInstallation(installation(pkg="app.itsmesamey.mypass")))
        assertFalse(pinnedControlPortableInstallation(installation(pkg="app.itsmesamey.mysync")))
        assertFalse(pinnedControlPortableInstallation(installation(first=0)))
        assertFalse(pinnedControlPortableInstallation(installation(first=3,last=2)))
        assertFalse(pinnedControlPortableInstallation(installation(version=0)))
        assertFalse(pinnedControlPortableInstallation(installation(shared="legacy-shared")))
    }
}
