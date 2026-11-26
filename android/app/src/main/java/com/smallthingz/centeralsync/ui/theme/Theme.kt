package com.smallthingz.centeralsync.ui.theme

import android.app.Activity
import android.content.Context
import android.content.res.Configuration
import android.os.Build
import android.view.View
import android.view.Window
import androidx.core.view.WindowCompat
import com.smallthingz.centeralsync.R
import smallthingz.ui.components.NativeThemeMode
import smallthingz.ui.components.NativeUiAppearance
import smallthingz.ui.text.font.createFontFamilyResolver
import smallthingz.ui.unit.Density

/** The standalone app owns this setting. Embedded presentation receives its host's resolved mode. */
internal class SyncAppearancePreference(private val activity: Activity) {
    private val prefs = activity.getSharedPreferences("centeralsync.appearance", Context.MODE_PRIVATE)
    val mode get() = NativeThemeMode.entries.firstOrNull { it.name == prefs.getString("theme", null) }
        ?: NativeThemeMode.SYSTEM
    val dark get() = when (mode) {
        NativeThemeMode.SYSTEM -> systemDark(activity)
        NativeThemeMode.LIGHT -> false
        NativeThemeMode.DARK -> true
    }

    fun select(value: NativeThemeMode) {
        prefs.edit().putString("theme", value.name).apply()
        applyActivityStyle()
    }

    fun applyActivityStyle() {
        activity.setTheme(if (dark) R.style.Theme_CenteralSync_Dark else R.style.Theme_CenteralSync_Light)
    }
}

private fun systemDark(context: Context) =
    context.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK == Configuration.UI_MODE_NIGHT_YES

/** Resolve against the Activity or dialog window, including its display and font scale. */
internal class SyncTheme(val context: Context) {
    val appearance = NativeUiAppearance.Default
    var dark = systemDark(context)
        private set
    var colors = appearance.resolveColorScheme(context, dark)
        private set

    fun updateDark(value: Boolean) {
        if (dark == value) return
        dark = value
        colors = appearance.resolveColorScheme(context, value)
    }

    val density = Density(context)
    val fonts = createFontFamilyResolver(context)

    @Suppress("DEPRECATION")
    fun applyWindow(window: Window, view: View) {
        window.setBackgroundDrawable(appearance.backdrops.windowBackground(colors))
        applyNavigationBarAppearance(window, view, colors.background, dark)
        if (Build.VERSION.SDK_INT < 35) window.statusBarColor = colors.background
        WindowCompat.getInsetsController(window, view).apply {
            isAppearanceLightStatusBars = !dark
            isAppearanceLightNavigationBars = !dark
        }
    }
}

@Suppress("DEPRECATION")
internal fun applyNavigationBarAppearance(window: Window, view: View, surfaceColor: Int, dark: Boolean) {
    if (Build.VERSION.SDK_INT >= 35) return
    if (window.navigationBarColor != surfaceColor) window.navigationBarColor = surfaceColor
    WindowCompat.getInsetsController(window, view).isAppearanceLightNavigationBars = !dark
}
