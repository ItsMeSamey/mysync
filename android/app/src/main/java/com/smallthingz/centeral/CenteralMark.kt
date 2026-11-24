package com.smallthingz.centeral

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.size
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.TextUnit
import androidx.compose.ui.unit.dp

/** Decorative counterpart of the desktop mark, in the former monogram's line-height slot. */
@Composable
internal fun CenteralMark(lineHeight: TextUnit, modifier: Modifier = Modifier) {
    val side = with(LocalDensity.current) {
        if (lineHeight.isSp) lineHeight.toDp() else 32.dp
    }
    val ink = MaterialTheme.colorScheme.onSurface
    val accent = MaterialTheme.colorScheme.primary
    // Canvas adds neither a redundant spoken label nor an interactive/focus target.
    Canvas(modifier.size(side)) {
        val edge = size.minDimension
        val origin = Offset((size.width - edge) / 2f, (size.height - edge) / 2f)
        val corner = edge * 0.27f
        val stroke = 1.dp.toPx().coerceAtMost(edge)
        drawRoundRect(
            color = accent.copy(alpha = 0.04f),
            topLeft = origin,
            size = Size(edge, edge),
            cornerRadius = CornerRadius(corner),
        )
        drawRoundRect(
            color = ink.copy(alpha = 0.45f),
            topLeft = origin + Offset(stroke / 2f, stroke / 2f),
            size = Size(edge - stroke, edge - stroke),
            cornerRadius = CornerRadius((corner - stroke / 2f).coerceAtLeast(0f)),
            style = Stroke(stroke),
        )
        drawCircle(
            color = ink,
            radius = edge * 0.10f,
            center = origin + Offset(edge * 0.295f, edge / 2f),
        )
        drawCircle(
            color = ink,
            radius = edge * 0.145f,
            center = origin + Offset(edge * 0.66f, edge / 2f),
        )
    }
}
