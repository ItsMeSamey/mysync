package com.smallthingz.centeral

import android.content.Context
import android.content.res.Configuration
import android.graphics.Canvas
import android.view.View
import com.smallthingz.centeral.R
import smallthingz.ui.components.NativeColorScheme
import smallthingz.ui.unit.Density
import smallthingz.ui.unit.TextUnit
import smallthingz.ui.unit.dp
import kotlin.math.min

/** Decorative mark using the actual adaptive launcher drawable and system mask. */
internal class CenteralMark(
    context: Context,
    @Suppress("UNUSED_PARAMETER") palette: NativeColorScheme,
    private val slot: Slot = Slot.Toolbar,
) : View(context) {
    sealed interface Slot {
        object Toolbar : Slot
        class Welcome(private val lineHeight: TextUnit) : Slot {
            private var localDensity: Density? = null
            private var sidePx = 0

            fun preferredSide(context: Context): Int {
                val resources = context.resources
                val cached = localDensity
                if (cached == null || cached.density != resources.displayMetrics.density ||
                    cached.fontScale != resources.configuration.fontScale) {
                    val current = Density(context)
                    sidePx = with(current) { (if (lineHeight.isSp) lineHeight.toDp() else 32.dp).roundToPx() }
                    localDensity = current
                }
                return sidePx
            }
        }
    }

    private var icon = requireNotNull(context.getDrawable(R.mipmap.ic_launcher)).mutate()

    init {
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        isFocusable = false
    }

    fun bind(@Suppress("UNUSED_PARAMETER") palette: NativeColorScheme) {
        invalidate()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        icon = requireNotNull(context.getDrawable(R.mipmap.ic_launcher)).mutate()
        invalidate()
        if (slot is Slot.Welcome) requestLayout()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        if (slot !is Slot.Welcome) return super.onMeasure(widthMeasureSpec, heightMeasureSpec)
        val side = slot.preferredSide(context)
        setMeasuredDimension(resolveSize(side, widthMeasureSpec), resolveSize(side, heightMeasureSpec))
    }

    override fun onDraw(canvas: Canvas) {
        val edge = min(width, height)
        val side = if (slot is Slot.Welcome) edge else (edge * .78f).toInt()
        if (side <= 0) return
        val left = (width - side) / 2
        val top = (height - side) / 2
        icon.setBounds(left, top, left + side, top + side)
        icon.draw(canvas)
    }
}
