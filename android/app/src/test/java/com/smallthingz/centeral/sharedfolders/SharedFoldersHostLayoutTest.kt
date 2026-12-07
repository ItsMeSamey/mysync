package com.smallthingz.centeral.sharedfolders

import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Rect
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import androidx.activity.ComponentActivity
import androidx.test.platform.app.InstrumentationRegistry
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.livefolder.*
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.transfer.*
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardOpenOption
import java.time.Duration
import org.junit.Assert.*
import org.junit.Rule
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
import org.robolectric.shadows.ShadowWindowManagerGlobal
import smallthingz.ui.components.NativeChip
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.scroll.NativeVerticalViewport
import smallthingz.ui.text.view.ParagraphView

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = CenteralApplication::class, manifest = Config.NONE, qualifiers = "w960dp-h720dp-land-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class SharedFoldersHostLayoutTest {
    @get:Rule val transferRuntime = IdleTransferRuntimeRule()

    private val original = SharedFoldersOwner("account-original", 4, "device-original", "provider-original", "centeral", "runtime-original")
    private val context = SharedFoldersContext(original, 7)
    private val export = SharedFolderExport(original.accountId, original.deviceId, original.appId, "photos", 2, "resource-original")
    private val row = SharedFolderRow(export, "Photos", "This device", "Family", SharedFolderOwnerState.Sharing)
    private val empty = SharedFoldersPage.Overview(SharedFolderListing.Ready(emptyList()), SharedFolderListing.Ready(emptyList()))
    private val data = SharedFoldersSnapshot(context, original, empty, SharedFoldersAvailability.Ready)
    private val retainedRecovery = SharedFoldersColdRecovery(true, listOf(
        SharedFoldersColdIssue(SafCopyColdKind.Requester, SafCopyColdReason.Unreadable, 1,
            SafCopyColdDiagnostic(SafCopyColdScope.Inventory, SafCopyColdStage.Startup, SafCopyColdFailure.SecurityRefused)),
        SharedFoldersColdIssue(SafCopyColdKind.Requester, SafCopyColdReason.Unsettled, 1),
        SharedFoldersColdIssue(SafCopyColdKind.Copy, SafCopyColdReason.UncertainWrite, 1)))
    private val labels = listOf("Folder sync", "Send files", "App folders")
    private val introduction = "Browsing shared folders and starting new copies are paused."
    private val diagnosis = "Saved-record check · 1 reported issue · Access to saved records was denied"
    private val lastLine = "Cleanup and retry are unavailable here. Reviewing these details leaves saved records unchanged."

    private class Source : SharedFoldersPresentation {
        override val binding = SharedFoldersMutableState<SharedFoldersHostBinding?>(null)
        override val coldRecovery = SharedFoldersMutableState<SharedFoldersColdRecovery?>(null)
        override val notice = SharedFoldersMutableState<String?>(null)
        var visibleHosts = 0
        override fun attachVisible(): AutoCloseable {
            visibleHosts++
            return AutoCloseable { visibleHosts-- }
        }
    }

    private fun View.tree(): Sequence<View> = sequence {
        yield(this@tree)
        if (this@tree is ViewGroup) for (i in 0 until childCount) yieldAll(getChildAt(i).tree())
    }
    private fun bounds(v: View): Rect {
        val at = IntArray(2)
        v.getLocationOnScreen(at)
        return Rect(at[0], at[1], at[0] + v.width, at[1] + v.height)
    }
    private fun fullyVisible(v: View) = Rect().let {
        v.getLocalVisibleRect(it) && it.left <= 0 && it.top <= 0 && it.right >= v.width && it.bottom >= v.height
    }
    /** Test the measured paragraph itself. A text node existing is insufficient evidence of readable content. */
    private fun readable(v: ParagraphView, value: String): Boolean {
        val paragraph = v.currentParagraph ?: return false
        if (v.getText() != value || paragraph.lineCount < 1 || paragraph.didExceedMaxLines || !fullyVisible(v)) return false
        if (paragraph.getLineStart(0) != 0 || paragraph.getLineEnd(paragraph.lineCount - 1) != value.length ||
            paragraph.getLineEnd(paragraph.lineCount - 1, visibleEnd = true) != value.trimEnd().length) return false
        return (0 until paragraph.lineCount).all { line ->
            !paragraph.isLineEllipsized(line) && paragraph.getLineTop(line) >= -0.5f &&
                paragraph.getLineBottom(line) <= v.height + 0.5f && paragraph.getLineLeft(line) >= -0.5f &&
                paragraph.getLineRight(line) <= v.width + 0.5f
        }
    }

    private inner class Host : AutoCloseable {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java).create()
        val frames = NativeUiTestFrames()
        val activity = controller.get()
        val nativeUi = CenteralNativeUi(activity, false)
        val epoch = FilesTabInputEpoch()
        val source = Source()
        val visible = mutableListOf<Boolean>()
        val shared = SharedFileActivity.attach(activity, null, inbox = SharedFileInbox())
        private val embedded = nativeUi.text("Original Folder sync body")
        val files = FileTransfersWorkspace(activity, nativeUi, embedded, { show, _, _, _ ->
            visible += show
            embedded.visibility = if (show) View.VISIBLE else View.GONE
        }, shared, source, epoch, null)
        val actions = mutableListOf<SharedFoldersIntent>()
        val published = SharedFoldersMutableState(SharedFoldersHostState(data))
        val bound: SharedFoldersHostBinding = object : SharedFoldersHostBinding {
            override val state = published
            override fun dispatch(intent: SharedFoldersIntent) { actions += intent }
        }
        var width = 960
        var height = 720
        var requested: FilesPane? = null
        fun start() {
            activity.setContentView(files.view)
            nativeUi.bindWindow(files.view)
            bind()
            controller.start().postCreate(null).resume().visible().topActivityResumed(true)
            val decor = activity.window.decorView
            until("Files attached to the activity window") {
                decor.isAttachedToWindow && files.view.isAttachedToWindow && files.view.rootView === decor
            }
            controller.windowFocusChanged(true)
            until("Files window gained focus") { files.view.hasWindowFocus() }
            frames.verifyDispatcher()
        }

        fun bind() {
            files.bind(FilesWorkspaceBinding(true, original.accountId, original.accountGeneration,
                requestedPane = requested, onPaneOpened = { requested = null; bind() }))
        }
        fun request(pane: FilesPane) { requested = pane; bind() }
        fun windows() = listOf(activity.window.decorView) + ShadowDialog.getShownDialogs().filter { it.isShowing }.mapNotNull { it.window?.decorView }
        fun views() = windows().asSequence().flatMap { it.tree() }.filter { it.isShown }
        fun tab(label: String) = views().filterIsInstance<NativeChip>().single { it.text.toString() == label }
        fun button(label: String) = views().filterIsInstance<NativeMaterialButtonView>().single { label in it.label.getText().lines() }
        fun text(label: String) = views().filterIsInstance<ParagraphView>().single { it.getText() == label }
        fun hasText(label: String) = views().filterIsInstance<ParagraphView>().any { label in it.getText().lines() }
        fun tick() {
            frames.advance()
            windows().forEach { decor ->
                decor.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
                decor.layout(0, 0, width, height)
            }
        }
        fun until(message: String, details: () -> String = { "" }, predicate: () -> Boolean) {
            var missing: NoSuchElementException? = null
            repeat(180) {
                tick()
                try {
                    if (predicate()) return
                } catch (notMounted: NoSuchElementException) { missing = notMounted }
            }
            throw AssertionError(listOf(message, details()).filter(String::isNotEmpty).joinToString("\n"), missing)
        }
        fun pressEnter(view: View) {
            assertTrue(view.requestFocus())
            until("keyboard focus reached control") { view.isFocused && view.hasWindowFocus() }
            for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) assertTrue(
                epoch.dispatchKey { activity.dispatchKeyEvent(KeyEvent(action, KeyEvent.KEYCODE_ENTER)) })
        }
        fun capture(window: View, name: String, stable: Boolean = true) {
            fun bitmap() = Bitmap.createBitmap(window.width, window.height, Bitmap.Config.ARGB_8888).also { window.draw(Canvas(it)) }
            if (stable) {
                var prior: IntArray? = null
                var count = 0
                until("three identical drawings for $name") {
                    val image = bitmap()
                    val pixels = IntArray(image.width * image.height)
                    try { image.getPixels(pixels, 0, image.width, 0, 0, image.width, image.height) } finally { image.recycle() }
                    count = if (prior?.contentEquals(pixels) == true) count + 1 else 1
                    prior = pixels
                    count >= 3
                }
            }
            val directory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() } ?: return
            val image = bitmap()
            try { Files.newOutputStream(Path.of(directory).resolve(name), StandardOpenOption.CREATE_NEW).use {
                assertTrue(image.compress(Bitmap.CompressFormat.PNG, 100, it))
            } } finally { image.recycle() }
        }
        override fun close() {
            files.close()
            assertEquals(0, source.visibleHosts)
            shared.finish()
            shared.destroy()
            nativeUi.close()
            controller.pause().stop().destroy()
            repeat(3) { frames.advance() }
        }
    }

    private fun withHost(fontScale: Float, run: Host.() -> Unit) {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        val touch = ShadowWindowManagerGlobal.getInTouchMode()
        val scale = RuntimeEnvironment.getApplication().resources.configuration.fontScale
        val paused = ShadowChoreographer.isPaused()
        val delay = ShadowChoreographer.getFrameDelay()
        try {
            instrumentation.setInTouchMode(false)
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            RuntimeEnvironment.setFontScale(fontScale)
            Host().use { host ->
                host.start()
                run(host)
            }
        } finally {
            RuntimeEnvironment.setFontScale(scale)
            instrumentation.setInTouchMode(touch)
            ShadowChoreographer.setPaused(paused)
            ShadowChoreographer.setFrameDelay(delay)
        }
    }

    @Test fun compactRecoveryEntryRemainsOneReadableActionBelowTabsAtBothFontScalesAndThemes() {
        for (scale in listOf(1f, 2f)) withHost(scale) {
            width = 320
            height = 480
            source.coldRecovery.value = retainedRecovery
            request(FilesPane.SendFiles)
            until("cold entry") { hasText("View recovery details") }
            val opener = button("View recovery details")
            val label = "Shared folders · New copies paused\nView recovery details"
            for (dark in listOf(false, true)) {
                nativeUi.setDark(dark)
                val theme = if (dark) "dark" else "light"
                val file = "shared-folders-cold-notice-${theme}-font-${scale.toInt()}-320x480"
                try {
                    until("compact recovery notice at $theme, $scale") {
                        val box = bounds(opener)
                        val paragraph = opener.label.currentParagraph
                        val split = label.indexOf('\n') + 1
                        val second = paragraph?.let { p -> (0 until p.lineCount).firstOrNull { p.getLineStart(it) == split } }
                        opener.isEnabled && opener.isClickable && box.width() >= 48 && box.height() >= 48 &&
                            opener.tree().mapNotNull { it.createAccessibilityNodeInfo() }.count {
                                it.className == android.widget.Button::class.java.name && it.isClickable
                            } == 1 &&
                            fullyVisible(opener) && box.contains(bounds(opener.label)) && readable(opener.label, label) &&
                            second != null && second > 0 &&
                            paragraph != null && paragraph.getLineTop(second) >= paragraph.getLineBottom(second - 1) - 0.5f &&
                            labels.all { fullyVisible(tab(it)) && bounds(tab(it)).bottom <= box.top }
                    }
                } catch (failure: AssertionError) {
                    capture(activity.window.decorView, "$file-failure.png", stable = false)
                    throw failure
                }
                assertEquals(scale, opener.resources.configuration.fontScale, 0.001f)
                assertTrue(opener.requestFocus())
                until("focused compact entry") { opener.isFocused }
                assertSame(opener, button("View recovery details"))
                assertSame(retainedRecovery, source.coldRecovery.value)
                assertTrue(actions.isEmpty())
                assertTrue(tab("Send files").isChecked)
                capture(activity.window.decorView, "$file.png")
            }
        }
    }

    @Test fun actualFilesHostPreservesTabsDefaultAndOriginalCleanupRoute() = withHost(1f) {
        until("default Folder sync") { tab("Folder sync").isChecked && visible.lastOrNull() == true }
        val originalTabs = labels.associateWith(::tab)
        assertTrue(views().filterIsInstance<NativeChip>().none { it.text == "Shared folders" })
        source.coldRecovery.value = retainedRecovery
        until("read-only entry without a live route") { hasText("View recovery details") }
        assertNull(sharedFoldersRoute(source.binding.value, null))
        assertTrue(tab("Send files").performClick())
        until("Send route has the recovery entry") {
            tab("Send files").isChecked && hasText("View recovery details") &&
                views().filterIsInstance<NativeChip>().none { it.text == "Shared folders" } && !visible.last()
        }
        assertTrue(activity.window.decorView.hasWindowFocus() && !activity.window.decorView.isInTouchMode)
        val opener = button("View recovery details")
        pressEnter(opener)
        until("read-only details opened with keyboard") { windows().size == 2 && hasText("Shared folders status") }
        val dialog = windows().last()
        for ((pane, title) in listOf(FilesPane.AppFolders to "App folders",
            FilesPane.FolderSync to "Folder sync", FilesPane.SendFiles to "Send files")) {
            request(pane)
            until("sheet survives $title") {
                requested == null && tab(title).isChecked && windows().last() === dialog && hasText("Shared folders status")
            }
            assertSame(opener, button("View recovery details"))
            assertSame(retainedRecovery, source.coldRecovery.value)
            assertNull(sharedFoldersRoute(source.binding.value, null))
            assertTrue(actions.isEmpty())
        }
        val body = listOf(introduction, "Some saved records could not be checked.", diagnosis,
            "Browsing · 1 reported issue · Cleanup is not confirmed",
            "Copy attempt · 1 reported issue · Record update is incomplete or uncertain",
            "Folder sync and Send files show their own status.", lastLine)
        for (line in body) assertTrue(line, hasText(line))
        for (line in listOf("SecurityException", "RecordOpen", "content://private/document", "Finish cleanup", "Check copy status", "Saved"))
            assertFalse(line, views().filterIsInstance<ParagraphView>().any { it.getText().contains(line, ignoreCase = false) &&
                (line != "Saved" || it.getText() == line) })
        assertFalse(visible.last())
        val close = button("Close")
        val viewport = dialog.tree().filterIsInstance<NativeVerticalViewport>().single { v -> v.tree().any { it === text(diagnosis) } }
        fun scrollToEnd(forward: Boolean) {
            val direction = if (forward) 1 else -1
            val action = if (forward) AccessibilityNodeInfo.ACTION_SCROLL_FORWARD else AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD
            var attempts = 0
            while (viewport.canScrollVertically(direction)) {
                assertTrue("scroll makes progress", attempts++ < 20)
                val before = viewport.state.value
                assertTrue(viewport.performAccessibilityAction(action, null))
                until("accessibility scroll moved") { viewport.state.value != before }
                repeat(40) { tick() }
            }
        }
        val diagnosisText = text(diagnosis)
        fun diagnosisGeometry(): String {
            val paragraph = diagnosisText.currentParagraph
            return "window=${bounds(dialog)}, viewport=${bounds(viewport)}, scroll=${viewport.state.value}, " +
                "diagnosis=${bounds(diagnosisText)}, readable=${readable(diagnosisText, diagnosis)}, " +
                "lines=${paragraph?.lineCount}, textVisible=${fullyVisible(diagnosisText)}, " +
                "close=${bounds(close)}, closeVisible=${fullyVisible(close)}, closeEnabled=${close.isEnabled}"
        }
        until("complete aggregate diagnosis visible in viewport", ::diagnosisGeometry) {
            readable(diagnosisText, diagnosis) && bounds(viewport).contains(bounds(diagnosisText)) &&
                close.isEnabled && fullyVisible(close) && bounds(dialog).contains(bounds(close))
        }
        scrollToEnd(true)
        until("last explanation visible") { fullyVisible(text(lastLine)) && bounds(viewport).contains(bounds(text(lastLine))) }
        scrollToEnd(false)
        until("explanation start") { viewport.state.value == 0 }
        capture(dialog, "shared-folders-cold-record-details-landscape.png")

        width = 360
        height = 480
        until("compact fixed footer and body viewport", {
            "${diagnosisGeometry()}, range=${viewport.state.maxValue}, forward=${viewport.canScrollVertically(1)}"
        }) {
            dialog.width == width && dialog.height == height && viewport.height > 0 && viewport.canScrollVertically(1) &&
                bounds(viewport).bottom <= bounds(close).top && fullyVisible(close)
        }
        val fixedFooter = bounds(close)
        scrollToEnd(true)
        until("last complete paragraph above fixed Close") {
            readable(text(lastLine), lastLine) && bounds(viewport).contains(bounds(text(lastLine))) && bounds(close) == fixedFooter
        }
        scrollToEnd(false)
        until("compact explanation start") { viewport.state.value == 0 && bounds(close) == fixedFooter }
        capture(dialog, "shared-folders-cold-record-details-measured-compact.png")
        assertTrue(close.performClick())
        width = 960
        height = 720
        until("recovery details completed dismissal") { windows().size == 1 }
        controller.windowFocusChanged(true)
        until("same recovery opener regained keyboard focus on Send") {
            windows().size == 1 && tab("Send files").isChecked && button("View recovery details") === opener && opener.isFocused
        }

        assertTrue(tab("Folder sync").performClick())
        until("original Folder sync route") { tab("Folder sync").isChecked && visible.last() }
        source.coldRecovery.value = SharedFoldersColdRecovery(true, emptyList())
        until("inventory entry replaced") { hasText("View recovery details") && button("View recovery details") !== opener }
        assertTrue(button("View recovery details").performClick())
        until("unknown inventory") { hasText("Some saved records could not be checked.") }
        assertFalse(hasText("Unfinished records were found."))
        assertFalse(hasText("Finish cleanup"))
        assertTrue(button("Close").performClick())
        source.coldRecovery.value = null
        until("cold entry removed") { windows().size == 1 && !hasText("View recovery details") }
        assertTrue(actions.isEmpty())
        assertEquals(originalTabs, labels.associateWith(::tab))

        request(FilesPane.SharedFolders)
        until("unavailable requested route normalizes") { requested == null && tab("Folder sync").isChecked }
        published.value = SharedFoldersHostState(data, setOf(SharedFoldersCapability.Stop))
        source.binding.value = bound
        until("only cleanup capability, no retained work") {
            views().filterIsInstance<NativeChip>().none { it.text == "Shared folders" }
        }
        published.value = published.value.copy(capabilities = SharedFoldersCapability.entries.toSet())
        until("shared route available") { views().filterIsInstance<NativeChip>().any { it.text == "Shared folders" } }
        source.coldRecovery.value = retainedRecovery
        until("recovery entry coexists with live route") { hasText("View recovery details") }
        val routedOpener = button("View recovery details")
        for (label in listOf("Shared folders", "App folders", "Folder sync", "Shared folders")) {
            pressEnter(tab(label))
            until("selected $label keeps keyboard focus") { tab(label).isChecked && tab(label).isFocused }
            assertEquals(originalTabs, labels.associateWith(::tab))
            assertSame(routedOpener, button("View recovery details"))
            val box = bounds(routedOpener)
            assertTrue(box.top >= (labels + "Shared folders").maxOf { bounds(tab(it)).bottom })
            assertTrue(box.height() >= 48 && routedOpener.isEnabled)
            assertSame(retainedRecovery, source.coldRecovery.value)
        }
        source.coldRecovery.value = null
        until("cleanup presentation") { !hasText("View recovery details") }
        published.value = published.value.copy(ui = data.copy(page = empty.copy(own = SharedFolderListing.Ready(listOf(row)))))
        source.binding.value = null
        until("withdrawal leaves original cleanup only") { tab("Shared folders").isChecked && !button("Share folder...").isEnabled }
        assertTrue(button("Stop sharing").performClick())
        assertEquals(listOf(SharedFoldersIntent.Stop(context, export)), actions)
        capture(activity.window.decorView, "shared-folders-host-original-cleanup-landscape.png")
        published.value = published.value.copy(ui = data, capabilities = emptySet())
        until("settled cleanup returns to the default") {
            views().filterIsInstance<NativeChip>().none { it.text == "Shared folders" } && tab("Folder sync").isChecked
        }
        assertEquals(originalTabs, labels.associateWith(::tab))
        assertNull(shadowOf(activity).peekNextStartedActivity())
        assertNull(shadowOf(activity).lastRequestedPermission)
    }
}
