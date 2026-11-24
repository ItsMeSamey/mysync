package com.smallthingz.centeral

import androidx.annotation.MainThread
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.key
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import com.smallthingz.centeral.desktop.DesktopRoute
import com.smallthingz.centeral.desktop.DesktopStreamOwner
import com.smallthingz.centeral.desktop.DesktopViewerController
import com.smallthingz.centeral.desktop.DesktopViewerPhase
import com.smallthingz.centeral.desktop.DesktopViewerRequest
import com.smallthingz.centeral.desktop.DesktopWorkspace
import com.smallthingz.centeral.desktop.NativeDesktopViewerController
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.util.UUID
import java.util.IdentityHashMap

internal data class RemoteDesktopTarget(
    val accountId: String,
    val displayName: String,
    val deviceId: String? = null,
)

internal data class DesktopCleanupState(
    val pending: Int = 0,
    val failed: Int = 0,
    val error: String? = null,
    val completionError: String? = null,
)

internal sealed interface DesktopCloseState {
    data object Closing : DesktopCloseState
    data class Closed(val failure: String?) : DesktopCloseState
    data class Failed(val message: String) : DesktopCloseState
}

internal class DesktopCloseTicket {
    val state = MutableStateFlow<DesktopCloseState>(DesktopCloseState.Closing)
}

/**
 * Closing work outlives a cleared Activity ViewModel. A failed join keeps its exact
 * controller here until an explicit retry closes it; a new session cannot pass it.
 */
internal class DesktopSessionClosureOwner(
    private val scope: CoroutineScope,
    private val joinDispatcher: CoroutineDispatcher = Dispatchers.IO,
) {
    private class Entry(
        val controller: DesktopViewerController,
        val ticket: DesktopCloseTicket,
        var job: Job? = null,
    )

    private val entries = IdentityHashMap<DesktopViewerController, Entry>()
    private var completionError: String? = null
    private val mutableState = MutableStateFlow(DesktopCleanupState())
    val state = mutableState.asStateFlow()

    @MainThread
    fun request(controller: DesktopViewerController): DesktopCloseTicket {
        entries[controller]?.let { return it.ticket }
        val entry = Entry(controller, DesktopCloseTicket())
        entries[controller] = entry
        controller.updateContext(null, visible = false, controlGranted = false)
        controller.stop(controller.owner)
        launchJoin(entry)
        return entry.ticket
    }

    @MainThread
    fun retryFailed() {
        entries.values.filter { it.job == null && it.ticket.state.value is DesktopCloseState.Failed }
            .toList().forEach(::launchJoin)
    }

    @MainThread
    fun dismissCompletionError() {
        completionError = null
        publish()
    }

    private fun publish() {
        val failures = entries.values.mapNotNull { it.ticket.state.value as? DesktopCloseState.Failed }
        mutableState.value = DesktopCleanupState(
            entries.size, failures.size, failures.firstOrNull()?.message, completionError,
        )
    }

    private fun launchJoin(entry: Entry) {
        if (entry.job != null) return
        entry.ticket.state.value = DesktopCloseState.Closing
        publish()
        entry.job = scope.launch(start = CoroutineStart.LAZY) {
            val result = withContext(joinDispatcher) {
                runCatching { entry.controller.awaitStopped(timeoutMillis = 10_000) }
            }
            val joined = result.getOrNull()
            entry.job = null
            if (joined?.nativeJoined == true && joined.decoderJoined && joined.workerJoined) {
                joined.failure?.let { completionError = it }
                entry.ticket.state.value = DesktopCloseState.Closed(joined.failure)
                entries.remove(entry.controller)
            } else {
                entry.ticket.state.value = DesktopCloseState.Failed(
                    joined?.failure ?: result.exceptionOrNull()?.message
                        ?: "The previous desktop session has not finished closing.",
                )
            }
            publish()
        }
        entry.job?.start()
    }
}

private val ProcessDesktopSessionClosures = DesktopSessionClosureOwner(
    CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate),
)

