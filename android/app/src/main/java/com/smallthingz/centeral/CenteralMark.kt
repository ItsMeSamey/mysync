package com.smallthingz.centeral

import android.content.Context
import android.content.res.Configuration
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.view.View
import androidx.core.graphics.ColorUtils
import smallthingz.ui.components.NativeColorScheme
import smallthingz.ui.unit.Density
import smallthingz.ui.unit.TextUnit
import smallthingz.ui.unit.dp
import kotlin.math.min

/** Decorative Centeral mark, drawn in the current window palette. */
internal class CenteralMark(
    context: Context,
    private var palette: NativeColorScheme,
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

    private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val bounds = RectF()

    init {
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        isFocusable = false
    }

    fun bind(palette: NativeColorScheme) {
        this.palette = palette
        invalidate()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        if (slot is Slot.Welcome) requestLayout()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        if (slot !is Slot.Welcome) return super.onMeasure(widthMeasureSpec, heightMeasureSpec)
        val side = slot.preferredSide(context)
        setMeasuredDimension(resolveSize(side, widthMeasureSpec), resolveSize(side, heightMeasureSpec))
    }

    override fun onDraw(canvas: Canvas) {
        val edge = min(width, height)
        val side = if (slot is Slot.Welcome) edge.toFloat() else edge * .78f
        if (side <= 0f) return
        val left = (width - side) / 2
        val top = (height - side) / 2
        val radius = side * .27f
        bounds.set(left, top, left + side, top + side)
        paint.style = Paint.Style.FILL
        paint.color = ColorUtils.setAlphaComponent(palette.primary, 10)
        canvas.drawRoundRect(bounds, radius, radius, paint)
        paint.strokeWidth = min(resources.displayMetrics.density, side)
        val halfStroke = paint.strokeWidth / 2f
        bounds.inset(halfStroke, halfStroke)
        val strokeRadius = if (slot is Slot.Welcome) (radius - halfStroke).coerceAtLeast(0f) else radius
        paint.style = Paint.Style.STROKE
        paint.color = ColorUtils.setAlphaComponent(palette.onSurface, 115)
        canvas.drawRoundRect(bounds, strokeRadius, strokeRadius, paint)
        paint.style = Paint.Style.FILL
        paint.color = palette.onSurface
        canvas.drawCircle(left + side * .295f, height / 2f, side * .10f, paint)
        canvas.drawCircle(left + side * .66f, height / 2f, side * .145f, paint)
    }
}
