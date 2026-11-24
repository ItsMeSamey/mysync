package com.smallthingz.centeralssh

import androidx.compose.runtime.mutableStateOf

internal class RecoveredTerminalDraft(val candidateId: String, val text: String)

/** Exact, already-bounded input owned by one pane; recovery never submits these actions. */
internal data class TerminalPendingSnapshot(
    val entries: List<TerminalPendingInput>,
    val retainedDraft: String?,
) {
    val isEmpty: Boolean get() = entries.isEmpty() && retainedDraft.isNullOrEmpty()

    /** The retired pane cannot prove delivery of its outstanding action or retry queued input. */
    fun interrupted(): TerminalPendingSnapshot = copy(entries = entries.map { entry ->
        entry.copy(status = when (entry.status) {
            TerminalPendingStatus.Queued -> TerminalPendingStatus.Rejected
            TerminalPendingStatus.Dispatched -> TerminalPendingStatus.Unknown
            TerminalPendingStatus.Rejected, TerminalPendingStatus.Unknown -> entry.status
        }, canRetry = false)
    })
}

internal class RecoveredTerminalPendingInput(val candidateId: String, val snapshot: TerminalPendingSnapshot)

internal data class TerminalDraftPreview(val text: String, val truncated: Boolean, val bytes: Int)

internal fun terminalDraftPreview(text: String): TerminalDraftPreview {
    var end = 0
    var characters = 0
    while (end < text.length && characters < 256) {
        end += if (Character.isHighSurrogate(text[end]) && end + 1 < text.length &&
            Character.isLowSurrogate(text[end + 1])) 2 else 1
        characters++
    }
    return TerminalDraftPreview(text.substring(0, end), end < text.length, text.encodeToByteArray().size)
}

internal interface TerminalPaneResource : AutoCloseable {
    val unsentCommand: String get() = ""
    val pendingSnapshot: TerminalPendingSnapshot? get() = null
    fun start()
}

internal data class TerminalPaneCallbacks(
    val established: () -> Unit,
    val firstOutput: () -> Unit,
    val failed: (TerminalViewFailure) -> Unit,
    val ended: (String?) -> Unit,
)