internal class BuiltInDesktopModel(
    private val openSession: suspend (DesktopStreamOwner, String) -> String,
    private val closures: DesktopSessionClosureOwner = ProcessDesktopSessionClosures,
    private val createController: (
        DesktopStreamOwner,
        RemoteDesktopTarget,
        DesktopRoute,
        suspend (DesktopStreamOwner, String) -> String,
    ) -> DesktopViewerController = { owner, target, route, request ->
        NativeDesktopViewerController(
            owner = owner,
            remoteName = target.displayName.ifBlank { target.accountId },
            request = DesktopViewerRequest(
                remoteAccount = target.accountId,
                remoteDeviceId = target.deviceId,
                wantControl = true,
                route = route,
            ),
            openSession = request,
        )
    },
) : ViewModel() {
    internal data class Attempt(
        val owner: DesktopStreamOwner,
        val controller: DesktopViewerController,
        val route: DesktopRoute,
        val joined: Boolean = false,
        val returnAfterClose: Boolean = false,
    )

    var accountId: String? by mutableStateOf(null)
        private set
    var accountGeneration: Long by mutableStateOf(0L)
        private set
    var targets: List<RemoteDesktopTarget> by mutableStateOf(emptyList())
        private set
    var loading: Boolean by mutableStateOf(true)
        private set
    var providerError: String? by mutableStateOf(null)
        private set
    var requestError: String? by mutableStateOf(null)
        private set
    var attempt: Attempt? by mutableStateOf(null)
        private set
    var selectedRoute: DesktopRoute by mutableStateOf(DesktopRoute.Direct)
        private set
    var enabled: Boolean by mutableStateOf(false)
        private set
    var visible: Boolean by mutableStateOf(false)
        private set
    private var resumed by mutableStateOf(false)
    private var windowFocused by mutableStateOf(false)
    private var nextStreamGeneration = 0L
    private var cleared = false
    private var stateObserver: Job? = null
    private var closeObserver: Job? = null
    private var closeTicket: DesktopCloseTicket? = null
    private var cleanup by mutableStateOf(closures.state.value)

    val cleanupPending: Boolean get() = cleanup.pending != 0
    val cleanupFailed: Boolean get() = cleanup.failed != 0
    val cleanupError: String? get() = cleanup.error
    val cleanupCompletionError: String? get() = cleanup.completionError
    val sceneVisible: Boolean get() = visible && resumed && windowFocused
    val canChooseRoute: Boolean get() = !cleared && accountId != null && enabled && sceneVisible &&
        closures.state.value.pending == 0 && attempt == null
    val canRequest: Boolean get() = canChooseRoute && !loading && providerError == null

    init {
        viewModelScope.launch {
            closures.state.collect { cleanup = it }
        }
    }

    @MainThread
    fun bind(accountId: String?, accountGeneration: Long, enabled: Boolean, visible: Boolean) {
        if (cleared) return
        require(accountGeneration >= 0)
        val nextAccount = accountId?.takeIf { it.isNotBlank() }
        if (this.accountId != nextAccount || this.accountGeneration != accountGeneration) {
            retireAttempt()
            this.accountId = nextAccount
            this.accountGeneration = accountGeneration
            targets = emptyList()
            loading = nextAccount != null
            providerError = null
            requestError = null
            selectedRoute = DesktopRoute.Direct
        }
        this.enabled = enabled
        this.visible = visible
        updateControllerContext()
    }

    @MainThread
    fun updateTargets(
        accountId: String,
        accountGeneration: Long,
        targets: List<RemoteDesktopTarget>,
        loading: Boolean,
        error: String?,
    ) {
        if (cleared || this.accountId != accountId || this.accountGeneration != accountGeneration) return
        this.targets = targets.filter {
            it.accountId.isNotBlank() && (it.accountId != accountId || !it.deviceId.isNullOrBlank())
        }.distinctBy { it.accountId to it.deviceId }
        this.loading = loading
        providerError = error
    }

    @MainThread
    fun setHostState(resumed: Boolean, windowFocused: Boolean) {
        if (cleared) return
        this.resumed = resumed
        this.windowFocused = windowFocused
        updateControllerContext()
    }

    private fun updateControllerContext() {
        attempt?.let { active ->
            val current = active.owner.takeIf {
                it.accountId == accountId && it.accountGeneration == accountGeneration && enabled
            }
            active.controller.updateContext(
                current,
                visible = sceneVisible && current != null,
                controlGranted = active.controller.state.value.controlGranted,
            )
        }
    }

    @MainThread
    fun selectRoute(
        route: DesktopRoute,
        expectedAccountId: String?,
        expectedAccountGeneration: Long,
    ) {
        if (accountId != expectedAccountId || accountGeneration != expectedAccountGeneration || !canChooseRoute) return
        selectedRoute = route
        requestError = null
    }

    @MainThread
    fun request(
        target: RemoteDesktopTarget,
        expectedAccountId: String?,
        expectedAccountGeneration: Long,
    ) {
        if (accountId != expectedAccountId || accountGeneration != expectedAccountGeneration ||
            !canRequest || targets.none { it == target }
        ) return
        val account = accountId ?: return
        if (nextStreamGeneration == Long.MAX_VALUE) {
            requestError = "Reopen Centeral before starting another desktop session."
            return
        }
        val owner = DesktopStreamOwner(
            account, accountGeneration, UUID.randomUUID().toString().replace("-", ""), ++nextStreamGeneration,
        )
        val route = selectedRoute
        val controller = try {
            createController(owner, target, route, openSession)
        } catch (failure: Exception) {
            requestError = failure.message ?: "The desktop request could not be prepared."
            return
        }
        requestError = null
        closeTicket = null
        attempt = Attempt(owner, controller, route)
        stateObserver = viewModelScope.launch {
            controller.state.collect { state ->
                if (attempt?.controller === controller &&
                    state.phase in setOf(DesktopViewerPhase.Stopping, DesktopViewerPhase.Stopped, DesktopViewerPhase.Failed)
                ) observeClose(controller)
            }
        }
        updateControllerContext()
        controller.start(owner)
    }

    private fun observeClose(controller: DesktopViewerController) {
        if (closeTicket != null) return
        val ticket = closures.request(controller)
        closeTicket = ticket
        closeObserver = viewModelScope.launch {
            ticket.state.first { it is DesktopCloseState.Closed }
            val current = attempt?.takeIf { it.controller === controller } ?: return@launch
            stateObserver?.cancel()
            stateObserver = null
            if (current.returnAfterClose) {
                attempt = null
                closeTicket = null
            } else {
                attempt = current.copy(joined = true)
            }
        }
    }

    @MainThread
    fun backToTargets() {
        val current = attempt ?: return
        if (current.joined) {
            stateObserver?.cancel()
            closeObserver?.cancel()
            stateObserver = null
            closeObserver = null
            attempt = null
            closeTicket = null
        } else {
            attempt = current.copy(returnAfterClose = true)
            observeClose(current.controller)
        }
    }

    @MainThread
    fun retryCleanup() = closures.retryFailed()

    @MainThread
    fun dismissCleanupCompletionError() = closures.dismissCompletionError()

    private fun retireAttempt() {
        stateObserver?.cancel()
        closeObserver?.cancel()
        stateObserver = null
        closeObserver = null
        attempt?.let { active ->
            if (!active.joined) closures.request(active.controller)
        }
        attempt = null
        closeTicket = null
    }

    override fun onCleared() {
        cleared = true
        retireAttempt()
        super.onCleared()
    }

    class Factory(
        private val openSession: suspend (DesktopStreamOwner, String) -> String,
    ) : ViewModelProvider.Factory {
        override fun <T : ViewModel> create(modelClass: Class<T>): T {
            require(modelClass.isAssignableFrom(BuiltInDesktopModel::class.java))
            @Suppress("UNCHECKED_CAST")
            return BuiltInDesktopModel(openSession) as T
        }
    }
}

