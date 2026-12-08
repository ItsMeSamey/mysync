package com.smallthingz.centeral

internal fun localPermissionDisplayId(value: String): String = buildString {
    append('"')
    for (character in value) when {
        character == '"' || character == '\\' -> { append('\\'); append(character) }
        character.isISOControl() || Character.getType(character) == Character.FORMAT.toInt() -> {
            append("\\u"); append(character.code.toString(16).padStart(4, '0'))
        }
        else -> append(character)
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
