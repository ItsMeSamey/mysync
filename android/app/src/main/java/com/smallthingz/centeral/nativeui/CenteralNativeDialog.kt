package com.smallthingz.centeral.nativeui

import android.content.Context
import android.graphics.Rect
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.LinearLayout
import android.widget.Space
import smallthingz.ui.common.NativeSurfaceInputAdmission
import smallthingz.ui.components.NativeActionSheet
import smallthingz.ui.components.NativeActionSheetStyle
import smallthingz.ui.components.NativeBoundedDialogContentLayout
import smallthingz.ui.components.NativeScreenSpacing
import smallthingz.ui.geometry.Size
import smallthingz.ui.input.NativeAndroidInteropHost
import smallthingz.ui.input.NativeAndroidInteropRequests
import smallthingz.ui.input.phase.NativeAndroidInteropNode
import smallthingz.ui.input.phase.NativeViewPointerHitLayout
import smallthingz.ui.reverb.ReverbDesign
import smallthingz.ui.reverb.ReverbTheme
import smallthingz.ui.reverb.bindReverbTheme
import smallthingz.ui.reverb.createReverbActionSheet
import smallthingz.ui.util.closePreservingPrimaryFailure
import kotlin.math.roundToInt

/**
 * One retained Reverb sheet. The route owns its draft and any saved state.
 * Accepted dismissal calls the route after releasing the window. Teardown is silent.
 */