private fun DesktopRoute.displayLabel(): String = when (this) {
    DesktopRoute.Direct -> "Direct"
    DesktopRoute.ProviderRelay -> "Centeral relay"
}

/** Targets are connected routes; the native request checks current desktop availability. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun BuiltInDesktops(
    model: BuiltInDesktopModel,
    modifier: Modifier = Modifier,
    onOpenPeople: () -> Unit,
) {
    val active = model.attempt
    val renderedAccountId = model.accountId
    val renderedAccountGeneration = model.accountGeneration
    BoxWithConstraints(modifier.fillMaxSize()) {
        val feedbackLimit = maxHeight / 3
        Column(Modifier.fillMaxSize(), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            if (model.cleanupPending || model.cleanupCompletionError != null) {
                Column(
                    Modifier.fillMaxWidth().heightIn(max = feedbackLimit)
                        .verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    if (!model.cleanupPending) {
                        Text(
                            model.cleanupCompletionError.orEmpty(),
                            color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                        )
                        TextButton(onClick = model::dismissCleanupCompletionError) { Text("Dismiss") }
                    } else if (model.cleanupFailed) {
                        Text(
                            model.cleanupError ?: "The previous session could not finish closing.",
                            color = MaterialTheme.colorScheme.error,
                            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                        )
                        Button(onClick = model::retryCleanup) { Text("Retry cleanup") }
                    } else {
                        LinearProgressIndicator(Modifier.fillMaxWidth())
                        Text("Closing the previous desktop session...", modifier = Modifier.semantics {
                            liveRegion = LiveRegionMode.Polite
                        })
                    }
                }
            }
            if (active != null) {
                key(active.controller) {
                    val sessionState by active.controller.state.collectAsState()
                    val actualRoute = sessionState.activeRoute
                    Text(
                        if (actualRoute == null) "Requested: " + sessionState.requestedRoute.displayLabel()
                        else "Route: " + actualRoute.displayLabel(),
                        style = MaterialTheme.typography.labelLarge,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                    )
                }
                DesktopWorkspace(
                    controller = active.controller,
                    currentOwner = active.owner.takeIf {
                        it.accountId == model.accountId && it.accountGeneration == model.accountGeneration && model.enabled
                    },
                    visible = model.sceneVisible,
                    modifier = Modifier.weight(1f, fill = false),
                    reportedError = model.cleanupCompletionError.takeIf { !model.cleanupPending },
                )
                TextButton(
                    onClick = model::backToTargets,
                    enabled = !active.returnAfterClose,
                ) {
                    Text(if (active.joined) "Choose another desktop" else "Close and choose another")
                }
            } else {
                LazyColumn(
                    Modifier.weight(1f).fillMaxWidth(),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    item(key = "intro") {
                        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                            Text(
                                "Choose a connected account or linked device. Requests include keyboard and mouse control, subject to system support and permission. The sharing computer can choose Allow viewing to share without control.",
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                    item(key = "connection-route") {
                        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                            Text("Connection route", style = MaterialTheme.typography.titleSmall)
                            FlowRow(
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                                verticalArrangement = Arrangement.spacedBy(4.dp),
                            ) {
                                DesktopRoute.entries.forEach { route ->
                                    FilterChip(
                                        selected = model.selectedRoute == route,
                                        onClick = {
                                            model.selectRoute(route, renderedAccountId, renderedAccountGeneration)
                                        },
                                        enabled = model.canChooseRoute,
                                        label = { Text(route.displayLabel()) },
                                    )
                                }
                            }
                            Text(
                                "Direct is the default. Centeral relay is a compatibility option. Switching routes requires a new request and sharing approval.",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                    model.providerError?.let { message ->
                        item(key = "provider-error") {
                            Text(message, color = MaterialTheme.colorScheme.error,
                                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                        }
                    }
                    model.requestError?.let { message ->
                        item(key = "request-error") {
                            Text(message, color = MaterialTheme.colorScheme.error,
                                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite })
                        }
                    }
                    when {
                        model.loading -> item(key = "loading") {
                            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                CircularProgressIndicator()
                                Text("Loading accounts and linked devices...")
                            }
                        }
                        model.targets.isEmpty() && model.providerError == null -> item(key = "empty") {
                            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                Text("No other accounts or devices", style = MaterialTheme.typography.titleMedium)
                                Text("Connect to an account in People or link another device from Account, then return here.")
                                Button(onClick = onOpenPeople) { Text("Open People") }
                            }
                        }
                        else -> items(model.targets, key = { "target:" + it.accountId + "/" + it.deviceId.orEmpty() }) { target ->
                            Column(Modifier.fillMaxWidth().padding(vertical = 4.dp),
                                verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                Text(
                                    target.displayName.takeUnless {
                                        it.isBlank() || it == target.accountId || it == target.deviceId
                                    } ?: if (target.deviceId == null) "Connected account" else "Linked device",
                                    style = MaterialTheme.typography.titleMedium,
                                )
                                SelectionContainer {
                                    Text(target.accountId, fontFamily = FontFamily.Monospace,
                                        style = MaterialTheme.typography.bodySmall)
                                }
                                target.deviceId?.let { device ->
                                    Text("Device", style = MaterialTheme.typography.labelSmall)
                                    SelectionContainer {
                                        Text(device, fontFamily = FontFamily.Monospace,
                                            style = MaterialTheme.typography.bodySmall)
                                    }
                                }
                                Row {
                                    Button(
                                        onClick = {
                                            model.request(target, renderedAccountId, renderedAccountGeneration)
                                        },
                                        enabled = model.canRequest,
                                    ) {
                                        Text("Check and request desktop")
                                    }
                                }
                                HorizontalDivider()
                            }
                        }
                    }
                }
            }
        }
    }
}
