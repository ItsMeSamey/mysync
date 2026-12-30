package com.smallthingz.centeral

import android.os.Looper
import android.os.SystemClock
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONObject

internal enum class DeviceLiveRoute(val label: String) {
    Direct("Connected · Direct"),
    DirectLocal("Connected · Direct · local address"),
    Relayed("Connected · Via relay"),
    Unknown("Connected · Path unknown"),
}

/** Read-only current generic inventory state, distinct from connection route. */
internal enum class ResourceInventoryStatus(val wire: String, val description: String) {
    WaitingHello("waiting_hello", "Waiting for sync capability"),
    Incompatible("incompatible", "Inventory sync unavailable: update peer MySync"),
    Reconciling("reconciling", "Inventory reconciling"),
    Current("current", "Last inventory reconciliation verified"),
    RetryWaiting("retry_waiting", "Inventory retry scheduled"),
    Deferred("deferred", "Inventory needs reconciliation"),
}

internal data class DeviceLiveSample(
    val binding: BuiltInTunnelBinding,
    val providerGeneration: String,
    val routes: Map<String, DeviceLiveRoute>,
    val inventory: Map<String, ResourceInventoryStatus> = emptyMap(),
)

internal data class DeviceLiveStatusState(
    val binding: BuiltInTunnelBinding? = null,
    val sample: DeviceLiveSample? = null,
    val loading: Boolean = false,
    val failed: Boolean = false,
    val requestStartedMillis: Long? = null,
) {
    val sectionStatus: String? get() = when {
        binding == null -> null
        loading && sample == null -> "Checking connections…"
        failed -> "Connection status unavailable"
        else -> null
    }

    fun connectionStatus(account: String, deviceId: String, nowMillis: Long = SystemClock.elapsedRealtime()): String? {
        val expected = binding ?: return null
        val current = sample ?: return null
        if (!isFresh(nowMillis) || failed || current.binding != expected ||
            !account.equals(expected.accountId, ignoreCase = true)) return null
        return current.routes[deviceId]?.label
    }

    fun inventoryStatus(account: String, deviceId: String, nowMillis: Long = SystemClock.elapsedRealtime()): ResourceInventoryStatus? {
        if (connectionStatus(account, deviceId, nowMillis) == null) return null
        return sample?.inventory?.get(deviceId)
    }

    fun isFresh(nowMillis: Long): Boolean {
        val started = requestStartedMillis ?: return false
        return nowMillis >= started && nowMillis - started <= 6_000
    }
}

/** A successful empty sample is different from a failed metrics read. Device IDs remain opaque. */
internal fun decodeDeviceLiveSample(
    binding: BuiltInTunnelBinding,
    generation: String,
    response: JSONObject,
): DeviceLiveSample {
    require(generation.isNotBlank() && generation.length <= 256)
    check(response.optString("result") == "connection_metrics")
    check(response.optString("provider_generation") == generation)
    val metrics = response.getJSONArray("data")
    require(metrics.length() <= 4096)
    val routes = linkedMapOf<String, DeviceLiveRoute>()
    // A distinct transport generation cannot contribute to the same status;
    // conflicting/absent duplicates stay unknown for this complete sample.
    val observations = mutableMapOf<String, Pair<ULong, ResourceInventoryStatus>?>()
    for (index in 0 until metrics.length()) {
        val row = metrics.getJSONObject(index)
        val account = row.getString("account_public_key")
        require(Regex("[0-9a-fA-F]{64}").matches(account))
        if (!account.equals(binding.accountId, ignoreCase = true)) continue
        val device = row.getString("device_id")
        require(device.isNotBlank() && device.length <= 256)
        val route = when (row.getString("route")) {
            "direct" -> {
                val endpoint = row.optJSONObject("selected_local_candidate")?.opt("endpoint") as? String
                if (!endpoint.isNullOrEmpty() && endpoint == row.opt("remote_endpoint")) {
                    DeviceLiveRoute.DirectLocal
                } else DeviceLiveRoute.Direct
            }
            "relayed" -> DeviceLiveRoute.Relayed
            "unknown" -> DeviceLiveRoute.Unknown
            else -> error("Unsupported connection path")
        }
        val generationToken = row.opt("generation") as? Number
        val peerGeneration = generationToken?.toString()?.let { raw ->
            raw.toULongOrNull()?.takeIf { it > 0uL && it.toString() == raw }
        }
        val wire = row.opt("resource_inventory_status") as? String
        val status = ResourceInventoryStatus.entries.firstOrNull { it.wire == wire }
        val observation = if (peerGeneration != null && status != null) peerGeneration to status else null
        if (!observations.containsKey(device)) observations[device] = observation
        else if (observations[device] != observation) observations[device] = null
        val previous = routes[device]
        routes[device] = when {
            previous == null || previous == route -> route
            previous == DeviceLiveRoute.Direct && route == DeviceLiveRoute.DirectLocal -> DeviceLiveRoute.Direct
            previous == DeviceLiveRoute.DirectLocal && route == DeviceLiveRoute.Direct -> DeviceLiveRoute.Direct
            else -> DeviceLiveRoute.Unknown
        }
    }
    val inventory = observations.mapNotNull { (device, observed) -> observed?.let { device to it.second } }.toMap()
    return DeviceLiveSample(binding, generation, routes.toMap(), inventory)
}

internal fun interface DeviceLiveStatusReader {
    fun load(binding: BuiltInTunnelBinding, stillCurrent: () -> Boolean): DeviceLiveSample
}

