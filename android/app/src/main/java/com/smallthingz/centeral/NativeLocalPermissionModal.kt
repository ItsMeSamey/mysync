package com.smallthingz.centeral

import android.content.Context
import android.view.MotionEvent
import android.view.View
import android.widget.FrameLayout
import android.widget.Space
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import smallthingz.ui.common.NativeSurfaceInputAdmission
import smallthingz.ui.components.NativeBoundedDialogContentLayout
import smallthingz.ui.geometry.Size
import smallthingz.ui.input.NativeAndroidInteropHost
import smallthingz.ui.input.NativeAndroidInteropRequests
import smallthingz.ui.input.phase.NativeAndroidInteropNode
import smallthingz.ui.reverb.bindReverbTheme
import smallthingz.ui.reverb.createReverbActionSheet

/** A review pins app identity and current draft totals above the scrolling permission editor. */
internal class NativeLocalPermissionModal(
    private val ui: CenteralNativeUi,
    onDismiss: () -> Unit,
) : AutoCloseable {
    private var closed = false
    private var dismissalAllowed = true
    private val anchor = ui.activity.window.decorView
    val header = NativeLocalContent(ui, gapDp = 4)
    val body = NativeLocalContent(ui, gapDp = 10)
    val actions = NativeLocalContent(ui, gapDp = 6)
    private val sheet = createReverbActionSheet(anchor, ui.environment.theme, "App permissions") {
        if (!closed && dismissalAllowed) {
            close()
            onDismiss()
        }
    }
    private val host = InputHost(sheet.context) { !closed && sheet.acceptsContentActions }
    private val input = NativeAndroidInteropNode(host, host.nativeInteropRequests)
    private val palette = ui.observePalette { sheet.bindReverbTheme(ui.environment.theme) }

    init {
        val margin = (8 * ui.environment.textDensity.density + .5f).toInt()
        val content = NativeBoundedDialogContentLayout(sheet.context, body.view, actions.view,
            contentInsetDp = 8, availableHeight = { anchor.height }, header = header.view)
        body.view.setPaddingRelative(0, margin, 0, margin)
        actions.view.setPaddingRelative(0, margin, 0, margin)
        host.addView(content, FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT))
        sheet.setAnimateCloseButton(true)
        sheet.setDismissalAdmission { !closed && dismissalAllowed }
        sheet.setContent(host, Space(sheet.context), listOf(sheet.contentContext.hit(host, listOf(input),
            minimumTouchTarget = Size.Zero)))
        try {
            sheet.show()
        } catch (failure: Throwable) {
            runCatching(::close).exceptionOrNull()?.let(failure::addSuppressed)
            throw failure
        }
    }

    fun setDismissalAllowed(allowed: Boolean) {
        if (dismissalAllowed == allowed) return
        dismissalAllowed = allowed
        sheet.refreshDismissalAdmission()
    }

    fun requestDismiss() {
        if (!closed && dismissalAllowed) sheet.requestAnimatedDismiss()
    }

    override fun close() {
        if (closed) return
        closed = true
        try {
            sheet.dismiss()
        } finally {
            input.close()
            palette.close()
            header.close()
            body.close()
            actions.close()
        }
    }

    private class InputHost(context: Context, private val acceptsInput: () -> Boolean) :
        FrameLayout(context), NativeAndroidInteropHost, NativeSurfaceInputAdmission {
        override val nativeInteropRequests = NativeAndroidInteropRequests()

        init { importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO }

        override fun admitsSurfaceInput(descendant: View): Boolean = acceptsInput()

        override fun requestDisallowInterceptTouchEvent(disallowIntercept: Boolean) {
            nativeInteropRequests.request(disallowIntercept)
            super.requestDisallowInterceptTouchEvent(disallowIntercept)
        }

        override fun dispatchTouchEvent(event: MotionEvent): Boolean =
            (acceptsInput() || event.actionMasked == MotionEvent.ACTION_CANCEL) && super.dispatchTouchEvent(event)
    }
}
