package com.smallthingz.centeralssh

import android.app.Application
import android.os.Handler
import android.os.Looper
import android.util.Log
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** Owns outgoing state; callbacks capture neither an Activity nor its composition. */
internal class TerminalScreenModel(
    application: Application,
    clientFactory: () -> CenteralClient,
) : AndroidViewModel(application) {
    // AndroidViewModel's ordinary factory requires this exact constructor.
    constructor(application: Application) : this(application, { CenteralClient(application.contentResolver) })

    val editorFocus = TerminalEditorFocusState()
    private val defaultClient by lazy(clientFactory)
    @Volatile private var boundClient: CenteralClient? = null
    private val forwardClients = java.util.Collections.synchronizedMap(
        java.util.IdentityHashMap<LocalForward, CenteralClient>())
    private val hostClients = java.util.Collections.synchronizedMap(
        java.util.IdentityHashMap<HostRecord, CenteralClient>())
    var providerIdentity by mutableStateOf<Pair<String, Long>?>(null)
        private set
    @Volatile private var embedded = false
    @Volatile private var requestsEnabled = true
    var providerEnabled by mutableStateOf(true)
        private set

    fun updateProviderEnabled(enabled: Boolean) {
        if (providerEnabled == enabled) return
        requestsEnabled = enabled
        providerEnabled = enabled
        if (!enabled) {
            generation++
            discovery?.cancel()
            discovery = null
            discovered = false
            if (retained.isInitialized()) {
                screen.suspendPendingOpen()
                if (screen.selected.value == null) screen.loading.value = false
            }
        }
    }

    fun bindProvider(accountId: String?, providerGeneration: Long?, requests: ManagedShellRequests) {
        val next = if (!accountId.isNullOrBlank() && providerGeneration != null)
            accountId to providerGeneration else null
        if (embedded && providerIdentity == next) return
        embedded = true
        accessLost()
        boundClient = next?.let { (_, generation) ->
            CenteralClient { method, json, expected, providerGeneration ->
                requests.request(method, json, expected, generation, providerGeneration)
            }
        }
        providerIdentity = next
    }

    private fun operationClient(): CenteralClient =
        if (embedded) checkNotNull(boundClient) { "The Centeral account is not ready" } else defaultClient
    private val handler = Handler(Looper.getMainLooper())
    private val retained = lazy {
        TerminalScreenState(
            open = { host ->
                check(!embedded || requestsEnabled) { "Wait for the account update to finish" }
                val client = if (embedded) checkNotNull(hostClients[host]) {
                    "Refresh remote shells for the current account before connecting"
                } else operationClient()
                client.open(host).also { forward -> forwardClients[forward] = client }
            },
            release = { forward ->
                try {
                    checkNotNull(forwardClients.remove(forward)) {
                        "The outgoing connection has no retained cleanup owner"
                    }.close(forward)
                } catch (failure: Exception) {
                    // Keep cleanup diagnostics without exposing IPC payloads or another host's status.
                    Log.w("CenteralSSH", "Outgoing connection cleanup failed (${failure.javaClass.simpleName})")
                    throw failure
                }
            },
            dispatch = { action -> handler.post { action() } },
            createPane = { forward, callbacks -> XtermSession(application, forward, callbacks) })
    }
    val screen: TerminalScreenState by retained
    private var discovered = false
    private var generation = 0L
    private var discovery: Job? = null

    fun pane(id: String): XtermSession = screen.resource(id) as XtermSession

    fun ensureDiscovery() {
        if (!discovered) refresh()
    }

    fun refresh() {
        if (!requestsEnabled || (embedded && providerIdentity == null) || discovery?.isActive == true || screen.selected.value != null) return
        discovered = true
        val attempt = ++generation
        val expectedAccount = providerIdentity?.first
        val client = operationClient()
        screen.beginDiscovery()
        discovery = viewModelScope.launch {
            try {
                val hosts = withContext(Dispatchers.IO) { client.discover(expectedAccount) }
                if (generation == attempt) {
                    hostClients.clear()
                    hosts.forEach { host -> hostClients[host] = client }
                    screen.completeDiscovery(Result.success(hosts))
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                if (generation == attempt) screen.completeDiscovery(Result.failure(failure))
            } finally {
                if (generation == attempt) screen.loading.value = false
            }
        }
    }

    fun accessLost() {
        generation++
        discovery?.cancel()
        discovery = null
        discovered = false
        hostClients.clear()
        if (retained.isInitialized()) {
            screen.closeTerminal()
            screen.resetDiscovery()
        }
    }

    override fun onCleared() {
        generation++
        if (retained.isInitialized()) screen.close()
    }
}
