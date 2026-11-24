package com.smallthingz.centeral

import com.smallthingz.centeral.network.VpnOwner
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test

class AndroidExitHostEntryErrorTest {
    @Test fun errorOnlyAppliesToItsOriginalOwnerGenerationAndDevice() {
        val owner = VpnOwner("a".repeat(64), 3L, "original-provider")
        val original = InternetChoices(owner, emptyList(), localDevice = "original-device")
        val error = AndroidExitHostEntryError(owner, "original-device")

        assertNotNull(error.forChoices(original))
        assertNull(error.forChoices(null))
        assertNull(error.forChoices(original.copy(owner = owner.copy(account = "b".repeat(64)))))
        assertNull(error.forChoices(original.copy(owner = owner.copy(accountGeneration = 4L))))
        assertNull(error.forChoices(original.copy(owner = owner.copy(providerGeneration = "replacement-provider"))))
        assertNull(error.forChoices(original.copy(localDevice = "replacement-device")))
        assertNull(error.forChoices(original.copy(localDevice = null)))
    }
}
