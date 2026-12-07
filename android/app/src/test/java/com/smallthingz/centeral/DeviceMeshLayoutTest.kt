package com.smallthingz.centeral

import android.app.Application
import android.graphics.Matrix
import android.graphics.Rect
import android.graphics.RectF
import android.os.Looper
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import android.view.inputmethod.BaseInputConnection
import android.widget.EditText
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.core.view.ViewCompat
import androidx.test.platform.app.InstrumentationRegistry
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.network.VpnStatus
import java.time.Duration
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import kotlin.math.roundToInt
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
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeToggleRow
import smallthingz.ui.scroll.NativeVerticalViewport
import smallthingz.ui.text.view.ParagraphView

/** Native presentation fixtures with local callbacks; no Provider, JNI, consent grant or VPN activation. */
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

    private fun descendants(root: View): List<View> = buildList {
        fun visit(view: View) {
            if (view.visibility != View.VISIBLE) return
            add(view)
            if (view is ViewGroup) repeat(view.childCount) { visit(view.getChildAt(it)) }
        }
        visit(root)
    }

    private fun displayedText(view: View): String? = when (view) {
        is ParagraphView -> view.getText()
        is EditText -> null // The query is editable input, not a result label.
        is TextView -> view.text.toString()
        else -> null
    }

    private fun boundsInDecor(view: View, rectangle: RectF = RectF(0f, 0f, view.width.toFloat(), view.height.toFloat())): RectF {
        val matrix = Matrix()
        view.transformMatrixToGlobal(matrix)
        view.rootView.transformMatrixToLocal(matrix)
        return RectF(rectangle).also { matrix.mapRect(it) }
    }

    private fun inside(bounds: RectF, outer: RectF) = !bounds.isEmpty &&
        bounds.left >= outer.left - .5f && bounds.right <= outer.right + .5f &&
        bounds.top >= outer.top - .5f && bounds.bottom <= outer.bottom + .5f

    private fun visible(view: View, area: RectF = boundsInDecor(view)): Boolean {
        if (!view.isShown || !view.isAttachedToWindow || !inside(area, boundsInDecor(view.rootView))) return false
        val ancestors = generateSequence(view) { it.parent as? View }
        for (ancestor in ancestors) {
            if (ancestor.alpha <= 0f) return false
            ancestor.clipBounds?.let { if (!inside(area, boundsInDecor(ancestor, RectF(it)))) return false }
            if (ancestor === view || ancestor !is ViewGroup) continue
            if ((ancestor.clipChildren || ancestor.clipToOutline) && !inside(area, boundsInDecor(ancestor))) return false
            val padded = ancestor.paddingLeft != 0 || ancestor.paddingTop != 0 || ancestor.paddingRight != 0 || ancestor.paddingBottom != 0
            if (padded && ancestor.clipToPadding && !inside(area, paddedBounds(ancestor))) return false
        }
        return true
    }

    private fun paddedBounds(view: View) = boundsInDecor(view, RectF(
        view.paddingLeft.toFloat(), view.paddingTop.toFloat(),
        (view.width - view.paddingRight).toFloat(), (view.height - view.paddingBottom).toFloat(),
    ))

    private fun scrollOwner(view: View) = generateSequence(view.parent as? View) { it.parent as? View }
        .filterIsInstance<ScrollView>().first()

    private fun maxScroll(scroll: ScrollView) =
        (scroll.getChildAt(0).height - scroll.height + scroll.paddingTop + scroll.paddingBottom).coerceAtLeast(0)

    private fun scrollBy(scroll: ScrollView, pixels: Float) = scroll.scrollBy(0, pixels.roundToInt())

    private fun touchBounds(view: View): RectF {
        val hit = Rect().also(view::getHitRect)
        val parent = view.parent as View
        hit.offset(-parent.scrollX, -parent.scrollY)
        return boundsInDecor(parent, RectF(hit))
    }

    private data class TextLine(val left: Float, val top: Float, val right: Float, val bottom: Float,
        val end: Int, val ellipsized: Boolean)

    /** Use the layout that drew the glyphs, including the native widget's text origin. */
    private fun checkedLines(view: View, value: String): List<TextLine> {
        assertEquals(value, displayedText(view))
        val lines = when (view) {
            is ParagraphView -> {
                val layout = requireNotNull(view.currentParagraph)
                assertEquals(value, layout.paragraphIntrinsics.text)
                assertFalse(layout.didExceedMaxLines)
                assertTrue(layout.height <= view.height - view.paddingTop - view.paddingBottom + .5f)
                List(layout.lineCount) { i -> TextLine(layout.getLineLeft(i), layout.getLineTop(i),
                    layout.getLineRight(i), layout.getLineBottom(i), layout.getLineEnd(i), layout.isLineEllipsized(i)) }
            }
            is TextView -> {
                val layout = requireNotNull(view.layout)
                assertEquals(value, layout.text.toString())
                assertTrue(layout.height <= view.height - view.totalPaddingTop - view.totalPaddingBottom)
                List(layout.lineCount) { i -> TextLine(layout.getLineLeft(i), layout.getLineTop(i).toFloat(),
                    layout.getLineRight(i), layout.getLineBottom(i).toFloat(), layout.getLineEnd(i), layout.getEllipsisCount(i) != 0) }
            }
            else -> error("Expected a laid-out label for $value")
        }
        val left = if (view is TextView) view.compoundPaddingLeft else view.paddingLeft
        val right = if (view is TextView) view.compoundPaddingRight else view.paddingRight
        val top = if (view is TextView) view.totalPaddingTop else view.paddingTop
        val bottom = if (view is TextView) view.totalPaddingBottom else view.paddingBottom
        assertTrue("Expected measured lines for $value", lines.isNotEmpty())
        assertEquals(value.length, lines.last().end)
        for (line in lines) {
            assertFalse(line.ellipsized)
            assertTrue("Horizontal text bounds for $value", line.left >= -.5f && line.right <= view.width - left - right + .5f)
            assertTrue("Vertical text bounds for $value", line.top >= -.5f && line.bottom <= view.height - top - bottom + .5f)
        }
        return lines
    }

    private fun checked(row: NativeToggleRow): Boolean {
        val info = requireNotNull(row.createAccessibilityNodeInfo())
        assertTrue(info.isCheckable)
        return info.isChecked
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
            var host: View? = null
            var originalTouchMode: Boolean? = null
            val owners = mutableListOf<AutoCloseable>()
            lateinit var bindFixture: () -> Unit
            var primary: Throwable? = null
            var addressStartupFailure: AssertionError? = null
            var review: MeshReviewUi? = MeshReviewUi("fixture-review", listOf(MeshDeviceUi("2".repeat(64), "My other computer", "Linux"),
                MeshDeviceUi("4".repeat(64), "My other computer", "Android")), listOf(MeshDeviceUi("3".repeat(64), "Earlier device", "Linux"))).takeUnless { dnsOnly }
            var state = DeviceMeshUiState(hasOriginalOwner = true, devices = listOf(MeshDeviceUi("2".repeat(64), "My other computer"), MeshDeviceUi("4".repeat(64), "My phone")),
                phase = "starting", consent = MeshConsent("fixture-consent", listOf("2".repeat(64), "4".repeat(64)), 1))
            var native: VpnStatus? = null
            var selection: DeviceMeshUiState? = null
            var selectionSnapshot = org.json.JSONObject()
            var subnetReview: SubnetReviewUi? = null
            var overviewSearch = ""
            var overviewLiveStatus = DeviceLiveStatusState()
            val actions = mutableListOf<String>()
            fun views() = listOf(controller.get().window.decorView) + ShadowDialog.getShownDialogs()
                .filter { it.isShowing }.mapNotNull { it.window?.decorView }
            fun nodes() = descendants(views().last())
            fun hasText(node: View, value: String) = displayedText(node) == value
            fun text(value: String) = nodes().first { hasText(it, value) }
            fun action(value: String) = nodes().filterIsInstance<NativeMaterialButtonView>().single { it.label.getText() == value }
            fun field() = nodes().filterIsInstance<EditText>().single()
            fun setQuery(query: String) {
                val args = android.os.Bundle().apply {
                    putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, query)
                }
                assertTrue(field().performAccessibilityAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args))
            }
            fun geometry() = views().flatMap { decor -> descendants(decor).map { view ->
                listOf<Any>(view, view.left, view.top, view.width, view.height, view.scrollX, view.scrollY,
                    view.translationX, view.translationY, view.scaleX, view.scaleY)
            } }
            var captureFailure: (() -> Unit)? = null
            fun frame(label: String, deadline: Long = System.nanoTime() + TimeUnit.SECONDS.toNanos(10),
                onTimeout: ((AssertionError, Boolean, Boolean, List<List<Any>>?) -> Unit)? = null, ready: () -> Boolean) {
                var previousGeometry: List<List<Any>>? = null
                var settled: Boolean
                var sameGeometry: Boolean
                do {
                    bindFixture()
                    shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                    views().forEach { decor ->
                        decor.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                            View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
                        decor.layout(0, 0, width, height)
                        decor.viewTreeObserver.dispatchOnPreDraw()
                    }
                    val currentGeometry = geometry()
                    settled = views().all { decor ->
                        !decor.isLayoutRequested && decor.width == width && decor.width == decor.measuredWidth &&
                            decor.height == height && decor.height == decor.measuredHeight
                    }
                    sameGeometry = currentGeometry == previousGeometry
                    if (settled && sameGeometry && ready()) return
                    previousGeometry = currentGeometry
                    Thread.sleep(2)
                } while (System.nanoTime() < deadline)
                val failure = AssertionError("Device connections did not reach $label at ${width}x$height")
                try {
                    println("Owned mesh frame did not settle: geometry=$previousGeometry")
                    onTimeout?.invoke(failure, settled, sameGeometry, previousGeometry)
                } catch (diagnostic: Throwable) { failure.addSuppressed(diagnostic) }
                throw failure
            }
            fun keyboardFocus(view: View) {
                controller.windowFocusChanged(true)
                frame("native window gains focus") { view.hasWindowFocus() }
                if (originalTouchMode == null) originalTouchMode = view.isInTouchMode
                InstrumentationRegistry.getInstrumentation().setInTouchMode(false)
                frame("native window is in keyboard mode") { !view.isInTouchMode }
                assertTrue(view.requestFocus())
                frame("native control owns keyboard focus") { view.isFocused && view.rootView.findFocus() === view }
            }
            fun revealView(value: String, find: () -> View) {
                val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
                try {
                    frame("text $value", deadline) { nodes().any { hasText(it, value) } }
                    val target = find()
                    if (visible(target)) return
                    // The review body has its own Reverb viewport. Its pinned actions and the
                    // Activity's ScrollView are outside that viewport.
                    val viewport = generateSequence(target.parent as? View) { it.parent as? View }
                        .filterIsInstance<NativeVerticalViewport>().firstOrNull()
                    if (viewport == null) {
                        target.requestRectangleOnScreen(Rect(0, 0, target.width, target.height), true)
                    } else {
                        val box = boundsInDecor(target)
                        val area = paddedBounds(viewport)
                        val delta = if (box.top < area.top) box.top - area.top else box.bottom - area.bottom
                        viewport.state.scrollBy(delta)
                    }
                    frame("complete $value inside its scrolling ancestors", deadline) { visible(find()) }
                } catch (failure: Throwable) {
                    try {
                        nodes().firstOrNull { hasText(it, value) }?.let { target ->
                            println("Reveal $value bounds=${boundsInDecor(target)} decor=${boundsInDecor(target.rootView)}")
                            for (ancestor in generateSequence(target.parent as? View) { it.parent as? View }) {
                                when (ancestor) {
                                    is ScrollView -> println("Activity viewport=${paddedBounds(ancestor)} scroll=${ancestor.scrollY}/${maxScroll(ancestor)}")
                                    is NativeVerticalViewport -> println("Sheet viewport=${paddedBounds(ancestor)} scroll=${ancestor.state.value}/${ancestor.state.maxValue}")
                                }
                            }
                        }
                        captureFailure?.invoke()
                    } catch (diagnostic: Throwable) { failure.addSuppressed(diagnostic) }
                    throw failure
                }
            }
            fun reveal(value: String) = revealView(value) { text(value) }
            fun click(value: String) {
                revealView(value) { action(value) }
                val button = action(value)
                assertTrue(visible(button))
                assertTrue(button.isEnabled)
                assertTrue(button.performClick())
            }
            fun assertPeerRow(name: String, id: String, status: String) {
                val label = "Show ID ${id.take(12)}"
                revealView(label) { action(label) }
                assertEquals("Peer name appears once in the status card", 1, nodes().count { hasText(it, name) })
                val nameNode = text(name)
                val disclosure = action(label)
                val statusNode = nodes().filter { hasText(it, status) }.single { node ->
                    boundsInDecor(node).top >= boundsInDecor(nameNode).top + nameNode.height - .5f &&
                        boundsInDecor(node).top + node.height <= boundsInDecor(disclosure).top + .5f
                }
                assertTrue("Peer name is fully visible beside its status", visible(nameNode))
                assertTrue("Peer status is fully visible beside its identity control", visible(statusNode))
                assertTrue("Peer identity control is fully visible", visible(disclosure))
                assertTrue("Identity disclosure retains its 48dp target",
                    disclosure.height + .5f >= 48f * controller.get().resources.displayMetrics.density)
                assertFalse("The separate all-peer status list is not repeated", nodes().any {
                    hasText(it, "$name · ID ${id.take(12)} · $status")
                })
            }
            fun capture(name: String) {
                val view = views().last()
                if (dnsOnly) {
                    assertEquals("The captured window inherits the requested resource font scale",
                        fontScale, view.resources.configuration.fontScale, 0.001f)
                    val labels = descendants(view).filterIsInstance<ParagraphView>().filter { it.width > 0 && it.height > 0 }
                    assertTrue("The captured window contains native paragraphs", labels.isNotEmpty())
                    labels.forEach { label ->
                        assertEquals("The measured paragraph uses the requested font scale", fontScale,
                            requireNotNull(label.currentParagraph).paragraphIntrinsics.density.fontScale, 0.001f)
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
                    selectionSnapshot = org.json.JSONObject().put("local_public_key", binding.accountId)
                        .put("devices", org.json.JSONArray().put(device(peer)).put(device(twin)))
                    if (firstDevice) {
                        selectionSnapshot.put("devices", org.json.JSONArray().put(
                            device(peer).put("name", "My phone").put("platform", "android").put("current", true)))
                        val model = checkNotNull(overviewModel)
                        model.bind(binding)
                        model.updateDevices(binding, emptyList())
                        state = model.state.value
                        assertEquals(DeviceMeshUiState(binding = binding), state)
                    } else if (mixedPeerOnly) {
                        val metricsGeneration = checkNotNull(binding.providerGeneration)
                        val local = "1".repeat(64)
                        val linked = "2".repeat(64)
                        selectionSnapshot.put("devices", org.json.JSONArray()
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
                        overviewLiveStatus = DeviceLiveStatusState(binding, sample,
                            requestStartedMillis = android.os.SystemClock.elapsedRealtime())
                        val model = checkNotNull(overviewModel)
                        model.bind(binding)
                        model.updateDevices(binding, listOf(MeshDeviceUi(peer, "Studio laptop", "Linux"),
                            MeshDeviceUi(twin, "Travel tablet", "Android"), MeshDeviceUi(linked, "Home desktop", "Windows")))
                        model.select(peer, true)
                        model.publish(1) { current -> current.copy(hasOriginalOwner = true,
                            owner = com.smallthingz.centeral.network.VpnOwner(binding.accountId, binding.accountGeneration, metricsGeneration),
                            meshPresentationId = "installed", selectionLocked = true, phase = "starting") }
                        state = model.state.value
                        val installed = VpnStatus.MeshConnected("installed", mapOf(peer to "100.90.0.2"), 1280, deviceNames = true)
                        native = installed
                        assertEquals(mapOf(peer to InstalledOverviewRoute("100.90.0.2",
                            "d-xo53xo53xo53xo53xo53xo53xo53xo53xo53xo53xo53xo53xo5q." +
                                "a-vkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkvkva.centeral.internal")),
                            installedOverviewRoutes(selectionSnapshot, binding, true, state, installed))
                    } else {
                        state = DeviceMeshUiState(binding = binding, hasOriginalOwner = true,
                            owner = com.smallthingz.centeral.network.VpnOwner(binding.accountId, binding.accountGeneration, "fixture"),
                            meshPresentationId = "installed", selected = listOf(peer), phase = "starting")
                        native = VpnStatus.MeshConnected("installed", mapOf(peer to "100.90.0.2"), 1280, deviceNames = true)
                    }
                }
                val activity = controller.get()
                val ui = CenteralNativeUi(activity, themeMode == ThemeMode.Dark).also(owners::add)
                val page = overviewModel?.let { MainRootDevices(activity, ui).also(owners::add) }
                val card = DeviceMeshStatusCard(ui)
                val choices = NetworkRows(ui)
                val meshSheet = NetworkSheet(ui).also(owners::add)
                val subnetSheet = NetworkSheet(ui).also(owners::add)
                val body = ui.column()
                val inset = ui.dp(16f)
                body.setPadding(inset, inset, inset, inset)
                val scrollHost = ui.scroll(body)
                host = scrollHost
                activity.setContentView(scrollHost)
                ui.bindWindow(scrollHost)
                if (rowDensityOnly) body.addView(View(activity), ViewGroup.LayoutParams(-1, height))
                var lastInputs: List<Any?>? = null
                bindFixture = {
                    val inputs = listOf(selectionSnapshot, state, native, selection, review, subnetReview, overviewSearch, overviewLiveStatus)
                    if (inputs != lastInputs) {
                        lastInputs = inputs
                        val selectionState = selection
                        val content = page?.view ?: if (selectionState == null) card else choices.root
                        if (content.parent !== body) {
                            val previous = body.getChildAt(0)
                            if (previous === card || previous === choices.root) body.removeView(previous)
                            body.addView(content, 0, android.widget.LinearLayout.LayoutParams(-1, -2))
                        }
                        if (page != null) {
                            page.bind(selectionSnapshot, checkNotNull(overviewModel), checkNotNull(state.binding),
                                overviewLiveStatus, overviewSearch, { overviewSearch = it },
                                mutationsEnabled = firstDevice || mixedPeerOnly, responsesEnabled = mixedPeerOnly,
                                inventoryCurrent = true, renameDeviceId = null,
                                onNavigate = { actions += "navigate" }, onSendFiles = { actions += "send" },
                                onAddDevice = { actions += "add" }, onRenameDevice = { actions += "rename" },
                                onRevokeDevice = { actions += "revoke" }, onRespondDevicePairing = { _, _ -> actions += "pair" },
                                meshState = state, nativeMesh = native)
                        } else if (selectionState == null) {
                            card.bind(state, native, onStop = { actions += "cleanup" }, onRefresh = { actions += "refresh" })
                        } else choices.render {
                            meshSelectionActions(selectionState, enabled = true,
                                noOtherDevices = meshSelectionKnownEmpty(selectionSnapshot, selectionState.binding),
                                canStart = true, onRemoveSelection = { actions += "remove-selection:$it" },
                                onReview = {
                                    actions += "review-selection"
                                    if (dnsOnly) review = MeshReviewUi("dns-review", selectionState.available, emptyList())
                                },
                                onDeviceNames = if (dnsOnly) ({ enabled ->
                                    actions += "device-names:$enabled"
                                    selection = selectionState.copy(deviceNames = enabled)
                                }) else null)
                        }
                        val currentReview = review
                        if (currentReview == null) meshSheet.close() else bindMeshReviewDialog(meshSheet, currentReview,
                            false, !dnsOnly, onCancel = { actions += "cancel"; review = null },
                            onConfirm = { actions += "unexpected-confirm" }, onStop = { actions += "disconnect-before-review" },
                            deviceNames = dnsOnly && selectionState?.deviceNames == true)
                        val subnet = subnetReview
                        if (subnet == null) subnetSheet.close() else bindSubnetReviewDialog(subnetSheet, subnet, false,
                            onCancel = { actions += "subnet-cancel"; subnetReview = null },
                            onConfirm = { actions += "subnet-confirm"; subnetReview = null })
                    }
                }
                if (mixedPeerOnly) {
                    val names = listOf("My phone", "Studio laptop", "Travel tablet", "Home desktop")
                    val labels = listOf("Android · This device", "Linux · Connected · Direct · local address",
                        "Android · Connected · Via relay", "Windows · Linked")
                    val collapsedLabels = listOf(labels[0], "Connected · Direct · local address",
                        "Connected · Via relay", labels[3])
                    val peer = "b".repeat(64)
                    val route = installedOverviewRoutes(selectionSnapshot,
                        checkNotNull(state.binding), true, state, native).getValue(peer)
                    assertNotNull(route.hostname)
                    fun detailsFor(name: String) = nodes().filterIsInstance<NativeMaterialButtonView>()
                        .single { it.contentDescription == "Details for $name" }
                    fun details() = detailsFor(names[1])
                    fun expectUnclipped(value: String) { checkedLines(text(value), value) }
                    fun focused() = details().isFocused
                    fun enter() {
                        val now = android.os.SystemClock.uptimeMillis()
                        for (direction in listOf(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.ACTION_UP)) {
                            controller.get().dispatchKeyEvent(android.view.KeyEvent(now, now, direction, android.view.KeyEvent.KEYCODE_ENTER, 0))
                        }
                    }
                    // The first measure can finish after the ordinary reveal deadline on a cold host.
                    // Wait for repeatable layout before scrolling; the row and clip assertions below still apply.
                    frame("initial mixed-peer Overview settles", System.nanoTime() + TimeUnit.SECONDS.toNanos(30)) {
                        listOf(names.first(), labels.first()).all { value ->
                            nodes().any { hasText(it, value) && it.width > 0 && it.height > 0 &&
                                ((rowDensityOnly && fontScale == 2f) || visible(it)) }
                        }
                    }
                    val first = text(names.first())
                    val scroll = scrollHost.viewport
                    assertSame(scroll, scrollOwner(first))
                    fun revealDetails() {
                        reveal(names[1])
                        val peer = details()
                        val box = touchBounds(peer)
                        val viewport = paddedBounds(scroll)
                        if (box.top < viewport.top) scrollBy(scroll, kotlin.math.floor(box.top - viewport.top))
                        else if (box.bottom > viewport.bottom) scrollBy(scroll, kotlin.math.ceil(box.bottom - viewport.bottom))
                        frame("entire Studio laptop title and disclosure are visible") {
                            details() === peer && visible(text(names[1])) && visible(peer, touchBounds(peer)) &&
                                inside(touchBounds(peer), paddedBounds(scroll))
                        }
                    }
                    fun cardLayout(node: View) = generateSequence(node) { it.parent as? View }
                        .filterIsInstance<NativeGroupLayout>().first { (it.tag as? String)?.startsWith("device:") == true }
                    fun cardBounds(node: View): RectF {
                        val cardView = cardLayout(node)
                        assertTrue(cardView.isAttachedToWindow)
                        assertEquals(cardView.measuredWidth, cardView.width)
                        assertEquals(cardView.measuredHeight, cardView.height)
                        return boundsInDecor(cardView)
                    }
                    val anchorTop = if (rowDensityOnly) cardBounds(first).top else boundsInDecor(first).top
                    val delta = anchorTop - paddedBounds(scroll).top - 20f
                    val requested = scroll.scrollY + delta
                    val target = requested.coerceIn(0f, maxScroll(scroll).toFloat())
                    if (rowDensityOnly) assertEquals("The matched anchor must be reachable without clamping", requested, target, 0f)
                    scrollBy(scroll, delta)
                    frame("four complete mixed-peer rows at one list anchor") {
                        kotlin.math.abs(scroll.scrollY - target) <= 1f &&
                            (!rowDensityOnly || kotlin.math.abs(cardBounds(text(names.first())).top - paddedBounds(scroll).top - 20f) <= 1f) &&
                            (names + collapsedLabels + route.ipv4).all { value -> nodes().any { hasText(it, value) &&
                                (rowDensityOnly || visible(it)) } } && nodes().none { hasText(it, route.label) }
                    }
                    for (index in 1..2) {
                        assertEquals(labels[index], text(collapsedLabels[index]).contentDescription)
                    }
                    assertTrue("Unobserved peer is linked; metrics did not report it offline", nodes().none { node ->
                        displayedText(node)?.contains("Offline", ignoreCase = true) == true
                    })
                    assertEquals("Only the selected LAN peer advertises an installed address",
                        1, nodes().count { hasText(it, route.ipv4) })
                    val suffix = themeMode.name.lowercase()
                    val rowCapture = "devices-row-density-$suffix-font${fontScale.toInt()}"
                    if (rowDensityOnly) {
                        val arm = requireNotNull(System.getenv("CENTERAL_DEVICE_ROWS_ARM"))
                        require(arm == "baseline" || arm == "candidate")
                        val viewport = paddedBounds(scroll)
                        fun overlaps(a: RectF, b: RectF) = minOf(a.right, b.right) - maxOf(a.left, b.left) > .5f &&
                            minOf(a.bottom, b.bottom) - maxOf(a.top, b.top) > .5f
                        fun checkboxFor(name: String) = nodes().filterIsInstance<NativeToggleRow>().singleOrNull {
                            it.contentDescription?.toString()?.startsWith("Select $name, ID ") == true
                        }
                        fun rowLabels(index: Int) = listOf(names[index], collapsedLabels[index]) +
                            (if (index == 1) listOf(route.ipv4) else emptyList())
                        fun effectiveTarget(node: View, outer: RectF): Boolean {
                            val bounds = touchBounds(node)
                            return visible(node, bounds) && inside(bounds, outer) && bounds.width() + .5f >= ui.dp(48f) && bounds.height() + .5f >= ui.dp(48f)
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
                                assertFalse(requireNotNull(checkbox).isEnabled)
                            }
                            val texts = rowTexts.map(::text)
                            val controls = listOfNotNull(checkbox, disclosure)
                            val card = cards[index]
                            val padded = RectF(card.left + 12f, card.top + 12f, card.right - 12f, card.bottom - 12f)
                            for (node in texts + controls) {
                                assertSame("All content belongs to the same measured card", cardLayouts[index], cardLayout(node))
                                assertTrue("Content stays inside the card's 12dp padding", inside(boundsInDecor(node), padded))
                            }
                            assertEquals("Collapsed", ViewCompat.getStateDescription(disclosure))
                            if (arm == "candidate") {
                                assertTrue("Details stays beside $name", boundsInDecor(disclosure).left >= boundsInDecor(title).left + title.width - .5f &&
                                    boundsInDecor(disclosure).top < boundsInDecor(title).top + title.height &&
                                    boundsInDecor(disclosure).top + disclosure.height > boundsInDecor(title).top)
                            }
                            val complete = inside(card, viewport) && texts.all { visible(it) } && controls.all { effectiveTarget(it, viewport) }
                            rows.put(org.json.JSONObject().put("name", name)
                                .put("top", card.top.toDouble()).put("bottom", card.bottom.toDouble())
                                .put("left", card.left.toDouble()).put("right", card.right.toDouble())
                                .put("checkbox_visible_at_anchor", checkbox?.let { effectiveTarget(it, viewport) } ?: org.json.JSONObject.NULL)
                                .put("disclosure_visible_at_anchor", effectiveTarget(disclosure, viewport))
                                .put("complete_at_anchor", complete))
                        }
                        if (arm == "candidate") assertEquals(boundsInDecor(text(names[1])).left, boundsInDecor(text(route.ipv4)).left, .5f)
                        val snapshot = org.json.JSONObject().put("arm", arm).put("font_scale", fontScale.toDouble())
                            .put("theme", suffix).put("width", width).put("height", height)
                            .put("viewport_height", viewport.height().toDouble())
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
                            fun currentViewport() = paddedBounds(scroll)
                            val card = cardBounds(text(name))
                            val window = currentViewport()
                            if (!inside(card, window)) {
                                val pixels = if (card.top < window.top) kotlin.math.floor(card.top - window.top)
                                    else kotlin.math.ceil(card.bottom - window.bottom)
                                scrollBy(scroll, pixels)
                            }
                            frame("entire card for $name") { inside(cardBounds(text(name)), currentViewport()) }
                            val visibleCard = cardBounds(text(name))
                            val texts = rowLabels(index).map(::text)
                            val disclosure = detailsFor(name)
                            val checkbox = checkboxFor(name)
                            val controls = listOfNotNull(checkbox, disclosure)
                            assertTrue("Every label is fully visible for $name", texts.all { visible(it) })
                            assertTrue("Both effective control targets fit for $name", controls.all { effectiveTarget(it, visibleCard) })
                            if (checkbox != null) {
                                // Standalone controls expose their accessibility node while on screen.
                                assertEquals(index == 1, checked(checkbox))
                                assertFalse("Selection and Details targets do not overlap",
                                    overlaps(touchBounds(checkbox), touchBounds(disclosure)))
                            }
                            assertTrue("No control target overlaps row text", controls.none { control ->
                                texts.any { overlaps(touchBounds(control), boundsInDecor(it)) }
                            })
                        }
                        revealDetails()
                    } else capture("devices-mixed-peers-$suffix-list")
                    val disclosureControl = details()
                    keyboardFocus(disclosureControl)
                    frame("Studio laptop details is keyboard focused") { focused() && visible(details()) }
                    enter()
                    frame("Enter expands Studio laptop and preserves disclosure focus") {
                        details() === disclosureControl && focused() &&
                            ViewCompat.getStateDescription(details()) == "Expanded" && nodes().any { hasText(it, peer) }
                    }
                    val expanded = listOf(names[1], labels[1], "IP address", route.ipv4, "Show hostname",
                        "Device ID", peer, "Rename device", "Send files", "Network access", "Remove device")
                    if (rowDensityOnly) {
                        for (label in expanded) reveal(label)
                    } else {
                        reveal("Remove device")
                        frame("default addresses and selected peer actions fit together") {
                            expanded.all { value -> nodes().any { hasText(it, value) && visible(it) } } &&
                                details() === disclosureControl && focused() && visible(details())
                        }
                    }
                    expectUnclipped(route.ipv4)
                    assertTrue(nodes().none { hasText(it, route.label) })
                    route.hostname?.let { hostname ->
                        assertTrue(nodes().none { hasText(it, hostname) })
                        reveal("Show hostname")
                        assertTrue(action("Show hostname").performClick())
                        reveal(hostname)
                        expectUnclipped(hostname)
                        reveal("Hide hostname")
                        assertTrue(action("Hide hostname").performClick())
                        frame("hostname is withdrawn while the device disclosure stays expanded") {
                            nodes().none { hasText(it, hostname) } && nodes().any { hasText(it, "Show hostname") } &&
                                ViewCompat.getStateDescription(details()) == "Expanded"
                        }
                    }
                    assertTrue(details() === disclosureControl && focused())
                    revealDetails()
                    assertTrue(details() === disclosureControl && focused() && visible(details()))
                    assertTrue(action("Rename device").isEnabled)
                    assertTrue(action("Send files").isEnabled)
                    assertFalse("Network access editing remains locked during active routing",
                        action("Network access").isEnabled)
                    capture(if (rowDensityOnly) "$rowCapture-details" else "devices-mixed-peers-$suffix-details")
                    enter()
                    frame("Enter closes details and leaves focus on the same visible row") {
                        details() === disclosureControl && focused() && visible(details()) &&
                            ViewCompat.getStateDescription(details()) == "Collapsed" &&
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
                    fun has(value: String) = nodes().any { hasText(it, value) }
                    fun above(earlier: View, later: View) =
                        boundsInDecor(earlier).top + earlier.height <= boundsInDecor(later).top + .5f
                    frame("first-device order and reachable idle refresh") {
                        has(phone) && has(addGuidance) && has(refreshLabel) && visible(action("Add device")) && visible(field()) &&
                            visible(text(phone)) && visible(action(refreshLabel)) && above(field(), text(phone)) &&
                            above(text(phone), action(refreshLabel))
                    }
                    if (clearFocusOnly) {
                        val decor = field().rootView
                        keyboardFocus(field())
                        setQuery("absent")
                        fun clear() = nodes().filterIsInstance<NativeMaterialButtonView>().single {
                            it.contentDescription == "Clear device search" && it.label.getText() == "Clear"
                        }
                        fun bounds(node: View) = Rect().also { boundsInDecor(node).round(it) }
                        fun draw(): android.graphics.Bitmap = android.graphics.Bitmap.createBitmap(
                            width, height, android.graphics.Bitmap.Config.ARGB_8888,
                        ).also { decor.draw(android.graphics.Canvas(it)) }
                        fun key(code: Int, modifiers: Int = 0) {
                            val input = BaseInputConnection(decor, false)
                            val now = android.os.SystemClock.uptimeMillis()
                            fun event(direction: Int) = KeyEvent(now, now, direction, code, 0, modifiers,
                                android.view.KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, android.view.InputDevice.SOURCE_KEYBOARD)
                            try { input.sendKeyEvent(event(KeyEvent.ACTION_DOWN)) }
                            finally { input.sendKeyEvent(event(KeyEvent.ACTION_UP)) }
                        }
                        frame("filtered search shows an unfocused Clear button") {
                            has("0 of 1 device") && field().isFocused &&
                                visible(clear()) && !clear().isFocused
                        }
                        val originalField = field()
                        val originalClear = clear()
                        val area = bounds(clear())
                        val label = "devices-clear-${themeMode.name.lowercase()}-font-${fontScale.toInt()}"
                        val touch = touchBounds(clear())
                        val density = controller.get().resources.displayMetrics.density
                        println("Clear visual layout=$area touch=$touch density=$density")
                        assertTrue("Clear keeps its 48dp touch target",
                            touch.width() >= 48f * density && touch.height() >= 48f * density)
                        capture("$label-unfocused")
                        val unfocused = draw()
                        try {
                            key(android.view.KeyEvent.KEYCODE_TAB)
                            frame("Tab focuses the same Clear button") {
                                clear() === originalClear && clear().isFocused &&
                                    visible(clear()) && !field().isFocused
                            }
                            frame("Clear outline and layout settle") { bounds(clear()) == area }
                            capture("$label-focused")
                            val focused = draw()
                            try {
                                assertEquals(area, bounds(clear()))
                                // Sample all four painted edges away from the label and field underline.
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
                            field() === originalField && field().isFocused && visible(field()) &&
                                !clear().isFocused && visible(clear())
                        }
                        val beforeReturnTab = bounds(clear())
                        fun reportReturnedFocus() {
                            val target = clear()
                            println("Clear after return Tab: expected=$originalClear actual=$target " +
                                "focus=${target.isFocused} visible=${visible(target)} " +
                                "original=$area beforeTab=$beforeReturnTab current=${bounds(target)}")
                        }
                        key(android.view.KeyEvent.KEYCODE_TAB)
                        try {
                            frame("Tab restores the same visible Clear focus") {
                                val target = clear()
                                val current = bounds(target)
                                target === originalClear && target.isFocused && visible(target) &&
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
                            overviewSearch.isEmpty() && visible(field()) && field() === originalField &&
                                field().isFocused && nodes().none { hasText(it, "Clear") } && has(phone)
                        }
                        assertTrue(queuedRefresh.isEmpty())
                        continue
                    }
                    capture("overview-first-device-idle-font-${fontScale.toInt()}")
                    val originalRefresh = action(refreshLabel)
                    val originalField = field()
                    val top = boundsInDecor(field()).top
                    keyboardFocus(field())
                    for ((query, label) in listOf("My phone" to "1 of 1 device", "absent" to "0 of 1 device")) {
                        setQuery(query)
                        frame("stable first-device search for $label") {
                            val matches = query != "absent"
                            val result = if (matches) phone else emptyHint
                            has(addGuidance) == matches && has(label) && has(result) && has(refreshLabel) &&
                                field() === originalField && field().isFocused && visible(field()) &&
                                (!matches || kotlin.math.abs(boundsInDecor(field()).top - top) <= .5f) && visible(text(label)) &&
                                visible(text(result)) && visible(action(refreshLabel)) &&
                                above(text(result), action(refreshLabel)) && action(refreshLabel) === originalRefresh
                        }
                        assertEquals(query != "absent", has(phone))
                    }
                    capture("overview-first-device-empty-font-${fontScale.toInt()}")
                    click(refreshLabel)
                    assertEquals(1, queuedRefresh.size)
                    assertTrue(checkNotNull(overviewModel).state.value.busy)
                    state = state.copy(error = "Owned recovery needs attention")
                    frame("recover-owner error stays above search") {
                        has(refreshLabel) && has("Owned recovery needs attention") && visible(action(refreshLabel)) &&
                            above(action(refreshLabel), field()) && above(text("Owned recovery needs attention"), field()) &&
                            action(refreshLabel) === originalRefresh && field() === originalField
                    }
                    state = state.copy(hasOriginalOwner = true, cleanupRequired = true,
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
                    val route = checkNotNull(native as? VpnStatus.MeshConnected)
                    val hostname = requireNotNull(com.smallthingz.centeral.network.endpointDeviceHostname(
                        checkNotNull(state.owner).account, route.peerAddresses.keys.single()))
                    val label = "$address · $hostname"
                    fun details() = nodes().filterIsInstance<NativeMaterialButtonView>()
                        .filter { it.contentDescription == "Details for Work laptop" }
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
                    val originalField = field()
                    keyboardFocus(originalField)
                    frame("Devices search is focused") { field().isFocused }
                    setQuery(hostname.uppercase())
                    frame("exact hostname matches the installed peer without disclosing it") {
                        details().size == 1 && has(address) && !has(hostname) && !has(label) && field() === originalField &&
                            field().isFocused
                    }
                    setQuery(address)
                    frame("IPv4 matches only the installed same-name peer") {
                        details().size == 1 && has(address) && !has(label)
                    }
                    assertTrue(details().single().performClick())
                    frame("explicit Details exposes the installed address and hostname disclosure") {
                        ViewCompat.getStateDescription(details().single()) == "Expanded" &&
                            has(address) && has("Show hostname") && !has(hostname) && !has(label)
                    }
                    click("Show hostname")
                    reveal(hostname)
                    val row = text(hostname)
                    assertTrue(visible(row))
                    assertTrue("The full hostname wraps at large text", checkedLines(row, hostname).size > 1)
                    checkedLines(text(address), address)
                    capture("overview-address-search-font2")
                    assertTrue(details().single().performClick())
                    frame("closing Details restores the compact address") {
                        ViewCompat.getStateDescription(details().single()) == "Collapsed" && has(address) && !has(hostname) && !has(label)
                    }
                    frame("search still owns focus before disconnect") {
                        field() === originalField && field().isFocused
                    }
                    state = state.copy(disconnectRequested = true)
                    native = VpnStatus.Stopped
                    val emptyResult = "No matching devices. Try a different name, platform or device ID."
                    frame("disconnect leaves the focused search and its empty result visible") {
                        details().isEmpty() && !has(address) && !has(hostname) && !has(label) && field() === originalField &&
                            field().isFocused &&
                            field().text.toString() == address && visible(field()) &&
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
                    selectionSnapshot = org.json.JSONObject().put("local_public_key", binding.accountId)
                        .put("devices", org.json.JSONArray().put(org.json.JSONObject().put("id", peer.id).put("current", false)))
                    selection = DeviceMeshUiState(binding = binding, available = listOf(peer), selected = listOf(peer.id))
                    frame("optional device-name choice") { nodes().any { hasText(it, "Use device names") } }
                    fun namesControl() = nodes().filterIsInstance<NativeToggleRow>().single {
                        it.createAccessibilityNodeInfo()?.contentDescription == "Use device names"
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
                        val lines = checkedLines(target, value)
                        for (index in listOf(0, lines.lastIndex)) {
                            val line = lines[index]
                            val local = RectF(target.paddingLeft.toFloat(), target.paddingTop + line.top,
                                (target.width - target.paddingRight).toFloat(), target.paddingTop + line.bottom)
                            val scroll = generateSequence(target.parent as? View) { it.parent as? View }
                                .filterIsInstance<NativeVerticalViewport>().first()
                            val delta = boundsInDecor(target, local).top - paddedBounds(scroll).top
                            scroll.state.scrollBy(delta)
                            frame("DNS consent line $index") { visible(target, boundsInDecor(target, local)) }
                        }
                    }
                    reveal("Use device names")
                    assertTrue(visible(namesControl()))
                    assertFalse(checked(namesControl()))
                    assertEquals(sdk < 29, !namesControl().isEnabled)
                    val availability = if (sdk >= 29)
                        "Optional. Use stable names unless Android has a named Private DNS provider. Connecting using device addresses remains available."
                    else "Device names require Android 10 or later. Device connections remain available."
                    reveal(availability)
                    reveal("Review selected devices (1)")
                    assertTrue(action("Review selected devices (1)").isEnabled)
                    if (sdk >= 29) {
                        reveal("Use device names")
                        keyboardFocus(namesControl())
                    } else keyboardFocus(action("Review selected devices (1)"))
                    capture("$suffix-choice")
                    if (sdk >= 29) {
                        enter()
                        frame("explicit optional device names enabled") { selection?.deviceNames == true &&
                            checked(namesControl()) }
                        selection = selection!!.copy(busy = true)
                        frame("busy selection keeps checked disabled choice") { !namesControl().isEnabled }
                        assertTrue(checked(namesControl()))
                        selection = selection!!.copy(busy = false)
                        frame("selection becomes editable again") { namesControl().isEnabled }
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
                    assertTrue("Dialog actions have separate vertical bounds: ${boundsInDecor(confirm)} and ${boundsInDecor(cancel)}",
                        boundsInDecor(cancel).top > boundsInDecor(confirm).top + confirm.height + .5f)
                    for ((button, label) in listOf(confirm to "Connect selected devices", cancel to "Cancel")) {
                        val labelNode = button.label
                        assertTrue("Complete action label is visible: $label", visible(labelNode))
                        checkedLines(labelNode, label)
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
                        selection = null
                        review = null
                        state = DeviceMeshUiState(hasOriginalOwner = true, phase = "idle")
                        native = VpnStatus.Failed(strict)
                        frame("strict policy failure presentation") { nodes().any { hasText(it, "Device connection could not start") } }
                        click("Connection details")
                        reveal(strict)
                        assertTrue(visible(text(strict)))
                        capture("$suffix-strict-policy")
                        reveal("Disconnect all devices")
                        keyboardFocus(action("Disconnect all devices"))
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
                            state = active
                            native = routes
                            reveal(address)
                            assertTrue(visible(text(address)))
                            assertTrue(nodes().any { hasText(it, "1 selected device") })
                            assertTrue(nodes().any { hasText(it, activeTitle) })
                            assertTrue(nodes().any { hasText(it, routePolicy) })
                            assertFalse(nodes().any { hasText(it, "Show device names") })
                            capture("$suffix-installed-address")

                            native = routes.copy(deviceNames = true)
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
                            state = active.copy(busy = true, selectionLocked = true, cleanupRequired = true,
                                disconnectRequested = true, phase = "stopping")
                            assertWithdrawn("Disconnecting all devices")
                            assertFalse(action("Retry disconnecting all devices").isEnabled)

                            state = active
                            showInstalledName()
                            state = active.copy(binding = BuiltInTunnelBinding(owner.account, 2), meshPresentationId = null,
                                selected = emptyList(), selectionLocked = true, cleanupRequired = true)
                            assertWithdrawn("Disconnect before changing devices")
                            assertTrue(action("Disconnect all devices").isEnabled)
                        }
                    }
                    assertTrue("The DNS fixture owns an attached native host", scrollHost.isAttachedToWindow)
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
                val authorization = state
                state = state.copy(consent = null, phase = "idle", cleanupRequired = true,
                    selectionLocked = true, disconnectRequested = false)
                frame("review cancelled with unchanged connections") { ShadowDialog.getShownDialogs().none { it.isShowing } &&
                    nodes().any { hasText(it, "Disconnect before changing devices") } }
                reveal("Disconnect before changing devices")
                reveal("Disconnect all devices")
                assertFalse(nodes().any { hasText(it, "Retry disconnecting all devices") })
                assertFalse(nodes().any { hasText(it, "Finish disconnecting your devices") })
                assertTrue(action("Disconnect all devices").isEnabled)
                state = authorization
                frame("authorization") { ShadowDialog.getShownDialogs().none { it.isShowing } && nodes().any { hasText(it, "Waiting for authorization or setup") } }
                reveal("Waiting for authorization or setup")
                assertFalse(action("Refresh").isEnabled)
                click("Disconnect all devices")
                state = state.copy(consent = null, phase = "starting", cleanupRequired = false, error = null,
                    observations = listOf(MeshPeerUi("2".repeat(64), "waiting_session", null),
                        MeshPeerUi("4".repeat(64), "negotiated_no_native", null),
                        MeshPeerUi("4".repeat(64), "waiting_session", null)))
                native = VpnStatus.CleanupPending("The original writer has not joined. Its cleanup owner is retained.")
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
                    val identity = text(id)
                    assertTrue("Grouped peer retains its exact selectable identity",
                        identity is TextView && identity.isTextSelectable && visible(identity))
                    click("Hide ID ${id.take(12)}")
                }
                reveal("Finish disconnecting your devices")
                capture("cleanup")
                native = VpnStatus.Failed("The selected device route could not be established.")
                frame("native failure") { nodes().any { hasText(it, "Device connection could not start") } }
                assertFalse(nodes().any { hasText(it, "Waiting for authorization or setup") })
                reveal("The selected device route could not be established.")
                assertFalse(nodes().any { hasText(it, "Retry disconnecting all devices") })
                click("Disconnect all devices"); click("Refresh")
                state = state.copy(phase = "closed", cleanupRequired = false,
                    observations = listOf(MeshPeerUi("2".repeat(64), "negotiated_no_native", null)))
                native = null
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
                selectionSnapshot = selfOnly
                selection = empty
                frame("loaded self-only selection") { nodes().any { hasText(it, guidance) } }
                reveal(guidance)
                assertFalse(nodes().any { hasText(it, "Select up to 32 of your other devices to connect together.") })
                assertFalse(nodes().any { hasText(it, "Review selected devices (0)") })
                for (unknown in listOf(
                    org.json.JSONObject().put("local_public_key", binding.accountId),
                    org.json.JSONObject(selfOnly.toString()).put("local_public_key", "b".repeat(64)),
                )) {
                    selectionSnapshot = unknown
                    frame("unknown selection is not empty") { nodes().any { hasText(it, "Review selected devices (0)") } }
                    assertFalse(nodes().any { hasText(it, guidance) })
                }
                selectionSnapshot = selfOnly
                for (retained in listOf(empty.copy(phase = "pending"), empty.copy(error = "Refresh failed"),
                    empty.copy(hasOriginalOwner = true), empty.copy(localCleanupError = "Cleanup pending"))) {
                    selection = retained
                    frame("retained or unavailable selection is not empty") { nodes().any { hasText(it, "Review selected devices (0)") } }
                    assertFalse(nodes().any { hasText(it, guidance) })
                }
                val missing = "2".repeat(64)
                selection = empty.copy(selected = listOf(missing))
                frame("missing selection remains reviewable") { nodes().any { hasText(it, "Selected device unavailable: ${missing.take(12)}") } }
                assertFalse(nodes().any { hasText(it, guidance) })
                reveal(missing)
                click("Remove unavailable selection ${missing.take(12)}")
                assertEquals("remove-selection:$missing", actions.last())
                selection = empty.copy(cleanupRequired = true, selectionLocked = true)
                val cleanupGuidance = "Disconnect all device connections before changing the selection."
                frame("cleanup remains visible without peers") { nodes().any { hasText(it, cleanupGuidance) } }
                reveal(cleanupGuidance)
                assertFalse(nodes().any { hasText(it, guidance) })
                val peer = MeshDeviceUi(missing, "My other computer", "Linux")
                selectionSnapshot = org.json.JSONObject(selfOnly.toString()).apply {
                    getJSONArray("devices").put(org.json.JSONObject().put("id", missing).put("current", false))
                }
                selection = empty.copy(available = listOf(peer), selected = listOf(missing))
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
                subnetReview = originalReview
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
                subnetReview = originalReview
                frame("same reviewed subnet is displayed again") { nodes().any { hasText(it, "Connect to this network") } }
                click("Confirm")
                assertEquals("subnet-confirm", actions.last())
                frame("subnet review callback closes disclosure") { ShadowDialog.getShownDialogs().none { it.isShowing } }
                assertTrue("The review fixture owns an attached native host", scrollHost.isAttachedToWindow)
            } catch (failure: Throwable) {
                addressStartupFailure?.takeUnless { it === failure }?.let(failure::addSuppressed)
                primary = failure
                throw failure
            }
            finally {
                var cleanupFailure: Throwable? = null
                val restoreInput: () -> Unit = {
                    originalTouchMode?.let { InstrumentationRegistry.getInstrumentation().setInTouchMode(it) }
                }
                val cleanups = listOf(restoreInput) + owners.asReversed().map { owner -> { owner.close() } } + listOf<() -> Unit>(
                    { controller.close() },
                    {
                        assertFalse("The owned native host detaches", host?.isAttachedToWindow == true)
                        assertTrue("All owned review windows close", ShadowDialog.getShownDialogs().none { it.isShowing })
                    },
                    { ShadowChoreographer.setFrameDelay(delay) },
                    { ShadowChoreographer.setPaused(paused) },
                    {
                        if (dnsOnly) {
                            RuntimeEnvironment.setFontScale(originalFontScale)
                            assertEquals("The fixture restores its original resource font scale",
                                originalFontScale, RuntimeEnvironment.getFontScale(), 0.001f)
                        }
                    },
                )
                for (cleanup in cleanups) {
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
