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
    val folderRoute: SyncDialogRoute? = null, private var pendingBodyY: Int? = null,
    val sharingEntry: SyncDialogRoute.Sharing? = null,
) : AutoCloseable {
    private companion object {
        val scrollAccessibilityActions = setOf(
            android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_FORWARD,
            android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD,
            android.R.id.accessibilityActionScrollUp,
            android.R.id.accessibilityActionScrollDown,
        )
    }

    private lateinit var surface: NativeFloatingPanelSurface
    private lateinit var header: NativeText
    lateinit var body: SyncRows
        private set
    lateinit var footer: SyncRows
        private set
    private var onDismiss = dismiss
    private val viewport get() = body.parent as android.widget.ScrollView
    val bodyY get() = pendingBodyY ?: viewport.scrollY
    val isDismissalRequested get() = (dialog as? NativeFloatingDialog)?.isDismissalRequested == true
    private var latestBodyReady = false
    private var restoreListener: View.OnLayoutChangeListener? = null
    private var closed = false
    private var nameField: SyncNameField? = null
    private val restoreInputActions = mutableSetOf<Int>()
    private val restoreInput = SyncSetupFocusInput(restoreInputActions, ::recordInput)
    private val editingRestoreChanged: () -> Unit = ::observeRestoreInput

    private fun observeRestoreInput() {
        val editing = !closed && nameField?.hasPendingEditingRestore == true
        restoreInputActions.clear()
        if (!closed && pendingBodyY != null) restoreInputActions += android.R.id.accessibilityActionShowOnScreen
        if (editing) restoreInputActions += android.view.accessibility.AccessibilityNodeInfo.ACTION_FOCUS
        if (restoreInputActions.isEmpty()) restoreInput.clear()
        else restoreInput.bind(if (editing) viewport else body, footer.takeIf { editing })
    }

    fun cancelScrollRestore() {
        restoreListener?.let(viewport::removeOnLayoutChangeListener)
        restoreListener = null
        pendingBodyY = null
        observeRestoreInput()
    }

    private fun recordInput() {
        if (closed) return
        cancelScrollRestore()
        onInput()
        observeRestoreInput()
    }

    private fun panel(context: Context): NativeFloatingPanelSurface {
        val theme = SyncTheme(context).apply { updateDark(hostTheme.dark) }
        // Only the Manage sharing chooser; the guarded "sharing-review:" is a different window.
        val chooser = key.startsWith("sharing:")
        body = SyncRows(theme, sharingLayout = if (chooser) SharingChooserLayout.CONTENT else null)
        footer = SyncRows(theme, sharingLayout = if (chooser) SharingChooserLayout.FOOTER else null)
        header = NativeText(context, theme.colors.pageControls, NativeTextStyle(22f, 28f, 600))
        if (key.startsWith("setup:") || folderRoute is SyncDialogRoute.Mode) {
            header.maxLines = if (context.resources.configuration.screenHeightDp <= 480) 1 else 2
            header.ellipsize = android.text.TextUtils.TruncateAt.END
        }
        androidx.core.view.ViewCompat.setAccessibilityHeading(header, true)
        val layout = NativeBoundedDialogContentLayout(
            context, body, footer, 16, { anchor.rootView.height }, header,
            minimumMeasuredBodyHeight = if (folderRoute is SyncDialogRoute.Add) {
                { nameField?.takeIf { it.visibility != View.GONE }?.measuredHeight ?: 0 }
            } else null,
        )
        // Keyboard users can leave the editor for the scrolling body without refocusing Name.
        viewport.apply {
            isFocusableInTouchMode = true
            descendantFocusability = android.view.ViewGroup.FOCUS_BEFORE_DESCENDANTS
            if (pendingBodyY != null) {
                accessibilityDelegate = object : View.AccessibilityDelegate() {
                    override fun performAccessibilityAction(host: View, action: Int, args: android.os.Bundle?): Boolean {
                        val accepted = super.performAccessibilityAction(host, action, args)
                        if (accepted && action in scrollAccessibilityActions) recordInput()
                        return accepted
                    }
                }
            }
        }
        return object : NativeFloatingPanelSurface(context, theme.density.density,
            theme.appearance.floatingWindowRecipe, theme.colors), NativeSurfaceInputAdmission {
            init { setPanelViewport(layout) }
            override fun admitsSurfaceInput(descendant: View) = isShown && isAttachedToWindow && hasWindowFocus()
            override fun dispatchTouchEvent(event: MotionEvent): Boolean {
                if (event.actionMasked == MotionEvent.ACTION_DOWN) recordInput()
                return super.dispatchTouchEvent(event)
            }
            override fun dispatchGenericMotionEvent(event: MotionEvent): Boolean {
                if (event.actionMasked == MotionEvent.ACTION_SCROLL) recordInput()
                return super.dispatchGenericMotionEvent(event)
            }
            override fun dispatchKeyEvent(event: KeyEvent): Boolean {
                if (event.action == KeyEvent.ACTION_DOWN) recordInput()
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
             bodyReadyForScroll: Boolean, content: SyncRows.() -> Unit, actions: SyncRows.() -> Unit) {
        latestBodyReady = bodyReadyForScroll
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
        val currentName = (0 until body.childCount).map(body::getChildAt)
            .filterIsInstance<SyncNameField>().singleOrNull()
        if (nameField !== currentName) {
            nameField?.onEditingRestoreChanged = null
            nameField = currentName
            currentName?.onEditingRestoreChanged = editingRestoreChanged
        }
        // One delegate owner for both pending operations: clearing a saved scroll must
        // not retire Name-input observation (or restore another retired wrapper).
        // Footer focus is independent of whether the body has a saved scroll offset.
        observeRestoreInput()
        val offset = pendingBodyY
        if (offset != null && restoreListener == null && bodyReadyForScroll) {
            val listener = View.OnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
                if (latestBodyReady && viewport.height > 0 && body.height > 0) {
                    viewport.scrollTo(0, offset)
                    cancelScrollRestore()
                }
            }
            restoreListener = listener
            viewport.addOnLayoutChangeListener(listener)
            viewport.requestLayout()
        }
        if (!dialog.isShowing) dialog.show()
        dialog.window?.let { window ->
            val bars = androidx.core.view.WindowCompat.getInsetsController(window, window.decorView)
            bars.isAppearanceLightStatusBars = !theme.dark
            bars.isAppearanceLightNavigationBars = !theme.dark
        }
    }

    override fun close() {
        closed = true
        nameField?.onEditingRestoreChanged = null
        nameField = null
        cancelScrollRestore()
        dialog.dismiss()
        body.close()
        footer.close()
    }
}
