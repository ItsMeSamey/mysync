package com.smallthingz.centeral

import android.graphics.Typeface
import android.os.Bundle
import android.view.View
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.LinearLayout
import androidx.core.view.ViewCompat
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeScreenSpacing
import smallthingz.ui.components.NativeThemeMode
import smallthingz.ui.reverb.settings.ReverbThemeSelector
import smallthingz.ui.text.NativeTypographyRole
import kotlin.math.roundToInt

internal class MainRootSettings(
    private val ui: CenteralNativeUi,
    saved: Bundle?,
    debugConfirmLogout: Boolean,
    private val canChangeTheme: () -> Boolean = { true },
) : AutoCloseable {
    private var closed = false
    private var accountId: String? = null
    private var savedAccountId = saved?.getString(LOGOUT_ACCOUNT)
    private var logoutWanted = saved?.getBoolean(LOGOUT_OPEN, debugConfirmLogout) ?: debugConfirmLogout
    private var logoutDialog: CenteralNativeDialog? = null
    private var confirmLogout: NativeMaterialButtonView? = null
    private var logoutAllowed = false
    private var logout: () -> Boolean = { false }

    private val publicId = ui.selectableText("").apply {
        setTextIsSelectable(false)
        typeface = Typeface.MONOSPACE
    }
    private val copy = ui.button("Copy", tier = CenteralButtonTier.TEXT) {}
    private var selectedTheme = NativeThemeMode.SYSTEM
    private var changeTheme: ((ThemeMode) -> Unit)? = null
    private val themeSelector = ReverbThemeSelector(
        ui.context, ui.environment.theme, selectedTheme,
        inputAllowed = { !closed && changeTheme != null && canChangeTheme() },
        onSelectionRequest = { mode ->
            val action = changeTheme
            if (closed || action == null || !canChangeTheme()) false else {
                action(when (mode) {
                    NativeThemeMode.SYSTEM -> ThemeMode.System
                    NativeThemeMode.LIGHT -> ThemeMode.Light
                    NativeThemeMode.DARK -> ThemeMode.Dark
                })
                true
            }
        },
    )
    private val palette = ui.observePalette { bindTheme() }
    private val export = ui.button("Export recovery key", false, CenteralButtonTier.OUTLINED) {}
    private val logoutButton = ui.button("Log out", false, CenteralButtonTier.OUTLINED) {}
    private val reclaim = ui.button("Reclaim transfer copies", false, CenteralButtonTier.OUTLINED) {}
    private val reclaimStatus = ui.text("", tone = CenteralTextTone.MUTED).apply { visibility = View.GONE }

    val view: View = ui.column(
        heading("Account ID"),
        ui.group(ui.row(publicId, copy, gapDp = 0).apply {
            isBaselineAligned = false
            publicId.layoutParams = LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f)
            val inset = (14 * resources.displayMetrics.density).roundToInt()
            setPaddingRelative(inset, inset, inset, inset)
        }),
        heading("Appearance"), themeSelector.view,
        reclaim, reclaimStatus, export, logoutButton, gapDp = NativeScreenSpacing.SECTION_VERTICAL_DP,
    )

    private val restoreLogout = Runnable { showLogoutIfNeeded() }
    private val attachment = object : View.OnAttachStateChangeListener {
        override fun onViewAttachedToWindow(v: View) {
            if (logoutWanted) v.post(restoreLogout)
        }

        override fun onViewDetachedFromWindow(v: View) {
            v.removeCallbacks(restoreLogout)
            logoutWanted = shouldRestoreLogoutDialog()
            closeLogoutDialog()
        }
    }

    init {
        view.addOnAttachStateChangeListener(attachment)
    }

    fun bind(
        identity: Identity,
        themeMode: ThemeMode,
        onThemeMode: (ThemeMode) -> Unit,
        canExport: Boolean,
        onExport: () -> Unit,
        canLogout: Boolean,
        onLogout: () -> Boolean,
        onCopy: (String) -> Unit,
        canReclaim: Boolean = false,
        reclaimResult: String? = null,
        onReclaim: () -> Unit = {},
    ) {
        if (closed) return
        if (savedAccountId != null && savedAccountId != identity.publicId) logoutWanted = false
        savedAccountId = null
        accountId = identity.publicId
        logoutAllowed = canLogout
        logout = onLogout
        val displayId = softKey(identity.publicId)
        if (publicId.text.toString() != displayId) publicId.text = displayId
        ui.bindButton(copy, "Copy") { onCopy(identity.publicId) }

        changeTheme = onThemeMode
        selectedTheme = when (themeMode) {
            ThemeMode.System -> NativeThemeMode.SYSTEM
            ThemeMode.Light -> NativeThemeMode.LIGHT
            ThemeMode.Dark -> NativeThemeMode.DARK
        }
        bindTheme()
        ui.bindButton(reclaim, "Reclaim transfer copies", canReclaim) { if (canReclaim) onReclaim() }
        reclaimStatus.visibility = if (reclaimResult == null) View.GONE else View.VISIBLE
        reclaimStatus.setText(reclaimResult.orEmpty())
        ui.bindButton(export, "Export recovery key", canExport) { if (canExport) onExport() }
        ui.bindButton(logoutButton, "Log out", canLogout) {
            if (logoutAllowed) {
                logoutWanted = true
                showLogoutIfNeeded()
            }
        }
        showLogoutIfNeeded()
    }

    private fun showLogoutIfNeeded() {
        if (closed || !logoutWanted || accountId == null || !view.isAttachedToWindow) return
        if (logoutDialog == null) {
            logoutDialog = ui.dialog("Log out of MySync?", onDismiss = {
                logoutWanted = false
                confirmLogout = null
                logoutDialog = null
            }, anchor = view) {
                body.addView(ui.text("This removes the account credential from this device. Synced data is kept."))
                actions.addView(ui.button("Cancel", tier = CenteralButtonTier.TEXT) { requestDismiss() })
                actions.addView(ui.button("Log out", false) {}.also { confirmLogout = it })
            }
        }
        confirmLogout?.let { button ->
            ui.bindButton(button, "Log out", logoutAllowed) {
                if (!closed && logoutWanted && logoutAllowed && logout()) {
                    logoutWanted = false
                    closeLogoutDialog()
                }
            }
        }
    }

    private fun heading(label: String) = ui.text(label.uppercase(), NativeTypographyRole.LABEL_MEDIUM, CenteralTextTone.MUTED).apply {
        ViewCompat.setAccessibilityHeading(this, true)
    }

    private fun bindTheme() = themeSelector.bind(selectedTheme, changeTheme != null && !closed && canChangeTheme(), ui.environment.theme)

    private fun closeLogoutDialog() {
        confirmLogout = null
        logoutDialog?.close()
        logoutDialog = null
    }

    // Silent detach can dispose an accepted exit before its onDismiss callback.
    private fun shouldRestoreLogoutDialog() = logoutWanted && logoutDialog?.isDismissalPending != true

    fun save(out: Bundle) {
        out.putBoolean(LOGOUT_OPEN, shouldRestoreLogoutDialog())
        out.putString(LOGOUT_ACCOUNT, accountId ?: savedAccountId)
    }

    override fun close() {
        if (closed) return
        closed = true
        view.removeOnAttachStateChangeListener(attachment)
        view.removeCallbacks(restoreLogout)
        logoutWanted = false
        closeLogoutDialog()
        logoutAllowed = false
        logout = { false }
        changeTheme = null
        palette.close()
        themeSelector.close()
        ui.release(view)
    }

    private companion object {
        const val LOGOUT_OPEN = "main.settings.logout.open"
        const val LOGOUT_ACCOUNT = "main.settings.logout.account"
    }
}
