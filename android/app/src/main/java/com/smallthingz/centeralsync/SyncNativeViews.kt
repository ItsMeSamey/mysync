package com.smallthingz.centeralsync

import android.content.Context
import android.text.TextUtils
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import smallthingz.ui.components.NativeChip
import android.widget.FrameLayout
import android.widget.LinearLayout
import smallthingz.ui.components.NativeIndeterminateLinearProgress
import smallthingz.ui.components.NativeModalWindowRuntime
import smallthingz.ui.interaction.view.readCachedAnimatorDurationScale
import android.widget.ScrollView
import androidx.core.view.ViewCompat
import com.smallthingz.centeralsync.ui.theme.SyncTheme
import smallthingz.ui.components.NativeButtonRecipe
import smallthingz.ui.components.NativeButtonInputPolicy
import smallthingz.ui.components.NativeDialogActionLayout
import smallthingz.ui.components.forDialogAction
import smallthingz.ui.components.NativeButtonTouchTarget
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeText
import smallthingz.ui.components.NativeTextRole
import smallthingz.ui.components.NativeTextStyle
import smallthingz.ui.controls.textSurfaceRange
import smallthingz.ui.gallery.GalleryPlatformScrollIndicator
import kotlin.math.roundToInt

internal fun Context.dp(value: Int) = (resources.displayMetrics.density * value).roundToInt()

/** Reconcile by domain identity before moving children. Stable rows keep Android focus, text
 * selection, input connections and the scroll anchor during snapshots and progress updates. */
