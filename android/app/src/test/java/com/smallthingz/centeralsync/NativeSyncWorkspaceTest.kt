package com.smallthingz.centeralsync

import android.graphics.Rect
import android.os.Bundle
import android.os.SystemClock
import android.view.InputDevice
import android.view.MotionEvent
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.inputmethod.BaseInputConnection
import android.view.View
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.core.view.doOnNextLayout
import androidx.core.view.doOnPreDraw
import androidx.core.widget.doOnTextChanged
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.startup.AppInitializer
import androidx.work.WorkManager
import androidx.work.WorkManagerInitializer
import org.junit.After
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.android.controller.ActivityController
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadow.api.Shadow
import org.robolectric.shadows.ShadowDialog
import org.robolectric.shadows.ShadowViewRootImpl
import org.robolectric.util.ReflectionHelpers
import smallthingz.ui.components.NativeButtonTouchTarget
import smallthingz.ui.components.NativeChip
import smallthingz.ui.components.NativeMaterialButtonView
import java.util.concurrent.TimeUnit

internal fun tapFinger(root: View, target: View, yInTarget: Int, whileHeld: (() -> Unit)? = null) {
    val origin = IntArray(2).also(root::getLocationOnScreen)
    val position = IntArray(2).also(target::getLocationOnScreen)
    val finger = MotionEvent.PointerProperties().apply { id = 0; toolType = MotionEvent.TOOL_TYPE_FINGER }
    val point = MotionEvent.PointerCoords().apply {
        x = position[0] - origin[0] + target.width / 2f
        y = (position[1] - origin[1] + yInTarget).toFloat()
        pressure = 1f
        size = 1f
    }
    val downTime = SystemClock.uptimeMillis()
    for (action in listOf(MotionEvent.ACTION_DOWN, MotionEvent.ACTION_UP)) {
        val event = MotionEvent.obtain(downTime, SystemClock.uptimeMillis(), action, 1, arrayOf(finger),
            arrayOf(point), 0, 0, 1f, 1f, 0, 0, InputDevice.SOURCE_TOUCHSCREEN, 0)
        try {
            val handled = root.dispatchTouchEvent(event)
            // A rebind may retire the controller's stream before UP; DOWN must always be admitted.
            if (action == MotionEvent.ACTION_DOWN || whileHeld == null) assertTrue(handled)
        } finally { event.recycle() }
        // Keep the original DOWN coordinates and time when the row rebinds before UP.
        if (action == MotionEvent.ACTION_DOWN) whileHeld?.invoke()
    }
}

