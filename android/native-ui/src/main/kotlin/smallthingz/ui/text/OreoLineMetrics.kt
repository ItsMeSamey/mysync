package smallthingz.ui.text

import android.graphics.Paint
import android.graphics.Rect
import android.os.Build
import android.text.SpannableString
import android.text.Spanned
import android.text.StaticLayout
import android.text.TextPaint
import android.text.style.LineHeightSpan
import android.text.style.MetricAffectingSpan
import android.text.style.ReplacementSpan

/** O/O-MR1 have no fallback-font line-spacing switch. Only their StaticLayout gets
 * a span: Android still breaks, positions and draws the original UTF-16 text. */
internal object OreoLineMetrics {
    fun enablePlatformFallback(builder: StaticLayout.Builder) {
        if (Build.VERSION.SDK_INT >= 28) builder.setUseLineSpacingFromFallbacks(true)
    }

    fun prepare(value: CharSequence, paint: TextPaint, minimum: Boolean = false): CharSequence {
        if (Build.VERSION.SDK_INT >= 28 || value.isEmpty()) return value
        val styled = SpannableString(value)
        val metrics = value as? Spanned
        val ink = Ink(value.toString(), paint, metrics?.takeIf {
            it.nextSpanTransition(-1, value.length, MetricAffectingSpan::class.java) < value.length
        }, minimum)
        val flags = Spanned.SPAN_EXCLUSIVE_EXCLUSIVE
        // Supply natural line extents before any authored line-height policy.
        styled.setSpan(ink, 0, value.length, flags or Spanned.SPAN_PRIORITY)
        if (minimum) {
            // The authored minimum span may reuse the first line's metrics. It
            // must not shrink a later line with taller glyphs or replacements.
            styled.setSpan(LineHeightSpan { _, _, _, _, _, fm ->
                fm.ascent = minOf(fm.ascent, ink.ascent)
                fm.descent = maxOf(fm.descent, ink.descent)
                fm.top = minOf(fm.top, fm.ascent)
                fm.bottom = maxOf(fm.bottom, fm.descent)
            }, 0, value.length, flags)
        }
        return styled
    }

    private class Ink(
        val string: String, val paint: TextPaint, val spans: Spanned?, val minimum: Boolean,
    ) : LineHeightSpan {
        private val bounds = Rect()
        private val scratch = if (spans != null) TextPaint() else null
        var ascent = 0
        var descent = 0

        override fun chooseHeight(text: CharSequence, start: Int, end: Int,
                                  spanstartv: Int, v: Int, fm: Paint.FontMetricsInt) {
            // A hard line break has no ink. Do not ask Paint to draw a newline.
            val limit = if (end > start && string[end - 1] == '\n') end - 1 else end
            var from = start
            while (from < limit) {
                val to = spans?.nextSpanTransition(from, limit, MetricAffectingSpan::class.java) ?: limit
                var selected = paint
                var replaced = false
                if (spans != null) {
                    val active = spans.getSpans(from, to, MetricAffectingSpan::class.java)
                    if (active.isNotEmpty()) {
                        val work = scratch!!
                        work.set(paint)
                        for (span in active) {
                            if (spans.getSpanStart(span) == spans.getSpanEnd(span)) continue
                            if (span is ReplacementSpan) { replaced = true; break }
                            span.updateMeasureState(work)
                        }
                        selected = work
                    }
                }
                // StaticLayout already obtained the ReplacementSpan's declared
                // metrics. Measuring its backing characters (or asking it for
                // its size again) would give the wrong glyphs or duplicate work.
                if (!replaced && !(to == from + 1 && string[from] == '\u200B')) {
                    selected.getTextBounds(string, from, to, bounds)
                    if (!bounds.isEmpty) {
                        fm.ascent = minOf(fm.ascent, bounds.top + selected.baselineShift)
                        fm.descent = maxOf(fm.descent, bounds.bottom + selected.baselineShift)
                    }
                }
                from = to
            }
            fm.top = minOf(fm.top, fm.ascent)
            fm.bottom = maxOf(fm.bottom, fm.descent)
            if (minimum) { ascent = fm.ascent; descent = fm.descent }
        }
    }
}