internal class SyncRows(val theme: SyncTheme, inset: Int = 0,
    private val sharingLayout: SharingChooserLayout? = null,
) : LinearLayout(theme.context), AutoCloseable {
    private val rows = mutableMapOf<String, View>()
    private val actionRevisions = mutableMapOf<String, Any?>()
    private val order = linkedSetOf<String>()
    private data class InlineResult(val stamp: NativeText, val detail: NativeText, val fullStamp: String)
    private var inlineResult: InlineResult? = null

    init {
        orientation = VERTICAL
        val pad = context.dp(inset)
        setPadding(pad, pad, pad, pad)
    }

    fun update(content: SyncRows.() -> Unit) {
        order.clear()
        inlineResult = null
        content()
        sharingLayout?.let { placement ->
            var first = true
            for (key in order) {
                placement.place(rows.getValue(key), first)
                first = false
            }
        }
        // Binding is complete. Skip reconciliation only for the exact mounted roster.
        val count = order.size
        if (rows.size == count && childCount == count) {
            var index = 0
            for (key in order) {
                if (rows[key] !== getChildAt(index)) break
                index++
            }
            if (index == count) return
        }
        val obsolete = rows.keys - order
        obsolete.forEach { key ->
            val row = rows.remove(key)!!
            actionRevisions.remove(key)
            removeView(row)
            release(row)
        }
        val orderedRows = order.map(rows::getValue)
        for ((index, row) in orderedRows.withIndex()) {
            // Insert in place: a new status or folder must not move every retained row after it.
            if (row.parent == null) {
                if (sharingLayout != null) addView(row, index) // Use the params placed above.
                else addView(row, index, LayoutParams(MATCH_PARENT, WRAP_CONTENT).apply {
                    topMargin = context.dp(4)
                })
            }
        }
        // The desired prefix can stay in place even when displaced rows precede it.
        // Moving only the remaining suffix to the end puts that prefix at the front.
        var firstMove = 0
        for (index in 0 until childCount) {
            if (firstMove < orderedRows.size && getChildAt(index) === orderedRows[firstMove]) firstMove++
        }
        if (firstMove == orderedRows.size) return
        // Reorder the tail in place so focus and input connections stay on their existing views.
        for (index in firstMove until orderedRows.size) {
            val row = orderedRows[index]
            if (row !== getChildAt(childCount - 1)) bringChildToFront(row)
        }
    }

    @Suppress("UNCHECKED_CAST")
    fun <V : View> retain(key: String, create: () -> V): V {
        check(order.add(key)) { "Duplicate sync row $key" }
        return rows.getOrPut(key) { create().also { it.tag = key } } as V
    }

    fun label(key: String, value: String, title: Boolean = false, selectable: Boolean = false,
              error: Boolean = false, live: Boolean = false, maxLines: Int = Int.MAX_VALUE,
              deferText: Boolean = false): NativeText {
        val text = retain("text:$key") {
            NativeText(context, theme.colors.pageControls,
                if (title) NativeTextStyle(20f, 26f, 600) else NativeTextStyle(14f, 20f),
                if (title) NativeTextRole.CONTENT else NativeTextRole.MUTED).apply {
                setTextIsSelectable(selectable)
                ViewCompat.setAccessibilityHeading(this, title)
                if (live || error) accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
                if (error) setTextColor(theme.colors.error)
            }
        }
        if (text.maxLines != maxLines) text.maxLines = maxLines
        text.ellipsize = TextUtils.TruncateAt.END.takeIf { maxLines != Int.MAX_VALUE }
        text.applyPalette(theme.colors.pageControls)
        if (error) text.setTextColor(theme.colors.error)
        if (!deferText && !TextUtils.equals(text.text, value)) text.text = value
        return text
    }

    fun fitResult(stamp: NativeText?, fullStamp: String, detail: NativeText, canCombine: Boolean) {
        if (stamp == null) {
            detail.visibility = View.VISIBLE
            return
        }
        // The retained label can already contain the combined text; keep its raw value separate.
        inlineResult = if (canCombine) InlineResult(stamp, detail, fullStamp) else null
        // A snapshot can rebind the timestamp without changing the card's measured dimensions.
        if (canCombine && width > 0) fitInlineResult(width)
        else {
            if (!TextUtils.equals(stamp.text, fullStamp)) stamp.text = fullStamp
            detail.visibility = View.VISIBLE
        }
    }

    private fun fitInlineResult(cardWidth: Int) {
        val result = inlineResult ?: return
        val stamp = result.stamp
        val candidate = "${result.fullStamp} · No changes"
        val available = cardWidth - paddingLeft - paddingRight - stamp.compoundPaddingLeft - stamp.compoundPaddingRight
        val fits = android.text.Layout.getDesiredWidth(candidate, stamp.paint) <= available
        val value = if (fits) candidate else result.fullStamp
        if (!TextUtils.equals(stamp.text, value)) stamp.text = value
        result.detail.visibility = if (fits) View.GONE else View.VISIBLE
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        fitInlineResult(MeasureSpec.getSize(widthMeasureSpec))
        super.onMeasure(widthMeasureSpec, heightMeasureSpec)
    }

    fun action(key: String, label: String, enabled: Boolean = true,
               recipe: NativeButtonRecipe = theme.appearance.buttons.text,
               description: String = label, expanded: Boolean? = null,
               revisionKey: Any? = null, click: () -> Unit): View {
        val rowKey = "action:$key"
        // Publish the input revision before bind(), independently of callers' View.tag values.
        actionRevisions[rowKey] = revisionKey
        val target = retain(rowKey) {
            lateinit var button: NativeMaterialButtonView
            val policy = NativeButtonInputPolicy(revisionKey = { actionRevisions[rowKey] ?: button })
            theme.buttonTarget(recipe, policy).also { button = it.button }
        }
        target.button.apply {
            if (!TextUtils.equals(contentDescription, description)) contentDescription = description
            if (expanded != null) ViewCompat.setStateDescription(this, if (expanded) "Expanded" else "Collapsed")
            bind(label, enabled, theme.colors.buttonPalette, onClick = click)
        }
        return target.button
    }

    fun toggle(key: String, label: String, id: String, checked: Boolean, enabled: Boolean, change: (Boolean) -> Unit) {
        retain("check:$key") { NativeChip(context, theme.colors.settingsControls) }.apply {
            applyPalette(theme.colors.settingsControls)
            bind(label, checked, enabled)
            contentDescription = "$label, group ID $id"
            onCheckedChange = change
        }
    }

    fun progress() {
        retain("progress") { SyncProgress(theme) }.bindColors(theme.colors.primary,
            theme.colors.secondaryContainer, theme.density.density)
    }

    fun card(key: String, content: SyncRows.() -> Unit) {
        retain("card:$key") { SyncCard(theme) }.bind(content)
    }

    private fun release(view: View) {
        when (view) {
            is NativeButtonTouchTarget -> view.button.close()
            is AutoCloseable -> view.close()
        }
    }

    override fun close() {
        removeAllViews()
        rows.values.forEach(::release)
        rows.clear()
        actionRevisions.clear()
        order.clear()
    }
}

private class SyncProgress(theme: SyncTheme, private val runtime: NativeModalWindowRuntime = NativeModalWindowRuntime(theme.context)) :
    NativeIndeterminateLinearProgress(theme.context, theme.colors.primary, theme.colors.secondaryContainer,
        theme.density.density, runtime.frames, runtime.scope, { readCachedAnimatorDurationScale(theme.context) }),
    AutoCloseable {
    override fun onVisibilityAggregated(isVisible: Boolean) {
        super.onVisibilityAggregated(isVisible)
        runtime.setStarted(isVisible)
    }

    override fun close() = runtime.close()
}

private class SyncCard(private val theme: SyncTheme) : FrameLayout(theme.context), AutoCloseable {
    val rows = SyncRows(theme, 12)
    private val recipe = theme.appearance.groupSurfaces.settingsGroup
    private val group = recipe.create(context)
    private var colors = theme.colors
    init {
        group.addRow(rows)
        recipe.bindImmediately(group, theme.colors)
        addView(group)
    }

    fun bind(content: SyncRows.() -> Unit) {
        if (colors != theme.colors) {
            colors = theme.colors
            recipe.bind(group, colors)
        }
        rows.update(content)
    }

