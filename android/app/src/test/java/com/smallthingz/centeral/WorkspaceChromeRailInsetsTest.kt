package com.smallthingz.centeral

import android.app.Application
import android.app.Dialog
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Insets
import android.graphics.Rect
import android.graphics.drawable.ColorDrawable
import android.net.Uri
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
import com.smallthingz.centeral.transfer.NativeSharedFileReviewHost
import com.smallthingz.centeral.transfer.SharedFileActivity
import com.smallthingz.centeral.transfer.SharedFileInbox
import com.smallthingz.centeral.transfer.SharedFileSource
import com.smallthingz.centeral.transfer.TransferAccountTransition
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
    private val primary = mobileDestinations.filter { it.primary }

    private class Scene(
        private val controller: ActivityController<ComponentActivity>,
        val ui: CenteralNativeUi,
    ) {
        val activity = controller.get()
        val root = ui.column(gapDp = 0)
        var selected = MobileTab.Overview
        var account = "a".repeat(64)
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
            chrome.bind(tab, account, null)
            content.setText("Chosen: ${tab.visibleDestination().label}")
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

    private fun assertTab(button: NativeMaterialButtonView, tab: MobileTab, selected: MobileTab) {
        assertTarget(button)
        assertLabel(button.label, tab.label)
        assertTrue(bounds(button).contains(bounds(button.label)))
        val info = AccessibilityNodeInfoCompat.wrap(requireNotNull(button.createAccessibilityNodeInfo()))
        assertEquals(button.context.getString(smallthingz.ui.R.string.tab), info.roleDescription?.toString())
        assertEquals(tab == selected, info.isSelected)
        assertTrue(info.isEnabled && info.isFocusable)
    }

    @Test
    @Config(qualifiers = "w360dp-h640dp-port-mdpi")
    fun accountWorkspaceConsumesTopInsetOnceAcrossNoticesAndHeader() = withScene {
        resize(360, 640)
        val inbox = SharedFileInbox()
        val owner = inbox.createOwner(activity.taskId)
        val share = SharedFileActivity(activity, owner, null, inbox = inbox)
        val draft = inbox.receive(owner, SharedFileSource(Uri.parse("content://owned.test/file")), null)
        val review = NativeSharedFileReviewHost(ui, share)
        val cleanup = ConnectionCleanupNotice(ui) {}
        root.addView(review.view, 0, LinearLayout.LayoutParams(-1, -2))
        root.addView(cleanup, 1, LinearLayout.LayoutParams(-1, -2))
        fun notices(id: String?, pending: Boolean) {
            review.bind(true, id, 1, true, { "Account" }, { "Device" }) {}
            cleanup.bind(TransferAccountTransition(null, null, cleanupPending = pending))
            chrome.visibility = if (id == null) View.GONE else View.VISIBLE
            frame()
        }
        fun checkPositions(vararg labels: String) {
            insets(top = 0)
            val before = labels.map { bounds(root.text(it)).top }
            insets(top = 32)
            for ((i, label) in labels.withIndex()) assertEquals(label, before[i] + 32, bounds(root.text(label)).top)
        }
        try {
            bind(MobileTab.Apps)
            val pending = "A shared file is ready to review."
            val header = "App integrations"
            val warning = "Connection cleanup needs attention"
            notices(account, false)
            checkPositions(pending, header)
            notices(account, true)
            checkPositions(warning, pending, header)
            notices(null, true)
            checkPositions("A file is waiting. Sign in to review it and choose a recipient.", warning)
            assertEquals(draft, inbox.snapshot(owner).slot?.id)
            assertTrue(inbox.cancel(owner, draft))
            notices(account, false)
            checkPositions(header)
            insets(ime = 180)
            assertEquals(bounds(root).bottom - 180, bounds(chrome).bottom)
        } finally {
            review.close()
            share.finish()
            share.destroy()
        }
    }

    @Test
    fun previousClientDestinationsRestoreToDevicesWithoutReactivatingClients() = withScene {
        resize(900, 412)
        for (retired in listOf(MobileTab.Ssh, MobileTab.Desktops)) {
            assertEquals(MobileTab.Overview, retired.visibleDestination())
            assertEquals(MobileTab.Overview, mobileDestination(retired.name))
            bind(retired)
            frame()
            assertTab(root.button("Devices"), MobileTab.Overview, MobileTab.Overview)
            assertFalse(root.tree().filterIsInstance<NativeMaterialButtonView>().any { it.label.getText() == retired.label })
        }
        assertTrue(selections.isEmpty())
        assertNull(shadowOf(activity).peekNextStartedActivity())
        for ((route, tab) in mapOf("Home" to MobileTab.Overview, "Account" to MobileTab.Account,
            "Tunnels" to MobileTab.Tunnels, "Files" to MobileTab.Files, "Integrations" to MobileTab.Apps)) {
            assertEquals(tab, mobileDestination(route))
        }
    }

    @Test
    fun scrollingRailKeepsSystemBarsOutsideViewportAndAccountReachable() {
        for (scale in listOf(1f, 2f)) withScene(scale) {
            resize(900, 412)
            bind(MobileTab.Apps)
            for (start in listOf(0, 35)) {
                insets(start = start)
                val apps = root.button("Apps")
                val viewport = generateSequence(apps.parent as View) { it.parent as? View }
                    .filterIsInstance<ScrollView>().first()
                assertTrue(viewport.width >= 104)
                assertEquals(bounds(root).left + start, bounds(viewport).left)
                assertEquals(bounds(root).top + 32, bounds(viewport).top)
                assertEquals(bounds(root).bottom - 24, bounds(viewport).bottom)
                assertTab(apps, MobileTab.Apps, MobileTab.Apps)
                resize(900, 290)
                assertTrue("Shrinking the viewport must reveal Apps", viewport.scrollY > 0)
                assertSame(apps, root.button("Apps"))
                assertTab(apps, MobileTab.Apps, MobileTab.Apps)
                viewport.scrollTo(0, 0)
                repeat(4) { frame() }
                assertEquals("Manual browsing keeps its position", 0, viewport.scrollY)
                assertTrue(selections.isEmpty())
                viewport.scrollTo(0, viewport.getChildAt(0).height)
                val settings = root.button("Settings")
                assertTarget(settings)
                assertTrue(bounds(viewport).contains(bounds(settings)))
                resize(900, 412)
            }
            val settings = root.button("Settings")
            settings.requestRectangleOnScreen(Rect(0, 0, settings.width, settings.height), true)
            assertTrue(settings.performClick())
            frame()
            assertEquals(listOf(MobileTab.Account), selections)
            assertTarget(settings)
            assertTrue(settings.isSelected)
        }
    }

    @Test
    @Config(qualifiers = "w900dp-h412dp-land-xhdpi")
    fun denseRailRestoresSelectedDestinationInPhysicalPixels() = withScene {
        resize(1800, 824)
        insets(64, 48, 70)
        bind(MobileTab.Account)
        frame()
        val settings = root.button("Settings")
        val viewport = generateSequence(settings.parent as View) { it.parent as? View }
            .filterIsInstance<ScrollView>().first()
        assertEquals(2f, activity.resources.displayMetrics.density, 0f)
        assertTrue(viewport.width >= 208)
        assertEquals(bounds(root).left + 70, bounds(viewport).left)
        assertEquals(bounds(root).top + 64, bounds(viewport).top)
        assertEquals(bounds(root).bottom - 48, bounds(viewport).bottom)
        assertTrue(viewport.scrollY > 0)
        assertTab(settings, MobileTab.Account, MobileTab.Account)
        assertTrue(selections.isEmpty())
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
    @Config(qualifiers = "w412dp-h800dp-port-mdpi")
    fun ordinaryBarPreservesFullLabelsSelectionAndPage() = withScene {
        resize(412, 800)
        insets()
        for (tab in primary) assertTab(root.button(tab.label), tab, MobileTab.Overview)
        assertTrue(root.button("People").performClick())
        frame()
        assertTab(root.button("People"), MobileTab.People, MobileTab.People)
        assertEquals(listOf(MobileTab.People), selections)
        assertSame(content, chrome.page.text("Chosen: People"))
        val people = root.button("People")
        resize(300, 800)
        val opener = root.button("People · Choose section")
        assertTarget(opener)
        assertTrue(opener.performClick())
        await("Chooser opens after the bar becomes too narrow") { dialogs().size == 1 }
        resize(412, 800)
        assertTrue(dialogs().isEmpty())
        assertSame(people, root.button("People"))
        assertTab(people, MobileTab.People, MobileTab.People)
        assertEquals(listOf(MobileTab.People), selections)
        assertSame(content, chrome.page.text("Chosen: People"))
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w900dp-h412dp-land-mdpi")
    fun restoredNavigationDoesNotReplacePageEditorFocus() = withScene {
        val editor = android.widget.EditText(activity).apply { setText("Family documents") }
        chrome.page.addView(editor, ViewGroup.LayoutParams(-1, -2))
        frame()
        assertTrue(root.button("Files").requestFocusFromTouch())
        assertEquals(MobileTab.Files, chrome.keyboardNavigationDestination())
        assertEquals(MobileTab.Overview, selected)
        assertTrue(editor.requestFocusFromTouch())
        editor.setSelection(7, 16)
        assertSame(editor, root.findFocus())
        assertNull("Page-editor focus must not be saved as navigation focus", chrome.keyboardNavigationDestination())

        chrome.restoreNavigationFocus(MobileTab.Files, selected, root)
        repeat(3) { frame() }
        assertSame("An existing page-editor owner wins over saved navigation focus", editor, root.findFocus())
        assertEquals("Family documents", editor.text.toString())
        assertEquals(7, editor.selectionStart)
        assertEquals(16, editor.selectionEnd)
        assertEquals(MobileTab.Overview, selected)
        assertTrue(selections.isEmpty())
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w900dp-h412dp-land-mdpi")
    fun newerAccessibilityFocusCancelsNavigationRestoration() = withScene {
        val editor = android.widget.EditText(activity).apply { setText("Newer input") }
        chrome.page.addView(editor, ViewGroup.LayoutParams(-1, -2))
        frame()
        assertTrue(root.requestFocusFromTouch())
        assertSame(root, root.findFocus())
        chrome.restoreNavigationFocus(MobileTab.Files, selected, root)
        assertNotSame("The accessibility request must actually change the focus owner", editor, root.findFocus())
        assertTrue(editor.performAccessibilityAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_FOCUS, null))
        assertSame(editor, root.findFocus())
        editor.setSelection(2, 5)
        // Return to the same neutral root before any layout: comparing only the final owner
        // would miss the intervening accepted focus choice and replay the obsolete restore.
        assertTrue(root.requestFocusFromTouch())
        assertSame(root, root.findFocus())
        repeat(3) { frame() }
        assertSame("Newer focus permanently supersedes the pending navigation restore", root, root.findFocus())
        assertEquals("Newer input", editor.text.toString())
        assertEquals(2, editor.selectionStart)
        assertEquals(5, editor.selectionEnd)
        assertEquals(MobileTab.Overview, selected)
        assertTrue(selections.isEmpty())
        assertTrue(dialogs().isEmpty())
    }


    @Test
    @Config(sdk = [28, 35], qualifiers = "w412dp-h800dp-port-mdpi")
    fun resizingNavigationKeepsKeyboardFocusOnTheSameDestination() = withScene {
        resize(412, 800)
        val peopleBar = root.button("People")
        assertTrue(peopleBar.requestFocusFromTouch())
        assertSame(peopleBar, root.findFocus())
        assertEquals(MobileTab.Overview, selected)

        resize(900, 412)
        val peopleRail = root.button("People")
        assertNotSame(peopleBar, peopleRail)
        assertFalse(peopleBar.isShown)
        await("Resizing from bar to rail must preserve the focused destination") {
            root.findFocus() === peopleRail
        }
        assertTarget(peopleRail)
        assertEquals("Resizing must not activate a destination", emptyList<MobileTab>(), selections)

        resize(412, 800)
        await("Returning to the bar must retain the same keyboard destination") {
            root.findFocus() === peopleBar
        }
        for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
            assertTrue(root.dispatchKeyEvent(KeyEvent(action, KeyEvent.KEYCODE_ENTER)))
        }
        frame()
        assertEquals(listOf(MobileTab.People), selections)
        assertSame(content, chrome.page.text("Chosen: People"))

        resize(300, 800)
        val chooser = root.button("People · Choose section")
        await("The compact chooser replaces the focused navigation item") {
            root.findFocus() === chooser
        }
        resize(900, 412)
        await("Expanding the focused chooser returns to the current destination") {
            root.findFocus() === peopleRail
        }
        assertEquals(listOf(MobileTab.People), selections)
        assertTrue(dialogs().isEmpty())
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w900dp-h800dp-land-mdpi")
    fun resizingWithOpenCompactChooserReturnsKeyboardFocusToSelectedSection() {
        for (focusEditor in listOf(false, true)) withScene(2f, automaticVsync = true) {
            val editor = android.widget.EditText(activity).apply { setText("Newer input") }
            chrome.page.addView(editor, ViewGroup.LayoutParams(-1, -2))
            resize(360, 800)
            bind(MobileTab.People)
            frame()
            val opener = root.button("People · Choose section")
            assertTrue(opener.requestFocusFromTouch())
            for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
                assertTrue(root.dispatchKeyEvent(KeyEvent(action, KeyEvent.KEYCODE_ENTER)))
            }
            await("Compact chooser attaches") { dialogs().singleOrNull()?.window?.decorView?.isAttachedToWindow == true }
            val dialog = dialogs().single()
            val decor = requireNotNull(dialog.window).decorView
            windowFocus(false)
            if (!decor.hasWindowFocus()) {
                Shadow.extract<ShadowViewRootImpl>(requireNotNull(decor.parent)).callWindowFocusChanged(true)
            }
            val apps = decor.button("Apps")
            await("Chooser receives window focus with its Apps choice visible") {
                val visible = Rect()
                decor.hasWindowFocus() && !root.hasWindowFocus() && apps.height > 0 &&
                    apps.getLocalVisibleRect(visible) && visible.height() == apps.height
            }
            assertTrue(apps.requestFocusFromTouch())
            assertSame(apps, decor.findFocus())
            assertTrue(decor.hasWindowFocus())
            assertFalse(root.hasWindowFocus())
            assertFalse(opener.isInTouchMode)
            assertSame(opener, root.findFocus())

            // The host can finish reflow before the window manager returns focus from the sheet.
            width = 900
            root.layoutParams = root.layoutParams.apply { width = 900 }
            root.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
            assertFalse(opener.isShown)
            assertFalse(dialog.isShowing)
            assertFalse(root.hasWindowFocus())
            if (focusEditor) {
                assertNotSame("The editor must differ from the fallback captured during measure", editor, root.findFocus())
                assertTrue(editor.requestFocusFromTouch())
                editor.setSelection(2, 5)
                assertSame(editor, root.findFocus())
            }
            assertFalse("Layout must run before host window focus returns", root.hasWindowFocus())
            root.layout(0, 0, width, height)
            assertFalse(root.hasWindowFocus())
            val people = root.button("People")
            val expectedFocus = if (focusEditor) editor else people
            assertSame("Layout must honor the latest keyboard focus choice", expectedFocus, root.findFocus())
            if (focusEditor) {
                assertEquals(2, editor.selectionStart)
                assertEquals(5, editor.selectionEnd)
            }

            windowFocus(true)
            await("Host window focus returns after the chooser closes") { root.hasWindowFocus() }
            assertSame("Window focus gain must preserve the layout's keyboard owner", expectedFocus, root.findFocus())
            if (focusEditor) {
                assertEquals(2, editor.selectionStart)
                assertEquals(5, editor.selectionEnd)
            }
            assertEquals(MobileTab.People, selected)
            assertTrue(people.isSelected)
            assertTrue(selections.isEmpty())
            assertTrue(dialogs().isEmpty())
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w412dp-h800dp-port-mdpi")
    fun resizingNavigationDoesNotTakeFocusFromThePageEditor() = withScene {
        val editor = android.widget.EditText(activity).apply { setText("Family documents") }
        chrome.page.addView(editor, ViewGroup.LayoutParams(-1, -2))
        resize(412, 800)
        assertTrue(editor.requestFocusFromTouch())
        editor.setSelection(7, 16)
        for ((w, h) in listOf(900 to 412, 300 to 800, 412 to 800)) {
            resize(w, h)
            repeat(3) { frame() }
            assertSame("Navigation reflow must leave the page's focus alone", editor, root.findFocus())
            assertEquals("Family documents", editor.text.toString())
            assertEquals(7, editor.selectionStart)
            assertEquals(16, editor.selectionEnd)
        }
        assertTrue(selections.isEmpty())
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w412dp-h800dp-port-mdpi")
    fun resizingSettingsNavigationKeepsItsEquivalentKeyboardTarget() = withScene {
        resize(412, 800)
        val settingsAction = root.tree().filterIsInstance<ReverbToolbarActionView>()
            .single { it.isShown }.accessibilityAction
        assertTrue(settingsAction.requestFocusFromTouch())
        resize(900, 412)
        val settingsRail = root.button("Settings")
        await("Growing the focused Settings action must focus its rail counterpart") {
            root.findFocus() === settingsRail
        }
        repeat(3) { frame() }
        assertTarget(settingsRail)
        resize(300, 800)
        await("Narrowing the rail must retain Settings rather than open the primary chooser") {
            root.findFocus() === settingsAction
        }
        assertTarget(settingsAction)
        resize(900, 412)
        await("The focused Settings toolbar returns to its rail row") {
            root.findFocus() === settingsRail
        }
        repeat(3) { frame() }
        assertTarget(settingsRail)
        resize(412, 800)
        await("Shrinking Settings navigation must return focus to the toolbar counterpart") {
            root.findFocus() === settingsAction
        }
        resize(300, 800)
        repeat(3) { frame() }
        assertSame("The still-visible Settings toolbar action keeps its focus", settingsAction, root.findFocus())
        assertEquals(MobileTab.Overview, selected)
        assertTrue(selections.isEmpty())
        for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
            assertTrue(root.dispatchKeyEvent(KeyEvent(action, KeyEvent.KEYCODE_ENTER)))
        }
        frame()
        assertEquals(listOf(MobileTab.Account), selections)
        assertTrue(dialogs().isEmpty())
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w900dp-h412dp-land-mdpi")
    fun heightOnlyRailResizeKeepsFocusedUnselectedDestinationVisible() = withScene {
        resize(900, 412)
        val settingsRail = root.button("Settings")
        val viewport = generateSequence(settingsRail.parent as View) { it.parent as? View }
            .filterIsInstance<ScrollView>().first()
        assertTrue(settingsRail.requestFocusFromTouch())
        repeat(3) { frame() }
        assertSame(settingsRail, root.findFocus())
        assertTarget(settingsRail)
        assertTrue(bounds(viewport).contains(bounds(settingsRail)))
        assertEquals(MobileTab.Overview, selected)
        assertFalse(settingsRail.isSelected)
        val oldHeight = viewport.height

        resize(900, 220)
        // No focus request, rectangle request, scroll or input after the resize.
        repeat(3) { frame() }
        assertEquals(900, root.width)
        assertEquals(220, root.height)
        assertTrue("The real rail viewport must shrink", viewport.height in 1 until oldHeight)
        assertSame(settingsRail, root.button("Settings"))
        assertSame("Height-only layout must retain the keyboard owner", settingsRail, root.findFocus())
        assertTarget(settingsRail)
        assertTrue("The whole focused row must remain inside the shortened rail",
            bounds(viewport).contains(bounds(settingsRail)))
        assertEquals(MobileTab.Overview, selected)
        assertFalse(settingsRail.isSelected)
        assertTrue(selections.isEmpty())

        // A separate, explicit user scroll may browse away from the focused row.
        // Unchanged later layouts must not repeatedly force that row back on screen.
        val revealedY = viewport.scrollY
        assertTrue(revealedY > 0 && viewport.canScrollVertically(-1))
        assertTrue(viewport.performAccessibilityAction(
            android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD, null))
        repeat(32) { frame(); viewport.computeScroll() }
        val manualY = viewport.scrollY
        assertTrue("Accepted manual browsing must move the viewport", manualY < revealedY)
        assertSame(settingsRail, root.findFocus())
        bind()
        chrome.requestLayout()
        repeat(4) {
            frame()
            viewport.computeScroll()
            assertEquals("Unchanged layout must preserve the user's scroll", manualY, viewport.scrollY)
        }
        assertEquals(MobileTab.Overview, selected)
        assertFalse(settingsRail.isSelected)
        assertTrue(selections.isEmpty())
        assertTrue(dialogs().isEmpty())
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w412dp-h800dp-port-mdpi")
    fun repeatedMeasureKeepsThePendingNavigationDestination() = withScene {
        resize(412, 800)
        assertTrue(root.button("People").requestFocusFromTouch())
        // Parents can measure multiple candidate widths before committing the layout.
        for ((w, h) in listOf(300 to 800, 900 to 412)) {
            width = w
            height = h
            root.layoutParams = root.layoutParams.apply { width = w; height = h }
            root.measure(View.MeasureSpec.makeMeasureSpec(w, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY))
        }
        root.layout(0, 0, width, height)
        repeat(3) { frame() }
        assertSame("Coalesced navigation presentations retain the original unselected target",
            root.button("People"), root.findFocus())
        assertEquals(MobileTab.Overview, selected)
        assertTrue(selections.isEmpty())
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w412dp-h800dp-port-mdpi")
    fun newerPageFocusSupersedesNavigationHandoffBeforeLayout() = withScene {
        val editor = android.widget.EditText(activity).apply { setText("Newer input") }
        chrome.page.addView(editor, ViewGroup.LayoutParams(-1, -2))
        resize(412, 800)
        assertTrue(root.button("People").requestFocusFromTouch())
        // Split the ordinary measure/layout traversal at the pending focus handoff.
        width = 900
        height = 412
        root.layoutParams = root.layoutParams.apply { width = 900; height = 412 }
        root.measure(View.MeasureSpec.makeMeasureSpec(900, View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(412, View.MeasureSpec.EXACTLY))
        assertNotSame("Fixture must introduce a different focus owner after measure", editor, root.findFocus())
        assertTrue(editor.requestFocusFromTouch())
        editor.setSelection(2, 5)
        root.layout(0, 0, 900, 412)
        repeat(3) { frame() }
        assertSame("A newer explicit focus request must win", editor, root.findFocus())
        assertEquals(2, editor.selectionStart)
        assertEquals(5, editor.selectionEnd)
        assertTrue(selections.isEmpty())
    }

    @Test
    @Config(qualifiers = "w360dp-h800dp-port-mdpi")
    fun compactNavigationKeepsFullLabelsSelectionAndDismissalAtLargeText() = withScene(2f) {
        resize(360, 800)
        insets()
        bind(MobileTab.People)
        frame()
        val nextSection = root.button("People · Choose section")
        fun open(): Dialog {
            assertTarget(nextSection)
            assertLabel(nextSection.label, "${selected.label} · Choose section", singleLine = false)
            val info = requireNotNull(nextSection.createAccessibilityNodeInfo())
            assertEquals("Current section: ${selected.label}", info.stateDescription?.toString())
            assertTrue(nextSection.requestFocusFromTouch())
            assertTrue(nextSection.performClick())
            await("Chooser choices must finish entering the visible window") {
                val decor = dialogs().singleOrNull()?.window?.decorView ?: return@await false
                val last = decor.button("Apps")
                val visible = Rect()
                last.height > 0 && last.getLocalVisibleRect(visible) && visible.height() == last.height
            }
            val dialog = dialogs().single()
            val decor = requireNotNull(dialog.window).decorView
            for (tab in primary) assertTab(decor.button(tab.label), tab, selected)
            val tabs = decor.tree().filterIsInstance<NativeMaterialButtonView>().filter { button ->
                button.isShown && button.createAccessibilityNodeInfo()?.let {
                    AccessibilityNodeInfoCompat.wrap(it).roleDescription == button.context.getString(smallthingz.ui.R.string.tab)
                } == true
            }
            assertEquals(primary.map { it.label }, tabs.map { it.label.getText() }.toList())
            return dialog
        }
        fun closed() = await("Chooser closes and returns keyboard focus to its retained opener") {
            dialogs().isEmpty() && nextSection.isFocused
        }
        var dialog = open()
        assertTrue(requireNotNull(dialog.window).decorView.button("Devices").requestFocusFromTouch())
        for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
            dialog.dispatchKeyEvent(KeyEvent(action, KeyEvent.KEYCODE_ESCAPE))
        }
        closed()
        dialog = open()
        @Suppress("DEPRECATION")
        dialog.onBackPressed()
        closed()
        assertTrue(requireNotNull(open().window).decorView.button("Cancel").performClick())
        closed()
        assertTrue(selections.isEmpty())
        for (tab in primary) {
            assertTrue(requireNotNull(open().window).decorView.button(tab.label).performClick())
            closed()
            assertEquals(tab, selected)
            assertSame(content, chrome.page.text("Chosen: ${tab.label}"))
        }
        val settings = root.tree().filterIsInstance<ReverbToolbarActionView>().single { it.isShown }.accessibilityAction
        assertEquals("Settings", requireNotNull(settings.createAccessibilityNodeInfo()).contentDescription.toString())
        assertTarget(settings)
        assertTrue(settings.requestFocusFromTouch())
        assertTrue(settings.performClick())
        frame()
        assertTrue(dialogs().isEmpty())
        assertEquals(primary + MobileTab.Account, selections)
        assertTrue(requireNotNull(open().window).decorView.button("Apps").performClick())
        closed()
        resize(360, 480)
        for (dark in listOf(false, true)) {
            ui.setDark(dark)
            account = if (dark) "b".repeat(64) else "a".repeat(64)
            bind()
            frame()
            val caption = root.text("Account · ${account.take(6)}…${account.takeLast(4)}")
            assertLabel(caption, caption.getText(), singleLine = false)
            assertTrue(bounds(chrome.page).top >= bounds(caption).bottom)
            assertTarget(settings)
            assertTarget(nextSection)
            assertTrue(nextSection.isFocused)
            assertSame(nextSection, root.button("Apps · Choose section"))
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h320dp-land-notnight-mdpi")
    fun openCompactSectionChooserKeepsFocusAndScrollAcrossLightAndDark() = withScene(2f, automaticVsync = true) {
        bind(MobileTab.People)
        val hostDecor = activity.window.decorView
        await("The short landscape window and workspace must share the display bounds") {
            hostDecor.width == 360 && hostDecor.height == 320 && root.width == hostDecor.width && root.height == hostDecor.height
        }
        val opener = root.button("People · Choose section")
        assertTarget(opener)
        assertTrue(opener.requestFocusFromTouch())
        for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
            assertTrue(root.dispatchKeyEvent(KeyEvent(action, KeyEvent.KEYCODE_ENTER)))
        }
        await("Compact chooser attaches") { dialogs().singleOrNull()?.window?.decorView?.isAttachedToWindow == true }
        val dialog = dialogs().single()
        val window = requireNotNull(dialog.window)
        val decor = window.decorView
        if (!decor.hasWindowFocus()) {
            val viewRoot = requireNotNull(decor.parent)
            Shadow.extract<ShadowViewRootImpl>(viewRoot).callWindowFocusChanged(true)
        }
        val apps = decor.button("Apps")
        val cancel = decor.button("Cancel")
        val viewport = decor.tree().filterIsInstance<NativeVerticalViewport>().single()
        val bars = WindowCompat.getInsetsController(window, decor)
        await("The focused light chooser exposes an overflowing body") {
            decor.hasWindowFocus() && bars.isAppearanceLightNavigationBars && viewport.canScrollVertically(1) &&
                viewport.createAccessibilityNodeInfo()?.actionList?.any {
                    it.id == AccessibilityNodeInfo.ACTION_SCROLL_FORWARD
                } == true
        }
        assertEquals(0, viewport.saveScrollPosition())
        assertTrue(viewport.performAccessibilityAction(AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, null))
        await("User scroll reveals the Apps choice in the body") {
            val visible = Rect()
            viewport.canScrollVertically(-1) && !viewport.canScrollVertically(1) &&
                apps.height > 0 && apps.getLocalVisibleRect(visible) && visible.height() == apps.height
        }
        assertTrue(apps.performAccessibilityAction(AccessibilityNodeInfo.ACTION_FOCUS, null))
        assertSame(apps, decor.findFocus())
        val offset = viewport.saveScrollPosition()
        assertTrue(offset > 0)

        for (dark in listOf(true, false)) {
            ui.setDark(dark)
            await("The existing chooser window adopts the new system bar appearance") {
                bars.isAppearanceLightNavigationBars == !dark
            }
            assertSame(dialog, dialogs().single())
            assertSame(apps, decor.findFocus())
            assertEquals(offset, viewport.saveScrollPosition())
            assertTarget(apps)
            assertEquals(listOf(MobileTab.People), primary.filter { decor.button(it.label).isSelected })
            assertSame(content, chrome.page.text("Chosen: People"))
        }

        assertTarget(cancel)
        assertTrue(cancel.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
        await("Cancel dismisses the chooser and returns focus to its opener") { dialogs().isEmpty() && opener.isFocused }
        assertEquals(MobileTab.People, selected)
        assertSame(content, chrome.page.text("Chosen: People"))
        assertTrue(selections.isEmpty())
    }

    @Test
    @Config(qualifiers = "w360dp-h800dp-port-mdpi")
    fun settingsPublicIdPaintsEveryWrappedLineInsideRoundedCard() {
        val id = "9abcdef0".repeat(8)
        for (scale in listOf(1f, 2f)) withScene(scale = scale) {
            MainRootSettings(ui, saved = null, debugConfirmLogout = false).use { settings ->
                settings.bind(
                    identity = Identity(authenticated = true, publicId = id), snapshot = JSONObject(),
                    search = "", onSearchChange = {}, mutationsEnabled = false, responsesEnabled = false,
                    themeMode = ThemeMode.Light, onThemeMode = {}, onPolicy = { false }, onRespond = { _, _ -> },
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
        assertTarget(root.button("Settings · Choose section"))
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
        assertTrue(root.button("Settings").isSelected)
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
        bind(MobileTab.People)
        frame()
        assertFalse(bar.isShown)
        assertFalse(notice.isShown)
        assertSame(content, chrome.page.text("Chosen: People"))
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
        bind(MobileTab.People)
        chrome.updateSettingsBackPreview(1f)
        frame()
        assertEquals(0f, chrome.page.translationX, 0f)
        assertEquals(0f, bar.translationX, 0f)
        assertSame(content, chrome.page.text("Chosen: People"))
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
    fun railSkipsButtonWidthsAndNarrowNavigationUsesItsIntegerShare() {
        // The fractional breakpoint rounds up to 751px, not down to 750.
        val density = 1.2515f
        val noFitProbe: (Int) -> Boolean = { error("Bar widths cannot decide this layout") }
        assertEquals(MainRootNavigationLayout.Rail, mainRootNavigationLayout(751, density, 5, noFitProbe))
        assertEquals(MainRootNavigationLayout.Chooser, mainRootNavigationLayout(750, density, 0, noFitProbe))
        for ((width, expected) in listOf(750 to MainRootNavigationLayout.Bar, 749 to MainRootNavigationLayout.Chooser)) {
            var calls = 0
            assertEquals(expected, mainRootNavigationLayout(width, density, 5) { share ->
                calls++
                assertEquals(if (width == 750) 150 else 149, share)
                150 <= share
            })
            assertEquals(1, calls)
        }
    }

    @Test
    fun inlineAccountSkipsTextProbeUnlessAllCheapPredicatesPass() {
        var scaleReads = 0
        var fitCalls = 0
        fun decide(account: Boolean = true, tab: MobileTab = MobileTab.Files,
                   layout: MainRootNavigationLayout = MainRootNavigationLayout.Rail,
                   height: Int = 600, scale: Float = 1f, fits: Boolean = true) =
            mainRootInlineAccount(account, tab, layout, height, 1.2515f, { scaleReads++; scale }) {
                fitCalls++
                fits
            }

        assertFalse(decide(account = false))
        assertFalse(decide(tab = MobileTab.Overview))
        assertFalse(decide(layout = MainRootNavigationLayout.Bar))
        assertFalse(decide(layout = MainRootNavigationLayout.Chooser))
        assertFalse(decide(height = 601)) // the rounded 480dp boundary itself is ineligible
        assertEquals(0, scaleReads)
        assertFalse(decide(scale = 1.01f))
        assertEquals(0, fitCalls)
        assertTrue(decide())
        assertFalse(decide(fits = false))
        assertEquals(3, scaleReads)
        assertEquals(2, fitCalls)
    }

    @Test
    @Config(qualifiers = "w900dp-h412dp-land-180dpi")
    fun shortFilesHeaderSwitchesAtExactRetainedParagraphWidth() = withScene {
        val density = activity.resources.displayMetrics.density
        fun px(dp: Float) = (dp * density).roundToInt()
        resize(px(900f), px(412f))
        insets(top = 0, bottom = 0)
        bind(MobileTab.Files)
        frame()
        val files = root.button("Files")
        val heading = chrome.tree().filterIsInstance<ParagraphView>().single {
            it.isShown && it !== files.label && it.getText() == "Files"
        }
        val label = "Account · aaaaaa…aaaa"
        val inline = root.text(label)
        val stacked = chrome.tree().filterIsInstance<ParagraphView>().single { it !== inline && it.getText() == label }
        assertFalse(stacked.isShown)
        val style = ui.environment.appearance.toolbars
        val edge = px(48f) + px(style.compactEdgeInsetDp) + px(style.centeredPaddingDp)
        assertEquals(edge, stacked.paddingStart)
        val needed = 2 * edge + heading.maxIntrinsicTextWidth() + px(16f) + inline.maxIntrinsicTextWidth()

        // Control only the offered pane width; the retained chrome measures its own real paragraphs.
        val rail = generateSequence(files as View) { it.parent as? View }.first { it.parent === chrome }
        val railWidth = chrome.width - chrome.paddingLeft - chrome.paddingRight - needed
        assertTrue(railWidth > 0)
        rail.layoutParams = rail.layoutParams.apply { width = railWidth }
        frame()
        assertSame(inline, root.text(label))
        assertTrue(files.requestFocusFromTouch())
        val fitWidth = width
        resize(fitWidth - 1, height)
        assertSame(stacked, root.text(label))
        resize(fitWidth, height)
        assertSame(inline, root.text(label))
        assertSame(files, root.button("Files"))
        assertTrue(files.isFocused && selections.isEmpty())
    }

    @Test
    fun shortFilesHeaderPreservesAccountAndFocusWhileRecoveringContentSpace() = withScene {
        resize(900, 412)
        insets(start = 35)
        bind(MobileTab.Files)
        frame()
        val files = root.button("Files")
        assertTrue(files.requestFocusFromTouch())
        val title = root.tree().filterIsInstance<ParagraphView>().single {
            it.isShown && it.getText() == "Files" && it !== files.label
        }
        fun caption() = root.text("Account · ${account.take(6)}…${account.takeLast(4)}")
        fun assertInline() {
            val accountText = caption()
            assertLabel(title, "Files")
            assertLabel(accountText, accountText.getText())
            val t = bounds(title)
            val c = bounds(accountText)
            assertTrue(t.top < c.bottom && c.top < t.bottom)
            assertTrue("Inline title and account need a gap", c.left >= t.right + 16)
            assertTrue(c.right <= bounds(chrome.page).right - 16)
            assertTrue(bounds(content).top >= maxOf(t.bottom, c.bottom))
        }
        assertInline()
        val inlineTop = bounds(content).top
        account = "b".repeat(64)
        bind()
        frame()
        assertInline()
        assertEquals(inlineTop, bounds(content).top)
        resize(900, 720)
        val stacked = caption()
        assertLabel(stacked, stacked.getText())
        assertTrue(bounds(stacked).top >= bounds(title).bottom)
        assertEquals(bounds(title).left, bounds(stacked).left + stacked.paddingLeft)
        assertEquals("Inline Files recovers the entire caption line and its bottom padding",
            stacked.height, bounds(content).top - inlineTop)
        assertSame(files, root.button("Files"))
        assertTrue(files.isFocused && files.isSelected)
        resize(412, 800)
        assertTrue(bounds(caption()).top >= bounds(title).bottom)
        assertSame(content, chrome.page.text("Chosen: Files"))
        assertTrue(selections.isEmpty())
    }

    @Test
    fun shortFilesHeaderStacksAtLargeText() = withScene(2f) {
        resize(900, 412)
        insets(start = 35)
        bind(MobileTab.Files)
        frame()
        val caption = root.text("Account · aaaaaa…aaaa")
        val heading = root.tree().filterIsInstance<ParagraphView>().single {
            it.isShown && it.getText() == "Files" && it !== root.button("Files").label
        }
        assertLabel(caption, caption.getText(), singleLine = false)
        assertLabel(heading, "Files")
        assertTrue(bounds(caption).top >= bounds(heading).bottom)
        assertTrue(bounds(content).top >= bounds(caption).bottom)
    }
}
