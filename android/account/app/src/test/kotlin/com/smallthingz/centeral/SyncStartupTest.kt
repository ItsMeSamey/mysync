package com.smallthingz.centeral

import android.content.Intent
import android.view.View
import android.view.ViewGroup
import org.robolectric.Robolectric
import smallthingz.ui.components.NativeToggleRow
import org.junit.Assert.*
import org.json.JSONObject
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.io.File

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SyncStartupTest {
    private val app = RuntimeEnvironment.getApplication()
    private val receiver = SyncStartup()
    private fun start(action: String): String? {
        receiver.onReceive(app, Intent(action))
        return shadowOf(app).nextStartedService?.component?.className
    }

    @Test fun bootAndUpdateHonorExplicitPause() {
        assertNull(start(Intent.ACTION_BOOT_COMPLETED))
        val dir = File(app.filesDir, "config/centeral").apply { mkdirs() }
        File(dir, "account.json").writeText("{}")
        assertNull(start(Intent.ACTION_SCREEN_ON))
        for (event in listOf(Intent.ACTION_BOOT_COMPLETED, Intent.ACTION_MY_PACKAGE_REPLACED))
            assertEquals(PeerService::class.java.name, start(event))
        app.rememberSync(false)
        assertFalse(app.syncAllowed())
        assertNull(start(Intent.ACTION_BOOT_COMPLETED))
        assertNull(start(Intent.ACTION_MY_PACKAGE_REPLACED))
        app.rememberSync(true)
        assertEquals(PeerService::class.java.name, start(Intent.ACTION_MY_PACKAGE_REPLACED))
    }

    @Test fun openingPausedAccountShowsSettingsUntilUserEnablesSync() {
        val dir = File(app.filesDir, "config/centeral").apply { mkdirs() }
        File(dir, "account.json").writeText("{}")
        app.rememberSync(false)
        fun toggle(view: View): NativeToggleRow? {
            if (view is NativeToggleRow) return view
            if (view is ViewGroup) for (i in 0 until view.childCount)
                toggle(view.getChildAt(i))?.let { return it }
            return null
        }
        val screen = Robolectric.buildActivity(MainActivity::class.java).setup()
        try {
            assertNull(shadowOf(app).nextStartedService)
            val sync = requireNotNull(toggle(screen.get().window.decorView))
            assertTrue(sync.performClick())
            assertTrue(app.syncEnabled())
            assertEquals(PeerService::class.java.name, shadowOf(app).nextStartedService?.component?.className)
        } finally { screen.pause().stop().destroy() }
    }

    @Test fun establishedAccountRestartsSyncOnReturnWithoutStartingPausedOrMissingAccount() {
        val dir = File(app.filesDir, "config/centeral").apply { mkdirs() }
        val account = File(dir, "account.json").apply { writeText("{}") }
        val screen = Robolectric.buildActivity(MainActivity::class.java).setup()
        try {
            val started = { shadowOf(app).nextStartedService?.component?.className }
            assertEquals(PeerService::class.java.name, started())
            assertNull(started()) // initial onResume must not duplicate onCreate

            // An in-flight initial provider start owns its existing deadline.
            screen.pause().stop().restart().start().resume()
            assertNull(started())

            // Synthetic status completes startup and shows the normal account.
            val show = MainActivity::class.java.getDeclaredMethod("show", JSONObject::class.java)
            show.isAccessible = true
            show.invoke(screen.get(), JSONObject("""{"account":"1111111111111111",
                "owner":"owner","devices":[],"requests":[],"pairing":false}"""))
            screen.pause().stop().restart().start().resume()
            assertEquals(PeerService::class.java.name, started())
            assertNull(started())

            app.rememberSync(false)
            screen.pause().stop().restart().start().resume()
            assertNull(started())
            app.rememberSync(true)
            assertTrue(account.delete())
            screen.pause().stop().restart().start().resume()
            assertNull(started())
        } finally { screen.pause().stop().destroy() }
    }

    @Test fun configuredAccountStartsOnOpenWithoutATap() {
        val dir = File(app.filesDir, "config/centeral").apply { mkdirs() }
        File(dir, "account.json").writeText("{}")
        val screen = Robolectric.buildActivity(MainActivity::class.java).setup()
        try {
            assertEquals(PeerService::class.java.name, shadowOf(app).nextStartedService?.component?.className)
        } finally { screen.pause().stop().destroy() }
    }
}
