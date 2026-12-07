package com.smallthingz.centeral

import android.app.Application
import android.content.Context
import android.os.Handler
import android.os.Looper
import android.util.Log
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.Executors
import java.util.concurrent.ExecutorService

internal data class BuiltInTunnelUiState(
    val catalog: BuiltInTunnelCatalog = BuiltInTunnelCatalog(emptyList(), emptyList(), emptyList()),
    val forwards: List<BuiltInForward> = emptyList(),
    val persistentForwards: List<PersistentTunnelView> = emptyList(),
    val busy: Boolean = false,
    val loaded: Boolean = false,
    val error: String? = null,
    val publicationValidationError: String? = null,
    val notice: String? = null,
    val publicationRevision: Long = 0,
)

internal class PreferencesTunnelJournal(context: Context) : BuiltInTunnelJournal {
    private val preferences = context.applicationContext.getSharedPreferences("builtin_tunnel_cleanup_v1", Context.MODE_PRIVATE)

    override fun records(accountId: String): List<TunnelCleanup> = synchronized(preferences) {
        val records = JSONArray(preferences.getString(accountId, "[]") ?: "[]")
        (0 until records.length()).map { index ->
            val value = records.getJSONObject(index)
            when (value.getString("kind")) {
                "publication" -> {
                    val json = value.getJSONObject("descriptor")
                    val bytes = JSONArray().apply { json.toString().encodeToByteArray().forEach { put(it.toInt() and 255) } }
                    val descriptor = requireNotNull(TunnelDescriptor.parse(value.getString("resource_id"), bytes)) {
                        "Saved tunnel cleanup needs repair; existing records have been preserved."
                    }
                    require(descriptor.accountId == accountId)
                    TunnelCleanup(descriptor = descriptor)
                }
                "forward" -> {
                    val forward = BuiltInForward(value.getString("id"), value.getString("session_id"),
                        value.getString("name"), value.getString("host"), value.getInt("port"))
                    require(forward.id.isNotBlank())
                    TunnelCleanup(forward = forward)
                }
                else -> error("Saved tunnel cleanup has an unknown record type; existing records have been preserved.")
            }
        }
    }

    override fun remember(accountId: String, record: TunnelCleanup) = synchronized(preferences) {
        val records = records(accountId).filterNot { key(it) == key(record) } + record
        write(accountId, records)
    }

    override fun forget(accountId: String, record: TunnelCleanup) = synchronized(preferences) {
        write(accountId, records(accountId).filterNot { key(it) == key(record) })
    }

    private fun key(record: TunnelCleanup) = record.descriptor?.let { "publication:" + it.tunnelId }
        ?: record.forward?.let { "forward:" + it.id } ?: error("Empty cleanup record")

    private fun write(accountId: String, records: List<TunnelCleanup>) {
        val encoded = JSONArray().apply {
            records.forEach { record ->
                put(record.descriptor?.let { descriptor ->
                    JSONObject().put("kind", "publication").put("resource_id", descriptor.resourceId)
                        .put("descriptor", descriptor.json())
                } ?: record.forward?.let { forward ->
                    JSONObject().put("kind", "forward").put("id", forward.id).put("session_id", forward.sessionId)
                        .put("name", forward.name).put("host", forward.host).put("port", forward.port)
                } ?: error("Empty cleanup record"))
            }
        }
        check(preferences.edit().putString(accountId, encoded.toString()).commit()) {
            "Could not save tunnel recovery state. A started operation may still need cleanup."
        }
    }
}

