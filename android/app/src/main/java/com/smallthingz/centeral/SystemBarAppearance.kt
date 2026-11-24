package com.smallthingz.centeral

import android.os.Build
import android.view.View
import android.view.Window
import androidx.core.view.WindowCompat

@Suppress("DEPRECATION") // Window colors are changed only before enforced edge-to-edge.
internal fun applySystemBarAppearance(
    window: Window,
    view: View,
    backgroundColor: Int,
    dark: Boolean,
) {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.VANILLA_ICE_CREAM) {
        if (window.statusBarColor != backgroundColor) window.statusBarColor = backgroundColor
        // Android 8.0 retains the theme's black navigation bar and light icons.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O_MR1 &&
            window.navigationBarColor != backgroundColor
        ) {
            window.navigationBarColor = backgroundColor
        }
    }
    val controller = WindowCompat.getInsetsController(window, view)
    // API 35+ must own appearance bits even when the resource value already matches.
    val lightStatusBars = !dark
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.VANILLA_ICE_CREAM ||
        controller.isAppearanceLightStatusBars != lightStatusBars
    ) {
        controller.isAppearanceLightStatusBars = lightStatusBars
    }
    val lightNavigationBars = Build.VERSION.SDK_INT >= Build.VERSION_CODES.O_MR1 && !dark
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.VANILLA_ICE_CREAM ||
        controller.isAppearanceLightNavigationBars != lightNavigationBars
    ) {
        controller.isAppearanceLightNavigationBars = lightNavigationBars
    }
}
