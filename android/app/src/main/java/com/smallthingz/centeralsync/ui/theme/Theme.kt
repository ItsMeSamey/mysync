package com.smallthingz.centeralsync.ui.theme

import android.os.Build
import android.view.View
import android.view.Window
import androidx.activity.compose.LocalActivity
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.SideEffect
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalView
import androidx.core.view.WindowCompat

@Composable
@Suppress("DEPRECATION") // Status-bar color is set only before enforced edge-to-edge.
fun CenteralSyncTheme(content: @Composable () -> Unit) {
    val dark = isSystemInDarkTheme()
    val context = LocalContext.current
    val colors = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
        if (dark) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
    } else if (dark) darkColorScheme() else lightColorScheme()
    val activity = LocalActivity.current
    val view = LocalView.current
    SideEffect {
        activity?.window?.let { window ->
            applyNavigationBarAppearance(window, view, colors.surface.toArgb(), dark)
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.VANILLA_ICE_CREAM) {
                val statusBarColor = colors.surface.toArgb()
                if (window.statusBarColor != statusBarColor) window.statusBarColor = statusBarColor
            }
            val controller = WindowCompat.getInsetsController(window, view)
            val lightStatusBars = !dark
            if (controller.isAppearanceLightStatusBars != lightStatusBars) {
                controller.isAppearanceLightStatusBars = lightStatusBars
            }
        }
    }
    MaterialTheme(colorScheme = colors, content = content)
}

@Suppress("DEPRECATION") // Explicit navigation-bar colors apply only before enforced edge-to-edge.
internal fun applyNavigationBarAppearance(
    window: Window,
    view: View,
    surfaceColor: Int,
    dark: Boolean,
) {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.VANILLA_ICE_CREAM) return
    if (window.navigationBarColor != surfaceColor) window.navigationBarColor = surfaceColor
    val controller = WindowCompat.getInsetsController(window, view)
    val lightNavigationBars = !dark
    if (controller.isAppearanceLightNavigationBars != lightNavigationBars) {
        controller.isAppearanceLightNavigationBars = lightNavigationBars
    }
}