/** Retains owned forwards through rotation and navigation; never retains an Activity. */
internal class BuiltInTunnelModel(
    application: Application,
    private val appId: String,
    private val request: BuiltInTunnelRequest,
    private val worker: ExecutorService = Executors.newSingleThreadExecutor(),
    private val dispatch: ((() -> Unit) -> Unit)? = null,
) : AndroidViewModel(application) {
    private val lock = Any()
    private val handler = Handler(Looper.getMainLooper())
    private val journal = PreferencesTunnelJournal(application)
    private val persistentJournal = PreferencesPersistentTunnelJournal(application, appId)
    private val retainedClients = mutableListOf<BuiltInTunnelClient>()
    private var current: BuiltInTunnelBinding? = null
    private var client: BuiltInTunnelClient? = null
    private var closed = false
    private var polling = false
    private val mutableUiState = MutableStateFlow(BuiltInTunnelUiState())
    val uiState = mutableUiState.asStateFlow()
    var state: BuiltInTunnelUiState
        get() = mutableUiState.value
        private set(value) { mutableUiState.value = value }

    fun bind(binding: BuiltInTunnelBinding?) {
        val previous: BuiltInTunnelClient?
        synchronized(lock) {
            if (closed || current == binding) return
            previous = client
            current = binding
            client = binding?.let { owned ->
                BuiltInTunnelClient(appId, owned, request, journal) {
                    synchronized(lock) { !closed && current == owned }
                }.also { it.enablePersistent(persistentJournal) }
            }
            polling = false
        }
        state = BuiltInTunnelUiState()
        if (previous != null) worker.execute { closeQuietly(previous) }
        if (binding != null) refresh()
    }

    private fun active(): Pair<BuiltInTunnelBinding, BuiltInTunnelClient>? = synchronized(lock) {
        if (closed) null else current?.let { binding -> client?.let { binding to it } }
    }

    fun dismissError() { state = state.copy(error = null) }

    fun dismissPublicationValidationError() { state = state.copy(publicationValidationError = null) }

    private fun post(action: () -> Unit) {
        if (dispatch != null) dispatch.invoke(action) else handler.post { action() }
    }

    fun refresh() = action(null) { client ->
        retainedClients.toList().forEach { previous -> closeQuietly(previous) }
        client.refreshSession()
    }

    fun publish(name: String, host: String, port: String, transport: String) {
        val number = port.toIntOrNull()
        if (number == null || number !in 1..65535) {
            state = state.copy(publicationValidationError = "Enter a port between 1 and 65535.")
            return
        }
        dismissPublicationValidationError()
        action("Service published for this app session.", publication = true) { it.publish(name, host.trim(), number, transport) }
    }

    fun remove(local: LocalBuiltInTunnel) = action("Service stopped.") { it.remove(local) }

    fun setGroup(local: LocalBuiltInTunnel, group: BuiltInTunnelGroup, allowed: Boolean) =
        action(if (allowed) "Group access updated." else "Group access removed.") { it.setGroup(local, group, allowed) }

    fun open(remote: TunnelDescriptor) {
        if (state.busy) return
        val owned = active() ?: return
        state = state.copy(busy = true, error = null, notice = null)
        worker.execute {
            val result = runCatching { owned.second.openPersistent(remote) }
            val listeners = runCatching { owned.second.persistentForwards() }
            post {
                if (active()?.first != owned.first) return@post
                result.fold(
                    onSuccess = { state = state.copy(busy = false,
                        persistentForwards = listeners.getOrNull() ?: state.persistentForwards,
                        error = listeners.exceptionOrNull()?.let(::feedback)) },
                    onFailure = { failure -> state = state.copy(busy = false, error = feedback(failure),
                        persistentForwards = listeners.getOrNull() ?: state.persistentForwards) },
                )
            }
        }
    }

    fun close(forward: BuiltInForward) {
        if (state.busy) return
        val owned = active() ?: return
        state = state.copy(busy = true, error = null)
        worker.execute {
            val result = runCatching { owned.second.close(forward) }
            post {
                if (active()?.first != owned.first) return@post
                result.fold(
                    onSuccess = { state = state.copy(busy = false, forwards = state.forwards.filterNot { it.id == forward.id }) },
                    onFailure = { state = state.copy(busy = false, error = feedback(it)) },
                )
            }
        }
    }

    fun closePersistent(forward: PersistentTunnelView) {
        if (state.busy) return
        val owned = active() ?: return
        state = state.copy(busy = true, error = null, notice = null)
        worker.execute {
            val result = runCatching { owned.second.closePersistent(forward.id) }
            val listeners = runCatching { owned.second.persistentForwards() }
            post {
                if (active()?.first != owned.first) return@post
                state = state.copy(busy = false, persistentForwards = listeners.getOrNull() ?: state.persistentForwards,
                    error = (result.exceptionOrNull() ?: listeners.exceptionOrNull())?.let(::feedback),
                    notice = if (forward.transport == "udp" && result.isSuccess && listeners.isSuccess)
                        "UDP port stopped." else null)
            }
        }
    }

    fun poll() {
        if (state.busy || (state.forwards.isEmpty() && state.persistentForwards.isEmpty())) return
        val owned = active() ?: return
        synchronized(lock) {
            if (polling) return
            polling = true
        }
        val before = state.forwards
        worker.execute {
            val result = runCatching { if (before.isEmpty()) before else owned.second.poll(before) }
            val persistentResult = runCatching { owned.second.pollPersistent(); owned.second.persistentForwards() }
            post {
                if (active()?.first != owned.first) return@post
                synchronized(lock) { polling = false }
                result.fold(
                    onSuccess = { updated ->
                        val byId = updated.associateBy { it.id }
                        state = state.copy(forwards = state.forwards.map { byId[it.id] ?: it })
                    },
                    onFailure = { failure ->
                        state = state.copy(error = feedback(failure),
                            forwards = state.forwards.map { it.copy(status = "unknown") })
                    },
                )
                state = state.copy(persistentForwards = persistentResult.getOrNull() ?: state.persistentForwards.map {
                    it.copy(phase = "unknown", host = null, port = null)
                }, error = persistentResult.exceptionOrNull()?.let(::feedback) ?: state.error)
            }
        }
    }

    private fun action(notice: String?, publication: Boolean = false, operation: (BuiltInTunnelClient) -> Unit) {
        if (state.busy) return
        val owned = active() ?: return
        state = state.copy(busy = true, error = null, notice = null)
        worker.execute {
            val operationResult = runCatching { operation(owned.second) }
            val catalogResult = runCatching { owned.second.load() }
            val forwardIds = owned.second.forwardIds()
            val warnings = owned.second.takeWarnings()
            val listeners = runCatching { owned.second.persistentForwards() }
            post {
                if (active()?.first != owned.first) return@post
                val failure = operationResult.exceptionOrNull() ?: catalogResult.exceptionOrNull() ?: listeners.exceptionOrNull()
                state = state.copy(
                    busy = false, loaded = state.loaded || catalogResult.isSuccess,
                    catalog = catalogResult.getOrNull() ?: state.catalog,
                    forwards = state.forwards.filter { it.id in forwardIds },
                    persistentForwards = listeners.getOrNull() ?: state.persistentForwards,
                    error = failure?.let(::feedback), notice = (listOfNotNull(notice.takeIf { failure == null }) + warnings)
                        .takeIf { it.isNotEmpty() }?.joinToString("\n"),
                    publicationRevision = state.publicationRevision + if (publication && operationResult.isSuccess) 1 else 0,
                )
            }
        }
    }

    override fun onCleared() {
        val previous = synchronized(lock) {
            closed = true
            current = null
            client.also { client = null }
        }
        worker.execute {
            (listOfNotNull(previous) + retainedClients.toList()).distinct().forEach(::closeQuietly)
        }
        worker.shutdown()
    }

    private fun closeQuietly(client: BuiltInTunnelClient) {
        runCatching { client.closeOwned() }.onSuccess { retainedClients.remove(client) }.onFailure {
            if (client !in retainedClients) retainedClients += client
            // Exact cleanup identities remain durable for the owning account's next session.
            Log.w("CenteralTunnels", "Tunnel cleanup remains pending (" + it.javaClass.simpleName + ")")
        }
    }

    private fun feedback(failure: Throwable): String {
        val detail = if (failure is BuiltInTunnelFailure && failure.code == "terminal_admission" &&
            failure.message == "terminal admission timed out") "Tunnel connection timed out."
        else failure.message ?: "The tunnel operation failed."
        return if (failure.suppressed.isNotEmpty()) "$detail Cleanup is still pending. Use Retry cleanup."
        else detail
    }

    class Factory(private val application: Application, private val appId: String, private val request: BuiltInTunnelRequest) :
        ViewModelProvider.Factory {
        override fun <T : ViewModel> create(modelClass: Class<T>): T {
            require(modelClass.isAssignableFrom(BuiltInTunnelModel::class.java))
            @Suppress("UNCHECKED_CAST")
            return BuiltInTunnelModel(application, appId, request) as T
        }
    }
}
