package com.smallthingz.centeral.desktop

import java.util.ArrayDeque

/** One ordered control queue, bounded before any work is posted to the native worker. */
internal class DesktopInputQueue(
    private val owner: DesktopStreamOwner,
    private val capacity: Int = 64,
    private val maxBytes: Int = 256 * 1024,
) {
    private data class Pending(val event: DesktopInputEvent, val bytes: Int)
    private val pending = ArrayDeque<Pending>()
    private var accepting = true
    private var epoch = 0L
    private var closurePacketTaken = false

    init { require(capacity > 0 && maxBytes > 0) }

    @Synchronized
    fun offer(expectedOwner: DesktopStreamOwner, events: List<DesktopInputEvent>): Boolean {
        if (!accepting || expectedOwner != owner || events.isEmpty() || events.size > 32) return false
        val pauses = events.size == 1 && events.single() == DesktopInputEvent.ReleaseAll
        if (events.any { it == DesktopInputEvent.ReleaseAll } && !pauses) return false
        val candidate = if (pauses) ArrayDeque<Pending>() else ArrayDeque(pending)
        for (event in events) {
            val bytes = runCatching { event.toWireJson().toString().toByteArray(Charsets.UTF_8).size }
                .getOrNull() ?: return false
            if (bytes > 16 * 1024) return false
            if (event is DesktopInputEvent.PointerMove && candidate.peekLast()?.event is DesktopInputEvent.PointerMove) {
                candidate.removeLast()
            }
            candidate.addLast(Pending(event, bytes))
        }
        // Reserve one slot for an explicit release even at ordinary queue capacity.
        val extraRelease = candidate.peekLast()?.event == DesktopInputEvent.ReleaseAll
        if (candidate.size > capacity + (if (extraRelease) 1 else 0) ||
            candidate.sumOf { it.bytes.toLong() } > maxBytes + (if (extraRelease) 64 else 0)
        ) return false
        pending.clear()
        pending.addAll(candidate)
        if (pauses) epoch++
        return true
    }

    @Synchronized
    fun poll(): DesktopQueuedInput? {
        val event = pending.pollFirst()?.event ?: return null
        return DesktopQueuedInput(epoch, event.toWireJson().toString())
    }

    @Synchronized
    fun epoch(): Long = epoch

    /** Unissued actions have no sequence yet. Only the final release crosses Stop. */
    @Synchronized
    fun closePacket(): String? {
        accepting = false
        pending.clear()
        epoch++
        if (closurePacketTaken) return null
        closurePacketTaken = true
        return DesktopInputEvent.ReleaseAll.toWireJson().toString()
    }

    @Synchronized
    fun closeWithoutTransport() {
        accepting = false
        pending.clear()
    }

    @Synchronized
    fun size(): Int = pending.size

}

/** Rust is the only wire sequence owner; epoch fences local, unissued work only. */
internal data class DesktopQueuedInput(val epoch: Long, val payload: String)
