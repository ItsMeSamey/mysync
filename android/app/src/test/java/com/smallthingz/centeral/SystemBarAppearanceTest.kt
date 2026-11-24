package com.smallthingz.centeral

import android.app.Activity
import android.content.res.Configuration
import android.graphics.Color
import android.os.Build
import android.view.WindowInsetsController
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsControllerCompat
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.util.ReflectionHelpers

@Suppress("DEPRECATION")
@RunWith(RobolectricTestRunner::class)
class SystemBarAppearanceTest {
    @Test
    @Config(sdk = [27, 34, 35], qualifiers = "notnight")
    fun darkAppThemeOverridesLightSystemBars() {
        withWindow { activity, controller ->
            assertEquals(
                Configuration.UI_MODE_NIGHT_NO,
                activity.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK,
            )
            assertTrue(controller.isAppearanceLightNavigationBars)
            val window = activity.window
            val previousStatusColor = window.statusBarColor
            val previousNavigationColor = window.navigationBarColor
            val background = Color.rgb(24, 25, 29)

            applySystemBarAppearance(window, window.decorView, background, dark = true)

            assertFalse(controller.isAppearanceLightStatusBars)
            assertFalse(controller.isAppearanceLightNavigationBars)
            if (Build.VERSION.SDK_INT < 35) {
                assertEquals(background, window.statusBarColor)
                assertEquals(background, window.navigationBarColor)
            } else {
                assertEquals(previousStatusColor, window.statusBarColor)
                assertEquals(previousNavigationColor, window.navigationBarColor)
            }
        }
    }

    @Test
    @Config(sdk = [27, 34, 35], qualifiers = "night")
    fun lightAppThemeOverridesDarkSystemBars() {
        withWindow { activity, controller ->
            assertEquals(
                Configuration.UI_MODE_NIGHT_YES,
                activity.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK,
            )
            assertFalse(controller.isAppearanceLightNavigationBars)
            val window = activity.window
            val previousStatusColor = window.statusBarColor
            val previousNavigationColor = window.navigationBarColor
            val background = Color.rgb(246, 247, 251)

            applySystemBarAppearance(window, window.decorView, background, dark = false)

            assertTrue(controller.isAppearanceLightStatusBars)
            assertTrue(controller.isAppearanceLightNavigationBars)
            if (Build.VERSION.SDK_INT < 35) {
                assertEquals(background, window.statusBarColor)
                assertEquals(background, window.navigationBarColor)
            } else {
                assertEquals(previousStatusColor, window.statusBarColor)
                assertEquals(previousNavigationColor, window.navigationBarColor)
            }
        }
    }

    @Test
    @Config(sdk = [35])
    fun explicitAppModeKeepsSystemBarAppearanceAfterResourceUpdate() {
        val mask = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS or
            WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS
        for (dark in listOf(false, true)) {
            // Each mode starts with a fresh controller whose resource bits are not app-owned.
            withWindow { activity, _ ->
                val window = activity.window
                val controller = requireNotNull(window.insetsController)
                val desired = if (dark) 0 else mask
                fun updateResourceAppearance(appearance: Int) {
                    // DecorView uses this real framework entry point for theme-derived appearance.
                    ReflectionHelpers.callInstanceMethod<Void>(
                        controller,
                        "setSystemBarsAppearanceFromResource",
                        ReflectionHelpers.ClassParameter.from(Int::class.javaPrimitiveType!!, appearance),
                        ReflectionHelpers.ClassParameter.from(Int::class.javaPrimitiveType!!, mask),
                    )
                }
                updateResourceAppearance(desired)
                assertEquals("matching resource precondition: dark=$dark", desired, controller.systemBarsAppearance and mask)

                val background = if (dark) Color.rgb(24, 25, 29) else Color.rgb(246, 247, 251)
                applySystemBarAppearance(window, window.decorView, background, dark)
                assertEquals("explicit app choice: dark=$dark", desired, controller.systemBarsAppearance and mask)

                updateResourceAppearance(desired xor mask)
                assertEquals("resource update must preserve explicit app choice: dark=$dark", desired, controller.systemBarsAppearance and mask)
            }
        }
    }

    @Test
    @Config(sdk = [26], qualifiers = "notnight")
    fun api26RetainsBlackNavigationBarWhileStatusBarFollowsTheAppTheme() {
        withWindow { activity, controller ->
            val window = activity.window
            assertEquals(Color.BLACK, window.navigationBarColor)
            assertFalse(controller.isAppearanceLightNavigationBars)

            for (dark in listOf(true, false)) {
                val background = if (dark) Color.rgb(24, 25, 29) else Color.rgb(246, 247, 251)
                applySystemBarAppearance(window, window.decorView, background, dark)

                assertEquals(background, window.statusBarColor)
                assertEquals(!dark, controller.isAppearanceLightStatusBars)
                assertEquals(Color.BLACK, window.navigationBarColor)
                assertFalse(controller.isAppearanceLightNavigationBars)
            }
        }
    }

    private fun withWindow(block: (Activity, WindowInsetsControllerCompat) -> Unit) {
        Robolectric.buildActivity(Activity::class.java).use { owner ->
            val activity = owner.get()
            activity.setTheme(R.style.Theme_Centeral)
            owner.setup()
            val decor = activity.window.decorView
            assertTrue(decor.isAttachedToWindow)
            block(activity, WindowCompat.getInsetsController(activity.window, decor))
        }
    }
}
