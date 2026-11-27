package com.smallthingz.centeral

import android.graphics.Rect
import android.graphics.Typeface
import android.os.Bundle
import android.view.View
import android.widget.ScrollView
import androidx.core.view.ViewCompat
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import org.json.JSONObject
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
    private val manual = ui.toggle("Manual", false, false) {}
    private val mutual = ui.toggle("Mutual", false, false) {}
    private val searchField = ui.field("Search requests", "") {}
    private var restoredSearchEditor = saved?.getBundle(SEARCH_EDITOR)
    private var viewport: ScrollView? = null
    private var revealRestoredSearch = false
    private val revealSearchAfterLayout = View.OnLayoutChangeListener { _, _, top, _, bottom, _, oldTop, _, oldBottom ->
        val height = bottom - top
        val editor = searchField.editor
        if (height <= 0 || editor.height <= 0 || !editor.isAttachedToWindow) return@OnLayoutChangeListener
        val restoredFocus = revealRestoredSearch
        revealRestoredSearch = false
        val shrankWithWindowFocus = height < oldBottom - oldTop && editor.hasWindowFocus()
        if ((restoredFocus || shrankWithWindowFocus) && editor.isShown && editor.isFocused) {
            // Use the full editor after the viewport has laid out and applied its saved scroll.
            // TextView can subsequently ask to reveal just the selection line.
            val bounds = Rect()
            editor.getDrawingRect(bounds)
            editor.requestRectangleOnScreen(bounds, true)
        }
    }
    private val requestNotice = ui.text("", NativeTypographyRole.BODY_MEDIUM, CenteralTextTone.MUTED)
    private val requests = MainPageRows(ui)
    private val export = ui.button("Export recovery key", false, CenteralButtonTier.OUTLINED) {}
    private val logoutButton = ui.button("Log out", false, CenteralButtonTier.OUTLINED) {}

    val view: View = ui.column(
        heading("Public connection ID"),
        ui.group(ui.column(publicId, copy).apply {
            val inset = (NativeScreenSpacing.SECTION_VERTICAL_DP * resources.displayMetrics.density).roundToInt()
            setPaddingRelative(inset, inset, inset, inset)
        }),
        heading("Appearance"), themeSelector.view,
        heading("Connection mode"), ui.group(manual, mutual),
        ui.text(
            "Manual: Approve incoming requests.\nMutual: Matching requests connect automatically; other requests need approval.\n" +
                "Linked devices are unchanged. File and app access still follows your sharing permissions.",
            NativeTypographyRole.BODY_SMALL, CenteralTextTone.MUTED,
        ),
        heading("Connection requests"), searchField, requestNotice, requests.column,
        export, logoutButton,
    )

    private val restoreLogout = Runnable { showLogoutIfNeeded() }
    private val attachment = object : View.OnAttachStateChangeListener {
        override fun onViewAttachedToWindow(v: View) {
            if (revealRestoredSearch) viewport?.requestLayout()
            if (logoutWanted) v.post(restoreLogout)
        }

        override fun onViewDetachedFromWindow(v: View) {
            revealRestoredSearch = false
            v.removeCallbacks(restoreLogout)
            closeLogoutDialog()
        }
    }

    init {
        view.addOnAttachStateChangeListener(attachment)
    }

    fun bindViewport(next: ScrollView) {
        if (viewport === next) return
        viewport?.removeOnLayoutChangeListener(revealSearchAfterLayout)
        viewport = next
        // This viewport belongs to Settings. A resize-triggered focus animation can
        // overwrite the post-layout editor reveal on its next frame. Keep focus
        // scrolling synchronous; touch scrolling and flings remain platform-owned.
        next.isSmoothScrollingEnabled = false
        next.addOnLayoutChangeListener(revealSearchAfterLayout)
    }

    fun bind(
        identity: Identity,
        snapshot: JSONObject,
        search: String,
        onSearchChange: (String) -> Unit,
        mutationsEnabled: Boolean,
        responsesEnabled: Boolean,
        themeMode: ThemeMode,
        onThemeMode: (ThemeMode) -> Unit,
        onPolicy: (String) -> Unit,
        onRespond: (String, Boolean) -> Unit,
        canExport: Boolean,
        onExport: () -> Unit,
        canLogout: Boolean,
        onLogout: () -> Boolean,
        onCopy: (String) -> Unit,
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
        val policy = snapshot.optString("connection_policy")
        ui.bindToggle(manual, policy == "open", mutationsEnabled) { if (mutationsEnabled) onPolicy("open") }
        ui.bindToggle(mutual, policy == "mutual", mutationsEnabled) { if (mutationsEnabled) onPolicy("mutual") }

        ui.bindField(searchField, search, onSearchChange)
        restoredSearchEditor?.let { state ->
            restoredSearchEditor = null
            val editor = searchField.editor
            if (state.getBoolean("focused") && editor.requestFocus()) {
                revealRestoredSearch = true
                viewport?.requestLayout()
            }
            val start = state.getInt("start", -1)
            val end = state.getInt("end", -1)
            if (start in 0..editor.length() && end in 0..editor.length()) editor.setSelection(start, end)
        }
        val matching = snapshot.array("connection_requests").filter {
            it.optBoolean("incoming") && (search.isBlank() || it.optString("public_key").contains(search, ignoreCase = true))
        }
        val notice = when {
            matching.isEmpty() -> if (search.isBlank()) "No incoming requests" else "No matching requests"
            !responsesEnabled -> "Updating requests before another response."
            else -> ""
        }
        requestNotice.setText(notice)
        requestNotice.visibility = if (notice.isEmpty()) View.GONE else View.VISIBLE
        requests.render {
            for (request in matching) {
                val id = request.optString("id")
                group(id) {
                    heading("key", softKey(request.optString("public_key")))
                    request.connectionRequestMessage()?.takeIf { it.isNotBlank() }?.let { label("message", it) }
                    action("decline", "Decline", responsesEnabled) { if (responsesEnabled) onRespond(id, false) }
                    action("accept", "Accept", responsesEnabled, CenteralButtonTier.FILLED) {
                        if (responsesEnabled) onRespond(id, true)
                    }
                }
            }
        }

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
            logoutDialog = ui.dialog("Log out of Centeral?", onDismiss = {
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

    private fun heading(label: String) = ui.text(label, NativeTypographyRole.TITLE_LARGE).apply {
        ViewCompat.setAccessibilityHeading(this, true)
    }

    private fun bindTheme() = themeSelector.bind(selectedTheme, changeTheme != null && !closed && canChangeTheme(), ui.environment.theme)

    private fun closeLogoutDialog() {
        confirmLogout = null
        logoutDialog?.close()
        logoutDialog = null
    }

    fun save(out: Bundle) {
        out.putBoolean(LOGOUT_OPEN, logoutWanted)
        out.putString(LOGOUT_ACCOUNT, accountId ?: savedAccountId)
        val editor = searchField.editor
        out.putBundle(SEARCH_EDITOR, restoredSearchEditor ?: Bundle().apply {
            putInt("start", editor.selectionStart)
            putInt("end", editor.selectionEnd)
            putBoolean("focused", editor.isAttachedToWindow && editor.hasFocus())
        })
    }

    override fun close() {
        if (closed) return
        closed = true
        viewport?.removeOnLayoutChangeListener(revealSearchAfterLayout)
        viewport = null
        view.removeOnAttachStateChangeListener(attachment)
        view.removeCallbacks(restoreLogout)
        logoutWanted = false
        closeLogoutDialog()
        logoutAllowed = false
        logout = { false }
        requests.render {}
        changeTheme = null
        palette.close()
        themeSelector.close()
        ui.release(view)
    }

    private companion object {
        const val LOGOUT_OPEN = "main.settings.logout.open"
        const val LOGOUT_ACCOUNT = "main.settings.logout.account"
        const val SEARCH_EDITOR = "main.settings.search.editor"
    }
}
