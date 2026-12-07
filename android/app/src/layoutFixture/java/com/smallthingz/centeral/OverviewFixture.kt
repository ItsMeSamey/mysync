package com.smallthingz.centeral

import android.os.SystemClock
import android.view.View
import android.widget.LinearLayout
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.repeatOnLifecycle
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.network.VpnOwner
import com.smallthingz.centeral.network.VpnStatus
import com.smallthingz.centeral.network.endpointDeviceHostname
import java.util.concurrent.AbstractExecutorService
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import org.json.JSONArray
import org.json.JSONObject
import smallthingz.ui.text.NativeTypographyRole

internal class PhysicalFixtureGuard {
    val prohibitedWork = AtomicInteger()

    fun blocked(action: String): Nothing {
        prohibitedWork.incrementAndGet()
        throw RejectedExecutionException("Fixture does not execute $action")
    }
}

internal class PhysicalFixtureExecutor(
    private val guard: PhysicalFixtureGuard,
    private val label: String,
) : AbstractExecutorService() {
    @Volatile private var closed = false

    override fun execute(command: Runnable) {
        guard.blocked(label)
    }
    override fun shutdown() { closed = true }
    override fun shutdownNow(): MutableList<Runnable> { shutdown(); return mutableListOf() }
    override fun isShutdown(): Boolean = closed
    override fun isTerminated(): Boolean = closed
    override fun awaitTermination(timeout: Long, unit: TimeUnit): Boolean = closed
}

internal class PhysicalOverviewFixture(
    activity: PhysicalLayoutActivity,
    ui: CenteralNativeUi,
    private val guard: PhysicalFixtureGuard,
) : AutoCloseable {
    private val account = "a".repeat(64)
    val studio = "b".repeat(64)
    val travel = "c".repeat(64)
    val home = "d".repeat(64)
    private val generation = "physical-overview-fixture"
    private val presentation = "synthetic-installed-route"
    val ip = "100.90.0.2"
    val hostname = checkNotNull(endpointDeviceHostname(account, studio))
    val names = listOf("My phone", "Studio laptop", "Travel tablet", "Home desktop")
    val statuses = listOf(
        "Android · This device",
        "Linux · Connected · Direct · local address",
        "Android · Connected · Via relay",
        "Windows · Linked",
    )
    val worker = PhysicalFixtureExecutor(guard, "device control work")
    private val binding = BuiltInTunnelBinding(account, 1, generation)
    private val model = DeviceMeshModel(activity.application, worker).also { model ->
        model.bind(binding)
        model.updateDevices(binding, listOf(
            MeshDeviceUi(studio, names[1], "Linux"),
            MeshDeviceUi(travel, names[2], "Android"),
            MeshDeviceUi(home, names[3], "Windows"),
        ))
        model.select(studio, true)
        model.publish(1) { current ->
            current.copy(
                owner = VpnOwner(account, binding.accountGeneration, generation),
                meshPresentationId = presentation,
                hasOriginalOwner = true,
                selectionLocked = true,
                phase = "starting",
            )
        }
    }

    val devices = MainRootDevices(activity, ui)
    val view = ui.scroll(ui.column(
        ui.text("Device layout fixture", NativeTypographyRole.LABEL_MEDIUM),
        devices.view,
    ).apply {
        val inset = activity.physicalDp(16)
        setPadding(inset, inset, inset, inset)
        // Equal slack lets both arms scroll to the same card anchor.
        addView(View(ui.context), LinearLayout.LayoutParams(-1, activity.physicalDp(640)))
    })

    private val snapshot = run {
        fun row(id: String, index: Int, platform: String) = JSONObject().put("id", id)
            .put("name", names[index]).put("platform", platform).put("current", index == 0).put("revoked", false)
        JSONObject().put("local_public_key", account).put("devices", JSONArray()
            .put(row("1".repeat(64), 0, "android")).put(row(studio, 1, "linux"))
            .put(row(travel, 2, "android")).put(row(home, 3, "windows")))
    }
    private val liveSample = run {
        fun metric(id: String, route: String) = JSONObject().put("account_public_key", account)
            .put("device_id", id).put("route", route)
        val endpoint = "192.0.2.3:4242"
        val response = JSONObject().put("result", "connection_metrics").put("provider_generation", generation)
            .put("data", JSONArray().put(metric(studio, "direct").put("remote_endpoint", endpoint)
                .put("selected_local_candidate", JSONObject().put("endpoint", endpoint)))
                .put(metric(travel, "relayed")))
        decodeDeviceLiveSample(binding, generation, response).also {
            check(it.routes == mapOf(studio to DeviceLiveRoute.DirectLocal, travel to DeviceLiveRoute.Relayed))
        }
    }
    private var liveStatus = DeviceLiveStatusState(binding, liveSample, requestStartedMillis = SystemClock.elapsedRealtime())
    private var search = ""
    private var deviceNames = true
    private var routeCurrent = true
    private val freshness = ui.scope.launch {
        activity.repeatOnLifecycle(Lifecycle.State.STARTED) {
            while (true) {
                // Keep the synthetic sample current through slow layout and capture.
                liveStatus = liveStatus.copy(requestStartedMillis = SystemClock.elapsedRealtime())
                bind()
                delay(2_000)
            }
        }
    }

    init {
        activity.viewModelStore.put("physical-overview-mesh", model)
        bind()
    }

    fun setDeviceNames(value: Boolean) {
        deviceNames = value
        bind()
    }

    fun setRouteCurrent(value: Boolean) {
        routeCurrent = value
        bind()
    }

    private fun bind() {
        val route = if (routeCurrent) {
            VpnStatus.MeshConnected(presentation, mapOf(studio to ip), 1280, deviceNames = deviceNames)
        } else null
        devices.bind(
            snapshot, model, binding, liveStatus, search, { search = it; bind() },
            mutationsEnabled = true, responsesEnabled = true, inventoryCurrent = true, renameDeviceId = null,
            onNavigate = { guard.blocked("navigation") },
            onSendFiles = { guard.blocked("file sending") },
            onAddDevice = { guard.blocked("device pairing") },
            onRenameDevice = { guard.blocked("device rename") },
            onRevokeDevice = { guard.blocked("device removal") },
            onRespondDevicePairing = { _, _ -> guard.blocked("pairing response") },
            meshState = model.state.value,
            nativeMesh = route,
        )
    }

    override fun close() {
        freshness.cancel()
        try {
            devices.close()
        } finally {
            worker.shutdown()
        }
    }
}
