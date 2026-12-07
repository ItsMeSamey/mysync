package com.smallthingz.centeral

import android.app.Instrumentation
import android.graphics.Rect
import android.os.SystemClock
import android.view.ActionMode
import android.view.Gravity
import android.view.InputDevice
import android.view.Menu
import android.view.MenuItem
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.textclassifier.TextClassifier
import android.widget.ScrollView
import android.widget.TextView

/** Capture only the Copy action from the real TextView selection menu. */
private class PhysicalAddressSelection(private val text: TextView) : ActionMode.Callback, AutoCloseable {
    private val priorCallback = text.customSelectionActionModeCallback
    private val priorClassifier = text.textClassifier
    private var active: ActionMode? = null
    var copied: String? = null
        private set
    var writes = 0
        private set
    var menuRequests = 0
        private set

    init {
        text.setTextClassifier(TextClassifier.NO_OP)
        text.customSelectionActionModeCallback = this
    }

    override fun onCreateActionMode(mode: ActionMode, menu: Menu): Boolean {
        menuRequests++
        active = mode
        return true
    }

    override fun onPrepareActionMode(mode: ActionMode, menu: Menu) = false

    override fun onActionItemClicked(mode: ActionMode, item: MenuItem): Boolean {
        if (item.itemId != android.R.id.copy) return false
        val start = minOf(text.selectionStart, text.selectionEnd)
        val end = maxOf(text.selectionStart, text.selectionEnd)
        check(start >= 0 && end > start)
        copied = text.text.subSequence(start, end).toString()
        writes++
        mode.finish()
        return true
    }

    override fun onDestroyActionMode(mode: ActionMode) {
        if (active === mode) active = null
    }

    fun offered(id: Int) = active?.menu?.findItem(id)?.let { it.isEnabled && it.isVisible } == true

    fun invoke(id: Int) {
        check(offered(id))
        check(checkNotNull(active).menu.performIdentifierAction(id, Menu.FLAG_PERFORM_NO_CLOSE))
    }

    override fun close() {
        try {
            active?.finish()
        } finally {
            text.customSelectionActionModeCallback = priorCallback
            text.setTextClassifier(priorClassifier)
        }
    }
}

private data class GlyphPlacement(
    val view: TextView,
    val scrollY: Int,
    val bounds: Rect,
    val viewport: Rect,
    val windowX: Float,
    val windowY: Float,
)

internal fun Instrumentation.checkPhysicalSelectedCopy(
    activity: PhysicalLayoutActivity,
    viewport: ScrollView,
    label: String,
    value: String,
    find: (String) -> View?,
) {
    fun sample(): GlyphPlacement? {
        if (!activity.hasWindowFocus()) return null
        val heading = find(label) ?: return null
        val text = find(value) as? TextView ?: return null
        check(text.isTextSelectable && text.physicalText() == value)
        val bounds = text.physicalBounds()
        if (heading.physicalBounds().bottom > bounds.top || !text.physicalWholeWithin(viewport)) return null
        val layout = text.layout ?: return null
        if (text.isLayoutRequested || layout.lineCount == 0) return null

        val line = layout.getLineForOffset(0)
        val x = text.compoundPaddingLeft + (layout.getPrimaryHorizontal(0) + layout.getPrimaryHorizontal(1)) / 2f
        val extraHeight = (text.height - text.extendedPaddingTop - text.extendedPaddingBottom - layout.height).coerceAtLeast(0)
        val verticalOffset = when (text.gravity and Gravity.VERTICAL_GRAVITY_MASK) {
            Gravity.BOTTOM -> extraHeight
            Gravity.CENTER_VERTICAL -> extraHeight / 2
            else -> 0
        }
        val y = text.extendedPaddingTop + verticalOffset + (layout.getLineTop(line) + layout.getLineBottom(line)) / 2f
        val visible = viewport.physicalVisibleBounds()
        val screenX = (bounds.left + x).toInt()
        val screenY = (bounds.top + y).toInt()
        if (!bounds.contains(screenX, screenY) || !visible.contains(screenX, screenY)) return null
        val location = IntArray(2).also(text::getLocationInWindow)
        return GlyphPlacement(text, viewport.scrollY, bounds, visible, location[0] + x, location[1] + y)
    }

    var previous: GlyphPlacement? = null
    var stableSamples = 0
    waitForPhysicalLayout("stable visible $label glyph") {
        val current = sample()
        stableSamples = if (current != null && current == previous) stableSamples + 1 else 0
        previous = current
        stableSamples >= 2
    }
    val settled = checkNotNull(previous)
    val selection = physicalMain { PhysicalAddressSelection(settled.view) }
    try {
        val down = SystemClock.uptimeMillis()
        val finger = MotionEvent.PointerProperties().apply {
            id = 0
            toolType = MotionEvent.TOOL_TYPE_FINGER
        }
        val position = MotionEvent.PointerCoords().apply {
            x = settled.windowX
            y = settled.windowY
            pressure = 1f
            size = 1f
        }
        fun touch(action: Int): Boolean = physicalMain {
            if (action != MotionEvent.ACTION_CANCEL) check(activity.hasWindowFocus())
            if (action == MotionEvent.ACTION_DOWN) check(sample() == settled) { "$label moved before touch: $settled" }
            val event = MotionEvent.obtain(down, SystemClock.uptimeMillis(), action, 1, arrayOf(finger),
                arrayOf(position), 0, 0, 1f, 1f, 0, 0, InputDevice.SOURCE_TOUCHSCREEN, 0)
            try {
                activity.dispatchTouchEvent(event)
            } finally {
                event.recycle()
            }
        }
        check(touch(MotionEvent.ACTION_DOWN)) { "Fixture window declined touch-down for $label at $settled" }
        val upHandled = try {
            SystemClock.sleep(ViewConfiguration.getLongPressTimeout() + 180L)
            touch(MotionEvent.ACTION_UP)
        } catch (failure: Throwable) {
            runCatching { touch(MotionEvent.ACTION_CANCEL) }
            throw failure
        }
        val heldMillis = SystemClock.uptimeMillis() - down
        try {
            waitForPhysicalLayout("selection offers Copy for $label") { selection.offered(android.R.id.copy) }
        } catch (failure: IllegalStateException) {
            val state = physicalMain { "menuRequests=${selection.menuRequests} scrollY=${viewport.scrollY} now=${sample()}" }
            throw IllegalStateException("$label gesture: $settled heldMs=$heldMillis upHandled=$upHandled $state", failure)
        }
        physicalMain {
            if (selection.offered(android.R.id.selectAll)) selection.invoke(android.R.id.selectAll)
        }
        waitForPhysicalLayout("the full $label is selected and offers Copy") {
            val start = settled.view.selectionStart
            val end = settled.view.selectionEnd
            minOf(start, end) == 0 && maxOf(start, end) == value.length &&
                selection.offered(android.R.id.copy)
        }
        physicalMain {
            selection.invoke(android.R.id.copy)
            check(selection.writes == 1 && selection.copied == value) { "Copy did not deliver the full $label" }
        }
    } finally {
        physicalMain { selection.close() }
    }
}
