package com.smallthingz.centeral

import android.app.Application
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.foundation.text.contextmenu.data.TextContextMenuItem
import androidx.compose.foundation.text.contextmenu.data.TextContextMenuSession
import androidx.compose.foundation.text.contextmenu.provider.LocalTextContextMenuToolbarProvider
import androidx.compose.foundation.text.contextmenu.provider.TextContextMenuDataProvider
import androidx.compose.foundation.text.contextmenu.provider.TextContextMenuProvider
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.Clipboard
import androidx.compose.ui.platform.ClipEntry
import androidx.compose.ui.platform.LocalClipboard
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import com.smallthingz.centeral.network.VpnOwner
import com.smallthingz.centeral.network.VpnStatus
import com.smallthingz.centeral.network.endpointDeviceHostname
import java.util.concurrent.AbstractExecutorService
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.delay
import org.json.JSONArray
import org.json.JSONObject

internal object PhysicalOverviewFixture {
    val account = "a".repeat(64)
    val studio = "b".repeat(64)
    val travel = "c".repeat(64)
    val home = "d".repeat(64)
    const val generation = "physical-overview-fixture"
    const val presentation = "synthetic-installed-route"
    const val ip = "100.90.0.2"
    val hostname: String get() = checkNotNull(endpointDeviceHostname(account, studio))
    var deviceNames by mutableStateOf(true)
    var routeCurrent by mutableStateOf(true)
    val names = listOf("My phone", "Studio laptop", "Travel tablet", "Home desktop")
    val statuses = listOf("Android · This device", "Linux · Connected · Direct · local address",
        "Android · Connected · Via relay", "Windows · Linked")
    val prohibitedWork = AtomicInteger(0)
    val selection = PhysicalAddressSelection()
    var overviewScroll: ScrollState? = null
    var overviewScope: CoroutineScope? = null

    fun blocked(action: String): Nothing {
        prohibitedWork.incrementAndGet()
        throw RejectedExecutionException("Fixture does not execute $action")
    }
}

internal class PhysicalAddressSelection : Clipboard, TextContextMenuProvider {
    private class Menu(val provider: TextContextMenuDataProvider) : TextContextMenuSession {
        val closed = CompletableDeferred<Unit>()
        override fun close() { closed.complete(Unit) }
    }

    private var active: Menu? = null
    var copied: String? = null
        private set
    var writes = 0
        private set
    var menuRequests = 0
        private set

    override suspend fun getClipEntry(): ClipEntry? = null
    override suspend fun setClipEntry(clipEntry: ClipEntry?) {
        val data = checkNotNull(clipEntry).clipData
        check(data.itemCount == 1)
        copied = checkNotNull(data.getItemAt(0).text).toString()
        writes++
    }

    override suspend fun showTextContextMenu(dataProvider: TextContextMenuDataProvider) {
        menuRequests++
        val menu = Menu(dataProvider)
        check(active == null)
        active = menu
        try {
            menu.closed.await()
        } finally {
            if (active === menu) active = null
        }
    }

    private fun item(menu: Menu, key: Any): TextContextMenuItem? =
        menu.provider.data().components.filterIsInstance<TextContextMenuItem>().singleOrNull { it.key == key }

    fun offered(key: Any): Boolean = active?.let { item(it, key) != null } == true

    fun perform(key: Any) {
        val menu = checkNotNull(active)
        checkNotNull(item(menu, key)).onClick(menu)
    }

    fun reset() {
        active?.close()
        active = null
        copied = null
        writes = 0
        menuRequests = 0
    }
}

private class PhysicalOverviewExecutor : AbstractExecutorService() {
    @Volatile private var closed = false
    override fun execute(command: Runnable) = PhysicalOverviewFixture.blocked("device control work")
    override fun shutdown() { closed = true }
    override fun shutdownNow(): MutableList<Runnable> { shutdown(); return mutableListOf() }
    override fun isShutdown(): Boolean = closed
    override fun isTerminated(): Boolean = closed
    override fun awaitTermination(timeout: Long, unit: TimeUnit): Boolean = closed
}