    override fun close() = rows.close()
}

internal class SyncScroll(theme: SyncTheme, content: View, private val limitToThird: Boolean = false) : ScrollView(theme.context), AutoCloseable {
    private val indicator = GalleryPlatformScrollIndicator(this, { theme.colors.pageControls },
        { textSurfaceRange(theme.colors.background) }, { theme.appearance.scrollIndicator })

    init {
        val gutter = theme.appearance.scrollIndicator.contentGutterPx(theme.density.density)
        setPadding(0, 0, gutter, 0)
        addView(content)
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val bound = if (limitToThird && MeasureSpec.getMode(heightMeasureSpec) != MeasureSpec.UNSPECIFIED)
            MeasureSpec.makeMeasureSpec(MeasureSpec.getSize(heightMeasureSpec) / 3, MeasureSpec.AT_MOST)
        else heightMeasureSpec
        super.onMeasure(widthMeasureSpec, bound)
    }

    override fun close() = indicator.close()
}

// The wrapper expands finger input. Accessibility reports the button's own visible bounds.
private fun SyncTheme.buttonTarget(recipe: NativeButtonRecipe,
                                   inputPolicy: NativeButtonInputPolicy = NativeButtonInputPolicy()): NativeButtonTouchTarget {
    val surface = recipe.surface.copy(minimumHeightDp = maxOf(recipe.surface.minimumHeightDp, recipe.minimumTouchTargetDp))
    return NativeButtonTouchTarget(NativeMaterialButtonView(context, recipe.copy(surface = surface), density, fonts,
        inputPolicy = inputPolicy) {})
}

internal data class SyncAction(val label: String, val enabled: Boolean = true,
                              val description: String = label, val click: () -> Unit)

internal fun SyncRows.actions(key: String, first: SyncAction, second: SyncAction, primarySecond: Boolean = true) {
    retain("pair:$key") { SyncActionPair(theme) }.bind(first, second, primarySecond)
}

internal class SyncActionPair(private val theme: SyncTheme, toolbar: Boolean = false, private val onInput: (() -> Unit)? = null) :
    FrameLayout(theme.context), AutoCloseable {
    private fun target(recipe: NativeButtonRecipe) = theme.buttonTarget(recipe.forDialogAction())
    private val first = target(theme.appearance.buttons.neutralText)
    private val second = target(theme.appearance.buttons.filled.copy(quietPaint = theme.appearance.buttons.tonal.enabledPaint))
    override fun dispatchTouchEvent(event: MotionEvent): Boolean {
        if (event.actionMasked == MotionEvent.ACTION_DOWN) onInput?.invoke()
        return super.dispatchTouchEvent(event)
    }

    override fun dispatchGenericMotionEvent(event: MotionEvent): Boolean {
        if (event.actionMasked == MotionEvent.ACTION_SCROLL) onInput?.invoke()
        return super.dispatchGenericMotionEvent(event)
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (event.action == KeyEvent.ACTION_DOWN) onInput?.invoke()
        return super.dispatchKeyEvent(event)
    }

    init {
        if (toolbar) {
            val gap = context.dp(smallthingz.ui.components.NativeScreenSpacing.CONTROL_GAP_DP)
            val row = object : LinearLayout(context) {
                override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
                    val stack = if (MeasureSpec.getMode(widthMeasureSpec) == MeasureSpec.UNSPECIFIED) false else {
                        val minimum = context.dp(48)
                        val required = maxOf(first.button.preferredWidth(false), minimum) +
                            maxOf(second.button.preferredWidth(false), minimum) + gap
                        required > MeasureSpec.getSize(widthMeasureSpec)
                    }
                    orientation = if (stack) VERTICAL else HORIZONTAL
                    val direction = layoutDirection
                    (second.layoutParams as LinearLayout.LayoutParams).apply {
                        marginStart = if (stack) 0 else gap
                        topMargin = if (stack) gap else 0
                        resolveLayoutDirection(direction)
                    }
                    super.onMeasure(widthMeasureSpec, heightMeasureSpec)
                }
            }.apply {
                gravity = android.view.Gravity.CENTER_VERTICAL or android.view.Gravity.END
                isBaselineAligned = false
                addView(first, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
                addView(second, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
            }
            addView(row, FrameLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT, android.view.Gravity.CENTER_VERTICAL or android.view.Gravity.END))
        } else addView(NativeDialogActionLayout(first, second))
    }

    fun bind(a: SyncAction, b: SyncAction, primarySecond: Boolean) {
        fun bind(target: NativeButtonTouchTarget, action: SyncAction) {
            target.button.contentDescription = action.description
            target.button.bind(action.label, action.enabled, theme.colors.buttonPalette,
                emphasized = target !== second || primarySecond, onClick = action.click)
        }
        bind(first, a)
        bind(second, b)
    }

    override fun close() {
        first.button.close()
        second.button.close()
    }
}
