package com.smallthingz.centeral

internal fun localPermissionDisplayId(value: String): String = buildString {
    append('"')
    var start = 0
    while (start < value.length) {
        val codePoint = value.codePointAt(start)
        val end = start + Character.charCount(codePoint)
        when {
            codePoint == '"'.code || codePoint == '\\'.code -> append('\\').append(value[start])
            Character.isISOControl(codePoint) || Character.getType(codePoint) == Character.FORMAT.toInt() -> {
                // Classify the whole character, but keep the existing four-digit UTF-16 escape syntax.
                for (i in start until end) append("\\u").append(value[i].code.toString(16).padStart(4, '0'))
            }
            else -> append(value, start, end)
        }
        start = end
    }
    append('"')
}

internal fun sharingShortIds(ids: List<String>): Map<String, String> {
    val previews = ids.associateWith(::compactSharingId)
    val counts = previews.values.groupingBy { it }.eachCount()
    return previews.mapValues { (id, preview) ->
        localPermissionDisplayId(if (counts.getValue(preview) > 1) id else preview)
    }
}

private fun compactSharingId(id: String): String {
    if (id.length <= 24) return id
    // Keep up to ten UTF-16 units per end without cutting a character in half.
    val edge = 10
    val headEnd = if (Character.isSurrogatePair(id[edge - 1], id[edge])) edge - 1 else edge
    val tail = id.length - edge
    val tailStart = if (Character.isSurrogatePair(id[tail - 1], id[tail])) tail + 1 else tail
    return id.substring(0, headEnd) + "..." + id.substring(tailStart)
}
