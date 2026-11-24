package com.smallthingz.centeralssh.ui.theme

import android.os.Build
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
fun CenteralSshTheme(content: @Composable () -> Unit) {
    val dark = isSystemInDarkTheme()
    val context = LocalContext.current
    val colors = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
        if (dark) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
    } else if (dark) darkColorScheme() else lightColorScheme()
    val activity = LocalActivity.current
    val view = LocalView.current
    SideEffect {
        activity?.window?.let { window ->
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
    MaterialTheme(colorScheme = colors, typography = MaterialTheme.typography, content = content)
}

