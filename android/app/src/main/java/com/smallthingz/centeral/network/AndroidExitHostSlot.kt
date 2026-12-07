package com.smallthingz.centeral.network

import android.content.Context
import com.smallthingz.centeral.RustBridge
import org.json.JSONObject
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.flow.MutableStateFlow

/** Separately retained from the active client/TUN slot, under the same VpnRun admission lock. */
internal class AndroidExitHostSlot(
    val application: Context,
    val owner: VpnOwner,
    val device: String,
    val names: (String, String) -> String,
) {
    val token = VpnWire.nonce()
    val ownerWire = JSONObject()
        .put("operation", token)
        .put("account", owner.account.lowercase())
        .put("account_generation", owner.accountGeneration)
        .put("provider_generation", owner.providerGeneration)
        .toString()
    var service: AndroidExitHostService? = null
    @Volatile var startupProblem: String? = null
    val stopped = AtomicBoolean(false)
    val controlStopRequested = AtomicBoolean(false)
    val closed = CountDownLatch(1)
    val retry = CountDownLatchSignal()
    @Volatile var lifecycle: AndroidExitHostLifecycle? = null
        private set
    var worker: Thread? = null
    private var nativeScopeAttempted = false

    fun control(command: String, setup: JSONObject.() -> Unit = {}): JSONObject {
        val owner = JSONObject(ownerWire)
        val request = JSONObject().put("command", command).put("owner", owner).apply(setup)
        val result = JSONObject(RustBridge.nativeVpnHostControl(request.toString()))
        check(result.getJSONObject("owner").sameJson(owner))
        return result
    }

    fun openScope(): Set<String> {
        nativeScopeAttempted = true
        val reply = control("open_offer")
        check(reply.getBoolean("offer_open"))
        val addresses = reply.getJSONArray("protected_ipv4")
        return (0 until addresses.length()).map(addresses::getString).toSet()
    }

    fun needsPartialSettlement(): Boolean = nativeScopeAttempted || originalPlatform != null

    fun closePartialScope(): Boolean {
        if (!nativeScopeAttempted) return true
        val receipt = control("close")
        return receipt.optBoolean("offer_closed") && (receipt.optBoolean("lane_closed") || receipt.optBoolean("lane_retired") || receipt.optBoolean("lane_never_admitted_after_withdrawal")) && receipt.optBoolean("withdrawn")
    }
    @Volatile var originalPlatformClosed = false
    @Volatile var originalPlatform: AndroidExitOriginalNetwork? = null
        private set

    @Synchronized fun capture(platform: AndroidExitOriginalNetwork) {
        originalPlatform = platform
        if (stopped.get()) platform.fence()
    }

    @Synchronized fun install(value: AndroidExitHostLifecycle) {
        lifecycle = value
        if (stopped.get()) value.stop()
    }

    /** Network callback: fence synchronously without joining or acquiring the service owner lock. */
    fun invalidate() {
        stopped.set(true)
        runCatching { check(RustBridge.nativeVpnHostFence(ownerWire) == "fenced") }
        retry.wake()
    }

    @Synchronized fun stop() {
        controlStopRequested.set(true)
        stopped.set(true)
        val current = lifecycle
        if (current == null) originalPlatform?.fence() else current.stop()
        retry.wake()
    }

    fun controlTick(output: MutableStateFlow<AndroidExitHostLifecycle.State?>) {
        val current = checkNotNull(lifecycle)
        do {
            current.step()
            output.value = current.state.value
            if (current.cleanupComplete()) return
            retry.await(if (current.state.value == AndroidExitHostLifecycle.State.CleanupPending) 1_000 else 100)
        } while (true)
    }
}

internal class CountDownLatchSignal {
    private val semaphore = java.util.concurrent.Semaphore(0)
    fun wake() { if (semaphore.availablePermits() == 0) semaphore.release() }
    fun await(milliseconds: Long) { semaphore.tryAcquire(milliseconds, TimeUnit.MILLISECONDS) }
}
