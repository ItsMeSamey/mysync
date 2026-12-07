package com.smallthingz.centeral.nativeui

import android.graphics.Rect
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.FrameLayout
import android.widget.ScrollView
import smallthingz.ui.controls.textSurfaceRange
import smallthingz.ui.gallery.GalleryPlatformScrollIndicator
import smallthingz.ui.reverb.ReverbEnvironment
import smallthingz.ui.scroll.nativeIsAutomaticFocusRectangle

/** Android owns scroll input and focused-descendant visibility. Kotlin-UI owns the indicator. */
internal class CenteralNativeScroll(
    content: View,
    initialScrollPosition: Int,
    initialEnvironment: ReverbEnvironment,
) : FrameLayout(content.context), AutoCloseable {
    private var pendingPosition = initialScrollPosition.coerceAtLeast(0).takeIf { it != 0 }
    private var environment = initialEnvironment
    private var gutter = 0
    private var closed = false

    val viewport: ScrollView = object : ScrollView(context) {
        override fun requestChildRectangleOnScreen(
            child: View, rectangle: Rect, immediate: Boolean, source: Int,
        ): Boolean {
            // Match Kotlin-UI's Android 16 focus guard. ScrollView's requestChildFocus
            // already reveals the full target; View.onFocusChanged can follow it with
            // undefined getLocalVisibleRect output when the target is offscreen.
            if (source == View.RECTANGLE_ON_SCREEN_REQUEST_SOURCE_INPUT_FOCUS &&
                nativeIsAutomaticFocusRectangle(this)
            ) return true
            return super.requestChildRectangleOnScreen(child, rectangle, immediate)
        }

        override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
            super.onLayout(changed, left, top, right, bottom)
            applyPendingPosition()
        }
    }

    private val indicator = GalleryPlatformScrollIndicator(
        viewport,
        { environment.palette.pageControls },
        { textSurfaceRange(environment.palette.background) },
        { environment.appearance.scrollIndicator },
    )

    init {
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        viewport.isFillViewport = true
        viewport.isSaveEnabled = false
        viewport.clipToPadding = true
        viewport.addView(content, LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        addView(viewport, LayoutParams(MATCH_PARENT, MATCH_PARENT))
    }

    internal fun bindTheme(next: ReverbEnvironment) {
        if (closed) return
        environment = next
        setIndicatorGutter(next.appearance.scrollIndicator.contentGutterPx(viewport.resources.displayMetrics.density))
        indicator.refresh()
    }

    val scrollPosition: Int get() = pendingPosition ?: viewport.scrollY

    fun scrollToPosition(y: Int) {
        pendingPosition = y.coerceAtLeast(0)
        if (viewport.isLaidOut && !viewport.isLayoutRequested) applyPendingPosition()
    }

    fun saveScrollPosition(): Int = scrollPosition

    override fun close() {
        if (closed) return
        closed = true
        indicator.close()
        setIndicatorGutter(0)
    }

    private fun setIndicatorGutter(next: Int) {
        if (next == gutter) return
        val contentRight = (viewport.paddingRight - gutter).coerceAtLeast(0)
        viewport.setPadding(viewport.paddingLeft, viewport.paddingTop, contentRight + next, viewport.paddingBottom)
        gutter = next
    }

    private fun applyPendingPosition() {
        val y = pendingPosition ?: return
        pendingPosition = null
        viewport.scrollTo(0, y)
    }
}
