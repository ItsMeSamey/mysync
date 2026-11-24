package com.smallthingz.centeral.desktop

/** Limits are shared with the native input protocol; no encoded text is logged. */
internal fun validDesktopTextPacket(text: String): Boolean {
    if (text.isEmpty() || text.length > 256) return false
    var count = 0
    var bytes = 0
    var index = 0
    while (index < text.length) {
        val code = validCodePointAt(text, index) ?: return false
        if (code < 0x20 || code in 0x7f..0x9f) return false
        count++
        bytes += utf8Bytes(code)
        if (count > 128 || bytes > 512) return false
        index += Character.charCount(code)
    }
    return true
}

/**
 * A commit is admitted atomically as a bounded batch. Newline and Tab use key
 * events; Unicode is never guessed into a keyboard scan code.
 */
internal fun desktopTextEvents(text: String): List<DesktopInputEvent>? {
    if (text.length > 2048) return null
    val result = mutableListOf<DesktopInputEvent>()
    val chunk = StringBuilder()
    var chunkScalars = 0
    var chunkBytes = 0
    var totalScalars = 0
    var totalBytes = 0
    var index = 0
    fun flush() {
        if (chunk.isNotEmpty()) result.add(DesktopInputEvent.CommittedText(chunk.toString()))
        chunk.setLength(0)
        chunkScalars = 0
        chunkBytes = 0
    }
    while (index < text.length) {
        val code = validCodePointAt(text, index) ?: return null
        index += Character.charCount(code)
        totalScalars++
        totalBytes += utf8Bytes(code)
        if (totalScalars > 1024 || totalBytes > 4096) return null
        if (code == 0x0a || code == 0x0d || code == 0x09) {
            flush()
            if (code == 0x0d && index < text.length && text[index].code == 0x0a) index++
            val key = if (code == 0x09) 15 else 28
            result.add(DesktopInputEvent.Key(key, DesktopInputEdge.Pressed))
            result.add(DesktopInputEvent.Key(key, DesktopInputEdge.Released))
        } else {
            if (code < 0x20 || code in 0x7f..0x9f) return null
            val size = utf8Bytes(code)
            if (chunkScalars == 128 || chunkBytes + size > 512) flush()
            chunk.appendCodePoint(code)
            chunkScalars++
            chunkBytes += size
        }
        if (result.size > 32) return null
    }
    flush()
    return result.takeIf { it.size <= 32 }
}

internal fun validCodePointAt(text: String, index: Int): Int? {
    val first = text[index]
    if (Character.isHighSurrogate(first)) {
        if (index + 1 >= text.length || !Character.isLowSurrogate(text[index + 1])) return null
        return Character.toCodePoint(first, text[index + 1])
    }
    if (Character.isLowSurrogate(first)) return null
    return first.code
}

private fun utf8Bytes(code: Int): Int = when {
    code <= 0x7f -> 1
    code <= 0x7ff -> 2
    code <= 0xffff -> 3
    else -> 4
}
