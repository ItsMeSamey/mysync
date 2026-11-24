package com.smallthingz.centeral

import android.app.Application
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Surface
import androidx.compose.runtime.mutableStateOf
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.semantics.getOrNull
import androidx.compose.ui.unit.dp
import com.smallthingz.centeral.network.VpnStatus
import java.time.Duration
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowChoreographer
import org.robolectric.shadows.ShadowDialog

/** Actual Compose projections/callbacks only; no Provider, JNI, consent grant or VPN activation. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE, qualifiers = "w360dp-h640dp-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class DeviceMeshLayoutTest {
    @Test fun overviewAddressSearchUsesOnlyInstalledRoutesForTheCurrentInventory() {
        val owner = com.smallthingz.centeral.network.VpnOwner("a".repeat(64), 4, "provider")
        val binding = BuiltInTunnelBinding(owner.account, owner.accountGeneration)
        val laptop = "b".repeat(64)
        val twin = "c".repeat(64)
        val revoked = "d".repeat(64)
        val missing = "e".repeat(64)
        val current = "f".repeat(64)
        val duplicate = "9".repeat(64)
        fun row(id: String, revoked: Boolean = false, current: Boolean = false) = org.json.JSONObject()
            .put("id", id).put("name", "Work laptop").put("platform", "linux")
            .put("revoked", revoked).put("current", current)
        val first = row(laptop)
        val second = row(twin)
        val inventory = org.json.JSONObject().put("local_public_key", owner.account).put("devices", org.json.JSONArray()
            .put(first).put(second).put(row(revoked, revoked = true)).put(row(current, current = true))
            .put(row(duplicate)).put(row(duplicate)))
        val mesh = DeviceMeshUiState(owner = owner, binding = binding, meshPresentationId = "installed",
            hasOriginalOwner = true, selected = listOf(laptop, twin, revoked, missing, current, duplicate))
        val native = VpnStatus.MeshConnected("installed", mapOf(laptop to "100.90.0.2", twin to "100.90.0.3",
            revoked to "100.90.0.4", missing to "100.90.0.5", current to "100.90.0.6", duplicate to "100.90.0.7"), 1280, deviceNames = true)
        val routes = installedOverviewRoutes(inventory, binding, true, mesh, native)
        assertEquals(setOf(laptop, twin), routes.keys)
        val hostname = requireNotNull(com.smallthingz.centeral.network.endpointDeviceHostname(owner.account, laptop))
        assertEquals("100.90.0.2 · $hostname", routes.getValue(laptop).label)
        fun matching(query: String, supplied: Map<String, InstalledOverviewRoute>) = listOf(first, second)
            .filter { overviewDeviceMatchesSearch(it, query, supplied) }.map { it.getString("id") }
        assertEquals(listOf(laptop, twin), matching("work laptop", routes))
        assertEquals(listOf(laptop, twin), matching("linux", routes))
        assertEquals(listOf(laptop), matching("100.90.0.2", routes))
        assertEquals(listOf(laptop), matching(hostname.uppercase(), routes))
        val addressOnly = installedOverviewRoutes(inventory, binding, true, mesh, native.copy(deviceNames = false))
        assertEquals(listOf(laptop), matching("100.90.0.2", addressOnly))
        assertTrue(matching(hostname, addressOnly).isEmpty())
        val withdrawn = listOf(
            installedOverviewRoutes(inventory, binding, true, mesh.copy(disconnectRequested = true), native),
            installedOverviewRoutes(inventory, binding, true, mesh, VpnStatus.Stopped),
            installedOverviewRoutes(inventory, binding, true, mesh, native.copy(presentationId = "old")),
            installedOverviewRoutes(inventory, binding.copy(accountGeneration = 5), true, mesh, native),
            installedOverviewRoutes(inventory, binding.copy(accountId = "7".repeat(64)), true, mesh, native),
            installedOverviewRoutes(inventory, binding, false, mesh, native),
        )
        for (empty in withdrawn) {
            assertTrue(empty.isEmpty())
            assertTrue(matching("100.90.0.2", empty).isEmpty())
            assertTrue(matching(hostname, empty).isEmpty())
            assertEquals(listOf(laptop, twin), matching("work laptop", empty))
        }
    }
    @Test fun reviewAndOriginalOwnerCleanupRemainReachableAtCompactAndWideSizes() = inspectMesh(false)

    @Test fun optionalDeviceNamesConsentAndPolicyRemainReachable() = inspectMesh(true)

    @Test @Config(sdk = [28])
    fun unavailableDeviceNamesPreserveAddressConnections() = inspectMesh(true)

    @Test fun installedAddressesRequireTheCurrentSelectionAndEnrollment() {
        val owner = com.smallthingz.centeral.network.VpnOwner("a".repeat(64), 1, "generation")
        val state = DeviceMeshUiState(owner = owner, hasOriginalOwner = true, meshPresentationId = "original",
            binding = BuiltInTunnelBinding(owner.account, 1), selected = listOf("peer"), phase = "starting")
        val active = VpnStatus.MeshConnected("original", mapOf("other" to "100.90.0.3", "peer" to "100.90.0.2"), 1280)
        assertEquals(mapOf("peer" to "100.90.0.2"), installedDeviceAddresses(state, active))
        for (unavailable in listOf(state.copy(meshPresentationId = "replacement"), state.copy(binding = null),
            state.copy(binding = BuiltInTunnelBinding(owner.account, 2)), state.copy(binding = BuiltInTunnelBinding(owner.account, 1, "replacement")),
            state.copy(selected = emptyList()), state.copy(cleanupRequired = true), state.copy(disconnectRequested = true),
            state.copy(phase = "stopping"), state.copy(phase = "closed"))) {
            assertTrue(installedDeviceAddresses(unavailable, active).isEmpty())
        }
        assertTrue(installedDeviceAddresses(state, VpnStatus.Connecting).isEmpty())
    }

    private data class LayoutCase(val width: Int, val height: Int, val fontScale: Float, val mode: ThemeMode)

    @Test fun overviewInstalledAddressWrapsAndKeepsFocusedSearchAfterDisconnect() = inspectMesh(dnsOnly = true, overviewOnly = true)

    @Test fun firstDeviceSearchPrecedesIdleRefreshAndKeepsRecoveryAboveIt() =
        inspectMesh(dnsOnly = true, overviewOnly = true, firstDevice = true)

    @Test fun clearDeviceSearchShowsKeyboardOutlineAndReturnsFocus() =
        inspectMesh(dnsOnly = true, overviewOnly = true, firstDevice = true, clearFocusOnly = true)

    @Test fun mixedPeersOverviewAndInstalledPeerDetails() =
        inspectMesh(dnsOnly = true, overviewOnly = true, mixedPeerOnly = true)

    @Test fun matchedDeviceRowDensityAndDisclosure() =
        inspectMesh(dnsOnly = true, overviewOnly = true, mixedPeerOnly = true, rowDensityOnly = true)

    private fun inspectMesh(
        dnsOnly: Boolean,
        overviewOnly: Boolean = false,
        firstDevice: Boolean = false,
        clearFocusOnly: Boolean = false,
        mixedPeerOnly: Boolean = false,
        rowDensityOnly: Boolean = false,
    ) {
        val cases = if (clearFocusOnly) listOf(ThemeMode.Light, ThemeMode.Dark).flatMap { mode ->
            listOf(1f, 2f).map { scale -> LayoutCase(360, 640, scale, mode) }
        } else if (rowDensityOnly) listOf(ThemeMode.Light, ThemeMode.Dark).flatMap { mode ->
            listOf(1f, 2f).map { scale -> LayoutCase(360, 640, scale, mode) }
        } else if (mixedPeerOnly) listOf(ThemeMode.Light, ThemeMode.Dark).map { LayoutCase(360, 640, 1f, it) }
            else if (firstDevice) listOf(1f, 2f).map { scale -> LayoutCase(360, 640, scale, ThemeMode.Light) }
            else if (overviewOnly) listOf(LayoutCase(360, 640, 2f, ThemeMode.Light))
            else if (dnsOnly) listOf(ThemeMode.Light, ThemeMode.Dark).flatMap { mode ->
            listOf(1f, 2f).map { scale -> LayoutCase(360, 640, scale, mode) }
        } else listOf(LayoutCase(360, 640, 1f, ThemeMode.Light), LayoutCase(900, 412, 1f, ThemeMode.Light))
        for ((width, height, fontScale, themeMode) in cases) {
            val originalFontScale = RuntimeEnvironment.getFontScale()
            val controller = Robolectric.buildActivity(ComponentActivity::class.java)
            val paused = ShadowChoreographer.isPaused()
            val delay = ShadowChoreographer.getFrameDelay()
            var host: ComposeView? = null
            val recomposers = linkedSetOf<androidx.compose.runtime.Recomposer>()
            var primary: Throwable? = null
            var addressStartupFailure: AssertionError? = null
            val review = mutableStateOf<MeshReviewUi?>(MeshReviewUi("fixture-review", listOf(MeshDeviceUi("2".repeat(64), "My other computer", "Linux"),
                MeshDeviceUi("4".repeat(64), "My other computer", "Android")), listOf(MeshDeviceUi("3".repeat(64), "Earlier device", "Linux"))).takeUnless { dnsOnly })
            val state = mutableStateOf(DeviceMeshUiState(hasOriginalOwner = true, devices = listOf(MeshDeviceUi("2".repeat(64), "My other computer"), MeshDeviceUi("4".repeat(64), "My phone")),
                phase = "starting", consent = MeshConsent("fixture-consent", listOf("2".repeat(64), "4".repeat(64)), 1)))
            val native = mutableStateOf<VpnStatus?>(null)
            val selection = mutableStateOf<DeviceMeshUiState?>(null)
            val selectionSnapshot = mutableStateOf(org.json.JSONObject())
            val subnetReview = mutableStateOf<SubnetReviewUi?>(null)
            val overviewSearch = mutableStateOf("")
            val overviewLiveStatus = mutableStateOf(DeviceLiveStatusState())
            val actions = mutableListOf<String>()
            fun roots(view: View): List<ViewRootForTest> = buildList {
                fun visit(current: View) {
                    if (current is ViewRootForTest) add(current)
                    if (current is ViewGroup) repeat(current.childCount) { visit(current.getChildAt(it)) }
                }
                visit(view)
            }
            fun views() = listOf(controller.get().window.decorView) + ShadowDialog.getShownDialogs()
                .filter { it.isShowing }.mapNotNull { it.window?.decorView }
            fun nodes() = buildList<SemanticsNode> {
                fun visit(node: SemanticsNode) { add(node); node.children.forEach(::visit) }
                views().takeLast(1).flatMap(::roots).forEach { visit(it.semanticsOwner.rootSemanticsNode) }
            }
            fun hasText(node: SemanticsNode, value: String) = node.config.contains(SemanticsProperties.Text) &&
                node.config[SemanticsProperties.Text].any { it.text == value }
            fun text(value: String) = nodes().first { hasText(it, value) }
            fun action(value: String) = nodes().single { hasText(it, value) && it.config.contains(SemanticsActions.OnClick) }
            fun contains(node: SemanticsNode, id: Int): Boolean = node.id == id || node.children.any { contains(it, id) }
            fun ancestors(view: View, decor: View): List<View> = buildList {
                var current: View? = view
                while (current != null) {
                    add(current)
                    if (current === decor) break
                    current = current.parent as? View
                }
                check(lastOrNull() === decor) { "Compose root must belong to its captured decor" }
            }
            fun owner(node: SemanticsNode): Pair<View, ViewRootForTest> = views().takeLast(1).flatMap { decor ->
                roots(decor).filter { contains(it.semanticsOwner.rootSemanticsNode, node.id) }.map { decor to it }
            }.single()
            fun inDecor(view: View, decor: View, rectangle: android.graphics.RectF): android.graphics.RectF {
                val matrix = android.graphics.Matrix()
                view.transformMatrixToGlobal(matrix)
                decor.transformMatrixToLocal(matrix)
                return android.graphics.RectF(rectangle).also { matrix.mapRect(it) }
            }
            fun geometry() = views().flatMap { decor -> roots(decor).flatMap { root ->
                ancestors(root.view, decor).map { view -> listOf<Any>(view, view.left, view.top,
                    view.width, view.height, view.measuredWidth, view.measuredHeight, view.isLayoutRequested) } +
                    listOf(listOf<Any>(root.view, root.semanticsOwner.rootSemanticsNode.size))
            } }
            var captureFailure: (() -> Unit)? = null
            fun frame(label: String, deadline: Long = System.nanoTime() + TimeUnit.SECONDS.toNanos(10),
                onTimeout: ((AssertionError, Boolean, Boolean, List<List<Any>>?) -> Unit)? = null, ready: () -> Boolean) {
                var previousGeometry: List<List<Any>>? = null
                var settled: Boolean
                var sameGeometry: Boolean
                do {
                    androidx.compose.runtime.snapshots.Snapshot.sendApplyNotifications()
                    shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                    views().forEach { view ->
                        // Compose may resize a child after the previous parent layout.
                        // Let the normal Android ancestor measurement place that child again.
                        roots(view).forEach { root -> ancestors(root.view, view).forEach { it.forceLayout() } }
                        view.forceLayout()
                        view.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                            View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
                        view.layout(0, 0, width, height)
                        roots(view).forEach { root ->
                            root.measureAndLayoutForTest()
                            generateSequence(root.view) { it.parent as? View }.map {
                                it.getTag(androidx.compose.ui.R.id.androidx_compose_ui_view_composition_context)
                            }.filterIsInstance<androidx.compose.runtime.Recomposer>().firstOrNull()?.let(recomposers::add)
                        }
                    }
                    val currentGeometry = geometry()
                    settled = views().all { decor -> roots(decor).isNotEmpty() && roots(decor).all { root ->
                        ancestors(root.view, decor).all { view -> !view.isLayoutRequested && view.width > 0 &&
                            view.height > 0 && view.width == view.measuredWidth && view.height == view.measuredHeight }
                    } }
                    sameGeometry = currentGeometry == previousGeometry
                    if (settled && sameGeometry && ready()) return
                    previousGeometry = currentGeometry
                    Thread.sleep(2)
                } while (System.nanoTime() < deadline)
                val failure = AssertionError("Device connections did not reach $label at ${width}x$height")
                try { println("Owned mesh frame did not settle: viewport=${width}x$height geometry=${geometry()}") }
                catch (evidenceFailure: Throwable) { failure.addSuppressed(evidenceFailure) }
                try { onTimeout?.invoke(failure, settled, sameGeometry, previousGeometry) }
                catch (evidenceFailure: Throwable) { failure.addSuppressed(evidenceFailure) }
                throw failure
            }
            fun visible(node: SemanticsNode): Boolean {
                val (decor, root) = owner(node)
                val p = node.positionInRoot
                val b = node.boundsInRoot
                if (!p.x.isFinite() || !p.y.isFinite() || node.size.width <= 0 || node.size.height <= 0 ||
                    b.width + .5f < node.size.width || b.height + .5f < node.size.height) return false
                val full = inDecor(root.view, decor, android.graphics.RectF(p.x, p.y,
                    p.x + node.size.width, p.y + node.size.height))
                val clipped = inDecor(root.view, decor, android.graphics.RectF(b.left, b.top, b.right, b.bottom))
                if (listOf(full.left, full.top, full.right, full.bottom, clipped.left, clipped.top,
                        clipped.right, clipped.bottom).any { !it.isFinite() }) return false
                if (!clipped.intersect(0f, 0f, decor.width.toFloat(), decor.height.toFloat())) return false
                val chain = ancestors(root.view, decor)
                for (view in chain) {
                    view.clipBounds?.let { bounds ->
                        if (!clipped.intersect(inDecor(view, decor, android.graphics.RectF(bounds)))) return false
                    }
                    if (view is ViewGroup) {
                        if (view.clipChildren && !clipped.intersect(inDecor(view, decor,
                                android.graphics.RectF(0f, 0f, view.width.toFloat(), view.height.toFloat())))) return false
                        // Padding clipping is independent of child-bound clipping.
                        val hasPadding = view.paddingLeft != 0 || view.paddingTop != 0 || view.paddingRight != 0 || view.paddingBottom != 0
                        if (view.clipToPadding && hasPadding && !clipped.intersect(inDecor(view, decor, android.graphics.RectF(
                                view.paddingLeft.toFloat(), view.paddingTop.toFloat(),
                                (view.width - view.paddingRight).toFloat(), (view.height - view.paddingBottom).toFloat())))) return false
                    }
                }
                return full.width() > 0 && full.height() > 0 && clipped.left <= full.left + .5f &&
                    clipped.top <= full.top + .5f && clipped.right >= full.right - .5f && clipped.bottom >= full.bottom - .5f
            }
            fun reveal(value: String) {
                val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
                var selectedScroll: Int? = null
                var expected: Float? = null
                try {
                    // Disclosure callbacks publish through Compose. Wait for the exact
                    // target using this operation's same deadline before reading geometry.
                    frame("text $value", deadline) { nodes().any { hasText(it, value) } }
                    repeat(8) {
                        if (visible(text(value))) return
                        val target = text(value)
                        // Only an ancestor of this exact text may move it. The
                        // background card and dialog have independent scrollers.
                        val scrolling = nodes().lastOrNull { it.config.contains(SemanticsActions.ScrollBy) &&
                            it.config.contains(SemanticsProperties.VerticalScrollAxisRange) && contains(it, target.id) }
                            ?: error("No owned vertical ancestor for $value")
                        selectedScroll = scrolling.id
                        val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                        val viewport = scrolling.boundsInRoot
                        val top = target.positionInRoot.y
                        val bottom = top + target.size.height
                        // Bring the complete text into view, not its top to the center.
                        val delta = when {
                            top < viewport.top -> top - viewport.top
                            bottom > viewport.bottom -> bottom - viewport.bottom
                            else -> 0f
                        }
                        val destination = java.lang.Math.round((range.value() + delta).coerceIn(0f, range.maxValue())).toFloat()
                        expected = destination
                        assertTrue(requireNotNull(scrolling.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                        frame("scroll $value", deadline) {
                            val current = nodes().single { it.id == scrolling.id }.config[SemanticsProperties.VerticalScrollAxisRange]
                            visible(text(value)) || kotlin.math.abs(current.value() - destination) <= .5f
                        }
                    }
                    assertTrue("Complete text is reachable: $value", visible(text(value)))
                } catch (failure: Throwable) {
                    try {
                        val target = text(value)
                        val scrolling = nodes().firstOrNull { it.id == selectedScroll }
                        val range = scrolling?.config?.get(SemanticsProperties.VerticalScrollAxisRange)
                        val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        if (target.config.contains(SemanticsActions.GetTextLayoutResult))
                            target.config[SemanticsActions.GetTextLayoutResult].action?.invoke(layouts)
                        println("Owned mesh reveal failure viewport=${width}x$height target=${target.id} " +
                            "position=${target.positionInRoot} size=${target.size} bounds=${target.boundsInRoot} geometry=${geometry()} " +
                            "scroll=${scrolling?.id} viewport=${scrolling?.boundsInRoot} range=${range?.value?.invoke()}/${range?.maxValue?.invoke()} expected=$expected " +
                            "textLayouts=${layouts.map { layout -> "lines=${layout.lineCount},lastEnd=${if (layout.lineCount > 0) layout.getLineEnd(layout.lineCount - 1) else -1},overflow=${layout.didOverflowHeight},ellipsis=${(0 until layout.lineCount).any(layout::isLineEllipsized)}" }}")
                        captureFailure?.invoke()
                    } catch (evidenceFailure: Throwable) { failure.addSuppressed(evidenceFailure) }
                    throw failure
                }
            }
            fun click(value: String) {
                reveal(value)
                val node = action(value)
                assertTrue(visible(node))
                assertFalse(node.config.contains(SemanticsProperties.Disabled))
                assertTrue(requireNotNull(node.config[SemanticsActions.OnClick].action).invoke())
            }
            fun assertPeerRow(name: String, id: String, status: String) {
                val label = "Show ID ${id.take(12)}"
                reveal(label)
                assertEquals("Peer name appears once in the status card", 1, nodes().count { hasText(it, name) })
                val nameNode = text(name)
                val disclosure = action(label)
                val statusNode = nodes().filter { hasText(it, status) }.single { node ->
                    node.positionInRoot.y >= nameNode.positionInRoot.y + nameNode.size.height - .5f &&
                        node.positionInRoot.y + node.size.height <= disclosure.positionInRoot.y + .5f
                }
                assertTrue("Peer name is fully visible beside its status", visible(nameNode))
                assertTrue("Peer status is fully visible beside its identity control", visible(statusNode))
                assertTrue("Peer identity control is fully visible", visible(disclosure))
                assertTrue("Identity disclosure retains its 48dp target",
                    disclosure.size.height + .5f >= 48f * controller.get().resources.displayMetrics.density)
                assertFalse("The separate all-peer status list is not repeated", nodes().any {
                    hasText(it, "$name · ID ${id.take(12)} · $status")
                })
            }
            fun capture(name: String) {
                val view = views().last()
                if (dnsOnly) {
                    assertEquals("The captured window inherits the requested resource font scale",
                        fontScale, view.resources.configuration.fontScale, 0.001f)
                    val capturedRoots = roots(view)
                    assertTrue("The captured window has an actual Compose root", capturedRoots.isNotEmpty())
                    capturedRoots.forEach { root ->
                        assertEquals("The captured host or dialog root uses the requested font scale",
                            fontScale, root.density.fontScale, 0.001f)
                    }
                }
                val directory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() } ?: return
                assertEquals(width, view.width); assertEquals(height, view.height)
                val bitmap = android.graphics.Bitmap.createBitmap(width, height, android.graphics.Bitmap.Config.ARGB_8888)
                try {
                    view.draw(android.graphics.Canvas(bitmap))
                    val root = java.io.File(directory).toPath()
                    check(java.nio.file.Files.isDirectory(root))
                    java.nio.file.Files.newOutputStream(root.resolve("mesh-$name-${width}x$height.png"),
                        java.nio.file.StandardOpenOption.CREATE_NEW, java.nio.file.StandardOpenOption.WRITE).use {
                        check(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                    }
                } finally { bitmap.recycle() }
            }
            captureFailure = { capture("reveal-failure") }
            try {
                ShadowChoreographer.setPaused(true); ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
                // Set ordinary isolated resources so separate dialog roots inherit the scale too.
                if (dnsOnly) RuntimeEnvironment.setFontScale(fontScale)
                controller.setup().visible()
                val queuedRefresh = mutableListOf<Runnable>()
                val overviewModel = if (firstDevice || mixedPeerOnly) {
                    // Observe the ordinary action's admission without entering its Provider work.
                    val executor = object : ThreadPoolExecutor(0, 1, 1, TimeUnit.SECONDS, LinkedBlockingQueue<Runnable>()) {
                        override fun execute(command: Runnable) { queuedRefresh += command }
                    }
                    DeviceMeshModel(controller.get().application, executor).also {
                        controller.get().viewModelStore.put("mesh-first-device", it)
                    }
                } else if (overviewOnly) androidx.lifecycle.ViewModelProvider(controller.get(),
                    DeviceMeshModel.Factory(controller.get().application))[DeviceMeshModel::class.java] else null
                if (overviewOnly) {
                    val generation = "mixed-peer-fixture-generation".takeIf { mixedPeerOnly }
                    val binding = BuiltInTunnelBinding("a".repeat(64), 1, generation)
                    val peer = "b".repeat(64)
                    val twin = "c".repeat(64)
                    fun device(id: String) = org.json.JSONObject().put("id", id).put("name", "Work laptop")
                        .put("platform", "linux").put("current", false).put("revoked", false)
                    selectionSnapshot.value = org.json.JSONObject().put("local_public_key", binding.accountId)
                        .put("devices", org.json.JSONArray().put(device(peer)).put(device(twin)))
                    if (firstDevice) {
                        selectionSnapshot.value.put("devices", org.json.JSONArray().put(
                            device(peer).put("name", "My phone").put("platform", "android").put("current", true)))
                        val model = checkNotNull(overviewModel)
                        model.bind(binding)
                        model.updateDevices(binding, emptyList())
                        state.value = model.state.value
                        assertEquals(DeviceMeshUiState(binding = binding), state.value)
                    } else if (mixedPeerOnly) {
                        val metricsGeneration = checkNotNull(binding.providerGeneration)
                        val local = "1".repeat(64)
                        val linked = "2".repeat(64)
                        selectionSnapshot.value.put("devices", org.json.JSONArray()
                            .put(device(local).put("name", "My phone").put("platform", "android").put("current", true))
                            .put(device(peer).put("name", "Studio laptop"))
                            .put(device(twin).put("name", "Travel tablet").put("platform", "android"))
                            .put(device(linked).put("name", "Home desktop").put("platform", "windows")))
                        fun metric(id: String, route: String) = org.json.JSONObject()
                            .put("account_public_key", binding.accountId).put("device_id", id).put("route", route)
                        val endpoint = "192.0.2.3:4242"
                        val response = org.json.JSONObject().put("result", "connection_metrics")
                            .put("provider_generation", metricsGeneration).put("data", org.json.JSONArray()
                                .put(metric(peer, "direct").put("remote_endpoint", endpoint)
                                    .put("selected_local_candidate", org.json.JSONObject().put("endpoint", endpoint)))
                                .put(metric(twin, "relayed")))
                        val sample = decodeDeviceLiveSample(binding, metricsGeneration, response)
                        assertEquals(mapOf(peer to DeviceLiveRoute.DirectLocal, twin to DeviceLiveRoute.Relayed), sample.routes)
                        overviewLiveStatus.value = DeviceLiveStatusState(binding, sample,
                            requestStartedMillis = android.os.SystemClock.elapsedRealtime())
                        val model = checkNotNull(overviewModel)
                        model.bind(binding)
                        model.updateDevices(binding, listOf(MeshDeviceUi(peer, "Studio laptop", "Linux"),
                            MeshDeviceUi(twin, "Travel tablet", "Android"), MeshDeviceUi(linked, "Home desktop", "Windows")))
                        model.select(peer, true)
                        model.publish(1) { current -> current.copy(hasOriginalOwner = true,
                            owner = com.smallthingz.centeral.network.VpnOwner(binding.accountId, binding.accountGeneration, metricsGeneration),
                            meshPresentationId = "installed", selectionLocked = true, phase = "starting") }
                        state.value = model.state.value
                        val installed = VpnStatus.MeshConnected("installed", mapOf(peer to "100.90.0.2"), 1280, deviceNames = true)
                        native.value = installed
                        assertEquals(mapOf(peer to InstalledOverviewRoute("100.90.0.2",
                            "d-xo53xo53xo53xo53xo53xo53xo53xo53xo53xo53xo53xo53xo5q." +
                                "a-vkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkva.centeral.internal")),
                            installedOverviewRoutes(selectionSnapshot.value, binding, true, state.value, installed))
                    } else {
                        state.value = DeviceMeshUiState(binding = binding, hasOriginalOwner = true,
                            owner = com.smallthingz.centeral.network.VpnOwner(binding.accountId, binding.accountGeneration, "fixture"),
                            meshPresentationId = "installed", selected = listOf(peer), phase = "starting")
                        native.value = VpnStatus.MeshConnected("installed", mapOf(peer to "100.90.0.2"), 1280, deviceNames = true)
                    }
                }
                host = ComposeView(controller.get()).apply { setContent {
                    CenteralTheme(themeMode) {
                        Surface(Modifier.fillMaxSize()) {
                            Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp)) {
                                val selectionState = selection.value
                                if (overviewModel != null) {
                                    OverviewPage(selectionSnapshot.value, overviewModel, checkNotNull(state.value.binding),
                                        overviewLiveStatus.value, overviewSearch.value, { overviewSearch.value = it },
                                        mutationsEnabled = firstDevice || mixedPeerOnly, responsesEnabled = mixedPeerOnly,
                                        inventoryCurrent = true, renameDeviceId = null,
                                        onNavigate = { actions += "navigate" }, onSendFiles = { actions += "send" },
                                        onAddDevice = { actions += "add" }, onRenameDevice = { actions += "rename" },
                                        onRevokeDevice = { actions += "revoke" }, onRespondDevicePairing = { _, _ -> actions += "pair" },
                                        meshState = state.value, nativeMesh = native.value)
                                } else if (selectionState == null) {
                                    DeviceMeshStatusCard(state.value, native.value, onStop = { actions += "cleanup" }, onRefresh = { actions += "refresh" })
                                } else {
                                    DeviceMeshSelectionActions(selectionState, enabled = true,
                                        noOtherDevices = meshSelectionKnownEmpty(selectionSnapshot.value, selectionState.binding),
                                        canStart = true, onRemoveSelection = { actions += "remove-selection:$it" },
                                        onReview = {
                                            actions += "review-selection"
                                            if (dnsOnly) review.value = MeshReviewUi("dns-review", selectionState.available, emptyList())
                                        },
                                        onDeviceNames = if (dnsOnly) ({ enabled ->
                                            actions += "device-names:$enabled"
                                            selection.value = selectionState.copy(deviceNames = enabled)
                                        }) else null)
                                }
                                // Equal test-only slack makes the same card anchor reachable in both arms.
                                // It is outside the measured cards and does not qualify native scroll extent.
                                if (rowDensityOnly) Spacer(Modifier.height(height.dp))
                            }
                            review.value?.let { current -> DeviceMeshReviewDialog(current, false, !dnsOnly,
                                onCancel = { actions += "cancel"; review.value = null },
                                onConfirm = { actions += "unexpected-confirm" }, onStop = { actions += "disconnect-before-review" },
                                deviceNames = dnsOnly && selection.value?.deviceNames == true) }
                            subnetReview.value?.let { current -> SubnetReviewDialog(current, false,
                                onCancel = { actions += "subnet-cancel"; subnetReview.value = null },
                                onConfirm = { actions += "subnet-confirm"; subnetReview.value = null }) }
                        }
                    }
                } }
                controller.get().setContentView(host)
                if (mixedPeerOnly) {
                    val names = listOf("My phone", "Studio laptop", "Travel tablet", "Home desktop")
                    val labels = listOf("Android · This device", "Linux · Connected · Direct · local address",
                        "Android · Connected · Via relay", "Windows · Linked")
                    val collapsedLabels = listOf(labels[0], "Connected · Direct · local address",
                        "Connected · Via relay", labels[3])
                    val peer = "b".repeat(64)
                    val route = installedOverviewRoutes(selectionSnapshot.value,
                        checkNotNull(state.value.binding), true, state.value, native.value).getValue(peer)
                    assertNotNull(route.hostname)
                    fun detailsFor(name: String) = nodes().single { node ->
                        node.config.contains(SemanticsActions.OnClick) && node.config.contains(SemanticsProperties.ContentDescription) &&
                            node.config[SemanticsProperties.ContentDescription] == listOf("Details for $name")
                    }
                    fun details() = detailsFor(names[1])
                    fun expectUnclipped(value: String) {
                        val node = text(value)
                        val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                        val layout = layouts.single()
                        assertEquals(value, layout.layoutInput.text.text)
                        assertEquals(value.length, layout.getLineEnd(layout.lineCount - 1, visibleEnd = false))
                        for (line in 0 until layout.lineCount) {
                            assertFalse(layout.isLineEllipsized(line))
                            assertTrue(layout.getLineLeft(line) >= -.5f && layout.getLineRight(line) <= node.size.width + .5f)
                            assertTrue(layout.getLineTop(line) >= -.5f && layout.getLineBottom(line) <= node.size.height + .5f)
                        }
                    }
                    fun focused() = details().config.contains(SemanticsProperties.Focused) && details().config[SemanticsProperties.Focused]
                    fun enter() {
                        val now = android.os.SystemClock.uptimeMillis()
                        for (direction in listOf(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.ACTION_UP)) {
                            controller.get().dispatchKeyEvent(android.view.KeyEvent(now, now, direction, android.view.KeyEvent.KEYCODE_ENTER, 0))
                        }
                    }
                    // Wait for repeatable layout before finding the comparison anchor. At 2x text
                    // the status card can put the first device below the initial viewport; scrolling
                    // below establishes visibility before the row, target and focus assertions.
                    frame("initial mixed-peer Overview settles", System.nanoTime() + TimeUnit.SECONDS.toNanos(30)) {
                        listOf(names.first(), labels.first()).all { value -> nodes().any {
                            hasText(it, value) && it.size.width > 0 && it.size.height > 0 &&
                                it.positionInRoot.x.isFinite() && it.positionInRoot.y.isFinite()
                        } }
                    }
                    val first = text(names.first())
                    if (rowDensityOnly) {
                        println("Owned matched-row startup: theme=$themeMode fontScale=$fontScale " +
                            listOf(names.first(), labels.first()).joinToString { value ->
                                val node = text(value)
                                "$value[position=${node.positionInRoot},size=${node.size}," +
                                    "clipped=${node.boundsInRoot},visible=${visible(node)}]"
                            })
                    }
                    val scroll = nodes().last { contains(it, first.id) && it.config.contains(SemanticsActions.ScrollBy) &&
                        it.config.contains(SemanticsProperties.VerticalScrollAxisRange) }
                    val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
                    fun revealDetails() {
                        reveal(names[1])
                        val disclosure = details()
                        val viewport = nodes().single { it.id == scroll.id }.boundsInRoot
                        if (!visible(disclosure)) {
                            // At 2x the centered 48dp button extends beyond the shorter title.
                            // Reveal its complete bounds without changing keyboard focus.
                            val top = disclosure.positionInRoot.y
                            val bottom = top + disclosure.size.height
                            val pixels = if (top < viewport.top) kotlin.math.floor(top - viewport.top)
                                else kotlin.math.ceil(bottom - viewport.bottom)
                            assertTrue(requireNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f, pixels))
                        }
                        frame("Details and its title are fully visible") {
                            visible(details()) && visible(text(names[1]))
                        }
                    }
                    fun cardLayout(node: SemanticsNode) = generateSequence(node.layoutInfo) { it.parentInfo }
                        .first { it.parentInfo === scroll.layoutInfo }
                    fun cardBounds(node: SemanticsNode): Rect {
                        val layout = cardLayout(node)
                        val coordinates = layout.coordinates
                        check(coordinates.isAttached && coordinates.size.width == layout.width && coordinates.size.height == layout.height)
                        val start = coordinates.localToRoot(Offset.Zero)
                        return Rect(start.x, start.y, start.x + layout.width, start.y + layout.height)
                    }
                    val anchorTop = if (rowDensityOnly) cardBounds(first).top else first.positionInRoot.y
                    val delta = anchorTop - scroll.boundsInRoot.top - 20f
                    val requested = range.value() + delta
                    val target = requested.coerceIn(0f, range.maxValue())
                    if (rowDensityOnly) assertEquals("The matched anchor must be reachable without clamping", requested, target, 0f)
                    assertTrue(requireNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                    frame("four complete mixed-peer rows at one list anchor") {
                        val currentScroll = nodes().single { it.id == scroll.id }
                        val current = currentScroll.config[SemanticsProperties.VerticalScrollAxisRange]
                        kotlin.math.abs(current.value() - target) <= 1f &&
                            (!rowDensityOnly || kotlin.math.abs(cardBounds(text(names.first())).top - currentScroll.boundsInRoot.top - 20f) <= 1f) &&
                            (names + collapsedLabels + route.ipv4).all { value -> nodes().any { hasText(it, value) &&
                                (rowDensityOnly || visible(it)) } } && nodes().none { hasText(it, route.label) }
                    }
                    for (index in 1..2) {
                        assertEquals(listOf(labels[index]), text(collapsedLabels[index]).config
                            .getOrNull(SemanticsProperties.ContentDescription))
                    }
                    assertTrue("Unobserved peer is linked; metrics did not report it offline", nodes().none { node ->
                        node.config.contains(SemanticsProperties.Text) &&
                            node.config[SemanticsProperties.Text].any { it.text.contains("Offline", ignoreCase = true) }
                    })
                    assertEquals("Only the selected LAN peer advertises an installed address",
                        1, nodes().count { hasText(it, route.ipv4) })
                    val suffix = themeMode.name.lowercase()
                    val rowCapture = "devices-row-density-$suffix-font${fontScale.toInt()}"
                    if (rowDensityOnly) {
                        val arm = requireNotNull(System.getenv("CENTERAL_DEVICE_ROWS_ARM"))
                        require(arm == "baseline" || arm == "candidate")
                        val viewport = nodes().single { it.id == scroll.id }.boundsInRoot
                        fun laidOut(node: SemanticsNode) = Rect(node.positionInRoot.x, node.positionInRoot.y,
                            node.positionInRoot.x + node.size.width, node.positionInRoot.y + node.size.height)
                        fun inside(bounds: Rect, outer: Rect) = bounds.width > 0f && bounds.height > 0f &&
                            bounds.left >= outer.left - .5f && bounds.right <= outer.right + .5f &&
                            bounds.top >= outer.top - .5f && bounds.bottom <= outer.bottom + .5f
                        fun overlaps(a: Rect, b: Rect) = minOf(a.right, b.right) - maxOf(a.left, b.left) > .5f &&
                            minOf(a.bottom, b.bottom) - maxOf(a.top, b.top) > .5f
                        fun checkboxFor(name: String) = nodes().singleOrNull { node ->
                            node.config.contains(SemanticsProperties.ToggleableState) &&
                                node.config.contains(SemanticsProperties.ContentDescription) &&
                                node.config[SemanticsProperties.ContentDescription].singleOrNull()?.startsWith("Select $name, ID ") == true
                        }
                        fun rowLabels(index: Int) = listOf(names[index], collapsedLabels[index]) +
                            (if (index == 1) listOf(route.ipv4) else emptyList())
                        fun effectiveTarget(node: SemanticsNode, outer: Rect): Boolean {
                            val bounds = node.touchBoundsInRoot
                            return visible(node) && inside(bounds, outer) && bounds.width + .5f >= 48f && bounds.height + .5f >= 48f
                        }
                        val rows = org.json.JSONArray()
                        val cardLayouts = names.map { cardLayout(text(it)) }
                        assertEquals(names.size, cardLayouts.toSet().size)
                        val cards = names.map { cardBounds(text(it)) }
                        cards.zipWithNext().forEach { (before, after) -> assertTrue(before.bottom <= after.top + .5f) }
                        for ((index, name) in names.withIndex()) {
                            val rowTexts = rowLabels(index)
                            rowTexts.forEach(::expectUnclipped)
                            val title = text(name)
                            val disclosure = detailsFor(name)
                            val checkbox = checkboxFor(name)
                            if (index == 0) assertNull(checkbox) else {
                                val selection = requireNotNull(checkbox)
                                assertEquals(if (index == 1) androidx.compose.ui.state.ToggleableState.On else androidx.compose.ui.state.ToggleableState.Off,
                                    selection.config[SemanticsProperties.ToggleableState])
                                assertTrue(selection.config.contains(SemanticsProperties.Disabled))
                            }
                            val texts = rowTexts.map(::text)
                            val controls = listOfNotNull(checkbox, disclosure)
                            val card = cards[index]
                            val padded = Rect(card.left + 12f, card.top + 12f, card.right - 12f, card.bottom - 12f)
                            for (node in texts + controls) {
                                assertSame("All content belongs to the same measured card", cardLayouts[index], cardLayout(node))
                                assertTrue("Content stays inside the card's 12dp padding", inside(laidOut(node), padded))
                            }
                            assertEquals("Collapsed", disclosure.config[SemanticsProperties.StateDescription])
                            if (arm == "candidate") {
                                assertTrue("Details stays beside $name", disclosure.positionInRoot.x >= title.positionInRoot.x + title.size.width - .5f &&
                                    disclosure.positionInRoot.y < title.positionInRoot.y + title.size.height &&
                                    disclosure.positionInRoot.y + disclosure.size.height > title.positionInRoot.y)
                            }
                            val complete = inside(card, viewport) && texts.all(::visible) && controls.all { effectiveTarget(it, viewport) }
                            rows.put(org.json.JSONObject().put("name", name)
                                .put("top", card.top.toDouble()).put("bottom", card.bottom.toDouble())
                                .put("left", card.left.toDouble()).put("right", card.right.toDouble())
                                .put("checkbox_visible_at_anchor", checkbox?.let { effectiveTarget(it, viewport) } ?: org.json.JSONObject.NULL)
                                .put("disclosure_visible_at_anchor", effectiveTarget(disclosure, viewport))
                                .put("complete_at_anchor", complete))
                        }
                        if (arm == "candidate") assertEquals(text(names[1]).positionInRoot.x, text(route.ipv4).positionInRoot.x, .5f)
                        val snapshot = org.json.JSONObject().put("arm", arm).put("font_scale", fontScale.toDouble())
                            .put("theme", suffix).put("width", width).put("height", height)
                            .put("viewport_height", viewport.height.toDouble())
                            .put("first_card_from_viewport_top", (cards.first().top - viewport.top).toDouble())
                            .put("card_span", (cards.last().bottom - cards.first().top).toDouble())
                            .put("rows", rows)
                        System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                            java.nio.file.Files.writeString(java.io.File(directory, "$rowCapture-geometry.json").toPath(),
                                snapshot.toString(2) + "\n", java.nio.file.StandardOpenOption.CREATE_NEW, java.nio.file.StandardOpenOption.WRITE)
                        }
                        capture("$rowCapture-list")
                        // At large text each complete card must fit in the actual scrolling viewport independently.
                        for ((index, name) in names.withIndex()) {
                            fun currentViewport() = nodes().single { it.id == scroll.id }.boundsInRoot
                            val card = cardBounds(text(name))
                            val window = currentViewport()
                            if (!inside(card, window)) {
                                val pixels = if (card.top < window.top) kotlin.math.floor(card.top - window.top)
                                    else kotlin.math.ceil(card.bottom - window.bottom)
                                assertTrue(requireNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f, pixels))
                            }
                            frame("entire card for $name") { inside(cardBounds(text(name)), currentViewport()) }
                            val visibleCard = cardBounds(text(name))
                            val texts = rowLabels(index).map(::text)
                            val disclosure = detailsFor(name)
                            val checkbox = checkboxFor(name)
                            val controls = listOfNotNull(checkbox, disclosure)
                            assertTrue("Every label is fully visible for $name", texts.all(::visible))
                            assertTrue("Both effective control targets fit for $name", controls.all { effectiveTarget(it, visibleCard) })
                            if (checkbox != null) assertFalse("Selection and Details targets do not overlap",
                                overlaps(checkbox.touchBoundsInRoot, disclosure.touchBoundsInRoot))
                            assertTrue("No control target overlaps row text", controls.none { control ->
                                texts.any { overlaps(control.touchBoundsInRoot, laidOut(it)) }
                            })
                        }
                        revealDetails()
                    } else capture("devices-mixed-peers-$suffix-list")
                    controller.windowFocusChanged(true)
                    val root = owner(details()).second
                    frame("mixed-peer Overview window gains focus") {
                        root.view.hasWindowFocus() && org.robolectric.util.ReflectionHelpers
                            .callInstanceMethod<androidx.compose.ui.platform.WindowInfo>(root, "getWindowInfo").isWindowFocused
                    }
                    val input = org.robolectric.util.ReflectionHelpers
                        .callInstanceMethod<androidx.compose.ui.input.InputModeManager>(root, "getInputModeManager")
                    assertTrue(input.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
                    val disclosureId = details().id
                    assertTrue(requireNotNull(details().config[SemanticsActions.RequestFocus].action).invoke())
                    frame("Studio laptop details is keyboard focused") { focused() && visible(details()) }
                    enter()
                    frame("Enter expands Studio laptop and preserves disclosure focus") {
                        details().id == disclosureId && focused() &&
                            details().config[SemanticsProperties.StateDescription] == "Expanded" && nodes().any { hasText(it, peer) }
                    }
                    val expanded = listOf(names[1], labels[1], "IP address", route.ipv4, "Show hostname",
                        "Device ID", peer, "Rename device", "Send files", "Network access", "Remove device")
                    if (rowDensityOnly) {
                        for (label in expanded) reveal(label)
                    } else {
                        reveal("Remove device")
                        frame("default addresses and selected peer actions fit together") {
                            expanded.all { value -> nodes().any { hasText(it, value) && visible(it) } } &&
                                details().id == disclosureId && focused() && visible(details())
                        }
                    }
                    expectUnclipped(route.ipv4)
                    assertTrue(nodes().none { hasText(it, route.label) })
                    route.hostname?.let { hostname ->
                        assertTrue(nodes().none { hasText(it, hostname) })
                        reveal("Show hostname")
                        assertTrue(requireNotNull(action("Show hostname").config[SemanticsActions.OnClick].action).invoke())
                        frame("explicit hostname disclosure completes") {
                            nodes().any { hasText(it, hostname) } && nodes().any { hasText(it, "Hide hostname") }
                        }
                        expectUnclipped(hostname)
                        reveal("Hide hostname")
                        assertTrue(requireNotNull(action("Hide hostname").config[SemanticsActions.OnClick].action).invoke())
                        frame("hostname disclosure closes") {
                            nodes().none { hasText(it, hostname) } && nodes().any { hasText(it, "Show hostname") }
                        }
                    }
                    assertEquals("Hostname disclosure keeps the original Details identity at $themeMode/$fontScale",
                        disclosureId, details().id)
                    assertTrue("Hostname disclosure retains actual Details focus at $themeMode/$fontScale", focused())
                    revealDetails()
                    assertEquals("Scrolling preserves Details identity", disclosureId, details().id)
                    assertTrue("Scrolling preserves actual Details focus", focused())
                    assertTrue("The complete focused Details control is visible", visible(details()))
                    assertFalse(action("Rename device").config.contains(SemanticsProperties.Disabled))
                    assertFalse(action("Send files").config.contains(SemanticsProperties.Disabled))
                    assertTrue("Network access editing remains locked during active routing",
                        text("Network access").config.contains(SemanticsProperties.Disabled))
                    capture(if (rowDensityOnly) "$rowCapture-details" else "devices-mixed-peers-$suffix-details")
                    enter()
                    frame("Enter closes details and leaves focus on the same visible row") {
                        details().id == disclosureId && focused() && visible(details()) &&
                            details().config[SemanticsProperties.StateDescription] == "Collapsed" &&
                            nodes().any { hasText(it, route.ipv4) && visible(it) } &&
                            nodes().none { hasText(it, peer) || hasText(it, "IP address") || hasText(it, "Show hostname") }
                    }
                    assertTrue("No device or navigation action took place", actions.isEmpty())
                    continue
                }
                if (firstDevice) {
                    val refreshLabel = "Refresh device connections"
                    val phone = "My phone"
                    val addGuidance = "Add another device to share files and app settings between your devices."
                    val emptyHint = "No matching devices. Try a different name, platform or device ID."
                    fun field() = nodes().single { it.config.contains(SemanticsActions.SetText) }
                    fun has(value: String) = nodes().any { hasText(it, value) }
                    fun above(earlier: SemanticsNode, later: SemanticsNode) =
                        earlier.positionInRoot.y + earlier.size.height <= later.positionInRoot.y + .5f
                    frame("first-device order and reachable idle refresh") {
                        has(phone) && has(addGuidance) && has(refreshLabel) && visible(action("Add device")) && visible(field()) &&
                            visible(text(phone)) && visible(action(refreshLabel)) && above(field(), text(phone)) &&
                            above(text(phone), action(refreshLabel))
                    }
                    if (clearFocusOnly) {
                        controller.windowFocusChanged(true)
                        val (decor, root) = owner(field())
                        frame("Clear fixture window gains focus") {
                            root.view.hasWindowFocus() && org.robolectric.util.ReflectionHelpers
                                .callInstanceMethod<androidx.compose.ui.platform.WindowInfo>(root, "getWindowInfo").isWindowFocused
                        }
                        val input = org.robolectric.util.ReflectionHelpers
                            .callInstanceMethod<androidx.compose.ui.input.InputModeManager>(root, "getInputModeManager")
                        assertTrue(input.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
                        assertTrue(requireNotNull(field().config[SemanticsActions.RequestFocus].action).invoke())
                        assertTrue(requireNotNull(field().config[SemanticsActions.SetText].action)
                            .invoke(androidx.compose.ui.text.AnnotatedString("absent")))
                        fun clear() = nodes().single { node ->
                            node.config.contains(SemanticsActions.OnClick) && (hasText(node, "Clear") ||
                                (node.config.contains(SemanticsProperties.ContentDescription) &&
                                    node.config[SemanticsProperties.ContentDescription] == listOf("Clear device search")))
                        }
                        fun bounds(node: SemanticsNode): android.graphics.Rect {
                            val position = node.positionInRoot
                            val size = node.size
                            return android.graphics.Rect().also { snapped ->
                                inDecor(root.view, decor, android.graphics.RectF(position.x, position.y,
                                    position.x + size.width, position.y + size.height)).round(snapped)
                            }
                        }
                        fun draw(): android.graphics.Bitmap = android.graphics.Bitmap.createBitmap(
                            width, height, android.graphics.Bitmap.Config.ARGB_8888,
                        ).also { decor.draw(android.graphics.Canvas(it)) }
                        fun key(code: Int, modifiers: Int = 0) {
                            val now = android.os.SystemClock.uptimeMillis()
                            for (direction in listOf(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.ACTION_UP)) {
                                controller.get().dispatchKeyEvent(android.view.KeyEvent(now, now, direction, code, 0, modifiers))
                            }
                        }
                        frame("filtered search shows an unfocused Clear button") {
                            has("0 of 1 device") && field().config[SemanticsProperties.Focused] &&
                                visible(clear()) && !clear().config[SemanticsProperties.Focused]
                        }
                        val fieldId = field().id
                        val clearId = clear().id
                        val area = bounds(clear())
                        val label = "devices-clear-${themeMode.name.lowercase()}-font-${fontScale.toInt()}"
                        val touch = clear().touchBoundsInRoot
                        val density = controller.get().resources.displayMetrics.density
                        println("Clear visual layout=$area touch=$touch density=$density")
                        assertTrue("Clear keeps its 48dp touch target",
                            touch.width >= 48f * density && touch.height >= 48f * density)
                        capture("$label-unfocused")
                        val unfocused = draw()
                        try {
                            key(android.view.KeyEvent.KEYCODE_TAB)
                            frame("Tab focuses the same Clear button") {
                                clear().id == clearId && clear().config[SemanticsProperties.Focused] &&
                                    visible(clear()) && !field().config[SemanticsProperties.Focused]
                            }
                            frame("Clear outline and layout settle") { bounds(clear()) == area }
                            capture("$label-focused")
                            val focused = draw()
                            try {
                                assertEquals(area, bounds(clear()))
                                // Sample straight spans of the visual layout, away from the label and
                                // TextField underline. The separate expanded touch region is not painted.
                                val midX = area.centerX()
                                val midY = area.centerY()
                                val tracks = listOf<(Int, Int) -> Pair<Int, Int>>(
                                    { offset, depth -> (midX + offset) to (area.top + depth) },
                                    { offset, depth -> (midX + offset) to (area.bottom - 1 - depth) },
                                    { offset, depth -> (area.left + depth) to (midY + offset) },
                                    { offset, depth -> (area.right - 1 - depth) to (midY + offset) },
                                )
                                val contrasts = tracks.map { track -> (-2..2).map { offset ->
                                    (0..8).maxOf { depth ->
                                        val (x, y) = track(offset, depth)
                                        androidx.core.graphics.ColorUtils.calculateContrast(
                                            focused.getPixel(x, y), unfocused.getPixel(x, y),
                                        )
                                    }
                                }.min() }
                                println("Clear button outline at ${themeMode.name} ${fontScale}x: $contrasts")
                                assertTrue("All four Clear focus edges have at least 3:1 contrast: $contrasts",
                                    contrasts.all { it >= 3.0 })
                            } finally { focused.recycle() }
                        } finally { unfocused.recycle() }
                        key(android.view.KeyEvent.KEYCODE_TAB, android.view.KeyEvent.META_SHIFT_ON)
                        frame("Shift+Tab returns to visible search") {
                            field().id == fieldId && field().config[SemanticsProperties.Focused] && visible(field()) &&
                                !clear().config[SemanticsProperties.Focused] && visible(clear())
                        }
                        val beforeReturnTab = bounds(clear())
                        fun reportReturnedFocus() {
                            val target = clear()
                            println("Clear after return Tab: expected id=$clearId actual id=${target.id} " +
                                "focus=${target.config[SemanticsProperties.Focused]} visible=${visible(target)} " +
                                "original=$area beforeTab=$beforeReturnTab current=${bounds(target)}")
                        }
                        key(android.view.KeyEvent.KEYCODE_TAB)
                        try {
                            frame("Tab restores the same visible Clear focus") {
                                val target = clear()
                                val current = bounds(target)
                                target.id == clearId && target.config[SemanticsProperties.Focused] && visible(target) &&
                                    current.width() == area.width() && current.height() == area.height()
                            }
                        } catch (failure: AssertionError) {
                            try { reportReturnedFocus() }
                            catch (diagnostic: Throwable) { failure.addSuppressed(diagnostic) }
                            throw failure
                        }
                        reportReturnedFocus()
                        key(android.view.KeyEvent.KEYCODE_ENTER)
                        frame("Enter clears the query and gives focus back to search") {
                            overviewSearch.value.isEmpty() && visible(field()) && field().id == fieldId &&
                                field().config[SemanticsProperties.Focused] && nodes().none { hasText(it, "Clear") } && has(phone)
                        }
                        assertTrue(queuedRefresh.isEmpty())
                        continue
                    }
                    capture("overview-first-device-idle-font-${fontScale.toInt()}")
                    val refreshId = action(refreshLabel).id
                    val fieldId = field().id
                    val top = field().positionInRoot.y
                    controller.windowFocusChanged(true)
                    val root = owner(field()).second
                    frame("first-device window gains focus") {
                        root.view.hasWindowFocus() && org.robolectric.util.ReflectionHelpers
                            .callInstanceMethod<androidx.compose.ui.platform.WindowInfo>(root, "getWindowInfo").isWindowFocused
                    }
                    val input = org.robolectric.util.ReflectionHelpers
                        .callInstanceMethod<androidx.compose.ui.input.InputModeManager>(root, "getInputModeManager")
                    assertTrue(input.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
                    assertTrue(requireNotNull(field().config[SemanticsActions.RequestFocus].action).invoke())
                    for ((query, label) in listOf("My phone" to "1 of 1 device", "absent" to "0 of 1 device")) {
                        assertTrue(requireNotNull(field().config[SemanticsActions.SetText].action)
                            .invoke(androidx.compose.ui.text.AnnotatedString(query)))
                        frame("stable first-device search for $label") {
                            val matches = query != "absent"
                            val result = if (matches) phone else emptyHint
                            has(addGuidance) == matches && has(label) && has(result) && has(refreshLabel) &&
                                field().id == fieldId && field().config[SemanticsProperties.Focused] && visible(field()) &&
                                (!matches || kotlin.math.abs(field().positionInRoot.y - top) <= .5f) && visible(text(label)) &&
                                visible(text(result)) && visible(action(refreshLabel)) &&
                                above(text(result), action(refreshLabel)) && action(refreshLabel).id == refreshId
                        }
                        assertEquals(query != "absent", has(phone))
                    }
                    capture("overview-first-device-empty-font-${fontScale.toInt()}")
                    click(refreshLabel)
                    assertEquals(1, queuedRefresh.size)
                    assertTrue(checkNotNull(overviewModel).state.value.busy)
                    state.value = state.value.copy(error = "Owned recovery needs attention")
                    frame("recover-owner error stays above search") {
                        has(refreshLabel) && has("Owned recovery needs attention") && visible(action(refreshLabel)) &&
                            above(action(refreshLabel), field()) && above(text("Owned recovery needs attention"), field()) &&
                            action(refreshLabel).id == refreshId && field().id == fieldId
                    }
                    state.value = state.value.copy(hasOriginalOwner = true, cleanupRequired = true,
                        disconnectRequested = true, phase = "cleanup_pending")
                    val retry = "Retry disconnecting all devices"
                    frame("retained owner cleanup remains prominent") {
                        has(retry) && !has(refreshLabel) && visible(action(retry)) && above(action(retry), field())
                    }
                    capture("overview-first-device-cleanup-font-${fontScale.toInt()}")
                    assertEquals(1, queuedRefresh.size)
                    continue
                }
                if (overviewOnly) {
                    val address = "100.90.0.2"
                    val route = checkNotNull(native.value as? VpnStatus.MeshConnected)
                    val hostname = requireNotNull(com.smallthingz.centeral.network.endpointDeviceHostname(
                        checkNotNull(state.value.owner).account, route.peerAddresses.keys.single()))
                    val label = "$address · $hostname"
                    fun field() = nodes().single { it.config.contains(SemanticsActions.SetText) }
                    fun details() = nodes().filter { node -> node.config.contains(SemanticsActions.OnClick) &&
                        node.config.contains(SemanticsProperties.ContentDescription) &&
                        node.config[SemanticsProperties.ContentDescription] == listOf("Details for Work laptop") }
                    fun has(value: String) = nodes().any { hasText(it, value) }
                    val startup = System.nanoTime()
                    val continuationDeadline = startup + TimeUnit.SECONDS.toNanos(30)
                    fun addressRowsReady() = details().size == 2 && has(address) && !has(label)
                    fun reportAddressStartup(stage: String) {
                        println("Overview address startup $stage: elapsedMs=${TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startup)} " +
                            "details=${details().size} ipv4=${has(address)} combinedLabel=${has(label)}")
                    }
                    try {
                        frame("two same-name Devices rows with a compact installed address",
                            startup + TimeUnit.SECONDS.toNanos(10), onTimeout = { failure, settled, sameGeometry, geometry ->
                                addressStartupFailure = failure
                                try {
                                    reportAddressStartup("original deadline")
                                    println("Overview address deadline: settled=$settled sameGeometry=$sameGeometry geometry=$geometry")
                                    capture("overview-address-startup-deadline-font2")
                                } catch (diagnostic: Throwable) {
                                    println("Overview address deadline observation failed: $diagnostic")
                                    throw diagnostic
                                }
                            }, ready = ::addressRowsReady)
                    } catch (initial: AssertionError) {
                        if (initial !== addressStartupFailure || System.nanoTime() >= continuationDeadline) throw initial
                        frame("two same-name Devices rows with a compact installed address after startup allowance",
                            continuationDeadline, ready = ::addressRowsReady)
                    } finally {
                        runCatching { reportAddressStartup("final observation") }
                            .onFailure { println("Overview address final observation failed: $it") }
                    }
                    controller.windowFocusChanged(true)
                    val root = owner(field()).second
                    frame("owned Devices window gains focus") {
                        root.view.hasWindowFocus() && org.robolectric.util.ReflectionHelpers
                            .callInstanceMethod<androidx.compose.ui.platform.WindowInfo>(root, "getWindowInfo").isWindowFocused
                    }
                    val input = org.robolectric.util.ReflectionHelpers
                        .callInstanceMethod<androidx.compose.ui.input.InputModeManager>(root, "getInputModeManager")
                    assertTrue(input.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
                    val fieldId = field().id
                    assertTrue(requireNotNull(field().config[SemanticsActions.RequestFocus].action).invoke())
                    frame("Devices search is focused") { field().config.contains(SemanticsProperties.Focused) && field().config[SemanticsProperties.Focused] }
                    fun search(query: String) = assertTrue(requireNotNull(field().config[SemanticsActions.SetText].action)
                        .invoke(androidx.compose.ui.text.AnnotatedString(query)))
                    search(hostname.uppercase())
                    frame("exact hostname matches the installed peer without disclosing it") {
                        details().size == 1 && has(address) && !has(label) && field().id == fieldId &&
                            field().config[SemanticsProperties.Focused]
                    }
                    search(address)
                    frame("IPv4 matches only the installed same-name peer") {
                        details().size == 1 && has(address) && !has(label)
                    }
                    assertTrue(requireNotNull(details().single().config[SemanticsActions.OnClick].action).invoke())
                    frame("explicit Details offers the installed hostname") {
                        details().single().config[SemanticsProperties.StateDescription] == "Expanded" &&
                            has("IP address") && has(address) && has("Show hostname")
                    }
                    assertFalse(has(hostname))
                    reveal("Show hostname")
                    assertTrue(requireNotNull(action("Show hostname").config[SemanticsActions.OnClick].action).invoke())
                    frame("explicit hostname disclosure completes") { has(hostname) && has("Hide hostname") }
                    reveal(hostname)
                    val row = text(hostname)
                    assertTrue(visible(row))
                    val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                    assertTrue(requireNotNull(row.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                    val layout = layouts.single()
                    assertEquals(hostname, layout.layoutInput.text.text)
                    assertTrue(layout.lineCount > 1)
                    assertFalse(layout.didOverflowHeight)
                    assertEquals(hostname.length, layout.getLineEnd(layout.lineCount - 1, visibleEnd = false))
                    for (line in 0 until layout.lineCount) {
                        assertFalse(layout.isLineEllipsized(line))
                        assertTrue(layout.getLineLeft(line) >= -.5f && layout.getLineRight(line) <= row.size.width + .5f)
                    }
                    capture("overview-address-search-font2")
                    assertTrue(requireNotNull(details().single().config[SemanticsActions.OnClick].action).invoke())
                    frame("closing Details restores the compact address") {
                        details().single().config[SemanticsProperties.StateDescription] == "Collapsed" && has(address) && !has(label)
                    }
                    frame("search still owns focus before disconnect") {
                        field().id == fieldId && field().config[SemanticsProperties.Focused]
                    }
                    state.value = state.value.copy(disconnectRequested = true)
                    native.value = VpnStatus.Stopped
                    val emptyResult = "No matching devices. Try a different name, platform or device ID."
                    frame("disconnect leaves the focused search and its empty result visible") {
                        details().isEmpty() && !has(address) && !has(label) && field().id == fieldId &&
                            field().config.contains(SemanticsProperties.Focused) && field().config[SemanticsProperties.Focused] &&
                            field().config[SemanticsProperties.EditableText].text == address && visible(field()) &&
                            nodes().any { hasText(it, "0 of 2 devices") && visible(it) } &&
                            nodes().any { hasText(it, emptyResult) && visible(it) }
                    }
                    assertTrue(actions.isEmpty())
                    capture("overview-address-withdrawn-font2")
                    addressStartupFailure?.let { initial ->
                        println("Overview address continuation completed all focus, text and withdrawal checks after the original deadline")
                        throw initial
                    }
                    continue
                }
                if (dnsOnly) {
                    val sdk = android.os.Build.VERSION.SDK_INT
                    val suffix = "dns-api$sdk-${themeMode.name.lowercase()}-font-${fontScale.toInt()}"
                    val binding = BuiltInTunnelBinding("a".repeat(64), 1)
                    val peer = MeshDeviceUi("2".repeat(64), "Research desktop with a long device name", "Linux")
                    selectionSnapshot.value = org.json.JSONObject().put("local_public_key", binding.accountId)
                        .put("devices", org.json.JSONArray().put(org.json.JSONObject().put("id", peer.id).put("current", false)))
                    selection.value = DeviceMeshUiState(binding = binding, available = listOf(peer), selected = listOf(peer.id))
                    frame("optional device-name choice") { nodes().any { hasText(it, "Use device names") } }
                    fun namesControl() = nodes().single { node ->
                        node.config.contains(SemanticsProperties.ContentDescription) &&
                            node.config[SemanticsProperties.ContentDescription] == listOf("Use device names") &&
                            node.config.contains(SemanticsProperties.ToggleableState)
                    }
                    fun focus(node: SemanticsNode) {
                        controller.windowFocusChanged(true)
                        val root = owner(node).second
                        frame("owned DNS fixture receives window focus") {
                            root.view.hasWindowFocus() && org.robolectric.util.ReflectionHelpers
                                .callInstanceMethod<androidx.compose.ui.platform.WindowInfo>(root, "getWindowInfo").isWindowFocused
                        }
                        val manager = org.robolectric.util.ReflectionHelpers
                            .callInstanceMethod<androidx.compose.ui.input.InputModeManager>(root, "getInputModeManager")
                        assertTrue(manager.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
                        frame("owned DNS fixture enters keyboard mode") { manager.inputMode == androidx.compose.ui.input.InputMode.Keyboard }
                        assertTrue(requireNotNull(node.config[SemanticsActions.RequestFocus].action).invoke())
                        frame("DNS control owns focus") {
                            nodes().singleOrNull { it.id == node.id }?.let {
                                it.config.contains(SemanticsProperties.Focused) && it.config[SemanticsProperties.Focused]
                            } == true
                        }
                    }
                    fun enter() {
                        var failure: Throwable? = null
                        try { assertTrue(controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN,
                            android.view.KeyEvent.KEYCODE_ENTER))) }
                        catch (caught: Throwable) { failure = caught; throw caught }
                        finally {
                            try { assertTrue(controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP,
                                android.view.KeyEvent.KEYCODE_ENTER))) }
                            catch (caught: Throwable) { failure?.addSuppressed(caught) ?: throw caught }
                        }
                    }
                    // Long consent paragraphs may span the viewport. Verify actual first/last
                    // text lines through their owned scroller without requiring simultaneous visibility.
                    fun longTextEdges(value: String) {
                        frame("DNS consent text") { nodes().any { hasText(it, value) } }
                        val target = text(value)
                        val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        assertTrue(requireNotNull(target.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                        val layout = layouts.single()
                        assertEquals(value, layout.layoutInput.text.text)
                        assertFalse(layout.didOverflowHeight)
                        for (line in 0 until layout.lineCount) {
                            assertFalse(layout.isLineEllipsized(line))
                            assertTrue(layout.getLineLeft(line) >= -.5f)
                            assertTrue(layout.getLineRight(line) <= target.size.width + .5f)
                        }
                        for (line in listOf(0, layout.lineCount - 1)) {
                            val scroll = nodes().last { it.config.contains(SemanticsActions.ScrollBy) &&
                                it.config.contains(SemanticsProperties.VerticalScrollAxisRange) && contains(it, target.id) }
                            val desired = text(value).positionInRoot.y + layout.getLineTop(line) - scroll.boundsInRoot.top
                            assertTrue(requireNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f, desired))
                            frame("DNS consent line $line") {
                                val current = text(value)
                                val viewport = nodes().single { it.id == scroll.id }.boundsInRoot
                                val top = current.positionInRoot.y + layout.getLineTop(line)
                                val bottom = current.positionInRoot.y + layout.getLineBottom(line)
                                top >= viewport.top - .5f && bottom <= viewport.bottom + .5f
                            }
                        }
                    }
                    reveal("Use device names")
                    assertTrue(visible(namesControl()))
                    assertEquals(androidx.compose.ui.state.ToggleableState.Off,
                        namesControl().config[SemanticsProperties.ToggleableState])
                    assertEquals(sdk < 29, namesControl().config.contains(SemanticsProperties.Disabled))
                    val availability = if (sdk >= 29)
                        "Optional. Use stable names unless Android has a named Private DNS provider. Connecting using device addresses remains available."
                    else "Device names require Android 10 or later. Device connections remain available."
                    reveal(availability)
                    reveal("Review selected devices (1)")
                    assertFalse(action("Review selected devices (1)").config.contains(SemanticsProperties.Disabled))
                    if (sdk >= 29) {
                        reveal("Use device names")
                        focus(namesControl())
                    } else focus(action("Review selected devices (1)"))
                    capture("$suffix-choice")
                    if (sdk >= 29) {
                        enter()
                        frame("explicit optional device names enabled") { selection.value?.deviceNames == true &&
                            namesControl().config[SemanticsProperties.ToggleableState] == androidx.compose.ui.state.ToggleableState.On }
                        selection.value = selection.value!!.copy(busy = true)
                        frame("busy selection keeps checked disabled choice") { namesControl().config.contains(SemanticsProperties.Disabled) }
                        assertEquals(androidx.compose.ui.state.ToggleableState.On, namesControl().config[SemanticsProperties.ToggleableState])
                        selection.value = selection.value!!.copy(busy = false)
                        frame("selection becomes editable again") { !namesControl().config.contains(SemanticsProperties.Disabled) }
                    } else assertFalse(actions.any { it.startsWith("device-names:") })
                    click("Review selected devices (1)")
                    frame("actual DNS review dialog") { ShadowDialog.getShownDialogs().any { it.isShowing } }
                    reveal(peer.name)
                    click("Show ID ${peer.id.take(12)}"); reveal(peer.id)
                    val policy = if (sdk >= 29)
                        "Android will request VPN authorization if needed. Selected devices can be reached by their stable names. Other DNS questions use Android's resolver on your current network, with its existing Private DNS policy. Internet traffic keeps its current route."
                    else "Android will request VPN authorization if needed. Only the selected device routes use this VPN; Internet routing and DNS stay unchanged."
                    longTextEdges(policy)
                    if (sdk >= 29) {
                        reveal("Device names are unavailable with a named Private DNS provider. You can connect using device addresses with this option off.")
                        reveal("If the current network changes, disconnect and review this connection again. Device names never grant additional access.")
                    }
                    val confirm = action("Connect selected devices")
                    val cancel = action("Cancel")
                    assertTrue(visible(confirm))
                    assertTrue(visible(cancel))
                    assertTrue("Dialog actions have separate vertical bounds: ${confirm.boundsInRoot} and ${cancel.boundsInRoot}",
                        cancel.positionInRoot.y > confirm.positionInRoot.y + confirm.size.height + .5f)
                    for ((button, label) in listOf(confirm to "Connect selected devices", cancel to "Cancel")) {
                        val labelNode = nodes().last { contains(button, it.id) && hasText(it, label) &&
                            it.config.contains(SemanticsActions.GetTextLayoutResult) }
                        assertTrue("Complete action label is visible: $label", visible(labelNode))
                        val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                        assertTrue(requireNotNull(labelNode.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                        val layout = layouts.single()
                        assertEquals(label, layout.layoutInput.text.text)
                        assertFalse(layout.didOverflowHeight)
                        for (line in 0 until layout.lineCount) {
                            assertFalse(layout.isLineEllipsized(line))
                            assertTrue(layout.getLineLeft(line) >= -.5f)
                            assertTrue(layout.getLineRight(line) <= labelNode.size.width + .5f)
                        }
                    }
                    capture("$suffix-review")
                    click("Cancel")
                    frame("DNS review cancelled without activation") { ShadowDialog.getShownDialogs().none { it.isShowing } }
                    assertEquals("cancel", actions.last())
                    assertFalse(actions.contains("unexpected-confirm"))
                    if (sdk >= 29) {
                        // Exact public failure text from strict Private DNS admission. This
                        // checks presentation only; policy enforcement has separate backend tests.
                        val strict = "Device names are unavailable with a named Private DNS provider. Connect using device addresses instead."
                        selection.value = null
                        review.value = null
                        state.value = DeviceMeshUiState(hasOriginalOwner = true, phase = "idle")
                        native.value = VpnStatus.Failed(strict)
                        frame("strict policy failure presentation") { nodes().any { hasText(it, "Device connection could not start") } }
                        click("Connection details")
                        reveal(strict)
                        assertTrue(visible(text(strict)))
                        capture("$suffix-strict-policy")
                        reveal("Disconnect all devices")
                        focus(action("Disconnect all devices"))
                        enter()
                        assertEquals("cleanup", actions.last())
                        if (themeMode == ThemeMode.Light && fontScale == 1f) {
                            val id = "c".repeat(64)
                            val owner = com.smallthingz.centeral.network.VpnOwner("a".repeat(64), 1, "generation")
                            val active = DeviceMeshUiState(owner = owner, binding = BuiltInTunnelBinding(owner.account, 1),
                                hasOriginalOwner = true, meshPresentationId = "current", selected = listOf(id),
                                devices = listOf(MeshDeviceUi(id, "Laptop")), phase = "starting")
                            val address = "100.90.0.2"
                            val routes = VpnStatus.MeshConnected("current", mapOf(id to address), 1280)
                            val activeTitle = "Selected device routes active"
                            val routePolicy = "Only selected device routes are active. Internet routing and DNS are unchanged."
                            val namePolicy = "Selected device routes and device-name DNS are active. Other DNS uses Android's resolver and current Private DNS policy; Internet routing is unchanged."
                            val hostname = requireNotNull(com.smallthingz.centeral.network.endpointDeviceHostname(owner.account, id))
                            state.value = active
                            native.value = routes
                            reveal(address)
                            assertTrue(visible(text(address)))
                            assertTrue(nodes().any { hasText(it, "1 selected device") })
                            assertTrue(nodes().any { hasText(it, activeTitle) })
                            assertTrue(nodes().any { hasText(it, routePolicy) })
                            assertFalse(nodes().any { hasText(it, "Show device names") })
                            capture("$suffix-installed-address")

                            native.value = routes.copy(deviceNames = true)
                            fun showInstalledName() {
                                click("Show device names")
                                reveal(hostname)
                                assertTrue(nodes().any { hasText(it, namePolicy) })
                                assertTrue(nodes().any { hasText(it, address) })
                            }
                            fun assertWithdrawn(title: String) {
                                frame(title) { nodes().any { hasText(it, title) } }
                                val activeTexts = listOf(activeTitle, routePolicy, namePolicy, address, hostname,
                                    "Show device names", "Hide device names", "Route active")
                                assertFalse("Retained native outcome must not advertise working routes or names",
                                    nodes().any { node -> activeTexts.any { hasText(node, it) } })
                            }
                            showInstalledName()
                            // Keep the native outcome throughout; the model changes first.
                            state.value = active.copy(busy = true, selectionLocked = true, cleanupRequired = true,
                                disconnectRequested = true, phase = "stopping")
                            assertWithdrawn("Disconnecting all devices")
                            assertTrue(action("Retry disconnecting all devices").config.contains(SemanticsProperties.Disabled))

                            state.value = active
                            showInstalledName()
                            state.value = active.copy(binding = BuiltInTunnelBinding(owner.account, 2), meshPresentationId = null,
                                selected = emptyList(), selectionLocked = true, cleanupRequired = true)
                            assertWithdrawn("Disconnect before changing devices")
                            assertFalse(action("Disconnect all devices").config.contains(SemanticsProperties.Disabled))
                        }
                    }
                    assertTrue("Owned DNS fixture compositions are observed for cleanup", recomposers.isNotEmpty())
                    continue
                }
                frame("review") { nodes().any { hasText(it, "Disconnect before reviewing") } }
                reveal("Devices to connect")
                click("Show ID ${"2".repeat(12)}"); reveal("2".repeat(64))
                click("Show ID ${"4".repeat(12)}"); reveal("4".repeat(64))
                reveal("Each device must enable device connections to this device too.")
                reveal("All existing device connections must disconnect first. After they close, review your selection again.")
                reveal("Connections that will close")
                click("Show ID ${"3".repeat(12)}"); reveal("3".repeat(64))
                reveal("Devices to connect")
                assertTrue("Review footer stays inside the captured decor", visible(action("Disconnect before reviewing")))
                assertTrue("Cancel stays inside the captured decor", visible(action("Cancel")))
                capture("review")
                click("Disconnect before reviewing")
                assertEquals(listOf("disconnect-before-review"), actions)
                click("Cancel")
                val authorization = state.value
                state.value = state.value.copy(consent = null, phase = "idle", cleanupRequired = true,
                    selectionLocked = true, disconnectRequested = false)
                frame("review cancelled with unchanged connections") { ShadowDialog.getShownDialogs().none { it.isShowing } &&
                    nodes().any { hasText(it, "Disconnect before changing devices") } }
                reveal("Disconnect before changing devices")
                reveal("Disconnect all devices")
                assertFalse(nodes().any { hasText(it, "Retry disconnecting all devices") })
                assertFalse(nodes().any { hasText(it, "Finish disconnecting your devices") })
                assertFalse(action("Disconnect all devices").config.contains(SemanticsProperties.Disabled))
                state.value = authorization
                frame("authorization") { ShadowDialog.getShownDialogs().none { it.isShowing } && nodes().any { hasText(it, "Waiting for authorization or setup") } }
                reveal("Waiting for authorization or setup")
                assertTrue(action("Refresh").config.contains(SemanticsProperties.Disabled))
                click("Disconnect all devices")
                state.value = state.value.copy(consent = null, phase = "starting", cleanupRequired = false, error = null,
                    observations = listOf(MeshPeerUi("2".repeat(64), "waiting_session", null),
                        MeshPeerUi("4".repeat(64), "negotiated_no_native", null),
                        MeshPeerUi("4".repeat(64), "waiting_session", null)))
                native.value = VpnStatus.CleanupPending("The original writer has not joined. Its cleanup owner is retained.")
                frame("cleanup") { nodes().any { hasText(it, "Retry disconnecting all devices") } }
                reveal("Finish disconnecting your devices")
                click("Connection details")
                reveal("The original writer has not joined. Its cleanup owner is retained.")
                assertPeerRow("My other computer", "2".repeat(64), "Waiting for this device")
                assertPeerRow("My phone", "4".repeat(64), "Status unavailable")
                assertFalse("Duplicate observations cannot imply an agreed session", nodes().any { hasText(it, "Session agreed") })
                for (id in listOf("2".repeat(64), "4".repeat(64))) {
                    click("Show ID ${id.take(12)}")
                    reveal(id)
                    assertTrue("Grouped peer retains its exact selectable identity", visible(text(id)))
                    click("Hide ID ${id.take(12)}")
                }
                reveal("Finish disconnecting your devices")
                capture("cleanup")
                native.value = VpnStatus.Failed("The selected device route could not be established.")
                frame("native failure") { nodes().any { hasText(it, "Device connection could not start") } }
                assertFalse(nodes().any { hasText(it, "Waiting for authorization or setup") })
                reveal("The selected device route could not be established.")
                assertFalse(nodes().any { hasText(it, "Retry disconnecting all devices") })
                click("Disconnect all devices"); click("Refresh")
                state.value = state.value.copy(phase = "closed", cleanupRequired = false,
                    observations = listOf(MeshPeerUi("2".repeat(64), "negotiated_no_native", null)))
                native.value = null
                frame("closed status") { nodes().any { hasText(it, "All device connections disconnected") } }
                assertFalse("Historical agreement is not current readiness after closure", nodes().any { hasText(it, "Session agreed") })
                assertPeerRow("My other computer", "2".repeat(64), "Disconnected")
                assertPeerRow("My phone", "4".repeat(64), "Disconnected")
                assertEquals(listOf("disconnect-before-review", "cancel", "cleanup", "cleanup", "refresh"), actions)
                val binding = BuiltInTunnelBinding("a".repeat(64), 1)
                val selfOnly = org.json.JSONObject().put("local_public_key", binding.accountId)
                    .put("devices", org.json.JSONArray().put(org.json.JSONObject()
                        .put("id", "1".repeat(64)).put("current", true)))
                val empty = DeviceMeshUiState(binding = binding)
                val guidance = "Add another device to connect your devices."
                selectionSnapshot.value = selfOnly
                selection.value = empty
                frame("loaded self-only selection") { nodes().any { hasText(it, guidance) } }
                reveal(guidance)
                assertFalse(nodes().any { hasText(it, "Select up to 32 of your other devices to connect together.") })
                assertFalse(nodes().any { hasText(it, "Review selected devices (0)") })
                for (unknown in listOf(
                    org.json.JSONObject().put("local_public_key", binding.accountId),
                    org.json.JSONObject(selfOnly.toString()).put("local_public_key", "b".repeat(64)),
                )) {
                    selectionSnapshot.value = unknown
                    frame("unknown selection is not empty") { nodes().any { hasText(it, "Review selected devices (0)") } }
                    assertFalse(nodes().any { hasText(it, guidance) })
                }
                selectionSnapshot.value = selfOnly
                for (retained in listOf(empty.copy(phase = "pending"), empty.copy(error = "Refresh failed"),
                    empty.copy(hasOriginalOwner = true), empty.copy(localCleanupError = "Cleanup pending"))) {
                    selection.value = retained
                    frame("retained or unavailable selection is not empty") { nodes().any { hasText(it, "Review selected devices (0)") } }
                    assertFalse(nodes().any { hasText(it, guidance) })
                }
                val missing = "2".repeat(64)
                selection.value = empty.copy(selected = listOf(missing))
                frame("missing selection remains reviewable") { nodes().any { hasText(it, "Selected device unavailable: ${missing.take(12)}") } }
                assertFalse(nodes().any { hasText(it, guidance) })
                reveal(missing)
                click("Remove unavailable selection ${missing.take(12)}")
                assertEquals("remove-selection:$missing", actions.last())
                selection.value = empty.copy(cleanupRequired = true, selectionLocked = true)
                val cleanupGuidance = "Disconnect all device connections before changing the selection."
                frame("cleanup remains visible without peers") { nodes().any { hasText(it, cleanupGuidance) } }
                reveal(cleanupGuidance)
                assertFalse(nodes().any { hasText(it, guidance) })
                val peer = MeshDeviceUi(missing, "My other computer", "Linux")
                selectionSnapshot.value = org.json.JSONObject(selfOnly.toString()).apply {
                    getJSONArray("devices").put(org.json.JSONObject().put("id", missing).put("current", false))
                }
                selection.value = empty.copy(available = listOf(peer), selected = listOf(missing))
                frame("eligible selection keeps review") { nodes().any { hasText(it, "Review selected devices (1)") } }
                assertFalse(nodes().any { hasText(it, guidance) })
                reveal("Select up to 32 of your other devices to connect together.")
                click("Review selected devices (1)")
                assertEquals("review-selection", actions.last())
                val subnetValue = org.json.JSONObject().put("review", "c".repeat(32)).put("kind", "subnet_connect")
                    .put("device", missing).put("account", binding.accountId).put("local_device", "1".repeat(64))
                    .put("provider_instance", "fixture-instance").put("prefix", "10.22.0.0/24")
                    .put("grant_revision", 2L).put("publication_revision", 3L).put("expires_at_ms", 2000000000000L)
                    .put("creates_packet_registration", false).put("native_ready", false)
                val originalReview = SubnetReviewUi.parse(subnetValue, missing)
                subnetReview.value = originalReview
                frame("explicit subnet review") { nodes().any { hasText(it, "Connect to this network") } }
                reveal(missing)
                assertTrue("Exact selected identity remains visible", visible(text(missing)))
                reveal("10.22.0.0/24")
                reveal("Only this approved IPv4 prefix will use the VPN. Internet routing and DNS remain unchanged; other IPv6 traffic bypasses it.")
                reveal("Android will ask for VPN authorization if needed. Stop the current VPN role first. This device will not act as a router.")
                reveal("Apps still need their own Centeral access permissions.")
                assertTrue("Subnet confirmation stays inside the captured decor", visible(action("Confirm")))
                assertTrue("Subnet cancel stays inside the captured decor", visible(action("Cancel")))
                capture("subnet-review")
                click("Cancel")
                frame("subnet review cancellation closes only disclosure") { ShadowDialog.getShownDialogs().none { it.isShowing } }
                assertEquals("subnet-cancel", actions.last())
                assertFalse(actions.contains("subnet-confirm"))
                subnetReview.value = originalReview
                frame("same reviewed subnet is displayed again") { nodes().any { hasText(it, "Connect to this network") } }
                click("Confirm")
                assertEquals("subnet-confirm", actions.last())
                frame("subnet review callback closes disclosure") { ShadowDialog.getShownDialogs().none { it.isShowing } }
                assertTrue("Owned Compose roots are observed for cleanup", recomposers.isNotEmpty())
            } catch (failure: Throwable) {
                addressStartupFailure?.takeUnless { it === failure }?.let(failure::addSuppressed)
                primary = failure
                throw failure
            }
            finally {
                var cleanupFailure: Throwable? = null
                for (cleanup in listOf<() -> Unit>({ controller.close() }, { host?.disposeComposition() }, {
                    val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
                    while (recomposers.any { it.currentState.value != androidx.compose.runtime.Recomposer.State.ShutDown } && System.nanoTime() < deadline) {
                        shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS); Thread.sleep(2)
                    }
                    assertTrue("All owned compositions close", recomposers.all { it.currentState.value == androidx.compose.runtime.Recomposer.State.ShutDown })
                }, { ShadowChoreographer.setFrameDelay(delay) }, { ShadowChoreographer.setPaused(paused) }, {
                    if (dnsOnly) {
                        RuntimeEnvironment.setFontScale(originalFontScale)
                        assertEquals("The fixture restores its original resource font scale",
                            originalFontScale, RuntimeEnvironment.getFontScale(), 0.001f)
                    }
                })) {
                    try { cleanup() } catch (failure: Throwable) {
                        val earlier = cleanupFailure
                        if (earlier == null) cleanupFailure = failure else earlier.addSuppressed(failure)
                    }
                }
                cleanupFailure?.let { failure -> primary?.addSuppressed(failure) ?: throw failure }
            }
        }
    }
}