/** Existing owner-bound local reads only; never registers an application or probes a peer. */
internal class ProviderDeviceLiveStatusReader(
    private val accountOwner: AccountOperationOwner<Identity>,
) : DeviceLiveStatusReader {
    private fun request(
        binding: BuiltInTunnelBinding,
        generation: String?,
        operation: String,
        result: String,
        stillCurrent: () -> Boolean,
    ): JSONObject {
        check(Looper.myLooper() != Looper.getMainLooper())
        val raw = accountOwner.executeBuiltin(
            eligible = { state ->
                stillCurrent() && state.accountGeneration == binding.accountGeneration &&
                    state.operation == null && state.dashboard.operation == null &&
                    state.identity?.let { it.authenticated && it.publicId.equals(binding.accountId, true) } == true
            },
            action = {
                val request = JSONObject().put("operation", operation).toString()
                if (generation == null) RustBridge.nativeRequestForAccount(APP_ID, request, binding.accountId)
                else RustBridge.nativeRequestForOwner(APP_ID, request, binding.accountId, generation)
            },
        )
        val response = JSONObject(raw)
        check(response.optString("result") == result)
        if (generation != null) check(response.optString("provider_generation") == generation)
        return response
    }

    override fun load(binding: BuiltInTunnelBinding, stillCurrent: () -> Boolean): DeviceLiveSample {
        // A new existing connection observation supersedes historical comparison receipts,
        // including when the read fails or reports a retired/disconnected generation.
        com.smallthingz.centeralsync.SyncRepository.invalidateNativePeerComparisons(binding.accountId)
        val identity = request(binding, null, "get_identity", "identity", stillCurrent)
        check(identity.getJSONObject("data").getString("public_key").equals(binding.accountId, true))
        val generation = identity.getString("provider_generation")
        require(generation.isNotBlank() && generation.length <= 256)
        val metrics = request(binding, generation, "get_connection_metrics", "connection_metrics", stillCurrent)
        return decodeDeviceLiveSample(binding, generation, metrics)
    }

    private companion object { const val APP_ID = "com.smallthingz.centeral.android" }
}

/** One Dashboard UI owner. Entered account reads finish; disposed UI cannot publish their result. */
internal class DeviceLiveStatusModel(
    private val reader: DeviceLiveStatusReader,
    private val elapsedMillis: () -> Long = SystemClock::elapsedRealtime,
) : AutoCloseable {
    private val closed = AtomicBoolean(false)
    private val busy = AtomicBoolean(false)
    private val workerThread = AtomicReference<Thread?>()
    private val worker = Executors.newSingleThreadExecutor { action ->
        Thread(action, "CenteralDeviceStatus").also(workerThread::set)
    }
    private val mutable = MutableStateFlow(DeviceLiveStatusState())
    val state = mutable.asStateFlow()
    @Volatile private var sequence = 0L

    @Synchronized fun bind(binding: BuiltInTunnelBinding?) {
        if (closed.get() || mutable.value.binding == binding) return
        sequence++
        mutable.value = DeviceLiveStatusState(binding = binding, loading = busy.get())
    }

    private fun current(binding: BuiltInTunnelBinding, request: Long): Boolean =
        !closed.get() && sequence == request && mutable.value.binding == binding

    /** Presentation expiry does not cancel an entered read or release its actual owner. */
    @Synchronized fun expire() {
        val current = mutable.value
        if (current.sample != null && !current.isFresh(elapsedMillis())) {
            mutable.value = DeviceLiveStatusState(binding = current.binding, loading = busy.get(), failed = true)
        }
    }

    @Synchronized fun refresh() {
        val binding = mutable.value.binding ?: return
        if (closed.get() || !busy.compareAndSet(false, true)) return
        val request = ++sequence
        val started = elapsedMillis()
        // A refresh preserves only the original still-fresh observation and its age.
        val previous = mutable.value
        mutable.value = if (previous.sample != null && previous.sample.binding == binding &&
            !previous.failed && previous.isFresh(started)) previous.copy(loading = true)
        else DeviceLiveStatusState(binding = binding, loading = true)
        try {
            worker.execute {
                var completed: DeviceLiveSample? = null
                try {
                    check(current(binding, request))
                    val sample = reader.load(binding) { current(binding, request) }
                    check(sample.binding == binding && sample.providerGeneration.isNotBlank() &&
                        sample.providerGeneration.length <= 256)
                    completed = sample
                } catch (_: Exception) {
                    // Failed reads never retain a previous positive or expose raw Provider errors.
                } finally {
                    synchronized(this) {
                        busy.set(false)
                        if (current(binding, request)) mutable.value = completed?.let {
                            DeviceLiveStatusState(binding, it, requestStartedMillis = started)
                                .takeIf { candidate -> candidate.isFresh(elapsedMillis()) }
                        } ?: DeviceLiveStatusState(binding = binding, failed = true)
                        else mutable.value = mutable.value.copy(loading = false)
                    }
                }
            }
        } catch (_: Exception) {
            busy.set(false)
            if (current(binding, request)) mutable.value = DeviceLiveStatusState(binding = binding, failed = true)
        }
    }

    override fun close() {
        synchronized(this) {
            if (!closed.compareAndSet(false, true)) return
            sequence++
            mutable.value = DeviceLiveStatusState()
        }
        worker.shutdown()
    }

    /** Test/lifecycle observation only; closing never cancels an entered account request. */
    internal fun awaitClosure(timeoutMillis: Long): Boolean {
        require(timeoutMillis in 1..30_000)
        if (!closed.get()) return false
        val thread = workerThread.get()
        check(thread !== Thread.currentThread())
        val deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMillis)
        if (!worker.awaitTermination(timeoutMillis, TimeUnit.MILLISECONDS)) return false
        if (thread != null) {
            val remaining = deadline - System.nanoTime()
            if (remaining > 0) thread.join(maxOf(1L, TimeUnit.NANOSECONDS.toMillis(remaining)))
        }
        return thread?.isAlive != true
    }
}