@Composable
internal fun PhysicalOverview() {
    val fixture = PhysicalOverviewFixture
    val app = LocalContext.current.applicationContext as Application
    val executor = remember(app) { PhysicalOverviewExecutor() }
    val binding = remember { BuiltInTunnelBinding(fixture.account, 1, fixture.generation) }
    val peers = remember { listOf(MeshDeviceUi(fixture.studio, fixture.names[1], "Linux"),
        MeshDeviceUi(fixture.travel, fixture.names[2], "Android"), MeshDeviceUi(fixture.home, fixture.names[3], "Windows")) }
    val deviceMesh = remember(app, executor) {
        DeviceMeshModel(app, executor).also { model ->
            model.bind(binding)
            model.updateDevices(binding, peers)
            model.select(fixture.studio, true)
            model.publish(1) { current -> current.copy(
                owner = VpnOwner(fixture.account, binding.accountGeneration, fixture.generation),
                meshPresentationId = fixture.presentation, hasOriginalOwner = true,
                selectionLocked = true, phase = "starting") }
        }
    }
    val scroll = rememberScrollState()
    val scope = rememberCoroutineScope()
    DisposableEffect(executor, scroll, scope) {
        fixture.overviewScroll = scroll
        fixture.overviewScope = scope
        onDispose {
            fixture.deviceNames = true
            fixture.routeCurrent = true
            fixture.selection.reset()
            fixture.overviewScroll = null
            fixture.overviewScope = null
            executor.shutdown()
        }
    }
    val snapshot = remember {
        fun row(id: String, index: Int, platform: String) = JSONObject().put("id", id)
            .put("name", fixture.names[index]).put("platform", platform).put("current", index == 0).put("revoked", false)
        JSONObject().put("local_public_key", fixture.account).put("devices", JSONArray()
            .put(row("1".repeat(64), 0, "android")).put(row(fixture.studio, 1, "linux"))
            .put(row(fixture.travel, 2, "android")).put(row(fixture.home, 3, "windows")))
    }
    val liveSample = remember {
        fun metric(id: String, route: String) = JSONObject().put("account_public_key", fixture.account)
            .put("device_id", id).put("route", route)
        val endpoint = "192.0.2.3:4242"
        val response = JSONObject().put("result", "connection_metrics").put("provider_generation", fixture.generation)
            .put("data", JSONArray().put(metric(fixture.studio, "direct").put("remote_endpoint", endpoint)
                .put("selected_local_candidate", JSONObject().put("endpoint", endpoint)))
                .put(metric(fixture.travel, "relayed")))
        val sample = decodeDeviceLiveSample(binding, fixture.generation, response)
        check(sample.routes == mapOf(fixture.studio to DeviceLiveRoute.DirectLocal, fixture.travel to DeviceLiveRoute.Relayed))
        sample
    }
    var liveStatus by remember(liveSample) {
        mutableStateOf(DeviceLiveStatusState(binding, liveSample, requestStartedMillis = android.os.SystemClock.elapsedRealtime()))
    }
    LaunchedEffect(liveSample) {
        // Preserve the real freshness gate while keeping the synthetic observation live during slow device layout.
        while (true) {
            delay(2_000)
            liveStatus = liveStatus.copy(requestStartedMillis = android.os.SystemClock.elapsedRealtime())
        }
    }
    val vpn = if (fixture.routeCurrent) {
        VpnStatus.MeshConnected(fixture.presentation, mapOf(fixture.studio to fixture.ip), 1280,
            deviceNames = fixture.deviceNames)
    } else null
    var search by remember { mutableStateOf("") }
    Column(Modifier.fillMaxSize().verticalScroll(scroll).padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text("Device layout fixture", style = MaterialTheme.typography.labelMedium)
        CompositionLocalProvider(
            LocalClipboard provides fixture.selection,
            LocalTextContextMenuToolbarProvider provides fixture.selection,
        ) {
            OverviewPage(snapshot, deviceMesh, binding, liveStatus, search, { search = it },
                mutationsEnabled = true, responsesEnabled = true, inventoryCurrent = true, renameDeviceId = null,
                onNavigate = { fixture.blocked("navigation") }, onSendFiles = { fixture.blocked("file sending") },
                onAddDevice = { fixture.blocked("device pairing") }, onRenameDevice = { fixture.blocked("device rename") },
                onRevokeDevice = { fixture.blocked("device removal") },
                onRespondDevicePairing = { _, _ -> fixture.blocked("pairing response") },
                meshState = deviceMesh.state.value, nativeMesh = vpn)
            // Equal fixture-only slack permits the same visible card anchor in both arms.
            Spacer(Modifier.height(640.dp))
        }
    }
}
