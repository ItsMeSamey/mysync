package com.smallthingz.centeral.network

/** Bounded observation of one default Network. Initial baseline callbacks are
 * compared with the captured snapshot, not counted as network transitions.
 * N and P are retained immutable identity/property snapshots (Network/LinkProperties). */
internal class EndpointDnsUnderlaySelection<N : Any, P : Any> {
    private var available: N? = null
    private var lastLost: N? = null
    private var capability: Pair<N, Boolean>? = null
    private var properties: Pair<N, P>? = null
    private var selected: Pair<N, P>? = null
    private var closed = false
    private var invalid = false
    @Volatile private var open = false

    private fun invalidate(): Boolean {
        if (closed || invalid) return false
        invalid = true; open = false
        return true
    }
    @Synchronized fun available(network: N): Boolean {
        if (closed) return false
        val changed = (available != null && available != network) || selected?.first?.let { it != network } == true
        available = network
        return if (changed) invalidate() else false
    }
    @Synchronized fun lost(network: N): Boolean {
        if (closed) return false
        lastLost = network
        return if (available == network || selected?.first == network) invalidate() else false
    }
    @Synchronized fun capabilities(network: N, ordinary: Boolean): Boolean {
        if (closed) return false
        if (available == null || available == network) capability = network to ordinary
        return if (selected?.first == network && !ordinary) invalidate() else false
    }
    @Synchronized fun properties(network: N, snapshot: P): Boolean {
        if (closed) return false
        if (available == null || available == network) properties = network to snapshot
        return if (selected?.let { it.first == network && it.second != snapshot } == true) invalidate() else false
    }
    @Synchronized fun select(network: N, snapshot: P) {
        check(selected == null && !closed && !invalid) { "The original DNS underlay cannot be selected again" }
        check(available == null || available == network) { "The default network changed during DNS setup" }
        check(lastLost != network) { "The selected default network was lost" }
        check(capability?.let { it.first == network && it.second } != false) { "The default network capability changed during DNS setup" }
        check(properties?.let { it.first == network && it.second == snapshot } != false) { "The default network properties changed during DNS setup" }
        selected = network to snapshot
        open = true
    }
    @Synchronized fun network(): N = checkNotNull(selected).first
    @Synchronized fun matches(network: N?, snapshot: P?, ordinary: Boolean): Boolean =
        open && !closed && !invalid && ordinary && selected?.let { it.first == network && it.second == snapshot } == true
    fun isOpen(): Boolean = open
    @Synchronized fun stop(): Boolean = invalidate()
    @Synchronized fun close() { closed = true; open = false }
    @Synchronized fun isClosed(): Boolean = closed
}
