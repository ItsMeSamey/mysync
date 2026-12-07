package com.smallthingz.centeral

import android.view.View
import android.view.ViewTreeObserver
import smallthingz.ui.scroll.NativeVerticalViewport

private fun View.dialogViewport(): NativeVerticalViewport? =
    generateSequence(parent as? View) { it.parent as? View }
        .filterIsInstance<NativeVerticalViewport>().firstOrNull()

internal fun View.mainRootDialogScrollPosition(): Int? =
    dialogViewport()?.takeIf { it.isLaidOut && it.state.viewportSize > 0 }?.saveScrollPosition()

internal fun View.restoreMainRootDialogScroll(position: Int) = MainRootDialogScrollRestore(this, position)

/** A recreated sheet gets one scroll restoration once its new viewport has measured the bound content. */
internal class MainRootDialogScrollRestore(
    private val body: View,
    position: Int,
) : AutoCloseable, ViewTreeObserver.OnPreDrawListener {
    var pendingPosition: Int? = position.coerceAtLeast(0)
        private set
    private val observer = body.viewTreeObserver
    private val initialValue = body.dialogViewport()?.state?.value

    init {
        observer.addOnPreDrawListener(this)
        if (body.isAttachedToWindow && body.isLaidOut && !body.isLayoutRequested) onPreDraw()
    }

    override fun onPreDraw(): Boolean {
        val requested = pendingPosition ?: return true
        val viewport = body.dialogViewport() ?: return true
        if (!viewport.isLaidOut || viewport.isLayoutRequested || viewport.state.viewportSize == 0) return true
        close()
        val state = viewport.state
        // A scroll made after the new sheet was bound owns its position.
        if (initialValue != null && state.value != initialValue) return true
        val destination = requested.coerceAtMost(state.maxValue)
        state.scrollBy((destination - state.value).toFloat())
        return true
    }

    override fun close() {
        if (pendingPosition == null) return
        pendingPosition = null
        val current = if (observer.isAlive) observer else body.viewTreeObserver
        if (current.isAlive) current.removeOnPreDrawListener(this)
    }
}
