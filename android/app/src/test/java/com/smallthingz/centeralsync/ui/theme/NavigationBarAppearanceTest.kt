package com.smallthingz.centeralsync.ui.theme

import smallthingz.ui.components.NativeUiAppearance
import android.app.Activity
import android.graphics.Color
import android.view.View
import android.view.WindowManager
import androidx.core.view.WindowCompat
import com.smallthingz.centeralsync.R
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 34])
@Suppress("DEPRECATION")
class NavigationBarAppearanceTest {
    @Test
    fun themedNavigationBarTracksLightDarkLightSurfaces() = withThemedActivity { activity ->
        val window = activity.window
        val view = window.decorView
        val controller = WindowCompat.getInsetsController(window, view)
        assertEquals(Color.TRANSPARENT, window.navigationBarColor)
        assertTrue(window.attributes.flags and WindowManager.LayoutParams.FLAG_DRAWS_SYSTEM_BAR_BACKGROUNDS != 0)
        assertFalse(window.attributes.flags and WindowManager.LayoutParams.FLAG_TRANSLUCENT_NAVIGATION != 0)

        window.statusBarColor = Color.MAGENTA
        controller.isAppearanceLightStatusBars = true
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        view.systemUiVisibility = view.systemUiVisibility or View.SYSTEM_UI_FLAG_LAYOUT_STABLE
        val statusBarColor = window.statusBarColor
        val lightStatusBars = controller.isAppearanceLightStatusBars
        val windowFlags = window.attributes.flags
        val unrelatedUiFlags = view.systemUiVisibility and View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR.inv()

        for (dark in listOf(false, true, false)) {
            val surfaceColor = effectiveSurface(activity, dark)
            applyNavigationBarAppearance(window, view, surfaceColor, dark)

            assertEquals(surfaceColor, window.navigationBarColor)
            assertEquals(!dark, controller.isAppearanceLightNavigationBars)
            assertEquals(statusBarColor, window.statusBarColor)
            assertEquals(lightStatusBars, controller.isAppearanceLightStatusBars)
            assertEquals(windowFlags, window.attributes.flags)
            assertEquals(unrelatedUiFlags,
                view.systemUiVisibility and View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR.inv())
        }
    }

    @Test
    @Config(sdk = [35])
    fun android15KeepsSystemNavigationAppearance() = withThemedActivity { activity ->
        val window = activity.window
        val view = window.decorView
        val controller = WindowCompat.getInsetsController(window, view)
        window.navigationBarColor = Color.MAGENTA
        window.navigationBarDividerColor = Color.CYAN
        window.isNavigationBarContrastEnforced = false
        controller.isAppearanceLightNavigationBars = true
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        view.systemUiVisibility = view.systemUiVisibility or View.SYSTEM_UI_FLAG_LAYOUT_STABLE

        // Observe the actual state: Android 15 may ignore requested bar colors.
        val navigationColor = window.navigationBarColor
        val dividerColor = window.navigationBarDividerColor
        val contrastEnforced = window.isNavigationBarContrastEnforced
        val lightNavigationBars = controller.isAppearanceLightNavigationBars
        val windowFlags = window.attributes.flags
        val uiFlags = view.systemUiVisibility
        for (dark in listOf(false, true)) {
            applyNavigationBarAppearance(window, view, effectiveSurface(activity, dark), dark)

            assertEquals(navigationColor, window.navigationBarColor)
            assertEquals(dividerColor, window.navigationBarDividerColor)
            assertEquals(contrastEnforced, window.isNavigationBarContrastEnforced)
            assertEquals(lightNavigationBars, controller.isAppearanceLightNavigationBars)
            assertEquals(windowFlags, window.attributes.flags)
            assertEquals(uiFlags, view.systemUiVisibility)
        }
    }

    private fun effectiveSurface(activity: Activity, dark: Boolean): Int =
        NativeUiAppearance.Default.resolveColorScheme(activity, dark).background

    private fun withThemedActivity(block: (Activity) -> Unit) {
        val controller = Robolectric.buildActivity(Activity::class.java)
        controller.get().setTheme(R.style.Theme_CenteralSync)
        try {
            controller.setup()
            block(controller.get())
        } finally {
            controller.pause().stop().destroy()
        }
    }
}
