package com.smallthingz.centeral

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.json.JSONObject
import org.json.JSONArray
import android.os.SystemClock
import androidx.core.view.ViewCompat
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
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.reverb.ReverbSettingsTopBar
import smallthingz.ui.reverb.ReverbTitledTopBarLayout
import smallthingz.ui.text.view.ParagraphView
import java.io.File
import java.util.Locale
import kotlinx.coroutines.runBlocking
import java.util.concurrent.TimeUnit
import kotlin.math.roundToInt

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class DashboardSharedRowsTest {
    private fun View.tree(): Sequence<View> = sequence {
        yield(this@tree)
        if (this@tree is ViewGroup) for (i in 0 until childCount) yieldAll(getChildAt(i).tree())
    }

    @Test
    fun inventoryProjectionCountsActualResourceValidationAndReconciliation() {
        class CountedResources : JSONArray() {
            var visits = 0
            override fun optJSONObject(index: Int): JSONObject? {
                visits++
                return super.optJSONObject(index)
            }
        }
        val resources = List(10) { CountedResources().apply {
            repeat(100) { put(JSONObject().put("display_name", "Resource").put("kind", "key_value")) }
        } }
        val raw = JSONObject().put("apps", JSONArray().apply {
            repeat(10) { put(JSONObject().put("id", "app$it")) }
        }).put("personal_apps", JSONArray().apply {
            resources.forEachIndexed { index, value ->
                put(JSONObject().put("id", "app$index").put("resources", value))
            }
        })
        val refreshes = 20
        var previousRenders = 0
        val baselineStart = System.nanoTime()
        // The pre-change code validated all resources and rendered once per overview bind.
        repeat(refreshes) {
            assertTrue(raw.personalAppInventory() is PersonalAppInventory.Available)
            raw.array("apps").groupingBy { it.optString("id") }.eachCount()
            previousRenders++
        }
        val baselineNanos = System.nanoTime() - baselineStart
        assertEquals(20_000, resources.sumOf { it.visits })
        resources.forEach { it.visits = 0 }
        val candidateStart = System.nanoTime()
        val projection = raw.dashboardPresentation()
        val binding = AppInventoryBinding()
        var renders = 0
        repeat(refreshes) { binding.update(projection.apps, true) { renders++ } }
        val candidateNanos = System.nanoTime() - candidateStart
        assertEquals(1_000, resources.sumOf { it.visits })
        assertEquals(20, previousRenders)
        assertEquals(1, renders)
        val equivalent = raw.dashboardPresentation()
        binding.update(equivalent.apps, true) { renders++ }
        assertEquals(1, renders)
        binding.update(equivalent.apps, false) { renders++ }
        assertEquals(2, renders)
        binding.clear()
        binding.update(equivalent.apps, false) { renders++ }
        assertEquals(3, renders)
        println("1000 synthetic resources; 20 binds: resource validations 20000 -> 1000, row reconciliations 20 -> 1, elapsed ns $baselineNanos -> $candidateNanos (informational)")
    }

    @Test
    fun inventoryProjectionDistinguishesMalformedEmptyAndDuplicateRegistrations() {
        fun project(raw: String) = JSONObject(raw).appInventoryPresentation()
        val malformed = project("""{"personal_apps":[{"id":"x","resources":[null]}]}""")
        assertTrue(malformed.inventory is PersonalAppInventory.Unavailable)
        assertTrue(malformed.deletable.isEmpty())
        val empty = project("""{"personal_apps":[]}""")
        assertEquals(PersonalAppInventory.Available(emptyList()), empty.inventory)
        assertNotEquals(empty, malformed)
        val duplicateApps = project("""{"personal_apps":[{"id":"x","resources":[{"display_name":"A","kind":"key_value"}]},{"id":"x","resources":[{"display_name":"A","kind":"key_value"}]}]}""")
        assertTrue(duplicateApps.inventory is PersonalAppInventory.Unavailable)
        val duplicateRegistration = project("""{"apps":[{"id":"x"},{"id":"x"}],"personal_apps":[{"id":"x","resources":[{"display_name":"A","kind":"key_value"}]}]}""")
        assertEquals(PersonalAppInventory.Available(listOf(PersonalAppInventoryRow("x","x",1))), duplicateRegistration.inventory)
        assertTrue(duplicateRegistration.deletable.isEmpty())
        assertTrue(project("""{"apps":[{"id":"x"}],"personal_apps":[{"id":"x","resources":[{"display_name":"A","kind":"key_value"}]}]}""").deletable.contains("x"))
    }

    @Test
    fun localeChangesKeepInventoryOrderAndEqualProjection() {
        val original = Locale.getDefault()
        try {
            val raw = JSONObject("""{"personal_apps":[{"id":"z","display_name":"Z","resources":[{"display_name":"A","kind":"key_value"}]},{"id":"i","display_name":"I","resources":[{"display_name":"A","kind":"key_value"}]},{"id":"a","display_name":"A","resources":[{"display_name":"A","kind":"key_value"}]}]}""")
            Locale.setDefault(Locale.US)
            val english = raw.appInventoryPresentation()
            Locale.setDefault(Locale.forLanguageTag("tr-TR"))
            val turkish = raw.appInventoryPresentation()
            assertEquals(english, turkish)
            assertEquals(listOf("a", "i", "z"),
                (turkish.inventory as PersonalAppInventory.Available).rows.map { it.id })
        } finally { Locale.setDefault(original) }
    }

    @Test
    fun equalInventoryCannotReuseAnOlderRequestTicketOrOwner() = runBlocking {
        val account = "fixture-account"
        val owner = AccountOperationOwner(bootstrap = { account }, signedOut = "", dispatch = { it() })
        fun awaitIdle() {
            val limit = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
            while (owner.snapshot().identity != account || owner.snapshot().operation != null ||
                owner.snapshot().dashboard.operation != null) {
                check(System.nanoTime() < limit) { "Synthetic account did not settle" }
                Thread.sleep(1)
            }
        }
        val oldToken = Any()
        val replacement = Any()
        suspend fun read(token: Any, requestId: String) = owner.readDashboardSnapshot(account, token,
            { value: DashboardPresentation -> value.raw.incomingRequestRows() }) {
            JSONObject("""{"device_pairing_requests":[{"id":"$requestId"}],"personal_apps":[{"id":"x","resources":[{"display_name":"A","kind":"key_value"}]}]}""").dashboardPresentation()
        }!!.getOrThrow()
        try {
            owner.subscribe {}
            awaitIdle()
            owner.attachDashboardUi(oldToken, account, owner.snapshot().accountGeneration)
            val first = read(oldToken, "old-request")
            val latest = read(oldToken, "current-request")
            assertEquals(first.value.apps, latest.value.apps)
            assertFalse(owner.requestResponsesReady(account, oldToken, first))
            assertTrue(owner.requestResponsesReady(account, oldToken, latest))
            val calls = java.util.concurrent.atomic.AtomicInteger()
            assertFalse(owner.submitRequestResponse(account, oldToken, first, IncomingRequestKind.DevicePairing, "old-request") {
                error("Old immutable content cannot authorize an old request")
            })
            assertFalse(owner.submitRequestResponse(account, oldToken, latest, IncomingRequestKind.DevicePairing, "old-request") {
                error("Equal app content must not restore consumed request ownership")
            })
            owner.detachDashboardUi(oldToken)
            owner.attachDashboardUi(replacement, account, owner.snapshot().accountGeneration)
            val current = read(replacement, "current-request")
            assertFalse(owner.requestResponsesReady(account, oldToken, latest))
            assertFalse(owner.requestResponsesReady(account, replacement, latest))
            assertEquals(current.value.apps, latest.value.apps)
            assertTrue(owner.submitRequestResponse(account, replacement, current, IncomingRequestKind.DevicePairing, "current-request") {
                calls.incrementAndGet()
                null
            })
            awaitIdle()
            assertEquals(1, calls.get())
        } finally { owner.close() }
    }

    @Test
    @Config(qualifiers = "w360dp-h640dp-port-mdpi")
    fun unchangedProjectionKeepsCurrentCallbackAndLiveDeviceRowsWhilePaletteChanges() {
        val oldScale = RuntimeEnvironment.getFontScale()
        RuntimeEnvironment.setFontScale(2f)
        try {
            Robolectric.buildActivity(ComponentActivity::class.java).use { ctl ->
                ctl.create()
                CenteralNativeUi(ctl.get(), false).use { ui ->
                    MainRootOverview(ui).use { overview ->
                        val account = "a".repeat(64)
                        val raw = JSONObject("""{"local_public_key":"$account","devices":[{"id":"remote","name":"Desktop","platform":"linux"}],"apps":[{"id":"x"}],"personal_apps":[{"id":"x","display_name":"App","resources":[{"display_name":"A","kind":"key_value"}]}]}""")
                        val projection = raw.dashboardPresentation()
                        val binding = BuiltInTunnelBinding(account, 1)
                        val calls = mutableListOf<String>()
                        fun bind(value: DashboardPresentation, route: DeviceLiveRoute, ready: Boolean, marker: String,
                                 inventory: ResourceInventoryStatus? = null) {
                            val live = DeviceLiveStatusState(binding, DeviceLiveSample(binding, "generation", mapOf("remote" to route),
                                inventory?.let { mapOf("remote" to it) }.orEmpty()),
                                requestStartedMillis = SystemClock.elapsedRealtime())
                            overview.bind(value.raw, value.apps, live, true, ready, {}, {}, { _, _ -> }, { calls.add("$marker:$it") })
                        }
                        ctl.get().setContentView(ui.scroll(overview.view))
                        ctl.start().postCreate(null).resume().visible().topActivityResumed(true)
                        ctl.windowFocusChanged(true)
                        bind(projection, DeviceLiveRoute.Direct, true, "old")
                        fun row(name: String) = overview.view.tree().filterIsInstance<DashboardNativeRow>().single { it.titleView.text == name }
                        fun delete() = overview.view.tree().filterIsInstance<smallthingz.ui.reverb.ReverbStandardIconButtonView>().single { it.visual.glyph.contentDescription == "Delete saved data for App" }
                        val retained = row("App")
                        val button = delete()
                        val device = row("Desktop")
                        assertEquals("Connected · Direct", ViewCompat.getStateDescription(device.titleView))
                        bind(projection, DeviceLiveRoute.Direct, true, "old-peer", ResourceInventoryStatus.Incompatible)
                        assertSame(device, row("Desktop"))
                        assertTrue(device.detailView.text.toString().contains("Update MySync"))
                        assertEquals("Connected · Direct · Inventory sync unavailable: update peer MySync", ViewCompat.getStateDescription(device.titleView))
                        bind(projection, DeviceLiveRoute.Direct, true, "covered", ResourceInventoryStatus.Current)
                        assertSame(device, row("Desktop"))
                        assertFalse(device.detailView.text.toString().contains("Update MySync"))
                        assertEquals("Connected · Direct · Last inventory reconciliation verified", ViewCompat.getStateDescription(device.titleView))
                        bind(raw.dashboardPresentation(), DeviceLiveRoute.Relayed, true, "latest")
                        assertSame(retained, row("App"))
                        assertSame(button, delete())
                        assertEquals("Connected · Via relay", ViewCompat.getStateDescription(row("Desktop").titleView))
                        assertTrue(button.visual.performClick())
                        assertEquals(listOf("latest:x"), calls)
                        val oldInk = ui.environment.palette.onSurface
                        ui.setDark(true)
                        assertNotEquals(oldInk, ui.environment.palette.onSurface)
                        assertSame(button, delete())
                        assertEquals("Delete saved data for App", button.visual.glyph.contentDescription)
                        bind(projection, DeviceLiveRoute.Direct, false, "disabled")
                        assertFalse(button.visual.isEnabled)
                        button.visual.performClick()
                        assertEquals(listOf("latest:x"), calls)
                        val changed = JSONObject(raw.toString())
                        changed.getJSONArray("personal_apps").getJSONObject(0).getJSONArray("resources")
                            .put(JSONObject().put("display_name", "B").put("kind", "key_value"))
                        bind(changed.dashboardPresentation(), DeviceLiveRoute.Direct, true, "changed")
                        assertSame(retained, row("App"))
                        assertEquals("2 items", retained.detailView.text.toString())
                        assertTrue(button.visual.performClick())
                        assertEquals(listOf("latest:x","changed:x"), calls)
                        overview.close()
                        button.visual.performClick()
                        assertEquals(listOf("latest:x","changed:x"), calls)
                    }
                }
            }
        } finally { RuntimeEnvironment.setFontScale(oldScale) }
    }

    @Test
    fun localNetworkActionIsConditionalAndExplicit() {
        Robolectric.buildActivity(ComponentActivity::class.java).use { ctl ->
            ctl.create()
            CenteralNativeUi(ctl.get(), false).use { ui ->
                MainRootDevices(ui).use { devices ->
                    val snapshot = JSONObject("""{"devices":[{"id":"local","name":"Phone","platform":"android","current":true}]}""")
                    var requests = 0
                    fun bind(action: LocalNetworkDeviceAction?) = devices.bind(snapshot, DeviceLiveStatusState(), true,
                        {}, {}, { _, _ -> }, action)
                    fun row() = devices.view.tree().filterIsInstance<DashboardNativeRow>()
                        .singleOrNull { it.titleView.text.toString() == "Allow local network" }
                    ctl.get().setContentView(devices.view)
                    ctl.start().postCreate(null).resume().visible().topActivityResumed(true)
                    ctl.windowFocusChanged(true)
                    bind(null)
                    assertNull(row())
                    bind(LocalNetworkDeviceAction(true, false) { requests++ })
                    assertEquals(0, requests)
                    assertTrue(checkNotNull(row()).isEnabled)
                    assertTrue(checkNotNull(row()).performClick())
                    assertEquals(1, requests)
                    bind(LocalNetworkDeviceAction(true, true) { requests++ })
                    assertFalse(checkNotNull(row()).isEnabled)
                    // Android programmatic performClick may return true on a disabled view;
                    // the actual listener must still refuse any permission action.
                    checkNotNull(row()).performClick()
                    assertEquals(1, requests)
                    bind(LocalNetworkDeviceAction(false, false) { requests++ })
                    assertNull(row())
                    assertEquals(1, requests)
                }
            }
        }
    }

    @Test
    @Config(qualifiers = "w360dp-h640dp-port-mdpi")
    fun narrowLargeTextLight() = exercise(360, 640, 2f, false)

    @Test
    @Config(qualifiers = "w900dp-h640dp-land-mdpi")
    fun wideDark() = exercise(900, 640, 1f, true)

    private fun exercise(w: Int, h: Int, scale: Float, dark: Boolean) {
        val oldScale = RuntimeEnvironment.getFontScale()
        val wasPaused = ShadowChoreographer.isPaused()
        RuntimeEnvironment.setFontScale(scale)
        ShadowChoreographer.setPaused(true)
        try {
            Robolectric.buildActivity(ComponentActivity::class.java).use { ctl ->
                ctl.create()
                CenteralNativeUi(ctl.get(), dark).use { ui ->
                    val selected = mutableListOf<MobileTab>()
                    WorkspaceChrome(ui) { selected.add(it) }.use { chrome ->
                        MainRootOverview(ui).use { overview ->
                            val calls = mutableListOf<String>()
                            val snapshot = JSONObject("""{"devices":[
                                {"id":"local","name":"Phone","platform":"android","current":true},
                                {"id":"remote","name":"Desktop","platform":"linux"}],
                                "device_pairing_requests":[{"id":"pair","device_name":"Tablet","platform":"android"}],
                                "apps":[{"id":"example.keyboard","display_name":"Keyboard"}],
                                "personal_apps":[{"id":"example.keyboard","display_name":"Keyboard",
                                      "resources":[{"display_name":"Settings","kind":"key_value"}]}]}""")
                            fun bind(ready: Boolean = true) = overview.bind(snapshot, snapshot.appInventoryPresentation(), DeviceLiveStatusState(), ready, true,
                                { calls += "invite" }, { calls += "device:$it" },
                                { id, accept -> calls += "pair:$id:$accept" }, { calls += "app:$it" })
                            val scroll = ui.scroll(overview.view)
                            chrome.page.addView(scroll)
                            chrome.bind(MobileTab.Overview, null)
                            chrome.showFeedback(false)
                            ctl.get().setContentView(chrome, ViewGroup.LayoutParams(w,h))
                            ui.bindWindow(chrome)
                            bind()
                            ctl.start().postCreate(null).resume().visible().topActivityResumed(true)
                            fun frame() {
                                shadowOf(android.os.Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                                chrome.measure(View.MeasureSpec.makeMeasureSpec(w, View.MeasureSpec.EXACTLY),
                                    View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY))
                                chrome.layout(0,0,w,h)
                            }
                            repeat(4) { frame() }
                            ctl.windowFocusChanged(true)
                            repeat(4) { frame() }
                            assertTrue(chrome.isAttachedToWindow)
                            assertEquals(1, chrome.tree().filterIsInstance<ReverbTitledTopBarLayout>().count { it.isShown })
                            assertEquals(0, chrome.tree().filterIsInstance<ReverbSettingsTopBar>().count { it.isShown })
                            val surfaces = overview.view.tree().filterIsInstance<NativeGroupLayout>().toList()
                            assertEquals(2, surfaces.size)
                            val devices = surfaces[0].pointerContent
                            val apps = surfaces[1].pointerContent
                            assertEquals(4, devices.childCount)
                            assertEquals(1, apps.childCount)
                            assertEquals(listOf(false,true,true,true), (0..3).map {
                                (devices.getChildAt(it).layoutParams as NativeGroupLayout.LayoutParams).dividerTop
                            })
                            assertFalse((apps.getChildAt(0).layoutParams as NativeGroupLayout.LayoutParams).dividerTop)
                            assertTrue(surfaces.all { it.paintedFillColor != 0 })
                            val labels = overview.view.tree().mapNotNull {
                                when (it) {
                                    is ParagraphView -> it.getText().toString()
                                    is DashboardNativeRow -> it.titleView.text.toString()
                                    else -> null
                                }
                            }.toList()
                            assertTrue((0 until devices.childCount).all { devices.getChildAt(it) is DashboardNativeRow })
                            assertTrue(apps.getChildAt(0) is DashboardNativeRow)
                            assertFalse(labels.any { it == "Remove" || it == "Approve" || it == "Decline" || it == "Delete data" })
                            val local = devices.getChildAt(2) as DashboardNativeRow
                            assertEquals("This device", androidx.core.view.ViewCompat.getStateDescription(local.titleView)?.toString())
                            assertFalse(local.detailView.text.toString().contains("This device"))
                            assertTrue(labels.indexOf("Devices") in 0 until labels.indexOf("Apps"))
                            assertTrue(labels.indexOf("Phone") in 0 until labels.indexOf("Apps"))
                            assertTrue(labels.indexOf("Keyboard") > labels.indexOf("Apps"))
                            fun button(desc: String) = overview.view.tree()
                                .filterIsInstance<smallthingz.ui.reverb.ReverbStandardIconButtonView>().single {
                                    it.visual.glyph.contentDescription?.toString() == desc
                                }
                            val revoke = button("Remove Desktop")
                            val remove = button("Delete saved data for Keyboard")
                            val approve = button("Approve Tablet")
                            val retained = devices.getChildAt(3)
                            for (target in listOf(revoke, remove, approve)) {
                                val minimum = (48 * target.resources.displayMetrics.density).roundToInt()
                                assertTrue("target size ${target.width}x${target.height}", target.width >= minimum && target.height >= minimum)
                            }
                            bind(false)
                            frame()
                            assertSame(retained, devices.getChildAt(3))
                            assertSame(revoke, button("Remove Desktop"))
                            assertFalse(revoke.visual.isEnabled)
                            assertFalse(approve.visual.isEnabled)
                            assertTrue(remove.visual.isEnabled)
                            bind()
                            frame()
                            assertTrue(revoke.visual.performClick())
                            assertTrue(approve.visual.performClick())
                            assertTrue(remove.visual.performClick())
                            assertEquals(listOf("device:remote","pair:pair:true","app:example.keyboard"),calls)
                            fun render(name: String) {
                                val bitmap = Bitmap.createBitmap(w,h,Bitmap.Config.ARGB_8888)
                                // Rendering the chrome alone omits the real themed window backdrop.
                                // Match MainActivity: CenteralNativeUi owns the Window background.
                                val decor = ctl.get().window.decorView
                                decor.measure(View.MeasureSpec.makeMeasureSpec(w, View.MeasureSpec.EXACTLY),
                                    View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY))
                                decor.layout(0, 0, w, h)
                                decor.draw(Canvas(bitmap))
                                val margin = bitmap.getPixel(2, h / 2)
                                val marginBrightness = (Color.red(margin) + Color.green(margin) + Color.blue(margin)) / 3
                                assertTrue("Window backdrop contrast: $marginBrightness", if (dark) marginBrightness < 128 else marginBrightness >= 128)
                                val distinct = (0 until h step 20).flatMap { y ->
                                    (0 until w step 20).map { x -> bitmap.getPixel(x,y) }
                                }.toSet()
                                assertTrue("Actual painted samples: ${distinct.size}", distinct.size > 1)
                                System.getProperty("dashboard.receipt.dir")?.let {
                                    File(it, "$name-${w}x${h}.png").outputStream().use { stream ->
                                        assertTrue(bitmap.compress(Bitmap.CompressFormat.PNG,100,stream))
                                    }
                                }
                                bitmap.recycle()
                            }
                            render("overview-top")
                            scroll.scrollToPosition(100000)
                            repeat(4) { frame() }
                            render("overview-bottom")
                            val settings = chrome.tree().filterIsInstance<smallthingz.ui.reverb.ReverbToolbarActionView>()
                                .single { it.isShown && it.accessibilityAction.createAccessibilityNodeInfo()?.contentDescription?.toString() == "Settings" }
                            assertTrue(settings.accessibilityAction.performClick())
                            assertEquals(listOf(MobileTab.Account), selected)
                            chrome.bind(MobileTab.Account,null)
                            repeat(8) { frame() }
                            assertEquals(1,chrome.tree().filterIsInstance<ReverbSettingsTopBar>().count { it.isShown })
                            chrome.bind(MobileTab.Overview,null)
                            repeat(8) { frame() }
                            assertSame(retained,devices.getChildAt(3))
                        }
                    }
                }
            }
        } finally {
            RuntimeEnvironment.setFontScale(oldScale)
            ShadowChoreographer.setPaused(wasPaused)
        }
    }
}
