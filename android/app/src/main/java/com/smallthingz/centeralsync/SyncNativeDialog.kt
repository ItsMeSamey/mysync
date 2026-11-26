package com.smallthingz.centeralsync

import android.app.Dialog
import android.content.Context
import android.graphics.Color
import android.graphics.drawable.ColorDrawable
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Gravity
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.Window
import android.view.WindowManager
import androidx.activity.ComponentDialog
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import com.smallthingz.centeralsync.ui.theme.SyncTheme
import smallthingz.ui.common.NativeSurfaceInputAdmission
import smallthingz.ui.components.NativeBoundedDialogContentLayout
import smallthingz.ui.components.NativeFloatingDialog
import smallthingz.ui.components.NativeFloatingDialogContent
import smallthingz.ui.components.NativeFloatingPanelSurface
import smallthingz.ui.components.NativeText
import smallthingz.ui.components.NativeTextStyle

/** One window per route. Progress and discovery bind its existing body and actions. */
internal class SyncNativeDialog(
    val key: String, private val anchor: View, private val guarded: Boolean, private val hostTheme: SyncTheme,
    private val onInput: () -> Unit, dismiss: () -> Unit,
) : AutoCloseable {
    private lateinit var surface: NativeFloatingPanelSurface
    private lateinit var header: NativeText
    lateinit var body: SyncRows
        private set
    lateinit var footer: SyncRows
        private set
    private var onDismiss = dismiss

    private fun panel(context: Context): NativeFloatingPanelSurface {
        val theme = SyncTheme(context).apply { updateDark(hostTheme.dark) }
        body = SyncRows(theme)
        footer = SyncRows(theme)
        header = NativeText(context, theme.colors.pageControls, NativeTextStyle(22f, 28f, 600))
        if (key.startsWith("setup:")) {
            header.maxLines = if (context.resources.configuration.screenHeightDp <= 480) 1 else 2
            header.ellipsize = android.text.TextUtils.TruncateAt.END
        }
        androidx.core.view.ViewCompat.setAccessibilityHeading(header, true)
        val layout = NativeBoundedDialogContentLayout(context, body, footer, 16, { anchor.rootView.height }, header)
        // Keyboard users can leave the editor for the scrolling body without refocusing Name.
        (body.parent as android.widget.ScrollView).apply {
            isFocusableInTouchMode = true
            descendantFocusability = android.view.ViewGroup.FOCUS_BEFORE_DESCENDANTS
        }
        return object : NativeFloatingPanelSurface(context, theme.density.density,
            theme.appearance.floatingWindowRecipe, theme.colors), NativeSurfaceInputAdmission {
            init { setPanelViewport(layout) }
            override fun admitsSurfaceInput(descendant: View) = isShown && isAttachedToWindow && hasWindowFocus()
            override fun dispatchTouchEvent(event: MotionEvent): Boolean {
                if (event.actionMasked == MotionEvent.ACTION_DOWN) onInput()
                return super.dispatchTouchEvent(event)
            }
            override fun dispatchGenericMotionEvent(event: MotionEvent): Boolean {
                if (event.actionMasked == MotionEvent.ACTION_SCROLL) onInput()
                return super.dispatchGenericMotionEvent(event)
            }
            override fun dispatchKeyEvent(event: KeyEvent): Boolean {
                if (event.action == KeyEvent.ACTION_DOWN) onInput()
                return super.dispatchKeyEvent(event)
            }
        }.apply {
            surface = this
            ViewCompat.setOnApplyWindowInsetsListener(this) { _, insets ->
                val safe = insets.getInsets(WindowInsetsCompat.Type.systemBars() or
                    WindowInsetsCompat.Type.displayCutout() or WindowInsetsCompat.Type.ime())
                setContentInsets(safe.left, safe.top, safe.right, safe.bottom)
                insets
            }
            isFocusableInTouchMode = true
            descendantFocusability = android.view.ViewGroup.FOCUS_BEFORE_DESCENDANTS
        }
    }

    // A guarded confirmation may become non-dismissible during an admitted operation.
    // Its current owner must accept Back before the window starts an exit transition.
    private val dialog: Dialog = if (guarded) {
        object : ComponentDialog(anchor.context) {
            override fun cancel() { onDismiss() }
        }.apply {
            requestWindowFeature(Window.FEATURE_NO_TITLE)
            setContentView(panel(context))
            window?.apply {
                setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
                setGravity(Gravity.TOP)
                setLayout(MATCH_PARENT, WRAP_CONTENT)
                setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE)
            }
        }
    } else NativeFloatingDialog(anchor, anchor.resources.displayMetrics.density, { onDismiss() }) { context, _, _ ->
        NativeFloatingDialogContent.forPanel(panel(context), bindWindowAccessibility = {}, dispose = {})
    }

    fun bind(title: String, cancel: () -> Unit, dismissible: Boolean,
             content: SyncRows.() -> Unit, actions: SyncRows.() -> Unit) {
        onDismiss = cancel
        val theme = body.theme
        if (theme.dark != hostTheme.dark) {
            theme.updateDark(hostTheme.dark)
            surface.bindSurface(theme.density.density, theme.appearance.floatingWindowRecipe, theme.colors)
            header.applyPalette(theme.colors.pageControls)
        }
        if (header.text.toString() != title) {
            header.text = title
            dialog.setTitle(title)
            ViewCompat.setAccessibilityPaneTitle(surface, title)
        }
        if (guarded) {
            val flag = WindowManager.LayoutParams.FLAG_SECURE
            val inherited = (anchor.rootView.layoutParams as? WindowManager.LayoutParams)?.flags ?: 0
            dialog.window?.setFlags(inherited and flag, flag)
        }
        dialog.setCancelable(dismissible)
        dialog.setCanceledOnTouchOutside(dismissible)
        body.update(content)
        footer.update(actions)
        if (!dialog.isShowing) dialog.show()
        dialog.window?.let { window ->
            val bars = androidx.core.view.WindowCompat.getInsetsController(window, window.decorView)
            bars.isAppearanceLightStatusBars = !theme.dark
            bars.isAppearanceLightNavigationBars = !theme.dark
        }
    }

    override fun close() {
        dialog.dismiss()
        body.close()
        footer.close()
    }
}
