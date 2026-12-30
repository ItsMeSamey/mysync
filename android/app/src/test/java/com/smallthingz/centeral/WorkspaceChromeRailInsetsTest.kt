package com.smallthingz.centeral

import android.app.Application
import android.app.Dialog
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Insets
import android.graphics.Rect
import android.graphics.drawable.ColorDrawable
import android.os.Looper
import android.view.DisplayCutout
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityManager
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.android.controller.ActivityController
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadow.api.Shadow
import org.robolectric.shadows.ShadowChoreographer
import org.robolectric.shadows.ShadowDialog
import org.robolectric.shadows.ShadowViewRootImpl
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.reverb.ReverbSettingsTopBar
import smallthingz.ui.reverb.ReverbToolbarActionView
import smallthingz.ui.scroll.NativeVerticalViewport
import smallthingz.ui.text.view.ParagraphView
import java.time.Duration
import java.util.concurrent.TimeUnit
import kotlin.math.abs
import kotlin.math.roundToInt

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w900dp-h412dp-land-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class WorkspaceChromeRailInsetsTest {

    private class Scene(
        private val controller: ActivityController<ComponentActivity>,
        val ui: CenteralNativeUi,
    ) {
        val activity = controller.get()
        val root = ui.column(gapDp = 0)
        var selected = MobileTab.Overview
        val selections = mutableListOf<MobileTab>()
        val content = ui.text("")
        var width = activity.resources.displayMetrics.widthPixels
        var height = activity.resources.displayMetrics.heightPixels
        val chrome = WorkspaceChrome(ui, ::select)

        fun attach() {
            root.isFocusableInTouchMode = true
            root.addView(chrome, LinearLayout.LayoutParams(-1, 0, 1f))
            chrome.page.addView(content)
            chrome.showFeedback(false)
            activity.setContentView(root, ViewGroup.LayoutParams(width, height))
            // MainActivity owns this stream for the entire notice stack and workspace.
            ui.bindWindow(root) { insets ->
                val area = insets.getInsets(WindowInsetsCompat.Type.systemBars() or
                    WindowInsetsCompat.Type.displayCutout() or WindowInsetsCompat.Type.ime())
                root.setPadding(area.left, area.top, area.right, area.bottom)
            }
            bind()
            controller.start().postCreate(null).resume().visible().topActivityResumed(true)
            // visible() idles due work, but a paused Choreographer can still owe the first traversal.
            val decor = activity.window.decorView
            await("Workspace content must attach to the activity decor before window focus") {
                decor.isAttachedToWindow && root.isAttachedToWindow && root.rootView === decor
            }
            controller.windowFocusChanged(true)
            await("Attached workspace must receive window focus") { root.hasWindowFocus() }
        }

        fun bind(tab: MobileTab = selected) {
            selected = tab
            chrome.bind(tab, null)
            content.setText("Chosen: ${tab.label}")
        }

        private fun select(tab: MobileTab) {
            selections.add(tab)
            bind(tab)
        }

        fun windowFocus(focused: Boolean) {
            controller.windowFocusChanged(focused)
        }

        fun resize(w: Int, h: Int) {
            width = w
            height = h
            root.layoutParams = root.layoutParams.apply {
                width = w
                height = h
            }
            frame()
        }

        fun insets(top: Int = 32, bottom: Int = 24, start: Int = 0, ime: Int = 0) {
            val bars = WindowInsets.Builder()
            fun set(type: Int, value: Insets) {
                bars.setInsets(type, value).setVisible(type, value != Insets.NONE)
            }
            set(WindowInsets.Type.statusBars(), Insets.of(0, top, 0, 0))
            set(WindowInsets.Type.navigationBars(), Insets.of(0, 0, 0, bottom))
            set(WindowInsets.Type.ime(), Insets.of(0, 0, 0, ime))
            if (start > 0) bars.setDisplayCutout(DisplayCutout(Insets.of(start, 0, 0, 0),
                Rect(0, 100, start, 140), null, null, null))
            assertTrue(root.dispatchApplyWindowInsets(bars.build()).isConsumed)
            layout(root)
            assertEquals(listOf(start, top, 0, maxOf(bottom, ime)),
                listOf(root.paddingLeft, root.paddingTop, root.paddingRight, root.paddingBottom))
        }

        fun dialogs(): List<Dialog> = ShadowDialog.getShownDialogs().filter { it.isShowing }

        private fun layout(view: View) {
            view.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
            view.layout(0, 0, width, height)
        }

        fun frame() {
            shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            layout(root)
            dialogs().forEach { layout(requireNotNull(it.window).decorView) }
        }

        fun await(message: String, ready: () -> Boolean) {
            repeat(180) {
                frame()
                if (ready()) return
            }
            fail(message)
        }

    }

    private fun withScene(
        scale: Float = 1f,
        dark: Boolean = false,
        automaticVsync: Boolean = false,
        run: Scene.() -> Unit,
    ) {
        val oldScale = RuntimeEnvironment.getFontScale()
        val paused = ShadowChoreographer.isPaused()
        val delay = ShadowChoreographer.getFrameDelay()
        try {
            RuntimeEnvironment.setFontScale(scale)
            // Robolectric shares the paused vsync slot across receivers. Automatic vsync
            // dispatches to the requesting receiver and allows the tint animation to settle.
            ShadowChoreographer.setPaused(!automaticVsync)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            Robolectric.buildActivity(ComponentActivity::class.java).use { controller ->
                controller.create()
                CenteralNativeUi(controller.get(), dark).use { ui ->
                    val scene = Scene(controller, ui)
                    scene.chrome.use {
                        scene.attach()
                        scene.run()
                    }
                }
            }
        } finally {
            RuntimeEnvironment.setFontScale(oldScale)
            ShadowChoreographer.setFrameDelay(delay)
            ShadowChoreographer.setPaused(paused)
        }
    }

    private fun View.tree(): Sequence<View> = sequence {
        yield(this@tree)
        if (this@tree is ViewGroup) for (i in 0 until childCount) yieldAll(getChildAt(i).tree())
    }

    private fun View.button(label: String) = tree().filterIsInstance<NativeMaterialButtonView>()
        .single { it.isShown && it.label.getText() == label }

    private fun View.text(label: String) = tree().filterIsInstance<ParagraphView>()
        .single { it.isShown && it.getText() == label }

    private fun bounds(v: View): Rect {
        val at = IntArray(2)
        v.getLocationInWindow(at)
        return Rect(at[0], at[1], at[0] + v.width, at[1] + v.height)
    }

    private fun assertVisible(v: View) {
        val visible = Rect()
        assertTrue("Visible bounds for $v", v.isShown && v.getLocalVisibleRect(visible))
        assertEquals("Unclipped bounds for $v", Rect(0, 0, v.width, v.height), visible)
    }

    private fun assertTarget(v: View) {
        val minSize = (48 * v.resources.displayMetrics.density).toInt()
        assertTrue("48dp target for $v: ${bounds(v)}", v.width >= minSize && v.height >= minSize)
        assertVisible(v)
    }

    private fun assertLabel(v: ParagraphView, expected: String, singleLine: Boolean = true) {
        assertEquals(expected, v.getText())
        assertVisible(v)
        val w = v.width - v.paddingLeft - v.paddingRight
        if (singleLine) assertTrue("Complete $expected on one line in ${bounds(v)}", w >= v.maxIntrinsicTextWidth())
        assertTrue(v.height - v.paddingTop - v.paddingBottom >= v.intrinsicTextHeight(w))
    }

    @Test
    fun rowsRetainWidgetsAcrossPollsAndOnlyRemoveActiveNoncurrentDevices() = withScene {
        val snapshot = JSONObject("""{"devices":[
            {"id":"a","name":"Phone","current":true},
            {"id":"b","name":"Desktop"},
            {"id":"c","name":"Old","revoked":true}]}""")
        val removed = mutableListOf<String>()
        MainRootDevices(ui).use { devices ->
            fun bindDevices() = devices.bind(snapshot, DeviceLiveStatusState(), true, {}, { removed.add(it) }, { _, _ -> })
            fun removeButton() = devices.view.tree().filterIsInstance<smallthingz.ui.reverb.ReverbStandardIconButtonView>()
                .single { it.visual.glyph.contentDescription == "Remove Desktop" }
            bindDevices()
            chrome.page.removeAllViews()
            chrome.page.addView(ui.scroll(devices.view))
            await("Retained device action mounts in the actual page") { removeButton().isShown && removeButton().isLaidOut }
            val original = removeButton()
            bindDevices()
            assertSame(original, removeButton())
            assertEquals("Remove Desktop", original.visual.glyph.contentDescription)
            assertTrue(original.visual.performClick())
            assertEquals(listOf("b"), removed)
        }
    }

    @Test
    fun appsHideInternalRegistrationsAndRemoveById() = withScene {
        val snapshot = JSONObject("""{"apps":[
            {"id":"${BuildConfig.BUILTIN_SYNC_APP_ID}","display_name":"Sync"},
            {"id":"example.keyboard","display_name":"Keyboard"}],
            "personal_apps":[{"id":"example.keyboard","display_name":"Keyboard",
                "resources":[{"display_name":"Settings","kind":"key_value"}]},
                {"id":"example.remote","display_name":"Remote app",
                "resources":[{"display_name":"Notes","kind":"key_value"}]}]}""")
        var removed: String? = null
        MainRootSavedApps(ui).use { apps ->
            apps.bind(snapshot.appInventoryPresentation(), true) { removed = it }
            chrome.page.removeAllViews()
            chrome.page.addView(ui.scroll(apps.view))
            await("Saved app action mounts in the actual page") {
                apps.view.tree().filterIsInstance<smallthingz.ui.reverb.ReverbStandardIconButtonView>().single().let { it.isShown && it.isLaidOut }
            }
            val button = apps.view.tree().filterIsInstance<smallthingz.ui.reverb.ReverbStandardIconButtonView>().single()
            assertEquals("Delete saved data for Keyboard", button.visual.glyph.contentDescription)
            val labels = apps.view.tree().filterIsInstance<DashboardNativeRow>().map { it.titleView.text.toString() }.toList()
            assertTrue("Remote account app data stays visible without local registration", "Remote app" in labels)
            assertFalse("Raw transport registrations must not appear", "Sync" in labels)
            assertTrue(button.visual.performClick())
            assertEquals("example.keyboard", removed)
        }
    }

    @Test
    @Config(qualifiers = "w412dp-h800dp-port-mdpi")
    fun compactSettingsGlyphPaintsPaletteInkOnColdDarkLaunchAndLightPreview() = withScene(
        dark = true,
        automaticVsync = true,
    ) {
        resize(412, 800)
        insets()
        fun settings() = root.tree().filterIsInstance<ReverbToolbarActionView>().single {
            it.isShown && it.accessibilityAction.createAccessibilityNodeInfo()
                ?.contentDescription?.toString() == "Settings"
        }
        val action = settings()

        fun assertPaintedInk(phase: String) {
            // Draw the actual glyph layer, excluding the card fill and outline. Checking the
            // sampled tint alone would miss an untinted vector when the cache already matches.
            val glyph = action.visual
            val bitmap = Bitmap.createBitmap(glyph.width, glyph.height, Bitmap.Config.ARGB_8888)
            try {
                glyph.draw(Canvas(bitmap))
                val pixels = IntArray(bitmap.width * bitmap.height)
                bitmap.getPixels(pixels, 0, bitmap.width, 0, 0, bitmap.width, bitmap.height)
                val expected = ui.environment.palette.onSurface
                assertTrue("$phase must paint the Settings strokes in the current palette ink",
                    pixels.count { it == expected } >= 4)
            } finally {
                bitmap.recycle()
            }
        }

        assertPaintedInk("Cold dark launch")
        val darkInk = ui.environment.palette.onSurface
        ui.setDark(false)
        assertNotEquals(darkInk, ui.environment.palette.onSurface)
        await("Settings tint settles on the light palette") {
            action.sampledIconTint == ui.environment.palette.onSurface
        }
        assertSame(action, settings())
        assertPaintedInk("Light preview")
    }

    @Test
    @Config(qualifiers = "w360dp-h800dp-port-mdpi")
    fun settingsPublicIdPaintsEveryWrappedLineInsideRoundedCard() {
        val id = "9abcdef0".repeat(8)
        for (scale in listOf(1f, 2f)) withScene(scale = scale) {
            MainRootSettings(ui, saved = null, debugConfirmLogout = false).use { settings ->
                settings.bind(
                    identity = Identity(authenticated = true, publicId = id),
                    themeMode = ThemeMode.Light, onThemeMode = {},
                    canExport = false, onExport = {}, canLogout = false, onLogout = { false }, onCopy = {},
                )
                settings.view.setPaddingRelative(16, 8, 16, 24)
                val scroll = ui.scroll(settings.view)
                chrome.page.removeView(content)
                chrome.page.addView(scroll)
                try {
                    bind(MobileTab.Account)
                    resize(360, 800)
                    insets()
                    val label = settings.view.tree().filterIsInstance<TextView>().single {
                        it.text.toString() == softKey(id)
                    }
                    val layout = checkNotNull(label.layout)
                    assertTrue("Public ID must exercise wrapping at font scale $scale", layout.lineCount > 1)
                    assertEquals(label.length(), layout.getLineEnd(layout.lineCount - 1))
                    for (line in 0 until layout.lineCount) assertEquals(0, layout.getEllipsisCount(line))

                    val card = generateSequence(label.parent as? View) { it.parent as? View }
                        .filterIsInstance<NativeGroupLayout>().first()
                    val offsetX = bounds(label).left - bounds(card).left
                    val offsetY = bounds(label).top - bounds(card).top
                    val raw = Bitmap.createBitmap(label.width, label.height, Bitmap.Config.ARGB_8888)
                    val drawn = Bitmap.createBitmap(card.width, card.height, Bitmap.Config.ARGB_8888)
                    try {
                        // Compare the label's own ink with the same pixels through the card's real clip.
                        label.draw(Canvas(raw))
                        card.draw(Canvas(drawn))
                        var solidPixels = 0
                        var missingPixels = 0
                        for (y in 0 until raw.height) for (x in 0 until raw.width) {
                            val ink = raw.getPixel(x, y)
                            if (Color.alpha(ink) < 250) continue
                            solidPixels++
                            val px = offsetX + x
                            val py = offsetY + y
                            if (!card.containsVisualPoint(px + 0.5f, py + 0.5f)) {
                                missingPixels++
                                continue
                            }
                            val shown = drawn.getPixel(px, py)
                            // Near-opaque antialiasing can vary slightly when blended over the card.
                            if (maxOf(abs(Color.red(ink) - Color.red(shown)),
                                    abs(Color.green(ink) - Color.green(shown)),
                                    abs(Color.blue(ink) - Color.blue(shown))) > 8) missingPixels++
                        }
                        assertTrue("Expected visible glyph ink at font scale $scale", solidPixels > id.length)
                        assertEquals("Card must paint every solid public ID glyph pixel at font scale $scale", 0, missingPixels)
                    } finally {
                        raw.recycle()
                        drawn.recycle()
                    }
                } finally {
                    chrome.page.removeView(scroll)
                    ui.release(scroll)
                }
            }
        }
    }

    @Test
    fun settingsBarBindsDraftActionsAndCuesChangedWarningsWithoutReplacingThePage() = withScene {
        resize(280, 412)
        insets()
        val calls = mutableListOf<String>()
        fun draft(dirty: Boolean, saving: Boolean = false, message: String? = null) {
            chrome.bindSettings(dirty, saving, message,
                { calls.add("Back") }, { calls.add("Undo") }, { calls.add("Apply") })
        }
        draft(false)
        bind(MobileTab.Account)
        frame()
        val bar = root.tree().filterIsInstance<ReverbSettingsTopBar>().single()
        fun action(label: String) = bar.tree().filterIsInstance<ReverbToolbarActionView>().single {
            it.accessibilityAction.tooltipText == label
        }.accessibilityAction
        val navigation = action("Back")
        val apply = action("Apply")
        assertVisible(bar)
        assertSame(content, chrome.page.text("Chosen: Settings"))
        assertFalse(apply.isEnabled)
        assertTrue(navigation.performClick())
        val warning = "Press Back again to discard changes."
        draft(true, message = warning)
        frame()
        assertSame(navigation, action("Undo"))
        assertSame(apply, action("Apply"))
        assertTrue(apply.isEnabled)
        assertTrue(navigation.performClick())
        assertTrue(apply.performClick())
        assertEquals(listOf("Back", "Undo", "Apply"), calls)
        val notice = root.text(warning)
        assertEquals(View.ACCESSIBILITY_LIVE_REGION_POLITE, notice.accessibilityLiveRegion)
        fun cueVisible() = android.graphics.Color.alpha((apply.background as ColorDrawable).color) > 0
        await("First dirty Back warns at the toolbar") { cueVisible() }
        await("Toolbar hint finishes") { !cueVisible() }
        draft(true, message = warning)
        resize(900, 412)
        ui.setDark(true)
        repeat(4) { frame(); assertFalse(cueVisible()) }
        assertSame(bar, root.tree().filterIsInstance<ReverbSettingsTopBar>().single())
        assertSame(content, chrome.page.text("Chosen: Settings"))
        draft(true, message = "Could not save changes.")
        await("A changed warning cues the actions again") { cueVisible() }
        assertSame(notice, root.text("Could not save changes."))
        draft(true, saving = true, message = "Saving changes…")
        frame()
        assertSame(notice, root.text("Saving changes…"))
        assertFalse(cueVisible())
        assertFalse(navigation.isEnabled)
        assertFalse(apply.isEnabled)
        navigation.performClick()
        apply.performClick()
        assertEquals(listOf("Back", "Undo", "Apply"), calls)
        draft(false, message = "Changes saved.")
        frame()
        assertSame(notice, root.text("Changes saved."))
        assertSame(navigation, action("Back"))
        bind(MobileTab.Overview)
        frame()
        assertFalse(bar.isShown)
        assertFalse(notice.isShown)
        assertSame(content, chrome.page.text("Chosen: MySync"))
    }

    @Test
    fun freshDirtyBackAttemptsRepeatTheCueAndAnnouncementWithoutReplacingSettings() = withScene {
        bind(MobileTab.Account)
        frame()
        var now = 100L
        val appearance = MainRootAppearance(MainAppearanceStore({ ThemeMode.System }) { _, _, _ ->
            error("A rejected Back must not write preferences")
        }, { now })
        val manager = checkNotNull(activity.getSystemService(AccessibilityManager::class.java))
        val shadow = shadowOf(manager)
        val initiallyEnabled = manager.isEnabled
        shadow.setEnabled(true)
        try {
            appearance.observe {
                chrome.bindSettings(appearance.dirty, appearance.saving, appearance.message,
                    {}, appearance::undo, appearance::apply, appearance.backWarning)
            }.use {
                val bar = root.tree().filterIsInstance<ReverbSettingsTopBar>().single()
                val apply = bar.tree().filterIsInstance<ReverbToolbarActionView>().single {
                    it.accessibilityAction.tooltipText == "Apply"
                }.accessibilityAction
                val warning = "Press Back again to discard appearance changes."
                fun cueIsVisible() = android.graphics.Color.alpha((apply.background as ColorDrawable).color) > 0
                fun announcements() = shadow.sentAccessibilityEvents.count { event ->
                    event.eventType == AccessibilityEvent.TYPE_ANNOUNCEMENT &&
                        event.text.any { text -> text.toString() == warning }
                }
                val initialAnnouncements = announcements()
                appearance.edit(ThemeMode.Dark)
                assertFalse(appearance.leave())
                await("First rejected Back cues Apply") { cueIsVisible() }
                assertEquals(initialAnnouncements + 1, announcements())
                assertSame(content, chrome.page.text("Chosen: Settings"))
                val notice = root.text(warning)
                await("First Back cue settles") { !cueIsVisible() }

                now += 2_001
                assertFalse(appearance.leave())
                await("Expired Back starts a fresh cue with the same message") { cueIsVisible() }
                assertEquals(initialAnnouncements + 2, announcements())
                assertSame(notice, root.text(warning))
                ui.setDark(true)
                repeat(4) { frame() }
                assertEquals("Palette and layout rebinds must not replay the cue", initialAnnouncements + 2, announcements())
                assertSame(content, chrome.page.text("Chosen: Settings"))

                now++
                assertTrue(appearance.leave())
                frame()
                assertFalse(notice.isShown)
                assertEquals(initialAnnouncements + 2, announcements())
            }
        } finally {
            shadow.setEnabled(initiallyEnabled)
        }
    }

    @Test
    fun settingsBackPreviewCancelsInPlaceAndRetiresOnNavigationOrSave() = withScene {
        bind(MobileTab.Account)
        fun draft(saving: Boolean = false) = chrome.bindSettings(true, saving, null,
            { fail("A preview cannot navigate") }, { fail("A preview cannot undo") }, { fail("A preview cannot apply") })
        draft()
        frame()
        val bar = root.tree().filterIsInstance<ReverbSettingsTopBar>().single()
        chrome.startSettingsBackPreview(fromRight = false, progress = 0f)
        chrome.updateSettingsBackPreview(0.6f)
        assertTrue(chrome.page.translationX > 0f)
        assertEquals(chrome.page.translationX, bar.translationX, 0.01f)
        assertSame(content, chrome.page.text("Chosen: Settings"))
        chrome.endSettingsBackPreview(animate = true)
        await("Cancelled Settings gesture restores the original pose") {
            chrome.page.translationX == 0f && bar.translationX == 0f
        }
        assertSame(content, chrome.page.text("Chosen: Settings"))
        assertTrue(selections.isEmpty())

        chrome.startSettingsBackPreview(fromRight = true, progress = 0.5f)
        assertTrue(chrome.page.translationX < 0f)
        draft(saving = true)
        assertEquals(0f, chrome.page.translationX, 0f)
        chrome.startSettingsBackPreview(fromRight = false, progress = 0.75f)
        assertEquals("Saving owns the active Settings route", 0f, chrome.page.translationX, 0f)

        draft()
        chrome.startSettingsBackPreview(fromRight = false, progress = 0.8f)
        assertTrue(chrome.page.translationX > 0f)
        bind(MobileTab.Overview)
        chrome.updateSettingsBackPreview(1f)
        frame()
        assertEquals(0f, chrome.page.translationX, 0f)
        assertEquals(0f, bar.translationX, 0f)
        assertSame(content, chrome.page.text("Chosen: MySync"))
    }

    @Test
    fun pinnedNoticesStayAboveFeedbackAndPageWhileBothScroll() = withScene {
        resize(412, 412)
        val pinned = ui.button("Review cleanup") {}
        chrome.notices.addView(pinned)
        val pageScroll = ui.scroll(ui.column(*Array(40) { ui.text("Page row $it") }))
        chrome.page.addView(pageScroll)
        repeat(40) { chrome.feedback.addView(ui.text("Feedback row $it")) }
        chrome.showFeedback(true)
        frame()

        val body = chrome.notices.parent as LinearLayout
        val feedbackScroll = generateSequence(chrome.feedback.parent as View) { it.parent as? View }
            .filterIsInstance<ScrollView>().first()
        val next = body.getChildAt(body.indexOfChild(chrome.notices) + 1)
        assertTrue(next.tree().any { it === feedbackScroll })
        assertTrue(generateSequence(pinned.parent as? View) { it.parent as? View }.none { it is ScrollView })
        val before = bounds(pinned)
        assertVisible(pinned)
        assertTrue(before.bottom <= bounds(feedbackScroll).top)
        feedbackScroll.scrollTo(0, feedbackScroll.getChildAt(0).height)
        pageScroll.viewport.scrollTo(0, pageScroll.viewport.getChildAt(0).height)
        frame()
        assertTrue(feedbackScroll.scrollY > 0)
        assertTrue(pageScroll.viewport.scrollY > 0)
        assertEquals(before, bounds(pinned))
        chrome.showFeedback(false)
        bind(MobileTab.Account)
        frame()
        assertSame(pinned, chrome.notices.getChildAt(0))
        assertVisible(pinned)
    }

    @Test
    fun onlyDashboardAndSettingsAreDestinations() {
        assertEquals(listOf(MobileTab.Overview, MobileTab.Account), mobileDestinations)
        for (removed in listOf("Apps", "Devices", "Integrations", "People", "Files", "Tunnels")) {
            assertEquals(MobileTab.Overview, mobileDestination(removed))
        }
    }

    @Test
    @Config(qualifiers = "w360dp-h640dp-port-mdpi")
    fun dashboardHasSharedHeaderAndNoBottomNavigationAtLargeText() = withScene(2f) {
        resize(360, 640)
        insets()
        await("The shared header is fully measured") {
            root.tree().filterIsInstance<smallthingz.ui.reverb.ReverbTitledTopBarLayout>()
                .single { it.isShown }.isLaidOut
        }
        assertEquals("MySync", root.text("MySync").getText())
        assertFalse(root.tree().filterIsInstance<NativeMaterialButtonView>().any {
            it.isShown && (it.label.getText().contains("Choose section") ||
                it.label.getText() in listOf("Devices", "Apps"))
        })
        val header = root.tree().filterIsInstance<smallthingz.ui.reverb.ReverbTitledTopBarLayout>().single { it.isShown }
        assertVisible(header)
        val settings = root.tree().filterIsInstance<ReverbToolbarActionView>().single {
            it.isShown && it.accessibilityAction.createAccessibilityNodeInfo()?.contentDescription?.toString() == "Settings"
        }
        assertTrue(settings.accessibilityAction.performClick())
        await("Shared settings header replaces the overview header") {
            !header.isShown && root.tree().filterIsInstance<ReverbSettingsTopBar>().single().isShown
        }
        assertEquals(listOf(MobileTab.Account), selections)
        assertFalse(header.isShown)
        assertTrue(root.tree().filterIsInstance<ReverbSettingsTopBar>().single().isShown)
        assertSame(content, chrome.page.text("Chosen: Settings"))
    }
    @Test
    fun combinedDashboardRetainsRowsAndIndependentActionsAcrossPolls() = withScene {
        val snapshot = JSONObject("""{
            "devices":[{"id":"local","name":"Phone","current":true},
                {"id":"pc","name":"Desktop"},{"id":"old","name":"Revoked","revoked":true}],
            "apps":[{"id":"example.keyboard","display_name":"Keyboard"},
                {"id":"${BuildConfig.BUILTIN_SYNC_APP_ID}","display_name":"Internal"}],
            "personal_apps":[{"id":"example.keyboard","display_name":"Keyboard",
                "resources":[{"display_name":"Settings","kind":"key_value"}]}],
            "device_pairing_requests":[{"id":"pair","device_name":"Tablet","platform":"android"}]
        }""")
        val calls = mutableListOf<String>()
        MainRootOverview(ui).use { overview ->
            chrome.page.removeAllViews()
            val scroll = ui.scroll(overview.view)
            chrome.page.addView(scroll)
            fun bind(deviceReady: Boolean = true, appsReady: Boolean = true) =
                overview.bind(snapshot, snapshot.appInventoryPresentation(), DeviceLiveStatusState(), deviceReady, appsReady,
                    { calls += "invite" }, { calls += "device:$it" },
                    { id, accept -> calls += "pair:$id:$accept" }, { calls += "app:$it" })
            bind()
            frame()
            val children = overview.view.tree().toList()
            val labels = children.mapNotNull {
                when (it) {
                    is ParagraphView -> it.getText().toString()
                    is DashboardNativeRow -> it.titleView.text.toString()
                    else -> null
                }
            }
            assertTrue(labels.indexOf("Devices") in 0 until labels.indexOf("Apps"))
            assertTrue(labels.indexOf("Phone") in 0 until labels.indexOf("Apps"))
            assertTrue(labels.indexOf("Keyboard") > labels.indexOf("Apps"))
            assertFalse(labels.any { it == "Internal" || it == "Revoked" })
            val groups = children.filterIsInstance<NativeGroupLayout>()
            assertEquals(2, groups.size)
            val deviceRows = groups[0].pointerContent
            val appRows = groups[1].pointerContent
            // Use real grouped rows, not one custom column painted inside an
            // outer card. Pairing details and controls share one row.
            assertEquals(4, deviceRows.childCount)
            assertEquals(1, appRows.childCount)
            assertEquals(listOf(false, true, true, true),
                (0 until deviceRows.childCount).map {
                    (deviceRows.getChildAt(it).layoutParams as NativeGroupLayout.LayoutParams).dividerTop
                })
            assertFalse((appRows.getChildAt(0).layoutParams as NativeGroupLayout.LayoutParams).dividerTop)
            val retainedDeviceRow = deviceRows.getChildAt(3)
            assertFalse(groups.any { it.tree().filterIsInstance<ParagraphView>().any { label ->
                label.getText() == "Devices" || label.getText() == "Apps"
            } })
            assertFalse(children.any { it is smallthingz.ui.components.NativeHorizontalSeparator })
            fun button(desc: String) = overview.view.tree()
                .filterIsInstance<smallthingz.ui.reverb.ReverbStandardIconButtonView>()
                .single { it.visual.glyph.contentDescription?.toString() == desc }
            val revoke = button("Remove Desktop")
            val removeApp = button("Delete saved data for Keyboard")
            val approval = button("Approve Tablet")
            bind(deviceReady = false)
            assertSame(retainedDeviceRow, deviceRows.getChildAt(3))
            assertSame(revoke, button("Remove Desktop"))
            assertSame(removeApp, button("Delete saved data for Keyboard"))
            assertSame(approval, button("Approve Tablet"))
            assertFalse(revoke.visual.isEnabled)
            assertFalse(approval.visual.isEnabled)
            assertTrue(removeApp.visual.isEnabled)
            bind()
            assertTrue(revoke.visual.performClick())
            assertTrue(approval.visual.performClick())
            assertTrue(removeApp.visual.performClick())
            assertEquals(listOf("device:pc", "pair:pair:true", "app:example.keyboard"), calls)
        }
    }

    @Test
    fun sharedScreenMotionSettlesAfterRouteChangesAndWindowFocusLoss() = withScene(automaticVsync = true) {
        bind(MobileTab.Account)
        await("Settings route settles") { chrome.page.alpha == 1f && chrome.page.translationY == 0f }
        bind(MobileTab.Overview)
        bind(MobileTab.Account)
        windowFocus(false)
        assertEquals(1f, chrome.page.alpha, 0f)
        assertEquals(0f, chrome.page.translationY, 0f)
        windowFocus(true)
        bind(MobileTab.Overview)
        await("Latest dashboard route settles") {
            chrome.page.alpha == 1f && chrome.page.translationY == 0f
        }
        assertSame(content, chrome.page.text("Chosen: MySync"))
    }

    @Test
    fun toolbarUsesTheSameAdaptiveDrawableAsLauncher() = withScene {
        val mark = root.tree().filterIsInstance<CenteralMark>().single()
        frame()
        val width = mark.width
        val height = mark.height
        assertTrue(width > 0 && height > 0)
        val actual = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
        val expected = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
        try {
            mark.draw(Canvas(actual))
            val edge = (minOf(width, height) * .78f).toInt()
            val left = (width - edge) / 2
            val top = (height - edge) / 2
            requireNotNull(activity.getDrawable(R.mipmap.ic_launcher)).mutate().apply {
                setBounds(left, top, left + edge, top + edge)
                draw(Canvas(expected))
            }
            assertTrue("In-app mark must paint the same launcher drawable", actual.sameAs(expected))
        } finally {
            actual.recycle()
            expected.recycle()
        }
    }

    @Test
    fun unavailablePersonalInventoryCannotMasqueradeAsEmptyOrApprovalQueue() = withScene {
        val raw = JSONObject("""{"apps":[{"id":"transport","display_name":"Transport"}]}""")
        var destructiveInvocations = 0
        MainRootSavedApps(ui).use { apps ->
            fun visibleLabels() = apps.view.tree().filterIsInstance<ParagraphView>()
                .map { it.getText() }.toList()
            fun bind(snapshot: JSONObject) = apps.bind(snapshot.appInventoryPresentation(), true) { destructiveInvocations++ }
            bind(raw)
            assertTrue("Provider did not supply an app inventory" in visibleLabels())
            assertFalse("No saved app data" in visibleLabels())
            bind(JSONObject("""{"personal_apps":[]}"""))
            assertTrue("No saved app data" in visibleLabels())
            assertFalse("Provider did not supply an app inventory" in visibleLabels())
            bind(JSONObject("""{"personal_apps":[{"id":"app","display_name":"Real app",
                "resources":[null]}]}"""))
            assertTrue("Invalid resource 1 for Real app" in visibleLabels())
            assertFalse(apps.view.tree().filterIsInstance<NativeMaterialButtonView>().any())
            assertEquals(0, destructiveInvocations)
            assertNull(raw.appRemoveTarget("transport"))
        }
    }

}
