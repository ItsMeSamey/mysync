package com.smallthingz.centeral.transfer

import org.robolectric.pluginapi.TestEnvironmentLifecyclePlugin
import org.robolectric.shadow.api.Shadow

/** Refresh process-wide OS wrappers when a reused sandbox installs a different shadow map. */
class LibcoreShadowLifecyclePlugin : TestEnvironmentLifecyclePlugin {
    override fun onSetupApplicationState() {
        // Robolectric 4.15.1 loads this SPI inside the sandbox and invokes it after
        // installing the current shadow map, before application construction.
        val libcore = Class.forName("libcore.io.Libcore", true, javaClass.classLoader)
        check(libcore.classLoader === javaClass.classLoader) {
            "Libcore lifecycle setup must execute in the Android sandbox"
        }
        // The SDK initializer creates Linux and BlockGuardOs together. Existing
        // descriptors and the directory fixture's handle/closure records stay owned
        // by their tests and resetters; this hook does no descriptor cleanup.
        Shadow.directInitialize(libcore)
    }
}
