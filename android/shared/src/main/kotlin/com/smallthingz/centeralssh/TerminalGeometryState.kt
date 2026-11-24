package com.smallthingz.centeralssh

/** Main-thread geometry ownership survives an inactive retained WebView without losing its latest grid. */
internal class TerminalGeometryState(private val send: (TerminalSize) -> Boolean) : AutoCloseable {
    private var latest: TerminalSize? = null
    private var accepted: TerminalSize? = null
    private var started = false
    private var active = false
    private var closed = false

    /** Hello owns this initial grid; subsequent changes are ordered after its Ready response. */
    fun started(initial: TerminalSize) {
        if (closed || started) return
        started = true
        accepted = initial
        if (latest == null) latest = initial
        flush()
    }

    fun update(size: TerminalSize) {
        if (closed) return
        latest = size
        flush()
    }

    fun setActive(value: Boolean) {
        if (closed) return
        active = value
        flush()
    }

    private fun flush() {
        val size = latest ?: return
        if (!closed && started && active && size != accepted && send(size)) accepted = size
    }

    override fun close() {
        closed = true
        latest = null
    }
}
