package com.smallthingz.centeralssh

import org.json.JSONObject

/** Effective host colors and type metrics; terminal glyphs remain monospaced. */
internal data class TerminalAppearance(
    val background: Int,
    val foreground: Int,
    val accent: Int,
    val selection: Int,
    val dark: Boolean,
    val fontSize: Float,
    val lineHeight: Float,
    val fontWeight: Int,
) {
    init {
        require(fontSize.isFinite() && fontSize > 0f)
        require(lineHeight.isFinite() && lineHeight >= 1f)
        require(fontWeight in 100..900)
    }

    fun json(): String = JSONObject().apply {
        put("background", color(background))
        put("foreground", color(foreground))
        put("accent", color(accent))
        put("selection", color(selection))
        put("dark", dark)
        put("fontSize", fontSize)
        put("lineHeight", lineHeight)
        put("fontWeight", fontWeight)
    }.toString()

    private fun color(value: Int) = "#" + (value and 0xffffff).toString(16).padStart(6, '0')
}

/** Main-thread delivery survives normal stream EOF; only renderer/owner disposal closes it. */
internal class TerminalAppearanceDelivery(private val apply: (TerminalAppearance) -> Unit) : AutoCloseable {
    private var latest: TerminalAppearance? = null
    private var ready = false
    private var closed = false

    fun update(value: TerminalAppearance) {
        if (closed || latest == value) return
        latest = value
        if (ready) apply(value)
    }

    fun pageReady() {
        if (closed || ready) return
        ready = true
        latest?.let(apply)
    }

    override fun close() {
        closed = true
        latest = null
    }
}