/** Drive the production embedded presentation and foreground owner. Only the provider's
 * observed snapshot and effects are supplied by this fixture. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w320dp-h480dp-notnight-mdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@LooperMode(LooperMode.Mode.PAUSED)
class NativeSyncWorkspaceTest : NativeSyncFrameTest() {
    private class Backend(initial: SyncForegroundSnapshot) : SyncForegroundBackend {
        var value = initial
        val actions = mutableListOf<SyncForegroundAction>()
        private var observer: (() -> Unit)? = null
        override fun observe(changed: () -> Unit): AutoCloseable {
            observer = changed
            return AutoCloseable { observer = null }
        }
        override fun snapshot() = value
        override fun hasPendingPicker() = false
        fun publish(next: SyncForegroundSnapshot) {
            value = next
            observer?.invoke()
        }
        override suspend fun execute(action: SyncForegroundAction) {
            actions += action
            if (action is SyncForegroundAction.SetEnabled) {
                value = value.copy(sets = value.sets.map {
                    if (it == action.expectedSet) it.copy(enabled = action.enabled) else it
                })
            }
        }
    }

    private lateinit var backend: Backend
    private var ownedScreen: NativeSyncScreen? = null
    private var ownedHost: ActivityController<ComponentActivity>? = null
    private val screen get() = checkNotNull(ownedScreen)
    private val host get() = checkNotNull(ownedHost)
    private val root get() = screen.view
    private val set = SyncSet("1".repeat(32), "Shared research and reference archive",
        "content://test.documents/tree/root", emptySet(), lastSyncMs = 123456789L, accountId = TEST_SYNC_ACCOUNT,
        lastConflictCount = 2, lastConflictMs = 123456789L, mode = SyncMode.ReceiveOnly)
    private val initial = SyncForegroundSnapshot(sets = listOf(set), accountId = TEST_SYNC_ACCOUNT,
        providerGeneration = "fixture-provider", sharingProjectionAvailable = true, reviewIds = emptySet())

    private fun open(
        snapshot: SyncForegroundSnapshot, font: Float, externalToolbar: Boolean = false, saved: Bundle? = null,
        accountId: String? = TEST_SYNC_ACCOUNT, generation: Long = 1, focusWindow: Boolean = true,
    ) {
        RuntimeEnvironment.setFontScale(font)
        val app = RuntimeEnvironment.getApplication()
        AppInitializer.getInstance(app).initializeComponent(WorkManagerInitializer::class.java)
        backend = Backend(snapshot)
        check(ownedHost == null && ownedScreen == null)
        ownedHost = Robolectric.buildActivity(ComponentActivity::class.java)
        host.create()
        val activity = host.get()
        val owner = ViewModelProvider(activity, object : ViewModelProvider.Factory {
            @Suppress("UNCHECKED_CAST")
            override fun <T : ViewModel> create(modelClass: Class<T>): T = SyncForegroundOwner(backend) as T
        })[SyncForegroundOwner::class.java]
        owner.embeddedPresentationAttached()
        ownedScreen = NativeSyncScreen(activity, owner, saved, embedded = true)
        if (externalToolbar) activity.setContentView(LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            addView(screen.takeToolbarActions())
            addView(root, LinearLayout.LayoutParams(-1, 0, 1f))
        }) else activity.setContentView(root)
        screen.bind(true, accountId, generation, true)
        host.start().postCreate(null).resume().visible()
        if (focusWindow) host.focusAttachedWindow()
        screen.onResume()
        await("Embedded surface did not settle") {
            root.windowToken != null && root.isLaidOut && root.hasWindowFocus() == focusWindow && !screen.refreshing
        }
    }

    @After fun close() {
        val s = ownedScreen
        val h = ownedHost
        ownedScreen = null
        ownedHost = null
        var first: Throwable? = null
        fun release(step: () -> Unit) {
            try { step() } catch (error: Throwable) {
                val primary = first
                if (primary == null) first = error else if (primary !== error) primary.addSuppressed(error)
            }
        }
        if (s != null) {
            release { s.onPause() }
            release { s.close() }
        }
        if (h != null) {
            release { h.pause() }
            release { h.stop() }
            release { h.destroy() }
            release { WorkManager.getInstance(RuntimeEnvironment.getApplication()).cancelUniqueWork("centeralsync")
                .result.get(5, TimeUnit.SECONDS) }
        }
        first?.let { throw it }
    }

    private fun show(view: View) {
        await("Target never laid out: ${view.tag}") { view.isLaidOut && view.width > 0 && view.height > 0 }
        val rect = Rect(0, 0, view.width, view.height)
        view.requestRectangleOnScreen(rect, true)
        val bounds = Rect()
        await("Target clipped: ${view.contentDescription ?: view.tag}") {
            view.getGlobalVisibleRect(bounds) && bounds.width() == view.width && bounds.height() == view.height
        }
    }

    private fun label(value: String): TextView {
        await("Missing $value") { text(root, value) != null }
        return requireNotNull(text(root, value))
    }

    private fun fullyLaidOut(view: TextView) {
        await("No text layout for ${view.text}") { view.layout != null && !view.isLayoutRequested }
        val layout = requireNotNull(view.layout)
        assertEquals(view.text.length, layout.getLineEnd(layout.lineCount - 1))
        repeat(layout.lineCount) { index ->
            assertEquals(0, layout.getEllipsisCount(index))
            assertTrue("Clipped line $index of ${view.text}", layout.getLineLeft(index) >= -.5f &&
                layout.getLineRight(index) <= layout.width + .5f)
        }
    }

    private fun target(view: NativeMaterialButtonView): NativeButtonTouchTarget {
        val target = view.parent as NativeButtonTouchTarget
        show(target)
        assertTrue(target.width >= root.context.dp(48) && target.height >= root.context.dp(48))
        return target
    }

    private fun enter() {
        for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP))
            assertTrue(host.get().dispatchKeyEvent(KeyEvent(action, KeyEvent.KEYCODE_ENTER)))
    }

    @Test @Config(sdk = [35], qualifiers = "w360dp-h640dp-port-notnight-mdpi")
    fun manageSharingSectionsRetainGroupIdentityAndRetireDemotedAction() {
        val original = RuntimeEnvironment.getQualifiers()
        val scale = RuntimeEnvironment.getApplication().resources.configuration.fontScale
        java.io.Closeable { RuntimeEnvironment.setFontScale(scale) }.use {
            java.io.Closeable { RuntimeEnvironment.setQualifiers(original) }.use {
                for ((width, font) in listOf(360 to 1.5f, 320 to 1f, 320 to 2f, 520 to 1f, 520 to 2f)) {
                    RuntimeEnvironment.setQualifiers("en-rUS-ldltr-w${width}dp-h640dp-port-notnight-mdpi")
                    java.io.Closeable { close() }.use { verifySharingCell(width, font) }
                }
            }
        }
    }

    private fun verifySharingCell(width: Int, font: Float) {
        val a = Group("0123456789abcdef".repeat(4), "Alpha", true, emptySet())
        // Keep the original 360dp/1.5x no-grant case; also exercise Revoke in the four added cells.
        val betaGrants = if (width == 360) emptySet() else setOf("sync/${set.id}/files")
        val b = Group("fedcba9876543210".repeat(4), "Beta", true, betaGrants)
        val missing = "9".repeat(64)
        val folder = set.copy(mode = SyncMode.SendOnly, groupIds = setOf(missing))
        val first = initial.copy(sets = listOf(folder), groups = listOf(b, a))
        open(first, font)
        val activityDecor = host.get().window.decorView
        await("Real Activity dimensions for $width/$font") { activityDecor.width == width && activityDecor.height == 640 }
        assertEquals(width, root.resources.configuration.screenWidthDp)
        assertEquals(font, root.resources.configuration.fontScale, 0f)
        fun openAction(description: String) {
            await("Missing configured-folder action: $description") { button(root, description) != null }
            val action = requireNotNull(button(root, description))
            show(action)
            assertTrue(action.performClick())
        }
        openAction("Details & sharing")
        openAction("Manage sharing")
        await("Manage sharing chooser did not mount") {
            ShadowDialog.getLatestDialog()?.takeIf { it.isShowing }?.window?.decorView?.let {
                it.isAttachedToWindow && text(it, "Sharing · ${folder.name}") != null
            } == true
        }
        val panel = requireNotNull(ShadowDialog.getLatestDialog())
        val decor = requireNotNull(panel.window).decorView
        // Same initial dialog-focus admission as the other native-window cases.
        host.windowFocusChanged(false)
        val windowRoot = requireNotNull(ReflectionHelpers.callInstanceMethod<Any?>(decor, "getViewRootImpl"))
        Shadow.extract<ShadowViewRootImpl>(windowRoot).callWindowFocusChanged(true)
        val surface = decor.descendants().filterIsInstance<smallthingz.ui.components.NativeFloatingPanelSurface>().single()
        await("Original sharing panel did not settle") {
            panel.isShowing && decor.hasWindowFocus() && surface.isLaidOut && !surface.isLayoutRequested &&
                surface.alpha == 1f && surface.translationX == 0f && surface.translationY == 0f && !screen.refreshing
        }

        fun section(key: String): SyncRows {
            val matches = decor.descendants().filter { it.tag == "card:$key" }.toList()
            assertEquals("Exactly one section for $key", 1, matches.size)
            assertTrue("Must be a retained row scope, not the old inset card", matches.single() is SyncRows)
            return matches.single() as SyncRows
        }
        assertEquals(width, decor.width)
        assertEquals(width, decor.resources.configuration.screenWidthDp)
        assertEquals(font, decor.resources.configuration.fontScale, 0f)
        val alpha = section(a.id)
        val beta = section(b.id)
        val absent = section("missing:$missing")
        assertTrue("Section must be directly in the dialog body", alpha.parent is SyncRows)
        val body = alpha.parent as SyncRows
        val bodyViewport = body.parent as ScrollView
        val bounded = surface.descendants().filterIsInstance<smallthingz.ui.components.NativeBoundedDialogContentLayout>().single()
        assertSame(bounded, bodyViewport.parent)
        val footerViewport = (0 until bounded.childCount).map(bounded::getChildAt)
            .filterIsInstance<ScrollView>().single { it !== bodyViewport }
        assertEquals(1, footerViewport.childCount)
        val footer = footerViewport.getChildAt(0) as SyncRows
        assertNotSame(body, footer)
        fun sections() = (0 until body.childCount).map(body::getChildAt).filterIsInstance<SyncRows>()
        assertEquals(listOf(alpha, beta, absent), sections())
        fun gaps(rows: SyncRows) {
            await("Sharing list geometry did not settle") { rows.isLaidOut && !rows.isLayoutRequested }
            var bottom = rows.paddingTop
            for (index in 0 until rows.childCount) {
                val row = rows.getChildAt(index)
                assertEquals("flat gap at $index", bottom + if (index == 0) 0 else rows.context.dp(8), row.top)
                bottom = row.bottom
            }
            assertEquals("no trailing list gap", bottom + rows.paddingBottom, rows.height)
        }
        fun placement(rows: SyncRows, action: NativeMaterialButtonView, end: Boolean = false, shortAction: Boolean = false) {
            val wrapper = action.parent as NativeButtonTouchTarget
            assertSame(rows, wrapper.parent)
            show(wrapper)
            val lo = rows.paddingLeft
            val hi = rows.width - rows.paddingRight
            val minimum = action.context.dp(action.minimumTouchTargetDp)
            assertTrue(action.width > 0 && action.width <= hi - lo)
            assertEquals(minOf(hi - lo, maxOf(minimum, action.width)), wrapper.width)
            assertTrue(wrapper.height >= minimum && action.left >= 0 && action.right <= wrapper.width)
            if (width == 520 && shortAction) assertTrue("Expected spare width outside the short action target",
                hi - lo > wrapper.width)
            val lp = wrapper.layoutParams as LinearLayout.LayoutParams
            assertEquals(android.view.ViewGroup.LayoutParams.WRAP_CONTENT, lp.width)
            assertEquals(if (end) android.view.Gravity.END else android.view.Gravity.START, lp.gravity)
            if (end != (rows.layoutDirection == View.LAYOUT_DIRECTION_RTL)) assertEquals(hi, wrapper.right)
            else assertEquals(lo, wrapper.left)
        }
        fun verifySection(s: SyncRows, id: String): TextView {
            assertSame(body, s.parent)
            assertNull("No nested settings-card background", s.background)
            val dividers = s.descendants().filterIsInstance<smallthingz.ui.components.NativeHorizontalSeparator>().toList()
            assertEquals("One real separator in group $id", 1, dividers.size)
            val divider = dividers.single()
            assertSame(divider, s.getChildAt(0))
            show(divider)
            assertTrue(divider.isShown && divider.width == s.width && divider.height == s.context.dp(1))
            assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_NO, divider.importantForAccessibility)
            assertFalse(divider.isClickable || divider.isFocusable)
            val label = requireNotNull(text(s, "Group ID: $id"))
            assertSame(s, label.parent)
            show(label)
            assertEquals(body.width - body.paddingLeft - body.paddingRight, s.width)
            assertEquals(s.width - s.paddingLeft - s.paddingRight, label.width)
            assertTrue(label.isTextSelectable)
            fullyLaidOut(label)
            val layout = requireNotNull(label.layout)
            if (width <= 360 || font == 2f) assertTrue("Exercise a wrapped, not abbreviated, group ID", layout.lineCount > 1)
            assertTrue("Last line must fit inside the revealed label",
                layout.getLineBottom(layout.lineCount - 1) <= label.height - label.compoundPaddingTop - label.compoundPaddingBottom)
            return label
        }
        val alphaId = verifySection(alpha, a.id)
        val betaId = verifySection(beta, b.id)
        verifySection(absent, missing)
        assertNotNull(text(absent, "Required group unavailable"))
        assertFalse(absent.descendants().any { it is NativeMaterialButtonView })
        val share = "Share folder…"
        val retired = requireNotNull(button(alpha, share))
        val surviving = requireNotNull(button(beta, share))
        assertNotSame(retired, surviving)
        gaps(body)
        for (s in sections()) gaps(s)
        placement(body, requireNotNull(button(body, "Refresh sharing")), shortAction = true)
        placement(alpha, retired)
        placement(beta, surviving)
        val stop = button(beta, "Stop sharing…")
        if (betaGrants.isEmpty()) assertNull(stop) else placement(beta, requireNotNull(stop))
        // Locate Done from the dialog's footer slot, never infer its expected container from Done.
        val done = requireNotNull(button(footer, "Done"))
        assertSame(done, button(decor, "Done"))
        assertEquals(footerViewport.paddingLeft, footer.left)
        assertEquals(footerViewport.width - footerViewport.paddingRight, footer.right)
        placement(footer, done, end = true, shortAction = true)
        val baseline = backend.actions.toList()
        assertFalse(baseline.any { it is SyncForegroundAction.ReviewGroupSharing || it is SyncForegroundAction.ApplySharing })

        // Change both the displayed folder value and the sort order; neither button is positional.
        val revised = folder.copy(name = "Rebound archive")
        val renamed = a.copy(name = "Zulu")
        val next = first.copy(sets = listOf(revised), groups = listOf(renamed, b))
        backend.publish(next)
        await("Reordered sections did not bind to this same dialog") {
            text(decor, "Sharing · ${revised.name}") != null && text(alpha, renamed.name) != null &&
                sections() == listOf(beta, alpha, absent) && !screen.refreshing
        }
        assertSame(panel, ShadowDialog.getLatestDialog())
        assertSame(alphaId, text(alpha, "Group ID: ${a.id}"))
        assertSame(betaId, text(beta, "Group ID: ${b.id}"))
        assertSame(retired, button(alpha, share))
        assertSame(surviving, button(beta, share))
        assertSame(stop, button(beta, "Stop sharing…"))
        gaps(body)
        gaps(beta)
        if (stop != null) placement(beta, stop)

        backend.publish(next.copy(groups = listOf(renamed.copy(canShareNewSpace = false), b)))
        await("Demotion did not retire the original group action") {
            text(alpha, "Only a current group administrator can change sharing.") != null &&
                !retired.isAttachedToWindow && !screen.refreshing
        }
        assertFalse(alpha.descendants().any { it is NativeMaterialButtonView })
        assertFalse("Old peer must refuse activation", retired.performClick())
        assertTrue(panel.isShowing)
        assertEquals(baseline, backend.actions)
        assertSame(surviving, button(beta, share))
        show(surviving)
        assertTrue(surviving.hasWindowFocus() && surviving.performClick())
        val expected = baseline + SyncForegroundAction.ReviewGroupSharing(revised, b.id, false)
        await("Expected only the current group's review request, followed by chooser dismissal") {
            backend.actions == expected && !screen.refreshing && !panel.isShowing
        }
        assertEquals(expected, backend.actions)
    }

    private fun openExpandedRemove(displayed: SyncSet): NativeMaterialButtonView {
        open(initial.copy(sets = listOf(displayed)), 1f)
        click(root, "Details & sharing")
        await("Expanded Remove did not appear") { button(root, "Remove from this device") != null }
        return requireNotNull(button(root, "Remove from this device")).also {
            target(it)
            awaitRemoveBinding(it, displayed)
        }
    }

    private fun awaitRemoveBinding(remove: NativeMaterialButtonView, displayed: SyncSet) {
        await("The displayed Remove configuration did not bind: $displayed") {
            screen.snapshot.sets == listOf(displayed) && !screen.refreshing &&
                text(root, displayed.name) != null &&
                text(root, if (displayed.enabled) "Automatic sync enabled" else "Paused on this device") != null &&
                button(root, "Sync mode: ${displayed.mode.label}") != null &&
                button(root, "Hide details & sharing") != null
        }
        val viewport = generateSequence(remove.parent) { it.parent }.filterIsInstance<SyncScroll>().first()
        awaitWorkspaceDraw(viewport)
        assertSame("Remove must retain its real native button", remove, button(root, "Remove from this device"))
        assertTrue(remove.isAttachedToWindow && remove.isEnabled && remove.hasWindowFocus())
    }

    private fun removeBounds(remove: NativeMaterialButtonView) = Rect().also {
        assertTrue(remove.getGlobalVisibleRect(it))
        assertEquals(remove.width, it.width())
        assertEquals(remove.height, it.height())
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w900dp-h1600dp-notnight-mdpi")
    fun removeGestureIsCancelledWhenDisplayedConfigurationChanges() {
        var displayed = set.copy(name = "Archive")
        val remove = openExpandedRemove(displayed)
        val actionsBefore = backend.actions.toList()
        val changes = listOf<Pair<String, (SyncSet) -> SyncSet>>(
            "pause" to { it.copy(enabled = false) },
            "resume" to { it.copy(enabled = true) },
            "name" to { it.copy(name = "Renamed archive") },
            "groups" to { it.copy(groupIds = setOf("a".repeat(32))) },
            "mode" to { it.copy(mode = SyncMode.SendReceive) },
            "initialization pending" to { it.copy(resourceCreationPending = true) },
            "initialization completed" to { it.copy(resourceCreationPending = false) },
        )
        for ((change, update) in changes) {
            val next = update(displayed)
            assertNotEquals(displayed, next)
            assertEquals(displayed.id, next.id)
            assertEquals(displayed.accountId, next.accountId)
            assertEquals(displayed.treeUri, next.treeUri)
            assertTrue(remove.isEnabled)
            val bounds = removeBounds(remove)
            tapFinger(root, remove, remove.height / 2) {
                backend.publish(initial.copy(sets = listOf(next)))
                awaitRemoveBinding(remove, next)
                assertEquals("$change must not make UP miss the retained button", bounds, removeBounds(remove))
                assertEquals("DOWN/rebind must not remove a folder", actionsBefore, backend.actions)
            }
            awaitRemoveBinding(remove, next)
            assertEquals("A held Remove must be cancelled after $change", actionsBefore, backend.actions)
            displayed = next
        }
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w900dp-h1600dp-notnight-mdpi")
    fun removeGestureSurvivesReportingProgress() {
        val original = set.copy(name = "Archive")
        val remove = openExpandedRemove(original)
        val expected = backend.actions.toMutableList()
        val synced = original.copy(lastSyncMs = original.lastSyncMs + TimeUnit.DAYS.toMillis(1))
        val conflicted = synced.copy(lastConflictCount = synced.lastConflictCount + 1)
        val reported = conflicted.copy(lastConflictMs = conflicted.lastConflictMs + TimeUnit.DAYS.toMillis(1))
        for (displayed in listOf(synced, conflicted, reported)) {
            assertTrue(remove.requestFocusFromTouch())
            assertTrue(remove.hasFocus())
            val bounds = removeBounds(remove)
            tapFinger(root, remove, remove.height / 2) {
                assertTrue("DOWN must retain Remove focus", remove.hasFocus())
                backend.publish(initial.copy(sets = listOf(displayed)))
                awaitRemoveBinding(remove, displayed)
                assertEquals("Reporting must not move the held target", bounds, removeBounds(remove))
                assertTrue("Reporting must retain Remove focus", remove.hasFocus())
                assertEquals(expected, backend.actions)
            }
            expected += SyncForegroundAction.Remove(displayed)
            await("Reporting-only rebind lost the held Remove activation") {
                backend.actions == expected && !screen.refreshing
            }
            awaitRemoveBinding(remove, displayed)
            assertTrue("The completed reporting gesture must retain focus", remove.hasFocus())
            assertEquals(expected, backend.actions)
        }
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w900dp-h1600dp-notnight-mdpi")
    fun reboundRemoveSupportsCurrentPointerKeyboardAndAccessibility() {
        var displayed = set.copy(name = "Archive")
        val remove = openExpandedRemove(displayed)
        val expected = backend.actions.toMutableList()
        val activations = listOf<Pair<String, () -> Unit>>(
            "pointer" to { tapFinger(root, remove, remove.height / 2) },
            "keyboard" to { assertTrue(remove.requestFocusFromTouch()); enter() },
            "accessibility" to {
                assertTrue(remove.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
            },
        )
        for ((index, activation) in activations.withIndex()) {
            val (kind, activate) = activation
            val next = displayed.copy(name = "Archive revision ${index + 1}", enabled = !displayed.enabled)
            val bounds = removeBounds(remove)
            assertTrue(remove.isEnabled)
            tapFinger(root, remove, remove.height / 2) {
                backend.publish(initial.copy(sets = listOf(next)))
                awaitRemoveBinding(remove, next)
                assertEquals("Rebinding must keep the held pointer over Remove", bounds, removeBounds(remove))
            }
            awaitRemoveBinding(remove, next)
            assertEquals("The cancelled gesture must not reach the backend", expected, backend.actions)

            // Refresh the callback again: every input path must submit the actual displayed row,
            // including reporting fields, rather than either the old row or the revision token.
            displayed = next.copy(lastSyncMs = next.lastSyncMs + 1, lastConflictCount = next.lastConflictCount + 1,
                lastConflictMs = next.lastConflictMs + 1)
            backend.publish(initial.copy(sets = listOf(displayed)))
            awaitRemoveBinding(remove, displayed)
            activate()
            expected += SyncForegroundAction.Remove(displayed)
            await("Fresh $kind Remove did not submit the latest displayed row exactly once") {
                backend.actions == expected && !screen.refreshing
            }
            awaitRemoveBinding(remove, displayed)
            assertEquals(expected, backend.actions)
        }
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w900dp-h1600dp-notnight-mdpi")
    fun unkeyedTaggedActionRetainsItsHeldGesture() {
        val archive = set.copy(name = "Archive")
        val other = set.copy(id = "2".repeat(32), name = "Other archive",
            treeUri = "content://test.documents/tree/other")
        val known = initial.copy(sets = listOf(archive, other), reviewIds = setOf(archive.id))
        open(known.copy(reviewIds = null), 1f)
        assertNull(root.findViewWithTag<View>("review-toggle"))
        // Add the tagged action to an already attached screen so its first attachment
        // observes the caller's tag, before any later action rebind can replace its owner.
        backend.publish(known)
        await("The tagged review action did not appear") {
            button(root, "Show folders needing review") != null
        }
        val review = requireNotNull(button(root, "Show folders needing review"))
        target(review)
        val viewport = generateSequence(label(archive.name).parent) { it.parent }.filterIsInstance<SyncScroll>().first()
        awaitWorkspaceDraw(viewport)
        assertSame(review, root.findViewWithTag<View>("review-toggle"))
        assertEquals("review-toggle", review.tag)
        val bounds = removeBounds(review)
        val actionsBefore = backend.actions.toList()
        val renamed = other.copy(name = "Updated other archive")
        val updated = known.copy(sets = listOf(archive, renamed))
        tapFinger(root, review, review.height / 2) {
            backend.publish(updated)
            await("The tagged review action did not rebind while held") {
                screen.snapshot.sets == updated.sets && text(root, renamed.name) != null && !screen.refreshing
            }
            awaitWorkspaceDraw(viewport)
            assertSame(review, button(root, "Show folders needing review"))
            assertSame(review, root.findViewWithTag<View>("review-toggle"))
            assertEquals("review-toggle", review.tag)
            assertTrue(review.isEnabled && review.hasWindowFocus())
            assertEquals("Rebinding must not move the held review action", bounds, removeBounds(review))
            assertFalse(screen.reviewOnly)
            assertEquals(actionsBefore, backend.actions)
        }
        await("The unkeyed tagged action lost its held activation") {
            screen.reviewOnly && button(root, "Show all folders") === review && text(root, renamed.name) == null
        }
        awaitWorkspaceDraw(viewport)
        assertNotNull(text(root, archive.name))
        assertSame(review, root.findViewWithTag<View>("review-toggle"))
        assertEquals("review-toggle", review.tag)
        assertEquals(actionsBefore, backend.actions)
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-notnight-mdpi")
    fun visibleDisabledHostKeepsAddDraftAndReenablePreservesNewerCancelFocus() {
        val supplied = initial.copy(sets = emptyList())
        open(supplied, 1f)
        val activity = host.get()
        click(root, "Add folder")
        await("Add dialog did not open") {
            org.robolectric.shadows.ShadowDialog.getLatestDialog()?.isShowing == true
        }
        val panel = requireNotNull(org.robolectric.shadows.ShadowDialog.getLatestDialog())
        val decor = requireNotNull(panel.window).decorView
        await("Add dialog did not attach") {
            decor.isAttachedToWindow && decor.windowToken != null && decor.parent != null
        }
        // One initial window-focus admission, matching the existing native-dialog fixture.
        // Neither this window nor any control is refocused after the host is reenabled.
        host.windowFocusChanged(false)
        val viewRoot = requireNotNull(org.robolectric.util.ReflectionHelpers
            .callInstanceMethod<Any?>(decor, "getViewRootImpl"))
        org.robolectric.shadow.api.Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(viewRoot)
            .callWindowFocusChanged(true)
        val name = decor.descendants().filterIsInstance<android.widget.EditText>().single()
        val choose = requireNotNull(button(decor, "Choose folder"))
        val cancel = requireNotNull(button(decor, "Cancel"))
        val surface = decor.descendants()
            .filterIsInstance<smallthingz.ui.components.NativeFloatingPanelSurface>().single()
        fun visible(view: View): Boolean {
            val rect = Rect()
            return view.isShown && view.width > 0 && view.height > 0 &&
                view.getGlobalVisibleRect(rect) && rect.width() == view.width && rect.height() == view.height
        }
        fun settle(message: String) {
            var stableFrames = 0
            val frame = object : Runnable {
                override fun run() {
                    val settled = !screen.refreshing && decor.hasWindowFocus() &&
                        !decor.isLayoutRequested && !name.isLayoutRequested && !choose.isLayoutRequested &&
                        surface.alpha == 1f && surface.translationX == 0f && surface.translationY == 0f &&
                        visible(name) && visible(choose) && visible(cancel)
                    stableFrames = if (settled) stableFrames + 1 else 0
                    if (stableFrames < 2) decor.postOnAnimation(this)
                }
            }
            decor.postOnAnimation(frame)
            try { await(message) { stableFrames >= 2 } }
            finally { decor.removeCallbacks(frame) }
        }
        fun assertRetainedForm() {
            assertSame(activity, host.get())
            assertTrue(root.isShown && panel.isShowing && decor.isShown)
            assertSame(panel, org.robolectric.shadows.ShadowDialog.getLatestDialog())
            assertSame(name, decor.descendants().filterIsInstance<android.widget.EditText>().single())
            for ((label, original) in listOf("Choose folder" to choose, "Cancel" to cancel)) {
                assertSame(original, decor.descendants().filterIsInstance<NativeMaterialButtonView>()
                    .single { it.contentDescription == label })
            }
            assertEquals(1L, screen.generation)
            assertEquals(supplied.accountId, screen.snapshot.accountId)
            assertEquals(supplied.providerGeneration, screen.snapshot.providerGeneration)
            assertEquals(SyncDialogRoute.Add(TEST_SYNC_ACCOUNT), screen.draft.route)
            assertFalse(screen.pickerPending)
            assertFalse(screen.pickerInFlight)
            assertFalse(screen.foreground.preparingFolderSelection)
            assertNull(screen.foreground.pickerLaunchRequest)
            assertEquals(supplied, backend.value)
            assertTrue("Only the existing fake owner's refresh may run",
                backend.actions.all { it == SyncForegroundAction.RefreshAndSync })
        }
        fun editText(value: String): Boolean = name.performAccessibilityAction(
            android.view.accessibility.AccessibilityNodeInfo.ACTION_SET_TEXT,
            android.os.Bundle().apply {
                putCharSequence(android.view.accessibility.AccessibilityNodeInfo
                    .ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, value)
            })

        settle("Initial Add form did not reach visible, focused-window geometry")
        assertRetainedForm()
        assertTrue(screen.hostEnabled && name.isEnabled && choose.isEnabled && cancel.isEnabled)
        // Initial focus is fixture admission, not a claim about physical touch or IME delivery.
        assertTrue(name.requestFocusFromTouch())
        await("Initial Name focus was not admitted") { decor.findFocus() === name && name.hasFocus() }
        val draft = "R28 visible host draft"
        assertTrue("Enabled Name must accept the public text action", editText(draft))
        settle("Initial public Name edit did not settle")
        assertEquals(draft, name.text.toString())
        assertEquals(draft, screen.draft.name)
        assertSame(name, decor.findFocus())

        screen.bind(true, TEST_SYNC_ACCOUNT, 1, false)
        settle("Visible disabled host did not retain its naturally laid-out form")
        assertRetainedForm()
        assertFalse(screen.hostEnabled)
        assertFalse("Visible host disable must disable the same Name editor", name.isEnabled)
        assertFalse("Visible host disable must disable the same Choose action", choose.isEnabled)
        assertTrue("Cancel remains usable while the host disables editing", cancel.isEnabled)
        assertFalse("Disabled Name must reject the same public text action", editText("must not replace draft"))
        settle("Disabled editing attempt did not settle")
        assertEquals(draft, name.text.toString())
        assertEquals(draft, screen.draft.name)

        assertTrue("A newer public keyboard-focus choice must be accepted by Cancel",
            cancel.performAccessibilityAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_FOCUS, null))
        await("Cancel did not become the actual dialog focus owner") {
            decor.hasWindowFocus() && decor.findFocus() === cancel && cancel.hasFocus() && !name.hasFocus()
        }
        val displacedFocus = mutableListOf<View?>()
        val focusObserver = android.view.ViewTreeObserver.OnGlobalFocusChangeListener { _, next ->
            if (next !== cancel) displacedFocus += next
        }
        val observer = decor.viewTreeObserver
        observer.addOnGlobalFocusChangeListener(focusObserver)
        try {
            screen.bind(true, TEST_SYNC_ACCOUNT, 1, true)
            settle("Reenabled host did not settle with the same visible form")
            assertRetainedForm()
            assertTrue(screen.hostEnabled && name.isEnabled && choose.isEnabled)
            assertEquals(draft, name.text.toString())
            assertEquals(draft, screen.draft.name)
            assertTrue("Reenabling must not displace newer Cancel focus: $displacedFocus", displacedFocus.isEmpty())
            assertSame(cancel, decor.findFocus())
            assertTrue(cancel.hasFocus())
            assertFalse(name.hasFocus())
        } finally {
            if (observer.isAlive) observer.removeOnGlobalFocusChangeListener(focusObserver)
        }
        assertTrue(cancel.performClick())
        await("Public Cancel did not close the retained Add form") { !panel.isShowing && screen.draft.route == null }
        assertFalse(screen.pickerPending)
        assertFalse(screen.pickerInFlight)
        assertEquals(supplied, backend.value)
        assertTrue(backend.actions.all { it == SyncForegroundAction.RefreshAndSync })
    }


    @Test @Config(sdk = [28, 35], qualifiers = "w640dp-h360dp-land-notnight-mdpi")
    fun longModeDraftNameRemainsReadableAtLargeText() {
        val folder = set.copy(name = "W".repeat(240))
        val saved = android.os.Bundle().apply {
            putString("route", "mode")
            putString("id", folder.id)
            putString("account", folder.accountId)
            putString("original", folder.mode.wireName)
            putString("mode", folder.mode.wireName)
        }
        open(initial.copy(sets = listOf(folder)), 2f, saved = saved)
        await("Restored mode draft did not open") {
            org.robolectric.shadows.ShadowDialog.getLatestDialog()?.isShowing == true
        }
        val panel = requireNotNull(org.robolectric.shadows.ShadowDialog.getLatestDialog())
        val decor = requireNotNull(panel.window).decorView
        val title = requireNotNull(text(decor, "Sync mode for ${folder.name}"))
        show(title)
        assertEquals(1, title.lineCount)
        assertTrue(requireNotNull(title.layout).getEllipsisCount(0) > 0)

        val name = requireNotNull(text(decor, "Folder: ${folder.name}"))
        fullyLaidOut(name)
        assertTrue(name.isTextSelectable)
        val viewport = generateSequence(name.parent) { it.parent }
            .filterIsInstance<android.widget.ScrollView>().first()
        val layout = requireNotNull(name.layout)
        val lastLine = Rect(0, layout.getLineTop(layout.lineCount - 1), name.width,
            layout.getLineBottom(layout.lineCount - 1))
        name.requestRectangleOnScreen(lastLine, true)
        await("The full folder name's final line must be reachable") {
            val position = IntArray(2).also(name::getLocationOnScreen)
            val visible = Rect()
            viewport.scrollY > 0 && viewport.getGlobalVisibleRect(visible) &&
                position[1] + lastLine.top >= visible.top &&
                position[1] + lastLine.bottom <= visible.bottom
        }
        show(requireNotNull(button(decor, "Cancel")))
        show(requireNotNull(button(decor, "Save mode")))
        assertEquals(folder.mode, screen.draft.selectedMode)
    }

    @Test fun buttonsExpose48DpBoundsAndAcceptAFingerTapAt44Dp() {
        open(initial, 1f)
        val detail = requireNotNull(button(root, "Details & sharing"))
        val refresh = requireNotNull(button(root, "Refresh and sync"))
        val minimum = root.context.dp(48)
        for (action in listOf(detail, refresh)) {
            show(action)
            val hit = Rect().also(action::getHitRect)
            val node = requireNotNull(action.createAccessibilityNodeInfo())
            val accessible = Rect().also(node::getBoundsInScreen)
            assertTrue("Button hit bounds $hit", hit.width() >= minimum && hit.height() >= minimum)
            assertTrue("Accessible button bounds $accessible", accessible.width() >= minimum && accessible.height() >= minimum)
        }

        val previous = backend.actions.count { it == SyncForegroundAction.RefreshAndSync }
        tapFinger(root, refresh, root.context.dp(44))
        await("Finger tap did not refresh once") {
            backend.actions.count { it == SyncForegroundAction.RefreshAndSync } == previous + 1
        }
    }

    @Test fun scrollRestoreSurvivesSaveBeforeVisibleLayoutAndAppliesOnce() {
        val offset = 320
        val saved = android.os.Bundle().apply { putInt("scroll", offset) }
        open(initial.copy(accountId = null, sets = emptyList()), 1f, saved = saved)
        screen.bind(false, TEST_SYNC_ACCOUNT, 1, true)
        backend.publish(initial.copy(sets = List(8) { set.copy(id = it.toString().padStart(32, '0')) }))
        await("Folder data did not arrive while hidden") { screen.snapshot.sets.size == 8 }
        assertEquals(offset, screen.save().getInt("scroll"))

        screen.bind(true, TEST_SYNC_ACCOUNT, 1, true)
        val card = requireNotNull(root.findViewWithTag<View>("card:attached:$TEST_SYNC_ACCOUNT:${"0".repeat(32)}"))
        val viewport = generateSequence(card.parent) { it.parent }.filterIsInstance<SyncScroll>().first()
        assertEquals(offset, screen.save().getInt("scroll"))
        await("Populated viewport did not restore the offset") { viewport.scrollY == offset }

        viewport.scrollTo(0, offset / 2)
        var laidOut = false
        viewport.doOnNextLayout { laidOut = true }
        viewport.requestLayout()
        await("Viewport did not lay out a second time") { laidOut }
        assertEquals(offset / 2, viewport.scrollY)
        assertEquals(offset / 2, screen.save().getInt("scroll"))
    }

    private fun folderListSnapshot(prefix: String) = initial.copy(reviewIds = null, sets = List(8) { index ->
        set.copy(id = index.toString().padStart(32, '0'), name = "$prefix folder $index",
            treeUri = "content://test.documents/tree/folder$index")
    })

    private fun workspaceViewport(firstName: String): SyncScroll {
        val first = label(firstName)
        val viewport = generateSequence(first.parent) { it.parent }.filterIsInstance<SyncScroll>().first()
        await("The workspace must have a measured, overflowing folder list") {
            root.hasWindowFocus() && first.isLaidOut && !first.isLayoutRequested &&
                viewport.height > 0 && !viewport.isLayoutRequested &&
                viewport.getChildAt(0).height - viewport.height > 320
        }
        return viewport
    }

    private fun awaitWorkspaceDraw(viewport: SyncScroll) {
        var drew = false
        viewport.doOnPreDraw { drew = true }
        viewport.requestLayout()
        viewport.invalidate()
        await("The bound folder list must reach pre-draw") { drew }
    }

    @Test @Config(sdk = [28, 35])
    fun newerWorkspaceAccessibilityScrollSurvivesMatchingSnapshotAfterRecreation() =
        checkWorkspaceScrollAfterMatchingSnapshot(revealMiddle = false)

    @Test @Config(sdk = [28, 35])
    fun newerWorkspaceChildAccessibilityRevealSurvivesMatchingSnapshotAfterRecreation() =
        checkWorkspaceScrollAfterMatchingSnapshot(revealMiddle = true)

    private fun checkWorkspaceScrollAfterMatchingSnapshot(revealMiddle: Boolean) {
        val folders = folderListSnapshot("Local")
        val middle = folders.sets.size / 2
        // Legacy attached folders show the same confirmation rows before and after discovery.
        // Keep geometry above the reveal target stable so a moving title cannot mimic lost scroll.
        val known = if (revealMiddle) folders.copy(sets = folders.sets.mapIndexed { index, folder ->
            if (index < middle) folder.copy(accountId = null) else folder
        }) else folders
        val firstName = known.sets.first().name
        open(known, 1f)
        val original = host.get()
        assertEquals(0, workspaceViewport(firstName).scrollY)
        val saved = screen.save()
        assertEquals(0, saved.getInt("scroll", -1))
        close()

        open(known.copy(accountId = null, providerGeneration = null, sharingProjectionAvailable = false),
            1f, saved = saved)
        assertNotSame(original, host.get())
        val viewport = workspaceViewport(firstName)
        val first = label(firstName)
        val observedFolder = known.sets[if (revealMiddle) middle else 0]
        val card = requireNotNull(root.findViewWithTag<View>("card:attached:$TEST_SYNC_ACCOUNT:${observedFolder.id}"))
        assertTrue(screen.changing)
        assertNotNull(button(card, "Settings and details"))
        assertEquals(0, viewport.scrollY)
        assertTrue(first.getGlobalVisibleRect(Rect()))
        val target = if (revealMiddle) label(observedFolder.name) else null
        fun fullyVisible(view: View): Boolean {
            val visible = Rect()
            return view.getGlobalVisibleRect(visible) && visible.width() == view.width && visible.height() == view.height
        }
        if (target != null) {
            assertTrue(target.isLaidOut && target.width > 0 && target.height > 0)
            assertFalse("The middle title must start offscreen", target.getGlobalVisibleRect(Rect()))
            assertTrue("The middle title must accept the public child reveal action",
                target.performAccessibilityAction(android.R.id.accessibilityActionShowOnScreen, null))
        } else {
            assertTrue("The unresolved list must accept accessibility paging",
                viewport.performAccessibilityAction(AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, null))
        }
        var previousY = 0
        var stable = 0
        await("The accepted navigation must settle with the first folder title above the viewport") {
            val y = viewport.scrollY
            val arrived = y > 0 && !first.getGlobalVisibleRect(Rect()) && (target == null || fullyVisible(target))
            stable = if (arrived && previousY == y) stable + 1 else 0
            previousY = y
            stable >= 4
        }
        val userY = viewport.scrollY
        if (target != null) assertTrue("Showing the middle title must leave room below", viewport.canScrollVertically(1))

        backend.publish(known)
        await("The same folder card must rebind to its matching workspace") {
            screen.controlsReady && button(card, "Details & sharing") != null
        }
        awaitWorkspaceDraw(viewport)
        assertSame(first, label(firstName))
        assertEquals("The saved top must yield to the user's newer page", userY, viewport.scrollY)
        assertFalse("The first folder title must remain above the viewport", first.getGlobalVisibleRect(Rect()))
        if (target != null) {
            assertSame(target, text(card, observedFolder.name))
            assertTrue("The revealed middle folder title must remain fully visible", fullyVisible(target))
        }
        assertEquals(userY, screen.save().getInt("scroll", -1))
    }

    @Test @Config(sdk = [28, 35])
    fun restoredWorkspaceScrollIsDiscardedForDifferentGeneration() {
        val originalList = folderListSnapshot("Original")
        open(originalList, 1f, generation = 1L)
        val original = host.get()
        val oldViewport = workspaceViewport(originalList.sets.first().name)
        oldViewport.scrollTo(0, 320)
        assertEquals(320, oldViewport.scrollY)
        val saved = screen.save()
        assertEquals(320, saved.getInt("scroll", -1))
        assertEquals(1L, requireNotNull(saved.getBundle("workspace")).getLong("generation"))
        close()

        val replacementList = folderListSnapshot("Replacement")
        open(replacementList, 1f, saved = saved, generation = 2L)
        assertNotSame(original, host.get())
        assertEquals(2L, screen.generation)
        assertTrue(screen.controlsReady)
        val firstName = replacementList.sets.first().name
        val viewport = workspaceViewport(firstName)
        // open() may already have completed the replacement layout. Observe automatic window
        // frames without requiring another traversal or changing the viewport's position.
        val decor = host.get().window.decorView
        var settledFrames = 0
        val witness = object : Runnable {
            override fun run() {
                val settled = decor.hasWindowFocus() && viewport.isLaidOut &&
                    !decor.isLayoutRequested && !viewport.isLayoutRequested
                settledFrames = if (settled) settledFrames + 1 else 0
                if (settledFrames < 4) decor.postOnAnimation(this)
            }
        }
        decor.postOnAnimation(witness)
        try {
            await("The new workspace generation must settle across window frames") { settledFrames == 4 }
        } finally {
            decor.removeCallbacks(witness)
        }
        assertEquals("A different workspace generation must open at the top", 0, viewport.scrollY)
        assertTrue("The first replacement folder title must be visible", label(firstName).getGlobalVisibleRect(Rect()))
        assertEquals(0, screen.save().getInt("scroll", -1))
    }

    @Test @Config(sdk = [28, 35])
    fun unresolvedLocalFolderRevealSurvivesSecondSaveAndMatchingDiscovery() {
        val folders = folderListSnapshot("Local")
        val middle = folders.sets.size / 2
        // Keep title geometry stable when the matching identity arrives.
        val known = folders.copy(sets = folders.sets.mapIndexed { index, folder ->
            if (index < middle) folder.copy(accountId = null) else folder
        })
        val local = known.copy(accountId = null, providerGeneration = null, sharingProjectionAvailable = false)
        val firstName = local.sets.first().name
        val middleName = local.sets[middle].name
        fun fullyVisible(title: View): Boolean {
            val rect = Rect()
            return title.height > 0 && title.getGlobalVisibleRect(rect) &&
                rect.width() == title.width && rect.height() == title.height
        }

        open(local, 1f)
        val original = host.get()
        val viewport = workspaceViewport(firstName)
        val title = label(middleName)
        assertTrue(screen.changing)
        assertEquals(0, viewport.scrollY)
        assertFalse(title.getGlobalVisibleRect(Rect()))
        assertTrue(title.performAccessibilityAction(android.R.id.accessibilityActionShowOnScreen, null))
        var previousY = 0
        var stable = 0
        await("The accepted reveal must settle on the middle folder") {
            val y = viewport.scrollY
            stable = if (y > 0 && previousY == y && fullyVisible(title)) stable + 1 else 0
            previousY = y
            stable >= 4
        }
        val readingY = viewport.scrollY
        assertTrue(viewport.canScrollVertically(1))
        val saved = screen.save()
        assertEquals(readingY, saved.getInt("scroll", -1))
        close()

        open(local.copy(sets = emptyList()), 1f, saved = saved)
        val replacement = host.get()
        assertNotSame(original, replacement)
        val placeholder = label("Choose what stays together")
        val short = generateSequence(placeholder.parent) { it.parent }.filterIsInstance<SyncScroll>().first()
        await("The empty local workspace must be laid out before the second save") {
            screen.changing && fullyVisible(placeholder) && !short.isLayoutRequested &&
                short.getChildAt(0).isLaidOut && !short.getChildAt(0).isLayoutRequested
        }
        assertEquals(0, short.scrollY)
        assertTrue("The placeholder cannot represent the reading position",
            short.getChildAt(0).height + short.paddingTop + short.paddingBottom - short.height < readingY)
        val resaved = screen.save()
        assertEquals("Saving the placeholder must retain the reading position", readingY, resaved.getInt("scroll", -1))
        close()

        open(local, 1f, saved = resaved)
        assertNotSame(replacement, host.get())
        val restored = workspaceViewport(firstName)
        val restoredTitle = label(middleName)
        assertTrue(screen.changing)
        assertTrue("The unresolved list can represent the saved position",
            restored.getChildAt(0).height - restored.height >= readingY)
        assertEquals("Returning local folders must restore the offset before discovery", readingY, restored.scrollY)
        assertTrue("The middle folder must be readable before discovery", fullyVisible(restoredTitle))

        backend.publish(known)
        val card = requireNotNull(root.findViewWithTag<View>("card:attached:$TEST_SYNC_ACCOUNT:${known.sets[middle].id}"))
        await("The local card must rebind with the matching account and provider") {
            screen.controlsReady && screen.snapshot.providerGeneration == known.providerGeneration &&
                button(card, "Details & sharing") != null
        }
        awaitWorkspaceDraw(restored)
        assertEquals("Discovery must preserve the restored reading position", readingY, restored.scrollY)
        assertSame(restoredTitle, text(card, middleName))
        assertTrue("The same middle folder must remain readable after discovery", fullyVisible(restoredTitle))
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w640dp-h240dp-land-notnight-mdpi")
    fun openAddDraftRestoresBodyScrollAfterSharingGroupsArrive() = addDraftBodyRestore(readyEmpty = false)

    @Test @Config(sdk = [28, 35], qualifiers = "w640dp-h240dp-land-notnight-mdpi")
    fun openAddDraftConsumesBodyScrollWhenSharingGroupsAreReadyAndEmpty() = addDraftBodyRestore(readyEmpty = true)

    private fun addDraftBodyRestore(readyEmpty: Boolean) {
        val populated = initial.copy(sets = emptyList(), groups = List(20) { index ->
            Group("group-$index", "Sharing group $index", canShareNewSpace = true)
        })
        val lastGroupId = "Group ID: ${populated.groups.last().id}"
        val editedMode = SyncMode.SendOnly
        fun addDecor(): View {
            await("The Add dialog did not attach") {
                ShadowDialog.getLatestDialog()?.takeIf { it.isShowing }?.window?.decorView?.let {
                    it.isAttachedToWindow && text(it, "New sync space") != null
                } == true
            }
            val dialog = requireNotNull(ShadowDialog.getLatestDialog())
            val decor = requireNotNull(dialog.window).decorView
            val surface = decor.descendants().filterIsInstance<smallthingz.ui.components.NativeFloatingPanelSurface>().single()
            val bounds = Rect()
            await("The Add dialog entrance must finish before checking group visibility") {
                surface.isLaidOut && !surface.isLayoutRequested && surface.alpha == 1f &&
                    surface.translationX == 0f && surface.translationY == 0f &&
                    surface.getGlobalVisibleRect(bounds) && bounds.width() == surface.width && bounds.height() == surface.height
            }
            return decor
        }
        fun body(decor: View): ScrollView = generateSequence(requireNotNull(text(decor, "Sync mode")).parent) { it.parent }
            .filterIsInstance<ScrollView>().first()
        fun mode(decor: View) = decor.descendants().filterIsInstance<NativeChip>()
            .single { it.text.toString() == editedMode.label }
        fun laidOut(view: View) = view.isLaidOut && !view.isLayoutRequested && view.width > 0 && view.height > 0
        fun bodyLaidOut(viewport: ScrollView) = laidOut(viewport) && laidOut(viewport.getChildAt(0))
        fun size(view: View) = view.width to view.height
        fun fullyVisible(view: View): Boolean {
            val visible = Rect()
            return view.getGlobalVisibleRect(visible) && visible.width() == view.width && visible.height() == view.height
        }

        open(populated, 1f)
        click(root, "Add folder")
        val original = addDecor()
        host.windowFocusChanged(false)
        val dialogRoot = requireNotNull(ReflectionHelpers.callInstanceMethod<Any?>(original, "getViewRootImpl"))
        Shadow.extract<ShadowViewRootImpl>(dialogRoot).callWindowFocusChanged(true)
        val originalBody = body(original)
        val choice = mode(original)
        show(choice)
        await("The Add mode choice must be enabled in the focused dialog") { original.hasWindowFocus() && choice.isEnabled }
        assertTrue(choice.performClick())
        val originalLastGroup = requireNotNull(text(original, lastGroupId))
        await("The edited mode and populated body did not settle") {
            choice.isChecked && bodyLaidOut(originalBody) && laidOut(originalLastGroup)
        }
        originalBody.scrollTo(0, Int.MAX_VALUE / 2)
        val offset = originalBody.scrollY
        assertTrue(offset > 0)
        assertTrue("The last group must be visible before replacement", fullyVisible(originalLastGroup))
        val hostSize = size(root)
        val bodySize = size(originalBody)
        val previousActivity = host.get()
        val generation = screen.generation
        val saved = screen.save()
        assertEquals(offset, saved.getInt("folder-body-y"))
        close()

        val short = populated.copy(groups = emptyList(), sharingProjectionAvailable = readyEmpty)
        open(short, 1f, saved = saved, generation = generation)
        assertNotSame(previousActivity, host.get())
        val restored = addDecor()
        val restoredBody = body(restored)
        await("The replacement Add dialog must lay out with a matching account and the empty group list") {
            screen.controlsReady && screen.snapshot.accountId == populated.accountId &&
                screen.snapshot.providerGeneration == populated.providerGeneration && screen.generation == generation &&
                screen.snapshot.groups.isEmpty() && screen.snapshot.sharingProjectionAvailable == readyEmpty &&
                text(restored, lastGroupId) == null && bodyLaidOut(restoredBody)
        }
        assertEquals(hostSize, size(root))
        assertEquals(bodySize, size(restoredBody))
        assertTrue(mode(restored).isChecked)
        val shortRange = (restoredBody.getChildAt(0).height + restoredBody.paddingTop +
            restoredBody.paddingBottom - restoredBody.height).coerceAtLeast(0)
        assertTrue("The short body cannot reach the original offset", shortRange < offset)
        val shortOffset = restoredBody.scrollY
        val resavedOffset = screen.save().getInt("folder-body-y")

        backend.publish(populated)
        await("The same Add dialog must lay out the populated group list") {
            screen.snapshot.sharingProjectionAvailable && bodyLaidOut(restoredBody) &&
                text(restored, lastGroupId)?.let(::laidOut) == true
        }
        assertSame(restored, addDecor())
        assertEquals(hostSize, size(root))
        assertEquals(bodySize, size(restoredBody))
        assertTrue(mode(restored).isChecked)
        if (readyEmpty) {
            assertEquals("A ready empty catalog applies the clamped offset", shortRange, shortOffset)
            assertEquals("A ready empty catalog saves the clamped offset", shortRange, resavedOffset)
            assertEquals("Later groups must not replay a consumed offset", shortOffset, restoredBody.scrollY)
        } else {
            assertEquals("Late groups must restore the exact original offset", offset, restoredBody.scrollY)
            assertTrue("The restored offset must reveal the last group", fullyVisible(requireNotNull(text(restored, lastGroupId))))
            assertEquals("Saving during the short layout must preserve the pending offset", offset, resavedOffset)
        }
    }

    private val offeredFolder = AvailableSet("e".repeat(32), "Archive", TEST_SYNC_ACCOUNT, true)
    private val setupLauncherTag get() = "setup:$TEST_SYNC_ACCOUNT:${offeredFolder.id}"
    private val setupSnapshot get() = initial.copy(
        sets = emptyList(), available = listOf(offeredFolder), availableAccessCurrent = true,
    )

    private fun saveAfterSetupCancel(): Bundle {
        open(setupSnapshot, 1f)
        val launcher = requireNotNull(button(root, "Set up folder Archive"))
        assertTrue(launcher.requestFocusFromTouch())
        assertFalse(root.isInTouchMode)
        assertSame(launcher, root.findFocus())
        assertTrue(launcher.performClick())
        await("Setup dialog did not open") { ShadowDialog.getLatestDialog()?.isShowing == true }
        val panel = requireNotNull(ShadowDialog.getLatestDialog())
        val decor = requireNotNull(panel.window).decorView
        await("Setup dialog did not attach") { decor.isAttachedToWindow && decor.windowToken != null }
        host.windowFocusChanged(false)
        val viewRoot = requireNotNull(ReflectionHelpers.callInstanceMethod<Any?>(decor, "getViewRootImpl"))
        Shadow.extract<ShadowViewRootImpl>(viewRoot).callWindowFocusChanged(true)
        await("Setup must own window focus before Cancel") {
            decor.hasWindowFocus() && !root.hasWindowFocus() && text(decor, "Set up folder · Archive") != null
        }
        val cancel = requireNotNull(button(decor, "Cancel"))
        show(cancel)
        assertTrue(cancel.performClick())
        await("Cancel must finish closing Setup before the page regains window focus") {
            !panel.isShowing && !decor.isAttachedToWindow && screen.draft.route == null && !root.hasWindowFocus()
        }
        return screen.save().also { close() }
    }

    @Test @Config(sdk = [28, 35])
    fun restoredSetupFocusSurvivesUnresolvedBindAndResaveBeforeLauncherIsReady() {
        val saved = saveAfterSetupCancel()
        val waiting = setupSnapshot.copy(availableAccessCurrent = false)
        val unresolved = waiting.copy(accountId = null, providerGeneration = null, available = emptyList())
        open(unresolved, 1f, saved = saved, accountId = null, focusWindow = false)
        assertTrue(root.isShown && screen.changing)
        assertNull(root.findViewWithTag<View>(setupLauncherTag))
        val unresolvedSave = screen.save()
        close()
        open(unresolved, 1f, saved = unresolvedSave, accountId = null, focusWindow = false)
        assertTrue(screen.changing)
        assertNull(root.findViewWithTag<View>(setupLauncherTag))

        screen.bind(true, TEST_SYNC_ACCOUNT, 1, true)
        backend.publish(waiting)
        await("The matching workspace must render while its Setup launcher is still disabled") {
            screen.controlsReady && !screen.refreshing && screen.snapshot.providerGeneration == waiting.providerGeneration &&
                !root.hasWindowFocus() && root.findViewWithTag<View>(setupLauncherTag)?.isEnabled == false
        }
        val resaved = screen.save()
        close()

        open(setupSnapshot, 1f, saved = resaved, focusWindow = false)
        val launcher = requireNotNull(button(root, "Set up folder Archive"))
        assertSame(launcher, root.findViewWithTag<View>(setupLauncherTag))
        val details = requireNotNull(button(root, "Folder details for Archive"))
        assertTrue(details.requestFocusFromTouch())
        assertSame(details, root.findFocus())
        host.windowFocusChanged(true)
        assertFalse(root.isInTouchMode)
        await("The resaved return must focus the exact Setup launcher after readiness") {
            root.hasWindowFocus() && root.findFocus() === launcher
        }
        assertFalse(ShadowDialog.getShownDialogs().any { it.isShowing })
    }

    @Test @Config(sdk = [28, 35])
    fun restoredSetupFocusWaitsForLauncherAfterWindowFocus() {
        val saved = saveAfterSetupCancel()
        open(setupSnapshot.copy(availableAccessCurrent = false), 1f, saved = saved, focusWindow = false)
        await("The saved workspace must render its disabled Setup launcher") {
            screen.canChoose && root.findViewWithTag<View>(setupLauncherTag)?.let { it.isShown && !it.isEnabled } == true &&
                button(root, "Folder details for Archive") != null
        }
        val launcher = requireNotNull(root.findViewWithTag<NativeMaterialButtonView>(setupLauncherTag))
        val details = requireNotNull(button(root, "Folder details for Archive"))
        assertTrue(screen.canChoose)
        assertFalse(launcher.isEnabled)
        assertTrue(details.requestFocusFromTouch())
        host.windowFocusChanged(true)
        assertFalse(root.isInTouchMode)
        assertFocusAfterSetupReturnFrames(details)
        assertFalse("Launcher readiness must still be withheld after the focus frames", launcher.isEnabled)

        backend.publish(setupSnapshot)
        await("The same launcher must become enabled without newer input") {
            !screen.refreshing && launcher.isEnabled && button(root, "Set up folder Archive") === launcher
        }
        await("The saved return must survive window focus before launcher readiness") {
            root.hasWindowFocus() && root.findFocus() === launcher
        }
    }

    @Test @Config(sdk = [28, 35])
    fun restoredSetupFocusIsDiscardedForDifferentWorkspaceGeneration() {
        val saved = saveAfterSetupCancel()
        open(setupSnapshot, 1f, saved = saved, generation = 2, focusWindow = false)
        assertEquals(2L, screen.generation)
        val launcher = requireNotNull(button(root, "Set up folder Archive"))
        assertSame(launcher, root.findViewWithTag<View>(setupLauncherTag))
        val details = requireNotNull(button(root, "Folder details for Archive"))
        assertTrue(details.requestFocusFromTouch())
        assertSame(details, root.findFocus())
        host.windowFocusChanged(true)
        assertFalse(root.isInTouchMode)
        assertFocusAfterSetupReturnFrames(details)
    }

    @Test @Config(sdk = [28, 35])
    fun reparentedToolbarKeyInputSupersedesRestoredSetupFocus() = restoredSetupFocusWithToolbar(keyInput = true)

    @Test @Config(sdk = [28, 35])
    fun reparentedToolbarFocusAloneDoesNotCancelRestoredSetupFocus() = restoredSetupFocusWithToolbar(keyInput = false)

    private fun restoredSetupFocusWithToolbar(keyInput: Boolean) {
        val saved = saveAfterSetupCancel()
        open(setupSnapshot, 1f, externalToolbar = true, saved = saved, focusWindow = false)
        val decor = host.get().window.decorView
        val refresh = requireNotNull(button(decor, "Refresh and sync"))
        assertNull(button(root, "Refresh and sync"))
        val launcher = requireNotNull(button(root, "Set up folder Archive"))
        assertTrue(refresh.requestFocusFromTouch())
        assertSame(refresh, decor.findFocus())
        val previousActions = backend.actions.toList()
        host.windowFocusChanged(true)
        assertFalse(decor.isInTouchMode)
        assertSame("The toolbar must own focus when the real keyboard event is delivered", refresh, decor.findFocus())
        if (!keyInput) {
            assertFocusAfterSetupReturnFrames(launcher)
            assertEquals(previousActions, backend.actions)
            return
        }
        val time = SystemClock.uptimeMillis()
        val down = KeyEvent(time, time, KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER, 0,
            0, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD)
        val up = KeyEvent(time, time, KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER, 0,
            0, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, KeyEvent.FLAG_CANCELED, InputDevice.SOURCE_KEYBOARD)
        assertTrue("The focused toolbar must consume the Enter key-down", host.get().dispatchKeyEvent(down))
        assertTrue(host.get().dispatchKeyEvent(up))
        assertFocusAfterSetupReturnFrames(refresh)
        assertEquals("The canceled key-up must avoid triggering a refresh", previousActions, backend.actions)
    }

    private fun assertFocusAfterSetupReturnFrames(expected: View) {
        val decor = host.get().window.decorView
        var frames = 0
        val witness = object : Runnable {
            override fun run() {
                if (++frames < 4) decor.postOnAnimation(this)
            }
        }
        decor.postOnAnimation(witness)
        try {
            await("Window focus and deferred Setup return frames must settle") { decor.hasWindowFocus() && frames == 4 }
            assertSame(expected, decor.findFocus())
            assertFalse(ShadowDialog.getShownDialogs().any { it.isShowing })
        } finally {
            decor.removeCallbacks(witness)
        }
    }

    @Test fun narrowCompletedPeers() = completedPeers(320, 1f, false)
    @Test @Config(qualifiers = "w320dp-h480dp-night-mdpi")
    fun narrowLargeCompletedPeers() = completedPeers(320, 2f, true)
    @Test @Config(qualifiers = "w520dp-h480dp-notnight-mdpi")
    fun wideCompletedPeers() = completedPeers(520, 1f, false)
    @Test @Config(qualifiers = "w520dp-h480dp-night-mdpi")
    fun wideLargeCompletedPeers() = completedPeers(520, 2f, true)

    private fun completedPeers(width: Int, font: Float, dark: Boolean) {
        val local = NativeCompletedView(ManagedFolderRunBundle("owned.sync", "1".repeat(32),
            "a".repeat(64), "b".repeat(64), "c".repeat(64)), 1, SyncMode.SendReceive, "d".repeat(64), 2)
        val peer = NativeFolderPeerTarget("0123456789abcdef".repeat(4), "fedcba9876543210".repeat(4), 1)
        val now = SystemClock.elapsedRealtime()
        val owned = NativePeerCompletedView("e".repeat(64), "f".repeat(64),
            "Owned laptop with a long descriptive device name", local.copy(mode = SyncMode.ReceiveOnly), 9000, 40, now)
        val running = NativePeerCompletedView(peer.accountPublicKey, peer.deviceId, "Owned connected device",
            null, 42000, 40, now, runningWhenChecked = true, actionCounts = NativePeerActionCounts(1, 2))
        val details = NativeCompletedDetails(local, now, listOf(owned, running), targets = listOf(peer))
        fun snapshot(value: NativeCompletedDetails) = initial.copy(completedViews = mapOf(set.id to value))
        open(snapshot(details), font)
        assertEquals(width, root.resources.configuration.screenWidthDp)
        assertEquals(font, root.resources.configuration.fontScale, 0f)
        assertEquals(dark, screen.theme.dark)
        click(root, "Details & sharing")
        val identity = "Account: ${peer.accountPublicKey}\nDevice: ${peer.deviceId}"
        identity.lines().forEach { line ->
            val identityText = label(line)
            fullyLaidOut(identityText)
            show(identityText)
            assertTrue(identityText.isTextSelectable)
        }
        show(label("Last completed syncs match"))
        show(label("Checked device: Receive only · last completed sync age when reported: 9s"))
        val choice = requireNotNull(button(root, "$identity, Select device"))
        target(choice)
        assertNull(button(root, "Check device"))
        assertTrue(choice.performClick())
        await("Selecting a peer did not retain the original selected action") {
            button(root, "$identity, Selected") === choice && choice.isSelected
        }
        fun checks() = backend.actions.filterIsInstance<SyncForegroundAction.CheckCompletedPeer>()
        assertTrue(checks().isEmpty())
        val check = requireNotNull(button(root, "Check device"))
        target(check)
        assertTrue(check.performClick())
        await("One check must use the exact folder, account, device and generation") {
            checks() == listOf(SyncForegroundAction.CheckCompletedPeer(set, peer))
        }
        listOf("Running when checked", "1 of 2 file transfers and local deletions completed when reported.",
            "Running status recorded 42s before the report.").forEach { show(label(it)) }
        val history = "These results are from the last reported syncs. Files may have changed since then."
        val guidance = "Use Check device to request a sync report."
        show(label(history))
        backend.publish(snapshot(details.copy(peers = emptyList())))
        show(label(guidance))
        assertNull(text(root, history))
        assertNull(text(root, "Comparison unavailable"))
        backend.publish(snapshot(NativeCompletedDetails.Unavailable))
        await("Retired peer still selectable") { button(root, "Check device") == null && text(root, guidance) == null }
        backend.publish(snapshot(details.copy(peers = listOf(running.copy(ageAtPeerSnapshotMs = 0,
            runningWhenChecked = false, actionCounts = null)))))
        show(label("Comparison unavailable"))
        show(label(history))
        assertEquals(1, checks().size)
    }

    @Test fun restoredPeerChoiceAndDisclosureRequireTheSameAccountAndProvider() {
        val target = NativeFolderPeerTarget(TEST_SYNC_ACCOUNT, "f".repeat(64), 7L)
        val details = NativeCompletedDetails.Unavailable.copy(targets = listOf(target))
        val known = initial.copy(completedViews = mapOf(set.id to details))
        open(known, 1f)
        click(root, "Details & sharing")
        val identity = "Account: ${target.accountPublicKey}\nDevice: ${target.deviceId}"
        click(root, "$identity, Select device")
        await("Peer did not become selected") { button(root, "Check device") != null }
        val saved = screen.save()
        close()

        open(initial.copy(accountId = null, providerGeneration = null), 1f, saved = saved)
        assertNull(button(root, "Check device"))
        backend.publish(known)
        await("Discovery did not restore the selected peer and disclosure") {
            button(root, "$identity, Selected")?.isSelected == true && button(root, "Check device") != null
        }
        assertTrue(backend.actions.none { it is SyncForegroundAction.CheckCompletedPeer })
        backend.publish(known.copy(providerGeneration = "replacement-provider"))
        await("Old disclosure crossed a provider boundary") { button(root, "Details & sharing") != null }
        click(root, "Details & sharing")
        await("Reopened disclosure did not show the replacement provider’s unselected peer") {
            button(root, "$identity, Select device")?.isSelected == false
        }
        val check = root.descendants().filterIsInstance<NativeMaterialButtonView>()
            .single { it.contentDescription == "Check device" && it.isShown }
        assertFalse(check.isEnabled)
        assertTrue(backend.actions.none { it is SyncForegroundAction.CheckCompletedPeer })
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w900dp-h480dp-land-mdpi")
    fun quietResultUsesOneLineOnlyWhenItFits() {
        val quiet = set.copy(lastConflictCount = 0, lastConflictMs = 0)
        val result = SyncLocalResultView.Recorded(SyncLocalResult(quiet.lastSyncMs, 0, 0, 0, quiet.mode, "fixture-provider"))
        val snapshot = initial.copy(sets = listOf(quiet), localResults = mapOf(quiet.id to result))
        open(snapshot, 1f)
        val locale = root.resources.configuration.locales[0]
        val stamp = requireNotNull(syncLocalResultText(quiet, result, locale).recordedTime)
        val originalText = "Last local sync: $stamp · No changes"
        val combined = label(originalText)
        fullyLaidOut(combined)
        assertEquals(1, combined.lineCount)
        assertNull(text(root, "No changes in the last sync."))
        val renamed = quiet.copy(name = "Renamed quiet folder")
        backend.publish(snapshot.copy(sets = listOf(renamed)))
        label(renamed.name)
        assertSame(combined, label(originalText))
        fullyLaidOut(combined)

        val details = requireNotNull(button(root, "Details & sharing"))
        assertNull(text(root, "This account"))
        val changes = mutableListOf<String>()
        val watcher = combined.doOnTextChanged { value, _, _, _ -> changes.add(value.toString()) }
        assertTrue(details.performClick())
        await("Expanded details did not finish layout") {
            val owner = text(root, "This account")
            details.label.getText() == "Hide details & sharing" && owner != null &&
                owner.isLaidOut && owner.height > 0 && !owner.isLayoutRequested && !root.isLayoutRequested
        }
        assertSame(combined, label(originalText))
        fullyLaidOut(combined)
        assertEquals("Unchanged timestamp was rewritten: $changes", 0, changes.size)

        val later = renamed.copy(lastSyncMs = renamed.lastSyncMs + TimeUnit.DAYS.toMillis(1))
        val laterResult = SyncLocalResultView.Recorded(result.result.copy(completedAtMs = later.lastSyncMs))
        val laterStamp = requireNotNull(syncLocalResultText(later, laterResult, locale).recordedTime)
        assertNotEquals(stamp, laterStamp)
        val laterText = "Last local sync: $laterStamp"
        val laterCombined = "$laterText · No changes"
        backend.publish(snapshot.copy(sets = listOf(later), localResults = mapOf(later.id to laterResult)))
        assertSame(combined, label(laterCombined))
        fullyLaidOut(combined)
        assertEquals(laterCombined, changes.lastOrNull())
        combined.removeTextChangedListener(watcher)

        val wideWidth = root.width
        val originalWidthParam = root.layoutParams.width
        val narrowerPane = combined.paint.measureText(combined.text.toString()).toInt()
        assertTrue(narrowerPane in 1 until wideWidth)
        root.layoutParams = root.layoutParams.apply { width = narrowerPane }
        await("Narrow card did not split the complete timestamp and result") {
            root.width == narrowerPane && text(root, laterText) === combined &&
                text(root, "No changes in the last sync.") != null
        }
        fullyLaidOut(combined)
        fullyLaidOut(label("No changes in the last sync."))

        root.layoutParams = root.layoutParams.apply { width = originalWidthParam }
        await("Widened card did not recombine the updated timestamp and result") {
            root.width == wideWidth && text(root, laterCombined) === combined &&
                text(root, "No changes in the last sync.") == null
        }
        fullyLaidOut(combined)
        assertEquals(1, combined.lineCount)

        val counted = SyncLocalResultView.Recorded(laterResult.result.copy(outgoingChanges = 2))
        backend.publish(snapshot.copy(sets = listOf(later), localResults = mapOf(later.id to counted)))
        assertSame(combined, label(laterText))
        fullyLaidOut(combined)
        fullyLaidOut(label(requireNotNull(syncLocalResultText(later, counted, locale).detail)))
        assertNull(text(root, laterCombined))

        backend.publish(snapshot.copy(sets = listOf(later), localResults = mapOf(later.id to laterResult)))
        assertSame(combined, label(laterCombined))
        fullyLaidOut(combined)
        assertNull(text(root, "No changes in the last sync."))
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-notnight-mdpi")
    fun folderActionAccessibilityNamesRetainTargetsAndFocus() {
        val research = set.copy(name = "Research")
        val unnamed = set.copy(id = "2".repeat(32), name = "", treeUri = "content://test.documents/tree/other")
        open(initial.copy(sets = listOf(research, unnamed)), 1f)
        fun action(folder: SyncSet, label: String): NativeMaterialButtonView =
            requireNotNull(root.findViewWithTag<View>("card:attached:${folder.accountId}:${folder.id}"))
                .descendants().filterIsInstance<NativeMaterialButtonView>().single { it.label.getText() == label }
        fun assertNode(control: NativeMaterialButtonView, description: String, enabled: Boolean = true) {
            target(control)
            val node = requireNotNull(control.createAccessibilityNodeInfo())
            assertTrue(node.isVisibleToUser)
            assertEquals("android.widget.Button", node.className.toString())
            assertEquals(description, node.contentDescription.toString())
            assertEquals(enabled, node.isEnabled)
            assertEquals(enabled, node.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK })
        }
        fun captured() = backend.actions.filter {
            it is SyncForegroundAction.SyncOne || it is SyncForegroundAction.SetEnabled
        }
        fun activate(control: NativeMaterialButtonView, expected: SyncForegroundAction) {
            target(control)
            assertTrue(control.requestFocusFromTouch())
            assertTrue(control.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
            await("Accessibility activation did not retain focus and finish its captured action") {
                captured().lastOrNull() == expected && !screen.refreshing && control.hasFocus()
            }
        }
        val researchSync = action(research, "Sync now")
        val researchPause = action(research, "Pause")
        val unnamedSync = action(unnamed, "Sync now")
        val unnamedPause = action(unnamed, "Pause")
        assertNode(researchSync, "Sync now: Research")
        assertNode(researchPause, "Pause sync for Research")
        assertNode(unnamedSync, "Sync now: Unnamed folder")
        assertNode(unnamedPause, "Pause sync for Unnamed folder")
        assertTrue(captured().isEmpty())

        activate(unnamedSync, SyncForegroundAction.SyncOne(unnamed.id))
        assertSame(unnamedSync, action(unnamed, "Sync now"))
        assertEquals(listOf(SyncForegroundAction.SyncOne(unnamed.id)), captured())

        activate(researchPause, SyncForegroundAction.SetEnabled(research, false))
        await("Pause did not become Resume on its retained button") { researchPause.label.getText() == "Resume" }
        assertSame(researchPause, action(research, "Resume"))
        assertNode(researchPause, "Resume sync for Research")
        assertTrue(researchPause.hasFocus())
        assertNode(researchSync, "Sync now: Research", enabled = false)
        assertFalse(researchSync.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
        assertEquals(listOf(SyncForegroundAction.SyncOne(unnamed.id),
            SyncForegroundAction.SetEnabled(research, false)), captured())

        activate(researchPause, SyncForegroundAction.SetEnabled(research.copy(enabled = false), true))
        await("Resume did not become Pause on its retained button") { researchPause.label.getText() == "Pause" }
        assertSame(researchPause, action(research, "Pause"))
        assertSame(researchSync, action(research, "Sync now"))
        assertNode(researchPause, "Pause sync for Research")
        assertTrue(researchPause.hasFocus())
        assertNode(researchSync, "Sync now: Research")
        assertSame(unnamedPause, action(unnamed, "Pause"))
        assertNode(unnamedPause, "Pause sync for Unnamed folder")
        assertEquals(listOf(SyncForegroundAction.SyncOne(unnamed.id),
            SyncForegroundAction.SetEnabled(research, false),
            SyncForegroundAction.SetEnabled(research.copy(enabled = false), true)), captured())
    }

    @Test fun localResultAtNormalText() = savedResult(1f)
    @Test fun localResultAtLargeText() = savedResult(2f)
    @Test @Config(qualifiers = "w320dp-h480dp-night-mdpi") fun darkLocalResultAtNormalText() = savedResult(1f)
    @Test @Config(qualifiers = "w320dp-h480dp-night-mdpi") fun darkLocalResultAtLargeText() = savedResult(2f)

    private fun savedResult(font: Float) {
        val original = SyncLocalResult(set.lastSyncMs, 0, 0, 0, set.mode, "fixture-provider")
        val noChanges = SyncLocalResultView.Recorded(original)
        val counted = SyncLocalResultView.Recorded(original.copy(outgoingChanges = 2, incomingChanges = 1, mode = SyncMode.SendReceive))
        fun snapshot(result: SyncLocalResultView) = initial.copy(localResults = mapOf(set.id to result))
        open(snapshot(noChanges), font)
        val stamp = requireNotNull(syncLocalResultText(set, noChanges, root.resources.configuration.locales[0]).recordedTime)
        val timestamp = "Last local sync: $stamp"
        val result = label("No changes in the last sync.")
        val sync = requireNotNull(button(root, "Sync now: ${set.name}"))
        val pause = requireNotNull(button(root, "Pause sync for ${set.name}"))
        val time = label(timestamp)
        fullyLaidOut(time)
        fun position(view: View): Int = IntArray(2).also(view::getLocationOnScreen)[1]
        assertTrue(position(time) >= position(label(set.mode.label)) + label(set.mode.label).height)
        assertTrue(position(sync) >= position(time) + time.height)
        assertTrue(position(result) >= position(pause) + pause.height)
        val title = label(set.name)
        val anchor = position(title)
        backend.publish(snapshot(counted))
        val rendered = syncLocalResultText(set, counted, root.resources.configuration.locales[0])
        fullyLaidOut(label(requireNotNull(rendered.detail)))
        assertEquals(anchor, position(title))
        assertSame(time, label(timestamp))
        assertEquals(1, root.descendants().filterIsInstance<TextView>().count { it.text.toString() == timestamp })
        target(sync)
        assertTrue(sync.requestFocusFromTouch())
        enter()
        await("Sync now did not finish with its original control focused") {
            backend.actions.contains(SyncForegroundAction.SyncOne(set.id)) && !screen.refreshing && sync.hasFocus()
        }
        // Unhandled Tab advances focus in the ViewRoot, after the activity's key dispatch.
        val keyboard = BaseInputConnection(host.get().window.decorView, false)
        val downTime = SystemClock.uptimeMillis()
        for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
            keyboard.sendKeyEvent(KeyEvent(downTime, SystemClock.uptimeMillis(), action, KeyEvent.KEYCODE_TAB,
                0, 0, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD))
        }
        await("Tab did not move from Sync now to Pause") { pause.hasFocus() }
        target(pause)
        enter()
        await("Resume lost the focused Pause control") { button(root, "Resume sync for ${set.name}") === pause && pause.hasFocus() }
        assertNull(button(root, "Sync now: ${set.name}"))
        enter()
        await("Pause did not retain focus after resuming") { button(root, "Pause sync for ${set.name}") === pause && pause.hasFocus() }
        assertEquals(listOf(SyncForegroundAction.SyncOne(set.id), SyncForegroundAction.SetEnabled(set, false),
            SyncForegroundAction.SetEnabled(set.copy(enabled = false), true)), backend.actions.filter {
            it is SyncForegroundAction.SyncOne || it is SyncForegroundAction.SetEnabled
        })
        backend.publish(snapshot(SyncLocalResultView.Unavailable))
        fullyLaidOut(label("Last sync activity: $stamp\nSaved sync result unavailable"))
        assertNull(text(root, timestamp))
        val file = SyncCurrentFile("Camera/November trip/Family-and-friends-at-the-riverside-report.zip",
            SyncFileDirection.Sending, 4L * 1024 * 1024, 20L * 1024 * 1024)
        val activity = SyncFolderActivity("token", set, "fixture-provider", 1L,
            SyncLocalProgress(SyncLocalPhase.Downloading, 0, 1, file))
        backend.publish(snapshot(counted).copy(folderActivity = activity))
        show(label("Syncing on this device"))
        show(label(file.fileLabel()))
        show(label(file.payloadSummary()))
        fullyLaidOut(label(rendered.fullText))
        assertNull(text(root, timestamp))
        backend.publish(snapshot(counted).copy(accountId = TEST_OTHER_ACCOUNT))
        screen.bind(true, TEST_OTHER_ACCOUNT, 2, true)
        show(label("Another account"))
        assertNull(button(root, "Sync now: ${set.name}"))
        assertNull(button(root, "Pause sync for ${set.name}"))
        assertNull(text(root, timestamp))
    }

    @Test fun externalToolbarStacksOnlyBelowTheExactBoundedPairWidth() {
        open(initial, 1f, externalToolbar = true)
        val pair = requireNotNull(screen.embeddedActions)
        val row = pair.getChildAt(0) as LinearLayout
        val first = row.getChildAt(0) as NativeButtonTouchTarget
        val second = row.getChildAt(1) as NativeButtonTouchTarget
        assertEquals("Refresh and sync", first.button.contentDescription.toString())
        assertEquals("Add folder", second.button.contentDescription.toString())
        val gap = row.context.dp(smallthingz.ui.components.NativeScreenSpacing.CONTROL_GAP_DP)
        val minimum = row.context.dp(48)
        val fit = maxOf(minimum, first.button.preferredWidth(false)) +
            maxOf(minimum, second.button.preferredWidth(false)) + gap
        fun measure(mode: Int, width: Int, stacked: Boolean) {
            row.forceLayout()
            row.measure(View.MeasureSpec.makeMeasureSpec(width, mode),
                View.MeasureSpec.makeMeasureSpec(0, View.MeasureSpec.UNSPECIFIED))
            assertEquals(if (stacked) LinearLayout.VERTICAL else LinearLayout.HORIZONTAL, row.orientation)
            val margins = second.layoutParams as LinearLayout.LayoutParams
            assertEquals(if (stacked) 0 else gap, margins.marginStart)
            assertEquals(if (stacked) gap else 0, margins.topMargin)
            assertTrue(row.measuredHeight > 0)
            assertSame(first, row.getChildAt(0))
            assertSame(second, row.getChildAt(1))
        }
        measure(View.MeasureSpec.AT_MOST, fit - 1, true)
        measure(View.MeasureSpec.UNSPECIFIED, 0, false)
        measure(View.MeasureSpec.AT_MOST, fit, false)
        measure(View.MeasureSpec.EXACTLY, fit - 1, true)
        measure(View.MeasureSpec.EXACTLY, fit, false)
    }

    @Test fun compactToolbarRetainsActionsAcrossAdmission() = toolbar(2f)
    @Test @Config(qualifiers = "w960dp-h480dp-land-mdpi") fun landscapeExternalToolbarRetainsActions() = toolbar(1f)

    private fun toolbar(font: Float) {
        open(initial.copy(accountId = null), font, externalToolbar = true)
        val decor = host.get().window.decorView
        val refresh = requireNotNull(button(decor, "Refresh and sync"))
        fun add() = decor.descendants().filterIsInstance<NativeMaterialButtonView>()
            .single { it.contentDescription == "Add folder" }
        val add = add()
        assertFalse(add.isEnabled)
        assertFalse(add.performClick())
        assertTrue(refresh.requestFocusFromTouch())
        fun bounds(view: View) = Rect().also { assertTrue(view.getGlobalVisibleRect(it)) }
        val originalRefresh = bounds(target(refresh))
        val originalAdd = bounds(target(add))
        backend.publish(initial)
        await("Toolbar did not retain controls and keyboard focus during admission") {
            button(decor, "Add folder") === add && button(decor, "Refresh and sync") === refresh && refresh.hasFocus()
        }
        assertEquals(originalRefresh, bounds(target(refresh)))
        assertEquals(originalAdd, bounds(target(add)))
        val before = backend.actions.size
        enter()
        await("Enter did not refresh once") { backend.actions.size == before + 1 }
        assertEquals(SyncForegroundAction.RefreshAndSync, backend.actions.last())
        screen.bind(false, TEST_SYNC_ACCOUNT, 1, true)
        assertFalse(refresh.isShown)
        assertFalse(add.isShown)
        screen.bind(true, TEST_SYNC_ACCOUNT, 1, true)
        await("Showing Sync replaced the external toolbar") { button(decor, "Refresh and sync") === refresh }
    }

    @Test @Config(sdk = [28, 35])
    fun newerMiddleFolderRevealSurvivesSecondRotationBeforeMatchingDiscovery() {
        val folders = folderListSnapshot("Local")
        val middle = folders.sets.size / 2
        val known = folders.copy(sets = folders.sets.mapIndexed { index, folder ->
            if (index < middle) folder.copy(accountId = null) else folder
        })
        val unresolved = known.copy(accountId = null, providerGeneration = null, sharingProjectionAvailable = false)
        val firstName = known.sets.first().name
        val middleName = known.sets[middle].name
        fun readable(title: View): Boolean {
            val rect = Rect()
            return title.height > 0 && title.getGlobalVisibleRect(rect) &&
                rect.height() == title.height && rect.width() == title.width
        }

        open(known, 1f)
        val original = host.get()
        assertEquals(0, workspaceViewport(firstName).scrollY)
        assertEquals(TEST_SYNC_ACCOUNT, screen.snapshot.accountId)
        assertEquals(known.providerGeneration, screen.snapshot.providerGeneration)
        val savedAtTop = screen.save()
        assertEquals(0, savedAtTop.getInt("scroll", -1))
        close()

        open(unresolved, 1f, saved = savedAtTop)
        val firstReplacement = host.get()
        assertNotSame(original, firstReplacement)
        val viewport = workspaceViewport(firstName)
        val title = label(middleName)
        assertTrue(screen.changing)
        assertEquals(0, viewport.scrollY)
        assertFalse(title.getGlobalVisibleRect(Rect()))
        assertTrue("The offscreen folder title must accept the reveal",
            title.performAccessibilityAction(android.R.id.accessibilityActionShowOnScreen, null))
        var previousY = 0
        var settled = 0
        await("The middle title must settle fully inside the viewport before saving") {
            val y = viewport.scrollY
            settled = if (y > 0 && y == previousY && readable(title)) settled + 1 else 0
            previousY = y
            settled >= 4
        }
        val readingY = viewport.scrollY
        assertTrue(viewport.canScrollVertically(1))
        val resaved = screen.save()
        assertEquals("The second save must capture the newer reading position", readingY, resaved.getInt("scroll", -1))
        close()

        open(unresolved, 1f, saved = resaved)
        assertNotSame(firstReplacement, host.get())
        val restored = workspaceViewport(firstName)
        val restoredTitle = label(middleName)
        assertNull(screen.snapshot.accountId)
        assertNull(screen.snapshot.providerGeneration)
        assertTrue(restored.getChildAt(0).height - restored.height >= readingY)
        assertEquals("The second replacement must restore the newer reveal before discovery", readingY, restored.scrollY)
        assertTrue("The revealed title must be readable while discovery is unresolved", readable(restoredTitle))

        backend.publish(known)
        val card = requireNotNull(root.findViewWithTag<View>("card:attached:$TEST_SYNC_ACCOUNT:${known.sets[middle].id}"))
        await("The middle folder must rebind to matching discovery") {
            screen.controlsReady && button(card, "Details & sharing") != null
        }
        awaitWorkspaceDraw(restored)
        assertEquals(readingY, restored.scrollY)
        assertSame(restoredTitle, text(card, middleName))
        assertTrue(readable(restoredTitle))
    }

    @Test @Config(sdk = [28, 35])
    fun readySnapshotWaitsForItsRowsBeforeConsumingWorkspaceScroll() {
        val folders = folderListSnapshot("Ordering")
        val middle = folders.sets.size / 2
        val known = folders.copy(sets = folders.sets.mapIndexed { index, folder ->
            if (index < middle) folder.copy(accountId = null) else folder
        })
        val local = known.copy(accountId = null, providerGeneration = null, sharingProjectionAvailable = false)
        val firstName = local.sets.first().name
        val middleName = local.sets[middle].name
        fun readable(title: View): Boolean {
            val rect = Rect()
            return title.height > 0 && title.getGlobalVisibleRect(rect) &&
                rect.width() == title.width && rect.height() == title.height
        }
        open(local, 1f)
        val original = workspaceViewport(firstName)
        val title = label(middleName)
        assertFalse(title.getGlobalVisibleRect(Rect()))
        assertTrue(title.performAccessibilityAction(android.R.id.accessibilityActionShowOnScreen, null))
        var previousY = 0
        var stable = 0
        await("The middle folder reveal must settle before saving") {
            val y = original.scrollY
            stable = if (y > 0 && y == previousY && readable(title)) stable + 1 else 0
            previousY = y
            stable >= 4
        }
        val readingY = original.scrollY
        val saved = screen.save()
        assertEquals(readingY, saved.getInt("scroll", -1))
        close()

        open(local.copy(sets = emptyList()), 1f, saved = saved)
        val placeholder = label("Choose what stays together")
        val viewport = generateSequence(placeholder.parent) { it.parent }.filterIsInstance<SyncScroll>().first()
        val rows = viewport.getChildAt(0)
        await("The placeholder must finish layout before the short local list binds") {
            rows.isLaidOut && !rows.isLayoutRequested && !viewport.isLayoutRequested
        }
        assertEquals(0, viewport.scrollY)
        var witnessed = false
        rows.doOnNextLayout {
            assertTrue(screen.changing)
            assertEquals(1, screen.snapshot.sets.size)
            assertNotNull(text(root, firstName))
            assertNull(text(root, middleName))
            val shortRange = rows.height + viewport.paddingTop + viewport.paddingBottom - viewport.height
            assertTrue("The bound cached list cannot represent the reading position", shortRange < readingY)
            // The child has laid out, but its parent has not dispatched the scroll-restore callback.
            backend.publish(known)
            assertEquals(TEST_SYNC_ACCOUNT, screen.snapshot.accountId)
            assertEquals(known.providerGeneration, screen.snapshot.providerGeneration)
            assertEquals(known.sets.size, screen.snapshot.sets.size)
            assertNotNull(text(root, firstName))
            assertNull("The ready snapshot's rows must still be awaiting the posted render", text(root, middleName))
            assertEquals(shortRange, rows.height + viewport.paddingTop + viewport.paddingBottom - viewport.height)
            witnessed = true
        }
        backend.publish(local.copy(sets = local.sets.take(1)))
        await("A ready snapshot must arrive while only the short cached rows are measured") { witnessed }
        await("The full ready list must bind after the short-list traversal") {
            screen.controlsReady && text(root, middleName) != null
        }
        val decor = host.get().window.decorView
        var frames = 0
        val witness = object : Runnable {
            override fun run() {
                frames = if (decor.hasWindowFocus() && !decor.isLayoutRequested &&
                    !viewport.isLayoutRequested && !rows.isLayoutRequested) frames + 1 else 0
                if (frames < 4) decor.postOnAnimation(this)
            }
        }
        decor.postOnAnimation(witness)
        try {
            await("The full list must settle across window frames") { frames == 4 }
        } finally {
            decor.removeCallbacks(witness)
        }
        assertEquals("Only the ready snapshot's measured rows may consume the saved position", readingY, viewport.scrollY)
        assertTrue("The middle folder must be readable after its rows arrive", readable(label(middleName)))
        assertEquals(readingY, screen.save().getInt("scroll", -1))
    }
}
