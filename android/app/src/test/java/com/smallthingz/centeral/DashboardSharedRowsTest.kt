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
                            fun bind(ready: Boolean = true) = overview.bind(snapshot, DeviceLiveStatusState(), ready, true,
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
