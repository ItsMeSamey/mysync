package com.smallthingz.centeral

import android.app.Instrumentation
import android.content.Context
import android.graphics.Rect
import android.os.SystemClock
import android.view.View
import android.view.ViewGroup
import android.widget.TextView
import kotlin.math.roundToInt
import smallthingz.ui.text.view.ParagraphView

internal fun Context.physicalDp(value: Int): Int = (value * resources.displayMetrics.density).roundToInt()

internal fun <T> Instrumentation.physicalMain(action: () -> T): T {
    var result: Result<T>? = null
    runOnMainSync { result = runCatching(action) }
    return checkNotNull(result).getOrThrow()
}

internal fun Instrumentation.waitForPhysicalLayout(
    description: String,
    timeoutMillis: Long = 8_000,
    ready: () -> Boolean,
) {
    val deadline = SystemClock.uptimeMillis() + timeoutMillis
    do {
        if (physicalMain(ready)) return
        SystemClock.sleep(32)
    } while (SystemClock.uptimeMillis() < deadline)
    error("Fixture did not settle: $description")
}

internal fun View.physicalViews(): Sequence<View> = sequence {
    if (!isAttachedToWindow || !isShown) return@sequence
    yield(this@physicalViews)
    val group = this@physicalViews as? ViewGroup ?: return@sequence
    for (index in 0 until group.childCount) yieldAll(group.getChildAt(index).physicalViews())
}

internal fun View.physicalBounds(): Rect {
    val location = IntArray(2).also(::getLocationOnScreen)
    return Rect(location[0], location[1], location[0] + width, location[1] + height)
}

internal fun View.physicalVisibleBounds(): Rect {
    val rect = Rect()
    if (!getLocalVisibleRect(rect)) return Rect()
    val bounds = physicalBounds()
    // The local rectangle uses the view's content origin, including its own scroll.
    rect.offset(bounds.left - scrollX, bounds.top - scrollY)
    return rect
}

internal fun View.physicalWholeWithin(viewport: View, touchTarget: Boolean = false): Boolean {
    if (!isAttachedToWindow || !isShown) return false
    val bounds = physicalBounds()
    if (bounds.isEmpty || !viewport.physicalVisibleBounds().contains(bounds) ||
        physicalVisibleBounds() != bounds) return false
    val minimum = if (touchTarget) context.physicalDp(48) else 1
    return bounds.width() >= minimum && bounds.height() >= minimum
}

internal fun View.physicalText(): String? = when (this) {
    is ParagraphView -> getText()
    is TextView -> text.toString()
    else -> null
}

/** Read the layout actually drawn by the widget, including its last character and clipped lines. */
internal fun View.physicalTextFits(expected: String): Boolean {
    if (physicalText() != expected || isLayoutRequested || width == 0 || height == 0) return false
    return when (this) {
        is ParagraphView -> {
            val paragraph = currentParagraph ?: return false
            val contentWidth = width - paddingLeft - paddingRight
            val contentHeight = height - paddingTop - paddingBottom
            !paragraph.didExceedMaxLines && paragraph.lineCount > 0 &&
                paragraph.getLineEnd(paragraph.lineCount - 1) == expected.length &&
                (0 until paragraph.lineCount).all { line ->
                    !paragraph.isLineEllipsized(line) && paragraph.getLineLeft(line) >= -.5f &&
                        paragraph.getLineRight(line) <= contentWidth + .5f &&
                        paragraph.getLineTop(line) >= -.5f && paragraph.getLineBottom(line) <= contentHeight + .5f
                }
        }
        is TextView -> {
            val drawn = layout ?: return false
            val contentWidth = width - compoundPaddingLeft - compoundPaddingRight
            val contentHeight = height - extendedPaddingTop - extendedPaddingBottom
            drawn.text.toString() == expected && drawn.lineCount > 0 &&
                drawn.getLineEnd(drawn.lineCount - 1) == expected.length &&
                (0 until drawn.lineCount).all { line ->
                    drawn.getEllipsisCount(line) == 0 && drawn.getLineLeft(line) >= -.5f &&
                        drawn.getLineRight(line) <= contentWidth + .5f &&
                        drawn.getLineTop(line) >= 0 && drawn.getLineBottom(line) <= contentHeight
                }
        }
        else -> false
    }
}