/** Activity-independent outgoing state. Only explicit close/access loss/owner clearing disposes it. */
internal class TerminalScreenState(
    open: (HostRecord) -> LocalForward,
    release: (LocalForward) -> Unit,
    dispatch: (() -> Unit) -> Unit,
    private val createPane: (LocalForward, TerminalPaneCallbacks) -> TerminalPaneResource,
) : AutoCloseable {
    val hosts = mutableStateOf<List<HostRecord>>(emptyList())
    val selected = mutableStateOf<HostRecord?>(null)
    val loading = mutableStateOf(true)
    val error = mutableStateOf<String?>(null)
    val discoveryError = mutableStateOf<String?>(null)
    // Feedback can be dismissed independently; only current discovery restores Connect.
    private val discoverySucceeded = mutableStateOf(false)
    val canConnect: Boolean
        get() = discoverySucceeded.value && !closed && !loading.value && panes.value.displayed == null
    val feedbackError: String?
        get() {
            val action = error.value
            val discovery = discoveryError.value
            return when {
                action == null -> discovery
                discovery == null || discovery == action -> action
                else -> "$action\n\n$discovery"
            }
        }
    val panes = mutableStateOf(TerminalPaneState())
    // One copyable recovery record; resolve it explicitly before admitting another candidate.
    // Never used to initialize or submit a replacement command.
    val failedReconnectDraft = mutableStateOf<RecoveredTerminalDraft?>(null)
    val failedReconnectInput = mutableStateOf<RecoveredTerminalPendingInput?>(null)
    private var closed = false
    private val resources = mutableMapOf<String, TerminalPaneResource>()
    private val connections = TerminalConnectionOwner(
        open, release, dispatch,
        // The owner dispatches and checks the initiating attempt immediately before this callback.
        releaseFailure = { failure ->
            if (!closed) {
                error.value = "Remote cleanup could not be confirmed. Check the remote host before connecting again. " +
                    "Reconnect starts a new session and does not retry cleanup. " +
                    "Details: ${failure.message ?: failure.javaClass.simpleName}"
            }
        },
    )

    fun clearFeedback() {
        error.value = null
        discoveryError.value = null
    }

    fun beginDiscovery() {
        discoverySucceeded.value = false
        loading.value = true
        discoveryError.value = null
    }

    fun completeDiscovery(result: Result<List<HostRecord>>) {
        result.onSuccess {
            hosts.value = it
            discoverySucceeded.value = true
            discoveryError.value = null
        }.onFailure {
            discoverySucceeded.value = false
            discoveryError.value = it.message ?: "Could not discover remote shells"
        }
        loading.value = false
    }

    fun resetDiscovery() {
        discoverySucceeded.value = false
        hosts.value = emptyList()
    }

    fun resource(id: String): TerminalPaneResource = checkNotNull(resources[id])

    private fun display(next: TerminalPaneState): Boolean {
        val forwards = listOfNotNull(next.visible, next.candidate)
        val added = mutableMapOf<String, TerminalPaneResource>()
        try {
            forwards.filter { it.id !in resources }.forEach { forward ->
                added[forward.id] = createPane(forward, TerminalPaneCallbacks(
                    established = { established(forward.id) },
                    firstOutput = { firstOutput(forward.id) },
                    failed = { viewFailed(forward.id, it) },
                    ended = { ended(forward.id, it) },
                ))
            }
        } catch (failure: Exception) {
            added.values.forEach { it.close() }
            connections.disconnect()
            loading.value = false
            error.value = failure.message ?: "Could not start the terminal"
            if (panes.value.visible == null) selected.value = null
            return false
        }
        resources.putAll(added)
        panes.value = next
        val keep = forwards.map { it.id }.toSet()
        resources.keys.filter { it !in keep }.forEach { resources.remove(it)?.close() }
        // Startup can fail synchronously; callbacks must see the admitted identity first.
        added.forEach { (id, resource) -> if (!closed && resources[id] === resource) resource.start() }
        return true
    }

    fun connect(host: HostRecord): Boolean {
        if (!canConnect || host !in hosts.value) return false
        if (!connections.connect(host) { result ->
            result.onSuccess { display(panes.value.initial(it)) }.onFailure {
                error.value = it.message ?: "Could not open the shell"
                selected.value = null
            }
            loading.value = false
        }) return false
        selected.value = host
        loading.value = true
        clearFeedback()
        return true
    }

    fun reconnect(forwardId: String): Boolean {
        val host = selected.value ?: return false
        if (closed || loading.value || failedReconnectDraft.value != null || failedReconnectInput.value != null ||
            panes.value.candidate != null || panes.value.visible?.id != forwardId || !panes.value.visibleClosed ||
            resources[forwardId]?.pendingSnapshot?.isEmpty == false) return false
        if (!connections.connect(host) { result ->
            if (failedReconnectDraft.value != null || failedReconnectInput.value != null || panes.value.candidate != null ||
                panes.value.visible?.id != forwardId || !panes.value.visibleClosed ||
                resources[forwardId]?.pendingSnapshot?.isEmpty == false) {
                result.getOrNull()?.let { connections.disconnectIfCurrent(it.id) }
                loading.value = false
                return@connect
            }
            result.onSuccess { candidate ->
                val next = panes.value.offer(candidate)
                if (next.candidate?.id == candidate.id) display(next)
                else {
                    connections.disconnectIfCurrent(candidate.id)
                    loading.value = false
                    error.value = "Could not start a new terminal. Tap Reconnect to try again."
                }
            }.onFailure {
                loading.value = false
                error.value = it.message ?: "Could not reconnect to the shell"
            }
        }) return false
        loading.value = true
        clearFeedback()
        return true
    }

    private fun established(id: String) {
        if (closed) return
        val next = panes.value.established(id)
        if (next === panes.value) return
        display(next)
        loading.value = false
        clearFeedback()
    }

    private fun firstOutput(id: String) {
        if (!closed) {
            val next = panes.value.outputReceived(id)
            if (next !== panes.value) display(next)
        }
    }

    private fun viewFailed(id: String, failure: TerminalViewFailure) {
        if (closed) return
        val wasDisplayed = panes.value.displayed?.id == id
        ended(id, failure.message)
        // EOF already marked the pane closed, but loss of its retained display is new information.
        // A hidden history pane must not overwrite the visible candidate's error/status.
        if (failure.reason == TerminalViewFailureReason.RENDERER && wasDisplayed &&
            panes.value.displayed?.id == id) {
            error.value = failure.message
        }
    }

    private fun ended(id: String, failure: String?) {
        if (closed) return
        val candidate = panes.value.candidate?.id == id
        val next = panes.value.ended(id)
        if (next === panes.value) return
        if (candidate && panes.value.displayed?.id == id) {
            resources[id]?.unsentCommand?.takeIf { it.isNotEmpty() }?.let { draft ->
                failedReconnectDraft.value = RecoveredTerminalDraft(id, draft)
            }
            resources[id]?.pendingSnapshot?.takeUnless { it.isEmpty }?.let { snapshot ->
                failedReconnectInput.value = RecoveredTerminalPendingInput(id, snapshot.interrupted())
            }
        }
        connections.disconnectIfCurrent(id)
        display(next)
        loading.value = false
        // Recovery instructions belong to the live draft card, not a stale terminal error.
        error.value = failure ?: if (candidate) "The connection closed before remote output arrived." else null
    }

    fun isCurrentRecoveredDraft(forwardId: String, draft: RecoveredTerminalDraft): Boolean =
        !closed && !loading.value && panes.value.visible?.id == forwardId &&
            panes.value.visibleClosed && panes.value.candidate == null &&
            failedReconnectDraft.value === draft

    fun discardRecoveredDraft(forwardId: String, draft: RecoveredTerminalDraft): Boolean {
        if (!isCurrentRecoveredDraft(forwardId, draft)) return false
        failedReconnectDraft.value = null
        return true
    }

    fun isCurrentRecoveredInput(forwardId: String, input: RecoveredTerminalPendingInput): Boolean =
        !closed && !loading.value && panes.value.visible?.id == forwardId &&
            panes.value.visibleClosed && panes.value.candidate == null && failedReconnectInput.value === input

    fun discardRecoveredInput(forwardId: String, input: RecoveredTerminalPendingInput): Boolean {
        if (!isCurrentRecoveredInput(forwardId, input)) return false
        failedReconnectInput.value = null
        return true
    }

    /** Pause new admission while retaining the already displayed transcript and its unsent draft. */
    fun suspendPendingOpen() {
        if (closed) return
        val current = panes.value
        val candidate = current.candidate
        if (candidate != null && !current.candidateReady) {
            connections.disconnectIfCurrent(candidate.id)
            display(current.ended(candidate.id))
            loading.value = false
        } else if (candidate == null && loading.value &&
            (current.visible == null || current.visibleClosed)) {
            // Also revokes an accepted forward whose completion is still queued for the UI.
            connections.disconnect()
            if (current.visible == null) selected.value = null
            loading.value = false
        }
    }

    fun closeTerminal() {
        if (closed) return
        connections.disconnect()
        display(TerminalPaneState())
        failedReconnectDraft.value = null
        failedReconnectInput.value = null
        selected.value = null
        loading.value = false
        clearFeedback()
    }

    override fun close() {
        if (closed) return
        closeTerminal()
        closed = true
        connections.close()
    }
}
