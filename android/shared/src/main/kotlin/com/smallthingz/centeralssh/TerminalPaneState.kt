package com.smallthingz.centeralssh

/** Retains the previous transcript until its replacement receives remote bytes. */
internal data class TerminalPaneState(
    val visible: LocalForward? = null,
    val candidate: LocalForward? = null,
    val visibleClosed: Boolean = false,
    val candidateReady: Boolean = false,
) {
    val displayed: LocalForward? get() = if (candidateReady) candidate else visible
    val displayedClosed: Boolean get() = !candidateReady && visibleClosed

    fun initial(forward: LocalForward): TerminalPaneState =
        if (visible == null && candidate == null) copy(visible = forward) else this

    fun offer(forward: LocalForward): TerminalPaneState =
        if (visible != null && visibleClosed && candidate == null && visible.id != forward.id) {
            copy(candidate = forward)
        } else this

    /** Local readiness allows input, but does not prove that the remote shell opened. */
    fun established(forwardId: String): TerminalPaneState =
        if (candidate?.id == forwardId && !candidateReady) copy(candidateReady = true) else this

    fun outputReceived(forwardId: String): TerminalPaneState =
        if (candidate?.id == forwardId) {
            copy(visible = candidate, candidate = null, visibleClosed = false, candidateReady = false)
        } else this

    fun ended(forwardId: String): TerminalPaneState = when {
        candidate?.id == forwardId -> copy(candidate = null, candidateReady = false)
        visible?.id == forwardId && !visibleClosed -> copy(visibleClosed = true)
        else -> this
    }

    fun clear(): TerminalPaneState = TerminalPaneState()
}