internal class CenteralNativeDialog(
    private val ui: CenteralNativeUi,
    anchor: View,
    internal val parentDialog: CenteralNativeDialog?,
    private var title: String,
    private var onDismiss: () -> Unit,
    private val pinHeader: Boolean,
    private val sheetStyle: (() -> NativeActionSheetStyle)? = null,
) : AutoCloseable {
    private var closed = false
    private var dismissalAllowed = true
    private val anchorContext = anchor.context
    private val sheet = if (sheetStyle == null) {
        createReverbActionSheet(anchor, ui.environment.theme, title, ::completeDismissal)
    } else {
        NativeActionSheet.create(anchor, sheetStyle.invoke(), title, ::completeDismissal,
            statusBarProtection = ReverbDesign.statusBarProtection(anchorContext, ui.environment.theme))
    }
    private val sheetHeader = DialogLayout(sheet.context, ::acceptsInput)
    private val sheetBody = DialogLayout(sheet.context, ::acceptsInput)
    private val sheetActions = DialogLayout(sheet.context, ::acceptsInput)
    private val inputBindings = mutableListOf<NativeAndroidInteropNode>()

    /** Independent of the sheet title. Mounted when [CenteralNativeUi.dialog] uses pinHeader. */
    val header: LinearLayout get() = sheetHeader
    val body: LinearLayout get() = sheetBody
    val actions: LinearLayout get() = sheetActions

    /** Read by the bounded layout after measuring the scrolling content at its offered width. */
    var minimumMeasuredBodyHeight: (() -> Int)? = null

    internal fun show(bodyToActionsGapDp: Int = 0) {
        require(bodyToActionsGapDp >= 0 && (pinHeader || bodyToActionsGapDp == 0))
        check(!closed) { "Cannot show a closed dialog" }
        sheet.setAnimateCloseButton(true)
        sheet.setDismissalAdmission(::admitsDismissal)
        if (pinHeader) {
            val windowRoot = sheet.contentContext.inputRoot
            fun availableHeight() = Rect().also(windowRoot::getWindowVisibleDisplayFrame).height()
            val bounded = NativeBoundedDialogContentLayout(
                sheet.context,
                body,
                actions,
                contentInsetDp = NativeScreenSpacing.CONTROL_GAP_DP,
                availableHeight = ::availableHeight,
                header = header,
                minimumMeasuredBodyHeight = { minimumMeasuredBodyHeight?.invoke() ?: 0 },
            )
            val host = if (bodyToActionsGapDp == 0) DialogLayout(sheet.context, ::acceptsInput)
                else SpacedContentHost(sheet.context, bounded, bodyToActionsGapDp, ::availableHeight)
            host.addView(bounded, LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
            // The inner layout owns both ScrollViews and the footer. Keep the outer sheet body bounded.
            sheet.setContent(host, Space(sheet.context), listOf(bindInput(host)), scrollable = false)
        } else {
            sheet.setContentWithPinnedActions(
                body, actions, listOf(bindInput(sheetBody)), listOf(bindInput(sheetActions)),
            )
        }
        sheet.show()
    }

    private fun bindInput(layout: DialogLayout): NativeViewPointerHitLayout {
        val node = NativeAndroidInteropNode(layout, layout.nativeInteropRequests)
        inputBindings.add(node)
        return sheet.contentContext.hit(layout, listOf(node), minimumTouchTarget = Size.Zero)
    }

    fun setTitle(title: String) {
        if (closed || this.title == title) return
        this.title = title
        sheet.bind(title, ::completeDismissal)
    }

    /** An accepted animated exit must not resurrect a canceled local draft on recreation. */
    internal val isDismissalPending: Boolean
        get() = !closed && !sheet.acceptsContentActions

    fun requestDismiss() {
        if (admitsDismissal()) sheet.requestAnimatedDismiss()
    }

    fun setDismissalAllowed(allowed: Boolean) {
        if (closed || dismissalAllowed == allowed) return
        dismissalAllowed = allowed
        sheet.refreshDismissalAdmission()
    }

    /** Observe keys before dispatch reaches a focused child (or the neutral sheet root). */
    fun onKeyInput(onInput: () -> Unit) {
        sheet.setOnKeyListener { _, _, event ->
            if (acceptsInput() && event.action == KeyEvent.ACTION_DOWN) onInput()
            false
        }
    }

    internal fun bindTheme(theme: ReverbTheme) {
        if (closed) return
        if (sheetStyle == null) {
            sheet.bindReverbTheme(theme)
        } else {
            sheet.updateStyle(sheetStyle.invoke())
            sheet.updateStatusBarProtection(ReverbDesign.statusBarProtection(anchorContext, theme))
        }
    }

    internal fun contains(view: View): Boolean {
        var current: View? = view
        while (current != null) {
            if (current === header || current === body || current === actions) return true
            current = current.parent as? View
        }
        return false
    }

    private fun acceptsInput() = !closed && ui.isTopDialog(this) && sheet.acceptsContentActions

    private fun admitsDismissal() = !closed && dismissalAllowed && ui.isTopDialog(this)

    private fun completeDismissal() {
        if (!admitsDismissal()) return
        val callback = onDismiss
        close()
        callback()
    }

    override fun close() {
        if (closed) return
        closed = true
        minimumMeasuredBodyHeight = null
        onDismiss = {}
        sheet.setOnKeyListener(null)
        var failure = closePreservingPrimaryFailure(null) { ui.removeDialog(this) }
        failure = closePreservingPrimaryFailure(failure, sheet::dismiss)
        for (binding in inputBindings) failure = closePreservingPrimaryFailure(failure, binding::close)
        inputBindings.clear()
        failure = closePreservingPrimaryFailure(failure) { ui.release(header) }
        failure = closePreservingPrimaryFailure(failure) { ui.release(body) }
        failure = closePreservingPrimaryFailure(failure) { ui.release(actions) }
        header.removeAllViews()
        body.removeAllViews()
        actions.removeAllViews()
        failure?.let { throw it }
    }

    /** Spacing for the app's review, not another scroll container or footer layout. */
    private inner class SpacedContentHost(
        context: Context,
        private val bounded: NativeBoundedDialogContentLayout,
        preferredGapDp: Int,
        private val availableHeight: () -> Int,
    ) : DialogLayout(context, ::acceptsInput) {
        private val density = context.resources.displayMetrics.density
        private val preferred = (preferredGapDp * density).roundToInt()
        private val inset = (NativeScreenSpacing.CONTROL_GAP_DP * density).roundToInt()

        override fun onMeasure(widthSpec: Int, heightSpec: Int) {
            val width = (MeasureSpec.getSize(widthSpec) - paddingLeft - paddingRight).coerceAtLeast(0)
            val params = bounded.layoutParams as LinearLayout.LayoutParams
            // The sheet has already inset this host. Put only the bounded child's empty gutters
            // outside it; keep its vertical inset and the minimum space reserved above the footer.
            val exactWidth = MeasureSpec.getMode(widthSpec) == MeasureSpec.EXACTLY
            val bodyViewport = body.parent as View
            val footerViewport = actions.parent as View
            var outset = if (exactWidth && width > 0) inset else 0
            while (true) {
                params.leftMargin = -outset
                params.rightMargin = -outset
                if (exactWidth && bounded.measuredWidth != width + 2 * outset) {
                    // View.measure can restore a container's size without measuring its children
                    // until layout. Both height reservations below need the *current* width now:
                    // measure the footer content and visit the body's heading rows in this pass.
                    footerViewport.forceLayout()
                    body.forceLayout()
                    bodyViewport.forceLayout()
                    bounded.forceLayout()
                }
                super.onMeasure(widthSpec, heightSpec)
                if (outset == 0) break
                // The shared layout can shrink its gutters on a narrow window. Use the actual
                // scrollport widths rather than copying its breakpoint or allowing clipped input.
                val overflow = maxOf(bodyViewport.measuredWidth, footerViewport.measuredWidth) - width
                if (overflow <= 0) break
                outset = (outset - (overflow + 1) / 2).coerceAtLeast(0)
            }
            val floor = minimumMeasuredBodyHeight?.invoke() ?: 0
            // The sole bounded child has no vertical margins or weight. Its offered height can change even
            // when neither control changes (window/IME or a fixed-height caller).
            val spec = ViewGroup.getChildMeasureSpec(heightSpec, paddingTop + paddingBottom, bounded.layoutParams.height)
            val limit = if (MeasureSpec.getMode(spec) == MeasureSpec.UNSPECIFIED) availableHeight()
                else MeasureSpec.getSize(spec)
            val current = actions.paddingTop
            val controlsHeight = actions.measuredHeight - current
            // Keep the natural footer, the original bounded-layout inset and the taller title first.
            // A clipped/scrolling footer never acquires a leading blank scroll region.
            val spare = limit - header.measuredHeight - controlsHeight - inset - maxOf(inset, floor)
            val gap = if (floor > 0 && actions.childCount > 0) spare.coerceIn(0, preferred) else 0
            if (gap != current) {
                actions.setPadding(actions.paddingLeft, gap, actions.paddingRight, actions.paddingBottom)
                (actions.parent as View).forceLayout()
                bounded.forceLayout()
                super.onMeasure(widthSpec, heightSpec)
            }
        }
    }

    /** The sheet owns pointer phases. These retained children use Android dispatch within a phase. */
    private open class DialogLayout(context: Context, private val active: () -> Boolean) :
        LinearLayout(context), NativeAndroidInteropHost, NativeSurfaceInputAdmission {
        override val nativeInteropRequests = NativeAndroidInteropRequests()

        init {
            orientation = VERTICAL
            importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        }

        override fun admitsSurfaceInput(descendant: View) = active()

        override fun requestDisallowInterceptTouchEvent(disallowIntercept: Boolean) {
            nativeInteropRequests.request(disallowIntercept)
            super.requestDisallowInterceptTouchEvent(disallowIntercept)
        }

        override fun dispatchTouchEvent(event: MotionEvent): Boolean =
            (active() || event.actionMasked == MotionEvent.ACTION_CANCEL) && super.dispatchTouchEvent(event)

        override fun dispatchKeyEvent(event: KeyEvent): Boolean = active() && super.dispatchKeyEvent(event)

        override fun addChildrenForAccessibility(outChildren: ArrayList<View>) {
            if (active()) super.addChildrenForAccessibility(outChildren)
        }
    }
}
