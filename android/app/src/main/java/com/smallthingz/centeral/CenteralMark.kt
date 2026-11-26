package com.smallthingz.centeral

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.view.View
import androidx.core.graphics.ColorUtils
import smallthingz.ui.components.NativeColorScheme
import kotlin.math.min

/** Decorative Centeral mark, drawn in the current window palette. */
internal class CenteralMark(context: Context, private var palette: NativeColorScheme) : View(context) {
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

    override fun onDraw(canvas: Canvas) {
        val side = min(width, height) * .78f
        if (side <= 0f) return
        val left = (width - side) / 2
        val top = (height - side) / 2
        val radius = side * .27f
        bounds.set(left, top, left + side, top + side)
        paint.style = Paint.Style.FILL
        paint.color = ColorUtils.setAlphaComponent(palette.primary, 10)
        canvas.drawRoundRect(bounds, radius, radius, paint)
        paint.strokeWidth = min(resources.displayMetrics.density, side)
        bounds.inset(paint.strokeWidth / 2, paint.strokeWidth / 2)
        paint.style = Paint.Style.STROKE
        paint.color = ColorUtils.setAlphaComponent(palette.onSurface, 115)
        canvas.drawRoundRect(bounds, radius, radius, paint)
        paint.style = Paint.Style.FILL
        paint.color = palette.onSurface
        canvas.drawCircle(left + side * .295f, height / 2f, side * .10f, paint)
        canvas.drawCircle(left + side * .66f, height / 2f, side * .145f, paint)
    }
}
