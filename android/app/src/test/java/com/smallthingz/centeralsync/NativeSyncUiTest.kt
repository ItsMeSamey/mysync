package com.smallthingz.centeralsync

import android.app.Activity
import android.app.Dialog
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.pm.ProviderInfo
import android.content.res.Configuration
import android.graphics.Insets
import android.graphics.Rect
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.EditText
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.activity.ComponentDialog
import androidx.startup.AppInitializer
import androidx.work.WorkManager
import androidx.work.WorkManagerInitializer
import java.util.concurrent.TimeUnit
import org.json.JSONArray
import org.json.JSONObject
import org.junit.After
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
import org.robolectric.shadows.ShadowDialog
import org.robolectric.shadows.ShadowSystemClock
import org.robolectric.shadows.ShadowViewRootImpl
import org.robolectric.util.ReflectionHelpers
import smallthingz.ui.components.NativeChip
import smallthingz.ui.components.NativeFloatingDialog
import smallthingz.ui.components.NativeFloatingPanelSurface
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeThemeMode
import smallthingz.ui.components.NativeUiAppearance
import smallthingz.ui.graphics.NoiseDrawable
import smallthingz.ui.unit.sp

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w360dp-h640dp-mdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@LooperMode(LooperMode.Mode.PAUSED)
class NativeSyncUiTest : NativeSyncFrameTest() {
    private val app get() = RuntimeEnvironment.getApplication()
    private val prefs get() = app.getSharedPreferences("sync", Context.MODE_PRIVATE)
    private var controller: ActivityController<out Activity>? = null
    private var displayQualifiersToRestore: String? = null
    private var fontScaleToRestore: Float? = null

    @After fun close() {
        try {
            controller?.pause()?.stop()?.destroy()
            WorkManager.getInstance(app).cancelUniqueWork("centeralsync").result.get(5, TimeUnit.SECONDS)
        } finally {
            try {
                displayQualifiersToRestore?.let {
                    org.robolectric.shadows.ShadowDisplayManager.changeDisplay(android.view.Display.DEFAULT_DISPLAY, it)
                    displayQualifiersToRestore = null
                }
            } finally {
                fontScaleToRestore?.let(RuntimeEnvironment::setFontScale)
                fontScaleToRestore = null
            }
        }
    }

    private fun standalone(intent: Intent? = null, configure: (AccountTestProvider) -> Unit = {}): ActivityController<MainActivity> {
        configure(installAccountTestProvider(app))
        shadowOf(app.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(app).grantPermissions(ProviderAccess.PERMISSION)
        AppInitializer.getInstance(app).initializeComponent(WorkManagerInitializer::class.java)
        return Robolectric.buildActivity(MainActivity::class.java, intent).also {
            controller = it
            it.create().start().postCreate(null).resume().visible()
            it.focusAttachedWindow()
        }
    }

    private fun dialog(): Dialog {
        await("Missing native dialog") { ShadowDialog.getLatestDialog()?.isShowing == true }
        return requireNotNull(ShadowDialog.getLatestDialog()).also(::focus)
    }

    private val Dialog.decor: View get() = requireNotNull(window).decorView
    private fun editor(dialog: Dialog) = dialog.decor.descendants().filterIsInstance<EditText>().single()
    private fun mode(dialog: Dialog, mode: SyncMode) = dialog.decor.descendants().filterIsInstance<NativeChip>()
        .single { it.text.toString() == mode.label }

    private fun Dialog.awaitSettledPanel() {
        val surface = decor.descendants().filterIsInstance<NativeFloatingPanelSurface>().single()
        val bounds = Rect()
        await("Dialog panel never reached its final visible bounds") {
            surface.isLaidOut && !surface.isLayoutRequested && surface.alpha == 1f &&
                surface.translationX == 0f && surface.translationY == 0f &&
                surface.getGlobalVisibleRect(bounds) && bounds.width() == surface.width && bounds.height() == surface.height
        }
    }

    private fun focus(dialog: Dialog) {
        await("Dialog decor did not attach") { dialog.decor.isAttachedToWindow && dialog.decor.windowToken != null }
        val root = requireNotNull(ReflectionHelpers.callInstanceMethod<Any?>(dialog.decor, "getViewRootImpl"))
        Shadow.extract<ShadowViewRootImpl>(root).callWindowFocusChanged(true)
        await("Dialog did not receive window focus") { dialog.decor.hasWindowFocus() }
    }

    // Robolectric models IME requests but not root-window IME insets. Model only
    // the owned dialog's ViewRootImpl; leave the View/ViewGroup shadow hierarchy intact.
    @org.robolectric.annotation.Implements(className = "android.view.ViewRootImpl", isInAndroidSdk = false)
    class DialogRootInsetsShadow : org.robolectric.shadows.ShadowViewRootImpl() {
        @org.robolectric.annotation.RealObject
        private lateinit var ownedRoot: Any

        companion object {
            private val modeled = java.util.IdentityHashMap<Any, android.view.WindowInsets>()
            fun model(view: View, insets: android.view.WindowInsets): Any {
                val root = requireNotNull(org.robolectric.util.ReflectionHelpers
                    .callInstanceMethod<Any?>(view, "getViewRootImpl"))
                synchronized(modeled) {
                    check(!modeled.containsKey(root)) { "Dialog root insets already modeled" }
                    modeled[root] = insets
                }
                return root
            }
            fun remove(root: Any) = synchronized(modeled) { modeled.remove(root) }
        }

        @org.robolectric.annotation.Implementation(minSdk = 28)
        protected fun getWindowInsets(forceConstruct: Boolean): android.view.WindowInsets? =
            synchronized(modeled) { modeled[ownedRoot] }
                ?: org.robolectric.shadow.api.Shadow.directlyOn<android.view.WindowInsets?>(
                    ownedRoot, "android.view.ViewRootImpl", "getWindowInsets",
                    org.robolectric.util.ReflectionHelpers.ClassParameter.from(
                        java.lang.Boolean.TYPE, forceConstruct))
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-mdpi",
        shadows = [DialogRootInsetsShadow::class])
    fun portraitDraftRetainsEditingAndVisibleActionsInShortLandscape() = assertDraftRotationAtFontScale(1f)

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-mdpi",
        shadows = [DialogRootInsetsShadow::class])
    fun largeTextDraftRetainsEditingAndAccessibleChoicesAfterRotation() = assertDraftRotationAtFontScale(2f)

    private fun assertDraftRotationAtFontScale(fontScale: Float) {
        check(displayQualifiersToRestore == null && fontScaleToRestore == null)
        displayQualifiersToRestore = RuntimeEnvironment.getQualifiers()
        fontScaleToRestore = app.resources.configuration.fontScale
        RuntimeEnvironment.setFontScale(fontScale)
        val host = standalone()
        val originalActivity = host.get()
        val originalDecor = originalActivity.window.decorView
        await("Initial portrait Activity geometry") { originalDecor.width == 360 && originalDecor.height == 640 }
        click(originalDecor, "Add folder")
        host.windowFocusChanged(false)
        val originalDialog = dialog()
        originalDialog.awaitSettledPanel()
        fun assertWindowGeometry(activity: MainActivity, panel: Dialog, width: Int, height: Int) {
            val size = android.graphics.Point()
            @Suppress("DEPRECATION")
            activity.windowManager.defaultDisplay.getRealSize(size)
            assertEquals(width, size.x)
            assertEquals(height, size.y)
            for (root in listOf(activity.window.decorView, panel.decor)) {
                assertEquals(width, root.width)
                // NativeFloatingDialog deliberately wraps short content; its window need not
                // fill the display, but natural traversal must keep the complete window inside it.
                if (root === activity.window.decorView) assertEquals(height, root.height)
                else assertTrue("Dialog height ${root.height} must fit $height", root.height in 1..height)
                val location = IntArray(2).also(root::getLocationOnScreen)
                assertTrue("Window location ${location.contentToString()} must fit ${width}x$height",
                    location[0] >= 0 && location[1] >= 0 &&
                        location[0] + root.width <= width && location[1] + root.height <= height)
                assertEquals(if (width > height) Configuration.ORIENTATION_LANDSCAPE else
                    Configuration.ORIENTATION_PORTRAIT, root.resources.configuration.orientation)
                assertEquals(width, root.resources.displayMetrics.widthPixels)
                assertEquals(height, root.resources.displayMetrics.heightPixels)
                assertEquals(1f, root.resources.displayMetrics.density, 0f)
                assertEquals(fontScale, root.resources.configuration.fontScale, 0f)
                assertEquals(width, root.resources.configuration.screenWidthDp)
                assertEquals(height, root.resources.configuration.screenHeightDp)
            }
            if (android.os.Build.VERSION.SDK_INT >= 30) {
                for (manager in listOf(activity.windowManager, requireNotNull(panel.window).windowManager)) {
                    assertEquals(Rect(0, 0, width, height), manager.currentWindowMetrics.bounds)
                }
            }
        }
        assertWindowGeometry(originalActivity, originalDialog, 360, 640)
        val originalName = editor(originalDialog)
        val nameSizeSp = generateSequence(originalName.parent) { it.parent }
            .filterIsInstance<SyncRows>().first().theme.appearance.joinedFields.fieldStyle.editorStyle.textStyle.sizeSp
        val expectedEditorSize = with(smallthingz.ui.unit.Density(originalName.context)) { nameSizeSp.sp.toPx() }
        assertEquals("Original Name uses the configured text scale", expectedEditorSize, originalName.textSize, .01f)
        val originalEditorTextSize = originalName.textSize
        fun assertNameFitsBody(panel: Dialog, name: EditText) {
            val field = generateSequence(name.parent) { it.parent }
                .filterIsInstance<smallthingz.ui.components.NativeLabeledTextField>().first()
            val body = generateSequence(field.parent) { it.parent }
                .filterIsInstance<android.widget.ScrollView>().first()
            await("Name and body finish natural layout at fontScale=$fontScale") {
                field.isLaidOut && !field.isLayoutRequested && !name.isLayoutRequested && !body.isLayoutRequested
            }
            val bodyBounds = Rect()
            assertTrue(body.getGlobalVisibleRect(bodyBounds))
            for (control in listOf(field, name)) {
                val bounds = Rect()
                val shown = control.isShown && control.getGlobalVisibleRect(bounds)
                val geometry = "${control.javaClass.simpleName} ${control.width}x${control.height}, visible=$bounds, " +
                    "body=${body.width}x${body.height}:$bodyBounds, scroll=${body.scrollY}, " +
                    "dialog=${panel.decor.width}x${panel.decor.height}, fontScale=$fontScale"
                assertTrue("The measured Name control must fit its body viewport: $geometry",
                    control.width <= body.width && control.height <= body.height)
                assertTrue("Focused Name must be fully visible without a reveal: $geometry",
                    shown && bounds.width() == control.width && bounds.height() == control.height && bodyBounds.contains(bounds))
            }
        }
        assertTrue(mode(originalDialog, SyncMode.SendOnly).performClick())
        await("Original draft mode") { mode(originalDialog, SyncMode.SendOnly).isChecked }
        assertTrue(originalName.requestFocusFromTouch())
        await("Original draft editing ownership") {
            originalName.hasWindowFocus() && !originalName.isInTouchMode &&
                originalDialog.decor.findFocus() === originalName
        }
        val input = requireNotNull(originalName.onCreateInputConnection(android.view.inputmethod.EditorInfo()))
        assertTrue(input.commitText("Family archive", 1))
        originalName.setSelection(7, 14)
        assertEquals("Family archive", originalName.text.toString())
        assertEquals(7, originalName.selectionStart)
        assertEquals(14, originalName.selectionEnd)
        if (fontScale > 1f) assertNameFitsBody(originalDialog, originalName)
        assertNull(shadowOf(originalActivity).nextStartedActivityForResult)

        val currentInsets = requireNotNull(originalDialog.decor.rootWindowInsets)
        val bottom = maxOf(currentInsets.systemWindowInsetBottom, currentInsets.stableInsetBottom) + 160
        @Suppress("DEPRECATION")
        val editingInsets = if (android.os.Build.VERSION.SDK_INT >= 30) {
            WindowInsets.Builder(currentInsets).setInsets(WindowInsets.Type.ime(), Insets.of(0, 0, 0, bottom))
                .setVisible(WindowInsets.Type.ime(), true).build()
        } else currentInsets.replaceSystemWindowInsets(currentInsets.systemWindowInsetLeft,
            currentInsets.systemWindowInsetTop, currentInsets.systemWindowInsetRight, bottom)
        val modeledRoot = DialogRootInsetsShadow.model(originalDialog.decor, editingInsets)
        try {
            assertTrue(androidx.core.view.ViewCompat.getRootWindowInsets(originalName)?.isVisible(
                androidx.core.view.WindowInsetsCompat.Type.ime()) == true)
            val previousConfiguration = Configuration(originalActivity.resources.configuration)
            val next = Configuration(previousConfiguration).apply {
                orientation = Configuration.ORIENTATION_LANDSCAPE
                screenWidthDp = 640
                screenHeightDp = 360
                smallestScreenWidthDp = 360
            }
            val metrics = android.util.DisplayMetrics().apply {
                setTo(originalActivity.resources.displayMetrics)
                widthPixels = 640
                heightPixels = 360
            }
            org.robolectric.android.Bootstrap.applyQualifiers("+w640dp-h360dp-land-mdpi",
                RuntimeEnvironment.getApiLevel(), next, metrics)
            assertEquals(previousConfiguration.fontScale, next.fontScale, 0f)
            assertEquals(360, next.smallestScreenWidthDp)
            val changed = previousConfiguration.diff(next)
            assertTrue(changed and ActivityInfo.CONFIG_ORIENTATION != 0)
            assertTrue(changed and ActivityInfo.CONFIG_SCREEN_SIZE != 0)
            // Update the display used by WindowManager as well as Activity resources. Merely
            // changing the orientation flag would retain a tall portrait dialog viewport.
            org.robolectric.shadows.ShadowDisplayManager.changeDisplay(0, "w640dp-h360dp-land-mdpi")
            try {
                host.configurationChange(next, metrics, changed).visible()
            } finally {
                if (originalActivity.lifecycle.currentState == androidx.lifecycle.Lifecycle.State.DESTROYED &&
                    originalDecor.isAttachedToWindow) {
                    originalActivity.windowManager.removeViewImmediate(originalDecor)
                }
            }
        } finally { DialogRootInsetsShadow.remove(modeledRoot) }

        val replacement = host.get()
        val restored = dialog()
        assertNotSame(originalActivity, replacement)
        assertEquals(androidx.lifecycle.Lifecycle.State.DESTROYED, originalActivity.lifecycle.currentState)
        assertFalse(originalDecor.isAttachedToWindow)
        assertNotSame(originalDialog, restored)
        assertFalse(originalDialog.isShowing)
        assertFalse(originalName.isAttachedToWindow)
        assertEquals(Configuration.ORIENTATION_LANDSCAPE, replacement.resources.configuration.orientation)
        assertEquals(640, replacement.resources.configuration.screenWidthDp)
        assertEquals(360, replacement.resources.configuration.screenHeightDp)
        assertEquals(640, replacement.resources.displayMetrics.widthPixels)
        assertEquals(360, replacement.resources.displayMetrics.heightPixels)
        await("Replacement Activity and dialog use the short landscape viewport") {
            replacement.window.decorView.width == 640 && replacement.window.decorView.height == 360 &&
                restored.decor.width == 640 && restored.decor.height in 1..360
        }
        restored.awaitSettledPanel()
        assertWindowGeometry(replacement, restored, 640, 360)
        val restoredName = editor(restored)
        assertEquals("Rotation retains the actual editor text size", originalEditorTextSize, restoredName.textSize, .01f)
        if (fontScale > 1f) assertNameFitsBody(restored, restoredName)
        fun fullyVisible(control: View): Rect {
            val rect = Rect()
            val visible = control.isShown && control.getGlobalVisibleRect(rect)
            assertTrue("Complete ${control.javaClass.simpleName} ${control.width}x${control.height} " +
                "at fontScale=$fontScale in 640x360: $rect",
                visible &&
                    rect.width() == control.width && rect.height() == control.height &&
                    rect.left >= 0 && rect.top >= 0 && rect.right <= 640 && rect.bottom <= 360)
            return rect
        }
        fullyVisible(generateSequence(restoredName.parent) { it.parent }
            .filterIsInstance<smallthingz.ui.components.NativeLabeledTextField>().first())
        val nameBounds = fullyVisible(restoredName)
        val cancelBounds = fullyVisible(requireNotNull(button(restored.decor, "Cancel")))
        val chooseBounds = fullyVisible(requireNotNull(button(restored.decor, "Choose folder")))
        assertFalse(Rect.intersects(cancelBounds, chooseBounds))
        assertFalse(Rect.intersects(nameBounds, cancelBounds))
        assertFalse(Rect.intersects(nameBounds, chooseBounds))
        assertEquals("Family archive", restoredName.text.toString())
        assertTrue(mode(restored, SyncMode.SendOnly).isChecked)
        assertEquals(7, minOf(restoredName.selectionStart, restoredName.selectionEnd))
        assertEquals(14, maxOf(restoredName.selectionStart, restoredName.selectionEnd))
        assertTrue(restoredName.hasWindowFocus())
        assertSame(restoredName, restored.decor.findFocus())
        // Touch mode belongs to the system and may change when the display is reconfigured.
        // The app must restore editing in either mode, without another tap or focus request.
        // Public editing input, with no replacement tap, focus or selection assignment.
        val replacementInput = requireNotNull(restoredName.onCreateInputConnection(android.view.inputmethod.EditorInfo()))
        assertTrue(replacementInput.commitText("notes", 1))
        assertEquals("Family notes", restoredName.text.toString())
        assertEquals(12, restoredName.selectionStart)
        assertEquals(12, restoredName.selectionEnd)
        assertNull(shadowOf(replacement).nextStartedActivityForResult)
        if (fontScale > 1f) {
            val body = generateSequence(restoredName.parent) { it.parent }
                .filterIsInstance<android.widget.ScrollView>().first()
            val selected = mode(restored, SyncMode.SendOnly)
            val style = selected.choiceStyle
            val sizeSp = (style.selectedTextStyle ?: style.textStyle)?.sizeSp ?: style.textSizeSp
            val expectedTextSize = with(smallthingz.ui.unit.Density(selected.context)) { sizeSp.sp.toPx() }
            assertEquals("The actual mode text uses the enlarged font", expectedTextSize, selected.textSize, .01f)
            assertTrue("Large text must grow beyond its unscaled size", selected.textSize > sizeSp)
            assertTrue("Large-text draft exercises an overflowing body", body.canScrollVertically(1))
            val beforeScroll = body.scrollY
            assertTrue(body.performAccessibilityAction(
                android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, null))
            await("Accessibility scrolling advances the large-text body") {
                body.computeScroll()
                body.scrollY > beforeScroll
            }
            // Finish the public paging animation before revealing a specific control. Page
            // offsets alone need not align a child fully with the viewport.
            val scrollSettledAt = android.os.SystemClock.uptimeMillis() + 400
            await("Accessibility page animation settles") {
                body.computeScroll()
                android.os.SystemClock.uptimeMillis() >= scrollSettledAt
            }
            // Exercise both choices, ending on the non-default one so reopening still proves
            // that Cancel discarded the selected mode as well as the edited name.
            for (choice in listOf(SyncMode.SendReceive, SyncMode.SendOnly)) {
                val target = mode(restored, choice)
                assertTrue("The mode target must fit the measured body viewport",
                    target.height <= body.height && target.width <= body.width)
                fun targetIsVisible(): Boolean {
                    val bounds = Rect()
                    return target.isShown && target.getGlobalVisibleRect(bounds) &&
                        bounds.width() == target.width && bounds.height() == target.height
                }
                if (!targetIsVisible()) {
                    assertTrue("Offscreen mode exposes the standard accessibility reveal action",
                        target.performAccessibilityAction(
                            android.view.accessibility.AccessibilityNodeInfo.AccessibilityAction.ACTION_SHOW_ON_SCREEN.id, null))
                }
                await("The full mode control is reachable at large text") { targetIsVisible() }
                val revealSettledAt = android.os.SystemClock.uptimeMillis() + 400
                await("Accessibility reveal animation settles") {
                    body.computeScroll()
                    android.os.SystemClock.uptimeMillis() >= revealSettledAt
                }
                val finalOffset = body.scrollY
                val stableAt = android.os.SystemClock.uptimeMillis() + 32
                await("Revealed mode remains stable after animation") {
                    body.computeScroll()
                    android.os.SystemClock.uptimeMillis() >= stableAt
                }
                assertEquals("A finished page animation must not move the revealed target", finalOffset, body.scrollY)
                fullyVisible(target)
                fullyVisible(requireNotNull(button(restored.decor, "Cancel")))
                fullyVisible(requireNotNull(button(restored.decor, "Choose folder")))
                assertTrue(target.performClick())
                await("Reachable mode accepts activation") { mode(restored, choice).isChecked }
                assertFalse(mode(restored, if (choice == SyncMode.SendOnly) SyncMode.SendReceive else SyncMode.SendOnly).isChecked)
                assertEquals("Changing a reachable choice retains the edited name", "Family notes", editor(restored).text.toString())
            }
            assertTrue(SyncRepository(app).sets().isEmpty())
            assertFalse(PendingFolderPicker(prefs).hasPending())
            assertNull(shadowOf(replacement).nextStartedActivityForResult)
        }
        click(restored.decor, "Cancel")
        await("Cancel closes the landscape draft") { !restored.isShowing }
        host.focusAttachedWindow()
        click(replacement.window.decorView, "Add folder")
        val fresh = dialog()
        fresh.awaitSettledPanel()
        assertEquals("", editor(fresh).text.toString())
        assertTrue(mode(fresh, SyncMode.SendReceive).isChecked)
        assertTrue(SyncRepository(app).sets().isEmpty())
        assertFalse(PendingFolderPicker(prefs).hasPending())
        assertNull(shadowOf(replacement).nextStartedActivityForResult)
        click(fresh.decor, "Cancel")
        await("Fresh landscape draft closes") { !fresh.isShowing }
    }

    @Test fun floatingPredictiveCommitStateExcludesGestureAndCancellationReturn() {
        val motion = smallthingz.ui.components.NativeFloatingPredictiveMotion(animateCancellation = true)
        assertFalse(motion.isCommitted)
        motion.started()
        motion.progressed(0.65f)
        assertTrue(motion.active)
        assertFalse(motion.isCommitted)
        motion.cancelled()
        assertTrue("Cancellation really has a pending return animation", motion.hasContinuation)
        assertFalse("A cancellation return must remain restorable", motion.isCommitted)
        assertFalse(motion.frame(0L, 1f))
        assertFalse(motion.frame(80_000_000L, 1f))
        assertTrue(motion.hasContinuation)
        assertFalse(motion.isCommitted)
        assertFalse(motion.frame(160_000_000L, 1f))
        assertFalse(motion.hasContinuation)
        assertFalse(motion.isCommitted)
        assertFalse("Ordinary Back still requires its commit animation", motion.ordinaryBack())
        assertTrue("Accepted commit is observable before its first frame", motion.isCommitted)
        assertFalse(motion.frame(200_000_000L, 1f))
        assertTrue(motion.frame(420_000_000L, 1f))
        assertTrue(motion.commitCompleted)
        assertTrue(motion.isCommitted)
        motion.finishCommitCallback()
        motion.started()
        assertFalse("A new uncommitted gesture is not the previous commit", motion.isCommitted)
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-notnight-mdpi")
    fun floatingDialogDismissalStatePreservesUncommittedBackAndDefersCallbacks() {
        val host = standalone()
        click(host.get().window.decorView, "Add folder")
        val open = dialog() as smallthingz.ui.components.NativeFloatingDialog
        open.awaitSettledPanel()
        editor(open).setText("Keep until accepted close")
        assertFalse(open.isDismissalRequested)
        val dispatcher = open.onBackPressedDispatcher
        dispatcher.dispatchOnBackStarted(androidx.activity.BackEventCompat(0f, 0f, 0f,
            androidx.activity.BackEventCompat.EDGE_LEFT))
        dispatcher.dispatchOnBackProgressed(androidx.activity.BackEventCompat(0f, 0f, 0.65f,
            androidx.activity.BackEventCompat.EDGE_LEFT))
        assertFalse("In-progress predictive Back is not a close", open.isDismissalRequested)
        dispatcher.dispatchOnBackCancelled()
        assertFalse("The cancellation-return interval is not a close", open.isDismissalRequested)
        assertTrue(open.isShowing && open.decor.isAttachedToWindow)
        assertEquals("Keep until accepted close", editor(open).text.toString())
        dispatcher.onBackPressed()
        assertTrue("Committed Back is observable without a frame", open.isDismissalRequested)
        assertTrue("The owner callback still waits for animation", open.isShowing && open.decor.isAttachedToWindow)
        await("Committed Back still delivers the owner callback") { !open.isShowing }
        host.focusAttachedWindow()
        click(host.get().window.decorView, "Add folder")
        val fresh = dialog() as smallthingz.ui.components.NativeFloatingDialog
        fresh.awaitSettledPanel()
        assertEquals("", editor(fresh).text.toString())
        assertFalse(fresh.isDismissalRequested)
        fresh.requestDismiss()
        assertTrue("The visibility-exit path reports accepted dismissal too", fresh.isDismissalRequested)
        assertTrue("Visibility exit is still animated", fresh.isShowing && fresh.decor.isAttachedToWindow)
        await("Visibility exit still delivers its owner callback") { !fresh.isShowing }
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-notnight-mdpi")
    fun backBeforeExitFrameDoesNotRestoreCanceledAddDraft() {
        val host = standalone()
        val originalActivity = host.get()
        val originalDecor = originalActivity.window.decorView
        await("Original portrait Activity and Add action are ready") {
            originalDecor.isAttachedToWindow && originalDecor.hasWindowFocus() &&
                originalDecor.isLaidOut && !originalDecor.isLayoutRequested &&
                originalDecor.width == 360 && originalDecor.height == 640 &&
                button(originalDecor, "Add folder") != null
        }
        val originalWidth = originalDecor.width
        val originalHeight = originalDecor.height
        val hadFoldersPreference = prefs.contains("sets")
        val originalFolders = prefs.getString("sets", null)
        assertTrue("Fixture starts without local folders",
            originalFolders == null || JSONArray(originalFolders).length() == 0)
        assertFalse(PendingFolderPicker(prefs).hasPending())
        assertNull(shadowOf(originalActivity).nextStartedActivityForResult)

        click(originalDecor, "Add folder")
        val original = dialog()
        original.awaitSettledPanel()
        assertTrue(original is smallthingz.ui.components.NativeFloatingDialog)
        assertEquals(originalWidth, original.decor.width)
        assertTrue(original.decor.height in 1..originalHeight)
        assertNotNull(text(original.decor, "New sync space"))
        val name = editor(original)
        assertEquals("", name.text.toString())
        assertTrue(name.requestFocus())
        val typedName = "Canceled local notes"
        val input = requireNotNull(name.onCreateInputConnection(android.view.inputmethod.EditorInfo()))
        assertTrue("The real editor accepts local text", input.commitText(typedName, 1))
        val nameBounds = Rect()
        await("Typed draft is visible, focused and ready for dialog Back") {
            original.decor.hasWindowFocus() && name.isAttachedToWindow && name.isShown && name.isEnabled &&
                name.hasFocus() && name.text.toString() == typedName &&
                name.selectionStart == typedName.length && name.selectionEnd == typedName.length &&
                name.getGlobalVisibleRect(nameBounds) && nameBounds.width() == name.width &&
                nameBounds.height() == name.height && button(original.decor, "Cancel") != null &&
                button(original.decor, "Choose folder") != null
        }
        original.awaitSettledPanel()
        assertTrue((original as ComponentDialog).onBackPressedDispatcher.hasEnabledCallbacks())
        assertTrue(org.robolectric.shadows.ShadowChoreographer.isPaused())
        assertEquals(java.time.Duration.ofMillis(16),
            org.robolectric.shadows.ShadowChoreographer.getFrameDelay())

        // A real unhandled configuration change replaces the Activity at the same viewport.
        // Prepare it before Back; the accepted input -> retirement edge must not pump a frame.
        val previous = Configuration(originalActivity.resources.configuration)
        val next = Configuration(previous).apply {
            hardKeyboardHidden = if (hardKeyboardHidden == Configuration.HARDKEYBOARDHIDDEN_YES)
                Configuration.HARDKEYBOARDHIDDEN_NO else Configuration.HARDKEYBOARDHIDDEN_YES
        }
        val changes = previous.diff(next)
        assertEquals(ActivityInfo.CONFIG_KEYBOARD_HIDDEN, changes)
        val metrics = android.util.DisplayMetrics().apply { setTo(originalActivity.resources.displayMetrics) }
        val choreographer = android.view.Choreographer.getInstance()
        var observedFrames = 0
        var framesAtRetirement: Int? = null
        var uptimeAtRetirement: Long? = null
        val frameWitness = android.view.Choreographer.FrameCallback { observedFrames++ }
        val retirementWitness = androidx.lifecycle.LifecycleEventObserver { _, event ->
            if (event == androidx.lifecycle.Lifecycle.Event.ON_DESTROY) {
                framesAtRetirement = observedFrames
                uptimeAtRetirement = android.os.SystemClock.uptimeMillis()
            }
        }
        originalActivity.lifecycle.addObserver(retirementWitness)
        choreographer.postFrameCallback(frameWitness)
        val inputTime = android.os.SystemClock.uptimeMillis()
        try {
            assertTrue("Original dialog still owns the input window", original.decor.hasWindowFocus())
            assertSame("The typed editor still owns focus", name, original.decor.findFocus())
            val down = android.view.KeyEvent(inputTime, inputTime, android.view.KeyEvent.ACTION_DOWN,
                android.view.KeyEvent.KEYCODE_BACK, 0)
            val up = android.view.KeyEvent(inputTime, inputTime, android.view.KeyEvent.ACTION_UP,
                android.view.KeyEvent.KEYCODE_BACK, 0)
            assertTrue("Dialog must consume the one Back press", original.dispatchKeyEvent(down))
            assertTrue("Dialog must consume the one Back release", original.dispatchKeyEvent(up))
            assertTrue("Framework, not the test, must mark Back as tracked", up.isTracking)
            assertFalse("Back must not be canceled", up.isCanceled)
            assertTrue("Accepted Back still owns an attached animated window", original.isShowing &&
                original.decor.isAttachedToWindow && original.decor.windowToken != null)
            assertSame(originalActivity, host.get())
            assertEquals("No frame may run before recreation starts", 0, observedFrames)
            assertEquals(inputTime, android.os.SystemClock.uptimeMillis())
            // No await, idle, extra input, manual dismissal or animation advance on this edge.
            host.configurationChange(next, metrics, changes).visible()
        } finally {
            choreographer.removeFrameCallback(frameWitness)
            originalActivity.lifecycle.removeObserver(retirementWitness)
        }
        assertEquals("The old Activity retires before any next frame", 0, framesAtRetirement)
        assertEquals("No animation time elapsed before retirement", inputTime, uptimeAtRetirement)
        val replacement = host.get()
        assertNotSame(originalActivity, replacement)
        assertEquals(androidx.lifecycle.Lifecycle.State.DESTROYED, originalActivity.lifecycle.currentState)
        assertEquals(androidx.lifecycle.Lifecycle.State.RESUMED, replacement.lifecycle.currentState)
        assertFalse("Original dialog retired with its Activity", original.isShowing)
        assertFalse(original.decor.isAttachedToWindow)
        assertEquals(next.hardKeyboardHidden, replacement.resources.configuration.hardKeyboardHidden)
        val replacementDecor = replacement.window.decorView
        var replacementFrameObserved = false
        replacementDecor.postOnAnimation { replacementFrameObserved = true }
        await("Replacement page has naturally rendered at the unchanged viewport") {
            replacementFrameObserved && replacementDecor.isAttachedToWindow && replacementDecor.isLaidOut &&
                !replacementDecor.isLayoutRequested && replacementDecor.width == originalWidth &&
                replacementDecor.height == originalHeight && button(replacementDecor, "Add folder") != null
        }
        // Do not focus the replacement page or wait for absence: either could obscure the oracle.
        assertFalse("Accepted Back must not restore the canceled Add route after Activity replacement",
            ShadowDialog.getShownDialogs().any { it.isShowing && text(it.decor, "New sync space") != null })
        assertNull(text(replacementDecor, typedName))
        assertEquals(hadFoldersPreference, prefs.contains("sets"))
        assertEquals(originalFolders, prefs.getString("sets", null))
        assertFalse(PendingFolderPicker(prefs).hasPending())
        assertNull(shadowOf(replacement).nextStartedActivityForResult)

        host.focusAttachedWindow()
        click(replacementDecor, "Add folder")
        val fresh = dialog()
        fresh.awaitSettledPanel()
        assertNotSame(original, fresh)
        assertNotSame(name, editor(fresh))
        assertEquals("Fresh Add must start with an empty name", "", editor(fresh).text.toString())
        assertTrue(mode(fresh, SyncMode.SendReceive).isChecked)
        assertEquals(originalFolders, prefs.getString("sets", null))
        assertFalse(PendingFolderPicker(prefs).hasPending())
        assertNull(shadowOf(replacement).nextStartedActivityForResult)
        click(fresh.decor, "Cancel")
        await("Fresh draft closes through its public Cancel action") { !fresh.isShowing }
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-mdpi")
    fun backBeforeExitFrameDoesNotRestoreCanceledModeDraft() =
        assertModeDraftRecreationWithoutSave(backBeforeReplacement = true)

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-mdpi")
    fun openModeDraftSurvivesActivityRecreationUntilCancel() =
        assertModeDraftRecreationWithoutSave(backBeforeReplacement = false)

    private fun assertModeDraftRecreationWithoutSave(backBeforeReplacement: Boolean) {
        // Same paused local-folder fixture as configuredFolderKeepsItsControlsDuringModeChangeResumeAndPause.
        val set = JSONObject().put("id", "c".repeat(32)).put("name", "Local archive")
            .put("tree_uri", "content://test.documents/tree/root").put("group_ids", JSONArray())
            .put("account_id", TEST_SYNC_ACCOUNT).put("enabled", false)
            .put("mode", SyncMode.SendReceive.wireName)
        val storedFolders = JSONArray().put(set).toString()
        assertTrue(prefs.edit().putString("sets", storedFolders).commit())
        fun unchangedStoredMode() {
            assertEquals("Editing/canceling Mode must not save the local folder", storedFolders, prefs.getString("sets", null))
            assertEquals(SyncMode.SendReceive.wireName,
                JSONArray(requireNotNull(prefs.getString("sets", null))).getJSONObject(0).getString("mode"))
        }
        fun noPicker(activity: Activity) {
            assertFalse(PendingFolderPicker(prefs).hasPending())
            assertNull(shadowOf(activity).nextStartedActivityForResult)
        }
        fun admitted(view: View): Boolean {
            val bounds = Rect()
            return view.isAttachedToWindow && view.isShown && view.isEnabled && view.hasWindowFocus() &&
                view.width > 0 && view.height > 0 && view.isLaidOut && !view.isLayoutRequested &&
                view.getGlobalVisibleRect(bounds) && bounds.width() == view.width && bounds.height() == view.height &&
                generateSequence(view.parent) { it.parent }.filterIsInstance<View>()
                    .all { it.isLaidOut && !it.isLayoutRequested }
        }
        var modeEntry = 0
        fun openMode(root: View): Dialog {
            await("The loaded local folder must expose its saved Mode action") {
                button(root, "Sync mode: Send and receive") != null
            }
            val action = requireNotNull(button(root, "Sync mode: Send and receive"))
            await("The Mode action must finish layout before visibility/reveal admission") {
                action.isAttachedToWindow && action.isShown && action.isEnabled && action.hasWindowFocus() &&
                    action.width > 0 && action.height > 0 && action.isLaidOut && !action.isLayoutRequested &&
                    generateSequence(action.parent) { it.parent }.filterIsInstance<View>()
                        .all { it.isLaidOut && !it.isLayoutRequested }
            }
            val viewport = generateSequence(action.parent) { it.parent }
                .filterIsInstance<android.widget.ScrollView>().first()
            val content = viewport.getChildAt(0)
            modeEntry++
            val entry = "${if (backBeforeReplacement) "back" else "open"}-$modeEntry"
            fun windowRect(view: View) = Rect(0, 0, view.width, view.height).apply {
                val location = IntArray(2).also(view::getLocationInWindow)
                offset(location[0], location[1])
            }
            fun geometry(): String = generateSequence<View>(action) { it.parent as? View }.joinToString("\n") { view ->
                val visible = Rect()
                val hasVisibleRect = view.getGlobalVisibleRect(visible)
                "${view.javaClass.simpleName} window=${windowRect(view)} visible=$hasVisibleRect:$visible " +
                    "shown=${view.isShown} enabled=${view.isEnabled} attached=${view.isAttachedToWindow} " +
                    "windowFocus=${view.hasWindowFocus()} laidOut=${view.isLaidOut} pending=${view.isLayoutRequested} " +
                    "scrollY=${view.scrollY} padding=${view.paddingTop},${view.paddingBottom} " +
                    "scrollBack=${view.canScrollVertically(-1)} scrollForward=${view.canScrollVertically(1)}"
            }
            // Capture only inside the animation frame, including ScrollView's draw-time work.
            fun capture(stage: String) {
                val info = action.createAccessibilityNodeInfo()
                val actions = try { info?.actionList?.map { it.id } } finally { info?.recycle() }
                val detail = "R26 Mode entry $entry/$stage actionIds=$actions\n${geometry()}"
                println(detail)
                val directory = System.getProperty("centeral.test.uiCaptureDir") ?: return
                val output = java.io.File(directory).apply { check(isDirectory || mkdirs()) }
                java.io.File(output, "mode-entry-$entry-$stage.txt").writeText(detail)
                val bitmap = android.graphics.Bitmap.createBitmap(root.width, root.height,
                    android.graphics.Bitmap.Config.ARGB_8888)
                try {
                    root.draw(android.graphics.Canvas(bitmap))
                    java.io.File(output, "mode-entry-$entry-$stage.png").outputStream().use {
                        check(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                    }
                } finally { bitmap.recycle() }
            }
            fun settle(stage: String) {
                var previous: List<Int>? = null
                var stable = 0
                var completed = false
                val frame = object : Runnable {
                    override fun run() {
                        // Keep native animation time frame-locked, as in the qualified R24 fixture.
                        viewport.computeScroll()
                        val target = windowRect(action)
                        val visible = Rect().also { action.getGlobalVisibleRect(it) }
                        val current = listOf(root.width, root.height, viewport.width, viewport.height,
                            viewport.scrollY, content.height, target.left, target.top, target.right, target.bottom,
                            visible.left, visible.top, visible.right, visible.bottom)
                        val laidOut = (listOf(action) + generateSequence(action.parent) { it.parent }
                            .filterIsInstance<View>().toList()).all { it.isLaidOut && !it.isLayoutRequested }
                        stable = if (laidOut && current == previous) stable + 1 else 0
                        previous = current
                        if (stable >= 4) {
                            capture(stage)
                            completed = true
                        } else viewport.postOnAnimation(this)
                    }
                }
                viewport.postOnAnimation(frame)
                try {
                    await("Mode entry geometry must settle on natural animation frames: $entry/$stage") { completed }
                } finally {
                    viewport.removeCallbacks(frame)
                    if (!completed) println("R26 Mode entry did not settle: $entry/$stage\n${geometry()}")
                }
            }
            settle("before-scroll")
            var page = 0
            while (!admitted(action)) {
                // This button's merged accessibility delegate does not accept SHOW_ON_SCREEN.
                // Page its real workspace viewport instead, accepting only forward progress.
                val visibleViewport = Rect()
                assertTrue("Mode entry needs a visible scrolling viewport", viewport.getGlobalVisibleRect(visibleViewport))
                assertTrue("The clipped Mode control must lie below the viewport; inspect captured geometry otherwise",
                    windowRect(action).bottom > minOf(visibleViewport.bottom,
                        windowRect(viewport).bottom - viewport.paddingBottom))
                assertTrue("The Mode viewport must have forward overflow", viewport.canScrollVertically(1))
                val before = viewport.scrollY
                assertTrue("The Mode viewport accepts public accessibility paging",
                    viewport.performAccessibilityAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, null))
                settle("after-page-${++page}")
                assertTrue("Accepted Mode navigation must make actual forward progress", viewport.scrollY > before)
                assertSame("Mode navigation must retain the current action", action,
                    button(root, "Sync mode: Send and receive"))
            }
            await("The public Mode action must be fully visible and ready") { admitted(action) }
            assertTrue("Open Mode through its actual visible control", action.performClick())
            return dialog().also { it.awaitSettledPanel() }
        }

        val host = standalone()
        val originalActivity = host.get()
        val originalDecor = originalActivity.window.decorView
        await("Original portrait Activity and local folder are ready") {
            originalDecor.isAttachedToWindow && originalDecor.hasWindowFocus() &&
                originalDecor.isLaidOut && !originalDecor.isLayoutRequested &&
                originalDecor.width == 360 && originalDecor.height == 640 &&
                text(originalDecor, "Local archive") != null && button(originalDecor, "Details & sharing") != null
        }
        val width = originalDecor.width
        val height = originalDecor.height
        click(originalDecor, "Details & sharing")
        val original = openMode(originalDecor)
        val title = "Sync mode for Local archive"
        assertTrue(original is smallthingz.ui.components.NativeFloatingDialog)
        assertEquals(width, original.decor.width)
        assertTrue(original.decor.height in 1..height)
        assertNotNull(text(original.decor, title))
        assertTrue(mode(original, SyncMode.SendReceive).isChecked)
        val sendOnly = mode(original, SyncMode.SendOnly)
        await("Mode selection and both footer actions must be fully visible") {
            admitted(sendOnly) && button(original.decor, "Cancel")?.let(::admitted) == true &&
                button(original.decor, "Save mode")?.let(::admitted) == true
        }
        assertTrue(sendOnly.performClick())
        await("The unsaved Mode draft must retain its selected chip") {
            sendOnly.isChecked && !mode(original, SyncMode.SendReceive).isChecked && admitted(sendOnly)
        }
        original.awaitSettledPanel()
        unchangedStoredMode()
        noPicker(originalActivity)
        assertTrue((original as ComponentDialog).onBackPressedDispatcher.hasEnabledCallbacks())
        assertTrue(org.robolectric.shadows.ShadowChoreographer.isPaused())
        assertEquals(java.time.Duration.ofMillis(16), org.robolectric.shadows.ShadowChoreographer.getFrameDelay())

        // Reuse R17's real, unhandled configuration replacement without changing the viewport.
        val previous = Configuration(originalActivity.resources.configuration)
        val next = Configuration(previous).apply {
            hardKeyboardHidden = if (hardKeyboardHidden == Configuration.HARDKEYBOARDHIDDEN_YES)
                Configuration.HARDKEYBOARDHIDDEN_NO else Configuration.HARDKEYBOARDHIDDEN_YES
        }
        val changes = previous.diff(next)
        assertEquals(ActivityInfo.CONFIG_KEYBOARD_HIDDEN, changes)
        val metrics = android.util.DisplayMetrics().apply { setTo(originalActivity.resources.displayMetrics) }
        val choreographer = android.view.Choreographer.getInstance()
        var observedFrames = 0
        var framesAtRetirement: Int? = null
        var uptimeAtRetirement: Long? = null
        val frameWitness = android.view.Choreographer.FrameCallback { observedFrames++ }
        val retirementWitness = androidx.lifecycle.LifecycleEventObserver { _, event ->
            if (event == androidx.lifecycle.Lifecycle.Event.ON_DESTROY) {
                framesAtRetirement = observedFrames
                uptimeAtRetirement = android.os.SystemClock.uptimeMillis()
            }
        }
        originalActivity.lifecycle.addObserver(retirementWitness)
        choreographer.postFrameCallback(frameWitness)
        val edgeTime = android.os.SystemClock.uptimeMillis()
        try {
            assertTrue("Original Mode dialog owns the input window", original.decor.hasWindowFocus())
            if (backBeforeReplacement) {
                val down = android.view.KeyEvent(edgeTime, edgeTime, android.view.KeyEvent.ACTION_DOWN,
                    android.view.KeyEvent.KEYCODE_BACK, 0)
                val up = android.view.KeyEvent(edgeTime, edgeTime, android.view.KeyEvent.ACTION_UP,
                    android.view.KeyEvent.KEYCODE_BACK, 0)
                assertTrue("Mode dialog must consume the one Back press", original.dispatchKeyEvent(down))
                assertTrue("Mode dialog must consume the one Back release", original.dispatchKeyEvent(up))
                assertTrue("Framework, not the test, must track Back", up.isTracking)
                assertFalse("Back must not be canceled", up.isCanceled)
            }
            assertTrue("Mode window must still be attached at the replacement edge", original.isShowing &&
                original.decor.isAttachedToWindow && original.decor.windowToken != null)
            assertSame(originalActivity, host.get())
            assertEquals("No frame may run before recreation starts", 0, observedFrames)
            assertEquals(edgeTime, android.os.SystemClock.uptimeMillis())
            // No await, idle, dismissal, extra input or animation advance on this edge.
            host.configurationChange(next, metrics, changes).visible()
        } finally {
            choreographer.removeFrameCallback(frameWitness)
            originalActivity.lifecycle.removeObserver(retirementWitness)
        }
        assertEquals("Old Activity retires before the next frame", 0, framesAtRetirement)
        assertEquals("No animation time elapses before retirement", edgeTime, uptimeAtRetirement)
        val replacement = host.get()
        assertNotSame(originalActivity, replacement)
        assertEquals(androidx.lifecycle.Lifecycle.State.DESTROYED, originalActivity.lifecycle.currentState)
        assertEquals(androidx.lifecycle.Lifecycle.State.RESUMED, replacement.lifecycle.currentState)
        assertFalse(original.isShowing)
        assertFalse(original.decor.isAttachedToWindow)
        assertEquals(next.hardKeyboardHidden, replacement.resources.configuration.hardKeyboardHidden)
        val replacementDecor = replacement.window.decorView
        var replacementFrameObserved = false
        replacementDecor.postOnAnimation { replacementFrameObserved = true }
        await("Replacement must naturally render the same loaded folder and saved Mode action") {
            replacementFrameObserved && replacementDecor.isAttachedToWindow && replacementDecor.isLaidOut &&
                !replacementDecor.isLayoutRequested && replacementDecor.width == width && replacementDecor.height == height &&
                text(replacementDecor, "Local archive") != null && button(replacementDecor, "Sync mode: Send and receive") != null
        }
        unchangedStoredMode()
        noPicker(replacement)
        if (backBeforeReplacement) {
            // Do not focus the page, wait for absence or issue another input before this oracle.
            assertFalse("Accepted Back must not restore the canceled Mode route after Activity replacement",
                ShadowDialog.getShownDialogs().any { it.isShowing && text(it.decor, title) != null })
        } else {
            val retained = dialog()
            retained.awaitSettledPanel()
            assertNotSame(original, retained)
            assertEquals(listOf(retained), ShadowDialog.getShownDialogs().filter { it.isShowing })
            assertNotNull(text(retained.decor, title))
            assertTrue("An open Mode draft must retain its unsaved choice", mode(retained, SyncMode.SendOnly).isChecked)
            assertFalse(mode(retained, SyncMode.SendReceive).isChecked)
            assertEquals(width, retained.decor.width)
            assertTrue(retained.decor.height in 1..height)
            click(retained.decor, "Cancel")
            await("The retained Mode draft closes through public Cancel") { !retained.isShowing }
        }
        host.focusAttachedWindow()
        val fresh = openMode(replacementDecor)
        assertNotSame(original, fresh)
        assertEquals(listOf(fresh), ShadowDialog.getShownDialogs().filter { it.isShowing })
        assertNotNull(text(fresh.decor, title))
        assertTrue("Reopened Mode starts from the unchanged saved value", mode(fresh, SyncMode.SendReceive).isChecked)
        assertFalse(mode(fresh, SyncMode.SendOnly).isChecked)
        unchangedStoredMode()
        noPicker(replacement)
        click(fresh.decor, "Cancel")
        await("Fresh Mode draft closes through public Cancel") { !fresh.isShowing }
        assertTrue(ShadowDialog.getShownDialogs().none { it.isShowing })
        unchangedStoredMode()
        noPicker(replacement)
    }

    @Test @Config(shadows = [DialogRootInsetsShadow::class])
    fun draftSelectionAndModeSurviveActivityRecreationAndBackClearsDraft() {
        val host = standalone()
        click(host.get().window.decorView, "Add folder")
        val before = dialog()
        val original = editor(before)
        original.setText("Family archive")
        original.setSelection(3, 9)
        assertTrue(mode(before, SyncMode.SendOnly).performClick())
        await("Send only was not published") { mode(before, SyncMode.SendOnly).isChecked }
        assertSame(original, editor(before))
        val oldActivity = host.get()
        assertTrue(original.requestFocus())
        original.setSelection(3, 9)
        val insets = android.view.WindowInsets.Builder(requireNotNull(before.decor.rootWindowInsets))
            .setInsets(android.view.WindowInsets.Type.ime(), android.graphics.Insets.of(0, 0, 0, 160))
            .setVisible(android.view.WindowInsets.Type.ime(), true).build()
        val modeledRoot = DialogRootInsetsShadow.model(before.decor, insets)
        try {
            host.configurationChange(Configuration(oldActivity.resources.configuration).apply {
                orientation = Configuration.ORIENTATION_LANDSCAPE
            }).visible()
        } finally {
            DialogRootInsetsShadow.remove(modeledRoot)
        }
        assertNotSame(oldActivity, host.get())
        val after = dialog()
        assertNotSame(before, after)
        assertFalse(before.isShowing)
        await("Restored editing focus unavailable") { editor(after).isEnabled && editor(after).hasFocus() }
        assertEquals("Family archive", editor(after).text.toString())
        assertEquals(3, editor(after).selectionStart)
        assertEquals(9, editor(after).selectionEnd)
        assertTrue(mode(after, SyncMode.SendOnly).isChecked)
        val retired = editor(after)
        (after as ComponentDialog).onBackPressedDispatcher.onBackPressed()
        await("Back did not dismiss draft") { !after.isShowing }
        click(host.get().window.decorView, "Add folder")
        val reopened = dialog()
        assertEquals("", editor(reopened).text.toString())
        assertTrue(mode(reopened, SyncMode.SendReceive).isChecked)
        assertFalse(PendingFolderPicker(prefs).hasPending())
        editor(reopened).setText("New draft")
        retired.setText("Late write from the dismissed dialog")
        rotate(host)
        assertEquals("New draft", editor(dialog()).text.toString())
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-notnight-mdpi")
    fun systemThemeRetainsTheOpenNameEditorUntilCancel() {
        val host = standalone()
        val activity = host.get()
        click(activity.window.decorView, "Add folder")
        val open = dialog()
        val name = editor(open)
        assertTrue(name.requestFocus())
        name.setText("Family archive")
        name.setSelection(9, 3)
        await("Initial selection frame") { true }
        assertEquals("Selection start before any configuration change", 9, name.selectionStart)
        assertEquals("Selection end before any configuration change", 3, name.selectionEnd)

        val bars = androidx.core.view.WindowCompat.getInsetsController(requireNotNull(open.window), open.decor)
        fun setNightMode(night: Boolean) {
            val original = activity.resources.configuration
            val next = Configuration(original).apply {
                uiMode = (uiMode and Configuration.UI_MODE_NIGHT_MASK.inv()) or
                    if (night) Configuration.UI_MODE_NIGHT_YES else Configuration.UI_MODE_NIGHT_NO
            }
            assertEquals(ActivityInfo.CONFIG_UI_MODE, original.diff(next))
            host.configurationChange(next, activity.resources.displayMetrics, ActivityInfo.CONFIG_UI_MODE)
            assertSame(activity, host.get())
            await("Open dialog did not apply the system theme") { bars.isAppearanceLightStatusBars == !night }
            assertTrue(open.isShowing)
            assertSame(open, ShadowDialog.getLatestDialog())
            assertSame(name, editor(open))
            assertTrue(name.hasFocus())
            assertEquals("Family archive", name.text.toString())
        }

        setNightMode(true)
        assertEquals(9, name.selectionStart)
        assertEquals(3, name.selectionEnd)
        name.setSelection(5)
        setNightMode(false)
        assertEquals(5, name.selectionStart)
        assertEquals(5, name.selectionEnd)

        click(open.decor, "Cancel")
        await("Cancel did not close the new-folder dialog") { !open.isShowing }
        host.focusAttachedWindow()
        click(activity.window.decorView, "Add folder")
        val reopened = dialog()
        assertNotSame(open, reopened)
        val freshName = editor(reopened)
        assertEquals("", freshName.text.toString())
        assertEquals(0, freshName.selectionStart)
        assertEquals(0, freshName.selectionEnd)
        assertFalse(freshName.hasFocus())
    }

    @Test @Config(sdk = [28])
    fun launcherOpensAndDismissesFolderDialogWithShortEdgeCutouts() {
        val launch = requireNotNull(app.packageManager.getLaunchIntentForPackage(app.packageName))
        assertEquals(Intent.ACTION_MAIN, launch.action)
        assertTrue(launch.hasCategory(Intent.CATEGORY_LAUNCHER))
        assertEquals(MainActivity::class.java.name, launch.component?.className)
        val activity = standalone(intent = launch).get()
        val page = activity.window.decorView
        click(page, "Add folder")
        val panel = dialog() as smallthingz.ui.components.NativeFloatingDialog
        assertEquals(android.view.WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES,
            requireNotNull(panel.window).attributes.layoutInDisplayCutoutMode)
        panel.awaitSettledPanel()

        fun assertVisible(view: View) {
            val bounds = Rect()
            assertTrue("${view.javaClass.simpleName} must be fully visible in New sync space",
                view.isShown && view.getGlobalVisibleRect(bounds) &&
                    bounds.width() == view.width && bounds.height() == view.height)
        }
        assertVisible(requireNotNull(text(panel.decor, "New sync space")))
        val name = editor(panel)
        assertVisible(name)
        assertTrue(name.isEnabled)
        name.setText("Offline folder")
        val choice = mode(panel, SyncMode.SendReceive)
        assertVisible(choice)
        assertTrue(choice.isChecked)
        assertVisible(requireNotNull(button(panel.decor, "Cancel")))

        panel.onBackPressedDispatcher.onBackPressed()
        await("Back did not return to the standalone folder page") {
            !panel.isShowing && !activity.isFinishing && button(page, "Add folder") != null
        }
        assertFalse(PendingFolderPicker(prefs).hasPending())
    }

    @Test fun availableReadOnlyFolderKeepsPublishingModesDisabledThroughRecreation() {
        val id = "e".repeat(32)
        val host = standalone {
            it.availableResources = syncFixtureResources(app, mapOf(id to "Family archive"))
            it.canWrite = false
        }
        click(host.get().window.decorView, "Set up folder Family archive")
        val first = dialog()
        assertTrue(mode(first, SyncMode.ReceiveOnly).isChecked)
        assertFalse(mode(first, SyncMode.SendOnly).isEnabled)
        assertFalse(mode(first, SyncMode.SendReceive).performClick())
        click(first.decor, "Folder details for Family archive")
        host.configurationChange(Configuration(host.get().resources.configuration).apply {
            orientation = Configuration.ORIENTATION_LANDSCAPE
        }).visible()
        val restored = dialog()
        assertFalse(first.isShowing)
        assertTrue(mode(restored, SyncMode.ReceiveOnly).isChecked)
        assertFalse(mode(restored, SyncMode.SendReceive).isEnabled)
        await("Expanded details did not restore the folder identity") {
            restored.decor.descendants().filterIsInstance<android.widget.TextView>().any { it.text.toString() == "Space ID: $id" }
        }
        await("Restored read-only chooser is not enabled") {
            button(restored.decor, "Choose local folder for Family archive") != null
        }
    }

    @Test @Config(qualifiers = "w900dp-h412dp-land-mdpi")
    fun readOnlyLandscapeNormalText() = landscapeSetup(1f)

    @Test @Config(qualifiers = "w900dp-h412dp-land-mdpi")
    fun readOnlyLandscapeLargeText() = landscapeSetup(2f)

    @Test @Config(sdk = [28, 35], qualifiers = "w900dp-h412dp-land-mdpi")
    fun newFolderDraftRestoresBodyScrollOnlyUntilDismissed() {
        val lastGroup = "Group ID: group-19"
        val host = standalone { provider ->
            val members = JSONArray().put(JSONObject().put("public_key", TEST_SYNC_ACCOUNT).put("role", "admin"))
            provider.groups = JSONArray().apply {
                repeat(20) { index ->
                    put(JSONObject().put("id", "group-$index").put("name", "Folder group $index").put("members", members))
                }
            }
        }
        fun openDraft(): Dialog {
            click(host.get().window.decorView, "Add folder")
            return dialog()
        }
        fun viewport(panel: Dialog): android.widget.ScrollView {
            await("The populated folder draft must lay out its group rows") {
                text(panel.decor, lastGroup)?.let { it.isLaidOut && !it.isLayoutRequested } == true
            }
            val row = requireNotNull(text(panel.decor, lastGroup))
            return generateSequence(row.parent) { it.parent }.filterIsInstance<android.widget.ScrollView>().first()
        }

        val first = openDraft()
        first.awaitSettledPanel()
        val body = viewport(first)
        await("Draft body must overflow") { body.canScrollVertically(1) }
        body.scrollTo(0, Int.MAX_VALUE / 2)
        val offset = body.scrollY
        assertTrue(offset > 0)

        // Exercise real Activity replacement without changing the viewport geometry.
        // ActivityController.recreate() focuses before this dialog host attaches.
        val previousActivity = host.get()
        host.configurationChange(Configuration(previousActivity.resources.configuration).apply {
            keyboardHidden = if (keyboardHidden == Configuration.KEYBOARDHIDDEN_YES)
                Configuration.KEYBOARDHIDDEN_NO else Configuration.KEYBOARDHIDDEN_YES
        }).visible()
        assertNotSame(previousActivity, host.get())
        val restored = dialog()
        assertFalse(first.isShowing)
        restored.awaitSettledPanel()
        val restoredBody = viewport(restored)
        await("Recreated draft lost body offset $offset") { restoredBody.scrollY == offset }
        click(restored.decor, "Cancel")
        await("Draft did not close") { !restored.isShowing }
        host.focusAttachedWindow()
        val fresh = openDraft()
        fresh.awaitSettledPanel()
        assertEquals(0, viewport(fresh).scrollY)
    }

    @Test @Config(sdk = [28, 35])
    fun acceptedCancelFocusSupersedesDeferredAddNameRestore() = checkDeferredAddNameFocus("cancel")

    @Test @Config(sdk = [28, 35])
    fun noNewInputPreservesDeferredAddNameRestore() = checkDeferredAddNameFocus("none")

    @Test @Config(sdk = [28, 35])
    fun rejectedDisabledActionPreservesDeferredAddNameRestore() = checkDeferredAddNameFocus("rejected")

    private fun checkDeferredAddNameFocus(input: String) {
        val activity = standalone().get()
        val savedName = "Family archive"
        val draft = SyncDrafts(Bundle().apply {
            putString("route", "add")
            putString("account", "test")
            putString("name", savedName)
            putInt("start", 3)
            putInt("end", 9)
            putString("new_space_name_editing_account", "test")
        })
        var activations = 0
        val panel = SyncNativeDialog("add:test", activity.window.decorView, false,
            com.smallthingz.centeralsync.ui.theme.SyncTheme(activity),
            { draft.editingAccount = null }, { activations++ }, draft.route)
        lateinit var name: SyncNameField
        fun bind(ready: Boolean) {
            panel.bind("New sync space", { activations++ }, true, true, {
                name = retain("name-field") {
                    SyncNameField(theme, draft, {
                        panel.cancelScrollRestore()
                        draft.editingAccount = null
                    }, {})
                }
                name.bind(ready, null)
                label("account", "Account ID: test", selectable = true)
            }, {
                actions("create", SyncAction("Cancel", click = { activations++ }),
                    SyncAction("Choose folder", ready, click = { activations++ }))
            })
        }
        fun admitted(view: View): Boolean {
            val bounds = Rect()
            return view.isAttachedToWindow && view.hasWindowFocus() && view.isShown &&
                view.isLaidOut && !view.isLayoutRequested && view.width > 0 && view.height > 0 &&
                view.getGlobalVisibleRect(bounds) && bounds.width() == view.width && bounds.height() == view.height &&
                generateSequence(view.parent) { it.parent }.filterIsInstance<View>()
                    .all { it.isLaidOut && !it.isLayoutRequested && it.isShown }
        }
        try {
            bind(ready = false)
            val window = dialog()
            window.awaitSettledPanel()
            val originalName = name
            val originalEditor = name.editor
            val cancel = requireNotNull(button(panel.footer, "Cancel"))
            val choose = panel.footer.descendants().filterIsInstance<NativeMaterialButtonView>()
                .single { it.contentDescription == "Choose folder" }
            val viewport = panel.body.parent as android.widget.ScrollView
            await("Disabled Name and enabled Cancel must have a current, visible dialog layout") {
                admitted(originalName) && admitted(cancel) && admitted(choose) &&
                    !originalEditor.isEnabled && cancel.isEnabled && !choose.isEnabled
            }
            // Initial neutral focus is fixture setup, not intervening user input.
            assertTrue(viewport.requestFocus())
            assertSame(viewport, window.decor.findFocus())
            assertNotSame(cancel, window.decor.findFocus())
            assertEquals(savedName, originalEditor.text.toString())
            assertEquals(3, originalEditor.selectionStart)
            assertEquals(9, originalEditor.selectionEnd)
            assertEquals("No pending body-scroll restoration is part of this fixture", 0, panel.bodyY)
            when (input) {
                "cancel" -> {
                    val info = requireNotNull(cancel.createAccessibilityNodeInfo())
                    try {
                        assertTrue("Cancel must advertise keyboard ACTION_FOCUS", info.actionList.any {
                            it.id == android.view.accessibility.AccessibilityNodeInfo.ACTION_FOCUS
                        })
                    } finally { info.recycle() }
                    assertTrue("Cancel must accept the public keyboard-focus action",
                        cancel.performAccessibilityAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_FOCUS, null))
                    assertSame("The accepted action must actually focus Cancel", cancel, window.decor.findFocus())
                }
                "rejected" -> {
                    assertFalse("The disabled chooser must reject keyboard focus",
                        choose.performAccessibilityAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_FOCUS, null))
                    assertSame("A rejected action must not move focus", viewport, window.decor.findFocus())
                }
                "none" -> Unit
                else -> error("Unknown fixture input $input")
            }
            // No click, key, touch, refocus or selection repair before or after this ready bind.
            bind(ready = true)
            assertSame(originalName, name)
            assertSame(originalEditor, name.editor)
            assertSame(cancel, button(panel.footer, "Cancel"))
            assertSame(window, ShadowDialog.getLatestDialog())
            await("The same Name and footer must finish their ready layout") {
                originalEditor.isEnabled && admitted(originalName) && admitted(cancel)
            }
            if (input == "cancel") {
                assertSame("Ready Name must not steal newer accepted Cancel keyboard focus", cancel, window.decor.findFocus())
                assertFalse(originalEditor.hasFocus())
            } else {
                assertSame("Without accepted newer input the saved Name focus must restore", originalEditor, window.decor.findFocus())
            }
            assertEquals(savedName, originalEditor.text.toString())
            assertEquals(3, originalEditor.selectionStart)
            assertEquals(9, originalEditor.selectionEnd)
            assertEquals("Focus actions must not activate Cancel or Choose folder", 0, activations)
            assertTrue(window.isShowing)
        } finally {
            panel.close()
        }
    }

    @Test @Config(sdk = [28, 35])
    fun completedScrollStillLetsCancelFocusSupersedeDeferredName() = checkCoexistingDraftRestores(scrollFirst = true)

    @Test @Config(sdk = [28, 35])
    fun restoredNameStillLetsChildRevealSupersedeDeferredScroll() = checkCoexistingDraftRestores(scrollFirst = false)

    private fun checkCoexistingDraftRestores(scrollFirst: Boolean) {
        val activity = standalone().get()
        val savedName = "Family archive"
        val draft = SyncDrafts(Bundle().apply {
            putString("route", "add")
            putString("account", "test")
            putString("name", savedName)
            putInt("start", 3)
            putInt("end", 9)
            putString("new_space_name_editing_account", "test")
        })
        var activations = 0
        val panel = SyncNativeDialog("add:test", activity.window.decorView, false,
            com.smallthingz.centeralsync.ui.theme.SyncTheme(activity),
            { draft.editingAccount = null }, { activations++ }, draft.route, 37)
        lateinit var name: SyncNameField
        lateinit var cancel: NativeMaterialButtonView
        lateinit var last: View
        val viewport = panel.body.parent as android.widget.ScrollView
        val delegates = linkedMapOf<View, androidx.core.view.AccessibilityDelegateCompat>()
        val importance = linkedMapOf<View, Int>()
        fun preserveDelegate(view: View) {
            if (view in delegates) return
            // Capture before observation starts. Compat may otherwise create a fresh wrapper
            // each time a native delegate is read; install this forwarding identity once.
            val value = view.importantForAccessibility
            val original = androidx.core.view.ViewCompat.getAccessibilityDelegate(view)
                ?: androidx.core.view.AccessibilityDelegateCompat()
            androidx.core.view.ViewCompat.setAccessibilityDelegate(view, original)
            view.importantForAccessibility = value
            delegates[view] = original
            importance[view] = value
        }
        preserveDelegate(viewport)
        fun bind(nameReady: Boolean, rowsReady: Boolean) {
            panel.bind("New sync space", { activations++ }, true, rowsReady, {
                name = retain("name-field") {
                    SyncNameField(theme, draft, {
                        panel.cancelScrollRestore()
                        draft.editingAccount = null
                    }, {})
                }
                preserveDelegate(name.editor)
                name.bind(nameReady, null)
                repeat(60) { index ->
                    val row = label("row-$index", "Folder option $index")
                    if (index == 59) {
                        last = row
                        preserveDelegate(row)
                    }
                }
            }, {
                // The same retained native action pair used by SyncRows.actions; capture
                // its real Cancel delegate before the dialog can observe its descendants.
                val pair = retain("pair:create") { SyncActionPair(theme) }
                pair.bind(SyncAction("Cancel", click = { activations++ }),
                    SyncAction("Choose folder", nameReady, click = { activations++ }), true)
                cancel = pair.descendants().filterIsInstance<NativeMaterialButtonView>()
                    .single { it.contentDescription == "Cancel" }
                preserveDelegate(cancel)
            })
        }
        fun fullyVisible(view: View): Boolean {
            val bounds = Rect()
            return view.isAttachedToWindow && view.hasWindowFocus() && view.isShown &&
                view.isLaidOut && !view.isLayoutRequested && view.width > 0 && view.height > 0 &&
                view.getGlobalVisibleRect(bounds) && bounds.width() == view.width && bounds.height() == view.height
        }
        fun settled(): Boolean = viewport.isLaidOut && !viewport.isLayoutRequested &&
            !panel.body.isLayoutRequested && !panel.footer.isLayoutRequested &&
            generateSequence(viewport.parent) { it.parent }.filterIsInstance<View>()
                .all { it.isLaidOut && !it.isLayoutRequested }
        fun originalDelegates(vararg views: View) {
            for (view in views) {
                assertSame("Retired restoration must return the captured delegate for ${view.javaClass.simpleName}",
                    delegates.getValue(view), androidx.core.view.ViewCompat.getAccessibilityDelegate(view))
                assertEquals("Retirement must preserve current accessibility importance",
                    importance.getValue(view), view.importantForAccessibility)
            }
        }
        var primaryFailure: Throwable? = null
        try {
            bind(nameReady = false, rowsReady = false)
            val window = dialog()
            window.awaitSettledPanel()
            val originalName = name
            val originalEditor = name.editor
            val originalCancel = cancel
            val originalLast = last
            await("Both restores need a naturally measured overflowing body and usable footer") {
                settled() && fullyVisible(name) && fullyVisible(cancel) && !name.editor.isEnabled &&
                    cancel.isEnabled && viewport.canScrollVertically(1)
            }
            assertFalse(last.getGlobalVisibleRect(Rect()))
            assertTrue(viewport.requestFocus())
            assertSame(viewport, window.decor.findFocus())
            assertEquals(0, viewport.scrollY)
            assertEquals(37, panel.bodyY)
            // A legitimate importance change made while restoration is pending must survive
            // retirement. AUTO and YES both preserve these controls' public accessibility.
            for (view in delegates.keys) {
                val changed = if (view.importantForAccessibility == View.IMPORTANT_FOR_ACCESSIBILITY_YES)
                    View.IMPORTANT_FOR_ACCESSIBILITY_AUTO else View.IMPORTANT_FOR_ACCESSIBILITY_YES
                view.importantForAccessibility = changed
                importance[view] = changed
            }
            if (scrollFirst) {
                bind(nameReady = false, rowsReady = true)
                await("Saved scroll must finish while Name remains disabled") {
                    settled() && viewport.scrollY == 37 && !originalEditor.isEnabled && fullyVisible(cancel)
                }
                assertNotSame(cancel, window.decor.findFocus())
                assertTrue("The visible Cancel must accept keyboard ACTION_FOCUS after scroll restoration",
                    cancel.performAccessibilityAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_FOCUS, null))
                assertSame(cancel, window.decor.findFocus())
                originalDelegates(*delegates.keys.toTypedArray())
                bind(nameReady = true, rowsReady = true)
                await("The ready Name bind must finish without moving the newer visible Cancel focus") {
                    settled() && originalEditor.isEnabled && fullyVisible(cancel)
                }
                assertSame("Completing scroll must not end protection of newer Cancel keyboard focus",
                    cancel, window.decor.findFocus())
                assertFalse(originalEditor.hasFocus())
            } else {
                bind(nameReady = true, rowsReady = false)
                await("Saved Name focus must restore visibly while the saved scroll is still deferred") {
                    settled() && originalEditor.isEnabled && originalEditor.hasFocus() && fullyVisible(name)
                }
                assertSame(originalEditor, window.decor.findFocus())
                assertEquals(0, viewport.scrollY)
                assertEquals(37, panel.bodyY)
                originalDelegates(cancel, viewport)
                assertFalse(last.getGlobalVisibleRect(Rect()))
                assertTrue("The offscreen child must accept a real public reveal after Name restoration",
                    last.performAccessibilityAction(android.R.id.accessibilityActionShowOnScreen, null))
                val userY = viewport.scrollY
                assertTrue("Accepted reveal must actually replace the old scroll position", userY > 37)
                assertTrue(fullyVisible(last))
                assertEquals(userY, panel.bodyY)
                originalDelegates(*delegates.keys.toTypedArray())
                bind(nameReady = true, rowsReady = true)
                await("Ready rows must settle without undoing the user's accepted reveal") {
                    viewport.computeScroll()
                    settled()
                }
                assertEquals("Completing Name restoration must not let a later saved scroll undo child reveal",
                    userY, viewport.scrollY)
                assertEquals(userY, panel.bodyY)
                assertTrue(fullyVisible(last))
                assertTrue(fullyVisible(cancel))
            }
            assertSame(originalName, name)
            assertSame(originalEditor, name.editor)
            assertSame(originalCancel, cancel)
            assertSame(originalLast, last)
            assertSame(window, ShadowDialog.getLatestDialog())
            assertEquals(savedName, originalEditor.text.toString())
            assertEquals(3, originalEditor.selectionStart)
            assertEquals(9, originalEditor.selectionEnd)
            assertEquals("Focus/reveal must not activate either footer action", 0, activations)
            assertTrue(window.isShowing)
            originalDelegates(*delegates.keys.toTypedArray())
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            try {
                panel.close()
                originalDelegates(*delegates.keys.toTypedArray())
            } catch (failure: Throwable) {
                if (primaryFailure == null) throw failure
                primaryFailure.addSuppressed(failure)
            }
        }
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w640dp-h240dp-land-notnight-mdpi")
    fun addDraftHardwareTabRevealsModeAndReachesCancel() {
        // The 360dp-tall form fits entirely; a short window must exercise real body scrolling.
        val host = standalone()
        val activity = host.get()
        val root = activity.window.decorView
        fun emptyWorkspace() {
            assertNotNull("The ordinary empty workspace must remain", text(root, "Choose what stays together"))
            assertFalse("Draft actions must not add a saved row", root.descendants().any {
                (it.tag as? String)?.startsWith("card:attached:") == true
            })
            assertNull("Keyboard draft input must not launch a chooser or result Activity",
                shadowOf(activity).nextStartedActivityForResult)
        }
        await("The real short-landscape workspace and Add action must be ready") {
            root.isAttachedToWindow && root.width == 640 && root.height == 240 &&
                button(root, "Add folder") != null && text(root, "Choose what stays together") != null
        }
        assertEquals(640, activity.resources.configuration.screenWidthDp)
        assertEquals(240, activity.resources.configuration.screenHeightDp)
        assertEquals(Configuration.ORIENTATION_LANDSCAPE, activity.resources.configuration.orientation)
        assertEquals(1f, activity.resources.configuration.fontScale, 0f)
        emptyWorkspace()
        click(root, "Add folder")
        host.windowFocusChanged(false)
        val panel = dialog()
        panel.awaitSettledPanel()
        assertEquals(listOf(panel), ShadowDialog.getShownDialogs().filter { it.isShowing })
        assertEquals(640, panel.decor.width)
        assertTrue("The natural dialog must fit the short window", panel.decor.height in 1..240)
        val name = editor(panel)
        val nameField = generateSequence(name.parent) { it.parent }.filterIsInstance<SyncNameField>().single()
        val viewport = generateSequence(name.parent) { it.parent }.filterIsInstance<android.widget.ScrollView>().first()
        val sendOnly = mode(panel, SyncMode.SendOnly)
        val sendReceive = mode(panel, SyncMode.SendReceive)
        val cancel = requireNotNull(button(panel.decor, "Cancel"))
        val keyboard = android.view.inputmethod.BaseInputConnection(panel.decor, false)
        fun fullyVisible(view: View): Boolean {
            val bounds = Rect()
            return view.isAttachedToWindow && view.hasWindowFocus() && view.isShown &&
                view.isLaidOut && !view.isLayoutRequested && view.width > 0 && view.height > 0 &&
                view.getGlobalVisibleRect(bounds) && bounds.width() == view.width && bounds.height() == view.height
        }
        fun geometry(view: View): String {
            val visible = Rect()
            val intersects = view.getGlobalVisibleRect(visible)
            return "${view.javaClass.simpleName}(size=${view.width}x${view.height},visible=$visible," +
                "intersects=$intersects,attached=${view.isAttachedToWindow},windowFocus=${view.hasWindowFocus()}," +
                "shown=${view.isShown},laidOut=${view.isLaidOut},layoutRequested=${view.isLayoutRequested}," +
                "enabled=${view.isEnabled})"
        }
        fun capture(label: String) {
            val directory = System.getProperty("centeral.test.uiCaptureDir") ?: return
            val output = java.io.File(directory)
            check(output.isDirectory || output.mkdirs())
            val bitmap = android.graphics.Bitmap.createBitmap(panel.decor.width, panel.decor.height,
                android.graphics.Bitmap.Config.ARGB_8888)
            try {
                panel.decor.draw(android.graphics.Canvas(bitmap))
                java.io.File(output, "$label.png").outputStream().use {
                    check(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                }
            } finally { bitmap.recycle() }
            java.io.File(output, "$label.txt").writeText("scrollY=${viewport.scrollY}; " +
                "viewport=${geometry(viewport)}; nameField=${geometry(nameField)}; " +
                "editor=${geometry(name)}; editorTop=${name.top}")
        }
        fun settled(): Boolean = !viewport.isLayoutRequested &&
            !viewport.getChildAt(0).isLayoutRequested &&
            generateSequence(viewport.parent) { it.parent }.filterIsInstance<View>()
                .all { it.isLaidOut && !it.isLayoutRequested }
        fun settleKeyboardScroll() {
            var previousY = viewport.scrollY
            var previousFocus = panel.decor.findFocus()
            var stableFrames = 0
            await("Keyboard focus and its natural scroll must settle") {
                viewport.computeScroll()
                val nextFocus = panel.decor.findFocus()
                stableFrames = if (settled() && viewport.scrollY == previousY && nextFocus === previousFocus)
                    stableFrames + 1 else 0
                previousY = viewport.scrollY
                previousFocus = nextFocus
                stableFrames >= 4
            }
        }
        fun key(code: Int, backwards: Boolean = false) {
            assertTrue("Key input needs the live dialog window", panel.isShowing && panel.decor.hasWindowFocus())
            assertSame(panel, ShadowDialog.getLatestDialog())
            val downTime = android.os.SystemClock.uptimeMillis()
            val modifiers = if (backwards) android.view.KeyEvent.META_SHIFT_ON or
                android.view.KeyEvent.META_SHIFT_LEFT_ON else 0
            for (action in listOf(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.ACTION_UP)) {
                // BaseInputConnection dispatches asynchronously but returns false on these APIs.
                // The following focus/selection/dismissal assertions prove actual handling.
                keyboard.sendKeyEvent(android.view.KeyEvent(downTime, android.os.SystemClock.uptimeMillis(), action, code,
                    0, modifiers, android.view.KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0,
                    android.view.InputDevice.SOURCE_KEYBOARD))
            }
        }
        fun focusLabel(view: View?): String = when (view) {
            name -> "Name"
            sendOnly -> "Send only"
            sendReceive -> "Send and receive"
            cancel -> "Cancel"
            null -> "no focus"
            else -> view.javaClass.simpleName
        }
        fun tabTo(target: View, backwards: Boolean = false) {
            // Traverse actual ViewRoot results; selectable text/viewport stops are legitimate.
            // A repeated observable state ends the attempt, rather than guessing a Tab count.
            // Leaving touch mode or scrolling can legitimately precede the next focus owner.
            val visited = mutableSetOf<Triple<View?, Boolean, Int>>()
            val path = mutableListOf<String>()
            while (panel.decor.findFocus() !== target) {
                val before = panel.decor.findFocus()
                val beforeTouchMode = panel.decor.isInTouchMode
                val beforeY = viewport.scrollY
                path += "${focusLabel(before)}(touch=$beforeTouchMode,y=$beforeY)"
                assertTrue("Keyboard traversal cycled before ${focusLabel(target)}: $path",
                    visited.add(Triple(before, beforeTouchMode, beforeY)))
                key(android.view.KeyEvent.KEYCODE_TAB, backwards)
                await("${if (backwards) "Shift+Tab" else "Tab"} must advance from ${focusLabel(before)}: $path") {
                    viewport.computeScroll()
                    panel.decor.findFocus() !== before || panel.decor.isInTouchMode != beforeTouchMode ||
                        viewport.scrollY != beforeY
                }
                settleKeyboardScroll()
            }
            settleKeyboardScroll()
            assertSame(target, panel.decor.findFocus())
            assertTrue("Keyboard-reached ${focusLabel(target)} must be fully visible; scroll=${viewport.scrollY}",
                fullyVisible(target))
        }
        try {
            await("The real Add body must overflow with enabled mode controls and a usable footer") {
                settled() && name.isEnabled && sendOnly.isEnabled && sendReceive.isEnabled &&
                    fullyVisible(nameField) && fullyVisible(cancel) && viewport.canScrollVertically(1)
            }
        } catch (failure: AssertionError) {
            throw AssertionError("Coverage precondition: settled=${settled()}," +
                "scrollY=${viewport.scrollY},canScrollDown=${viewport.canScrollVertically(1)}," +
                "focus=${focusLabel(panel.decor.findFocus())}; viewport=${geometry(viewport)}; " +
                "body=${geometry(viewport.getChildAt(0))}; name=${geometry(name)}; " +
                "nameField=${geometry(nameField)}; sendOnly=${geometry(sendOnly)}; " +
                "sendReceive=${geometry(sendReceive)}; cancel=${geometry(cancel)}", failure)
        }
        assertTrue(viewport.getChildAt(0).height + viewport.paddingTop + viewport.paddingBottom > viewport.height)
        assertTrue("The complete mode chip must fit its viewport",
            sendOnly.width > 0 && sendOnly.height > 0 && sendOnly.width <= viewport.width && sendOnly.height <= viewport.height)
        assertTrue(sendReceive.isChecked)
        assertFalse(sendOnly.isChecked)
        // Obtain or confirm Name focus; window admission never repairs a target.
        tabTo(name)
        val input = requireNotNull(name.onCreateInputConnection(android.view.inputmethod.EditorInfo()))
        assertTrue(input.commitText("Keyboard local draft", 1))
        await("The public input connection must edit the retained Name") {
            editor(panel) === name && name.text.toString() == "Keyboard local draft"
        }
        settleKeyboardScroll()
        assertTrue(fullyVisible(nameField))
        capture("initial-name")
        assertFalse("Coverage precondition: Send only must start clipped, otherwise no keyboard reveal was exercised",
            fullyVisible(sendOnly))
        val beforeReveal = viewport.scrollY
        tabTo(sendOnly)
        assertTrue("Keyboard traversal must reveal the lower mode chip by actually scrolling", viewport.scrollY > beforeReveal)
        assertTrue(sendOnly.isEnabled)
        key(android.view.KeyEvent.KEYCODE_SPACE)
        await("Space on the focused Send only chip must select it") { sendOnly.isChecked && !sendReceive.isChecked }
        settleKeyboardScroll()
        assertSame(sendOnly, mode(panel, SyncMode.SendOnly))
        assertSame(name, editor(panel))
        assertSame(sendOnly, panel.decor.findFocus())
        assertTrue(fullyVisible(sendOnly))
        assertEquals("Keyboard local draft", name.text.toString())
        tabTo(name, backwards = true)
        capture("returned-name")
        assertTrue("Keyboard return must expose the complete named field: scrollY=${viewport.scrollY}; " +
            "viewport=${geometry(viewport)}; field=${geometry(nameField)}; editor=${geometry(name)}; editorTop=${name.top}",
            fullyVisible(nameField))
        assertTrue(sendOnly.isChecked)
        assertEquals("Keyboard local draft", name.text.toString())
        tabTo(cancel)
        assertSame(cancel, button(panel.decor, "Cancel"))
        assertTrue(cancel.isEnabled)
        assertEquals("Keyboard local draft", name.text.toString())
        assertTrue(sendOnly.isChecked)
        assertNull(shadowOf(activity).nextStartedActivityForResult)
        // Space is delivered only after positively identifying focused, visible Cancel.
        key(android.view.KeyEvent.KEYCODE_SPACE)
        await("Keyboard Cancel must close the edited draft") { !panel.isShowing }
        host.focusAttachedWindow()
        emptyWorkspace()
        click(root, "Add folder")
        host.windowFocusChanged(false)
        val fresh = dialog()
        fresh.awaitSettledPanel()
        assertNotSame(panel, fresh)
        assertNotSame(name, editor(fresh))
        assertEquals("", editor(fresh).text.toString())
        assertTrue(mode(fresh, SyncMode.SendReceive).isChecked)
        assertFalse(mode(fresh, SyncMode.SendOnly).isChecked)
        assertNull(shadowOf(activity).nextStartedActivityForResult)
        click(fresh.decor, "Cancel")
        await("The fresh draft must also close without saving") { !fresh.isShowing }
        host.focusAttachedWindow()
        assertTrue(ShadowDialog.getShownDialogs().none { it.isShowing })
        emptyWorkspace()
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w640dp-h360dp-land-notnight-mdpi",
        shadows = [DialogRootInsetsShadow::class])
    fun landscapeImeReflowKeepsTheFloatingNameLabelVisible() {
        val host = standalone()
        val activity = host.get()
        val root = activity.window.decorView
        await("Landscape workspace must have its natural 640x360 window and enabled Add") {
            root.isAttachedToWindow && root.width == 640 && root.height == 360 &&
                button(root, "Add folder") != null && text(root, "Choose what stays together") != null
        }
        assertEquals(1f, activity.resources.configuration.fontScale, 0f)
        assertEquals(1f, activity.resources.displayMetrics.density, 0f)
        assertEquals(Configuration.ORIENTATION_LANDSCAPE, activity.resources.configuration.orientation)
        assertEquals(640, activity.resources.configuration.screenWidthDp)
        assertEquals(360, activity.resources.configuration.screenHeightDp)
        click(root, "Add folder")
        host.windowFocusChanged(false)
        val panel = dialog()
        panel.awaitSettledPanel()
        val decor = panel.decor
        val name = editor(panel)
        val named = generateSequence(name.parent) { it.parent }.filterIsInstance<SyncNameField>().single()
        val labeled = generateSequence(name.parent) { it.parent }
            .filterIsInstance<smallthingz.ui.components.NativeLabeledTextField>().single()
        val body = generateSequence(name.parent) { it.parent }.filterIsInstance<android.widget.ScrollView>().first()
        val rows = body.getChildAt(0) as ViewGroup
        val layout = body.parent as smallthingz.ui.components.NativeBoundedDialogContentLayout
        val title = requireNotNull(text(decor, "New sync space"))
        val cancel = requireNotNull(button(decor, "Cancel"))
        val choose = requireNotNull(button(decor, "Choose folder"))
        val footer = generateSequence(cancel.parent) { it.parent }.filterIsInstance<android.widget.ScrollView>().first()
        fun windowRect(view: View) = Rect(0, 0, view.width, view.height).apply {
            val location = IntArray(2).also(view::getLocationInWindow)
            offset(location[0], location[1])
        }
        fun visibleRect(view: View) = Rect().also { assertTrue(view.getGlobalVisibleRect(it)) }
        fun fullyVisible(view: View): Boolean {
            val visible = Rect()
            return view.isShown && view.isAttachedToWindow && view.hasWindowFocus() && view.isLaidOut &&
                !view.isLayoutRequested && view.width > 0 && view.height > 0 &&
                view.getGlobalVisibleRect(visible) && visible == windowRect(view)
        }
        fun settle() {
            var previous: List<Int>? = null
            var stable = 0
            var completed = false
            val scroller = ReflectionHelpers.getField<android.widget.OverScroller>(body, "mScroller")
            val frame = object : Runnable {
                override fun run() {
                    // ScrollView normally advances while Choreographer's animation clock is
                    // locked to the frame. Polling between frames can run behind its start time
                    // after Robolectric resets uptime between tests in the same native runtime.
                    body.computeScroll()
                    val geometry = listOf(decor.width, decor.height, layout.height, title.top,
                        body.height, body.scrollY, rows.height, named.top, labeled.height,
                        name.top, name.scrollX, footer.height)
                    val laidOut = listOf(decor, layout, title, body, rows, named, labeled, name, footer)
                        .all { it.isLaidOut && !it.isLayoutRequested }
                    stable = if (scroller.isFinished && laidOut && geometry == previous) stable + 1 else 0
                    previous = geometry
                    completed = stable >= 4
                    if (!completed) body.postOnAnimation(this)
                }
            }
            body.postOnAnimation(frame)
            try {
                await("Natural inset layout and editor scrolling must settle") { completed }
            } finally {
                body.removeCallbacks(frame)
            }
        }
        // Draw the existing measured field, without laying it out or changing its state.
        // Above the editor, exclude the two pixels nearest its border: remaining alpha
        // is actual floating-label ink, not the outer wrapper's margin/background.
        fun upperLabelInk(): Pair<Rect, Int> {
            assertSame(labeled, name.parent)
            assertNull(labeled.background)
            assertTrue("Floating label must reserve real space above the editor", name.top > 2)
            val bitmap = android.graphics.Bitmap.createBitmap(labeled.width, labeled.height,
                android.graphics.Bitmap.Config.ARGB_8888)
            try {
                labeled.draw(android.graphics.Canvas(bitmap))
                val pixels = IntArray(labeled.width * (name.top - 2))
                bitmap.getPixels(pixels, 0, labeled.width, 0, 0, labeled.width, name.top - 2)
                val ink = Rect()
                pixels.forEachIndexed { index, color ->
                    if (android.graphics.Color.alpha(color) != 0) {
                        val x = index % labeled.width
                        val y = index / labeled.width
                        ink.union(x, y, x + 1, y + 1)
                    }
                }
                return ink to pixels.contentHashCode()
            } finally { bitmap.recycle() }
        }
        fun capture(stage: String, detail: String) {
            val directory = System.getProperty("centeral.test.uiCaptureDir") ?: return
            val output = java.io.File(directory).apply { check(isDirectory || mkdirs()) }
            val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                android.graphics.Bitmap.Config.ARGB_8888)
            try {
                decor.draw(android.graphics.Canvas(bitmap))
                java.io.File(output, "landscape-ime-$stage.png").outputStream().use {
                    check(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                }
            } finally { bitmap.recycle() }
            java.io.File(output, "landscape-ime-$stage.txt").writeText(detail)
        }
        settle()
        assertEquals(640, decor.width)
        assertTrue(decor.height in 1..360) // Keep the content-sized window contract.
        if (android.os.Build.VERSION.SDK_INT >= 30) {
            assertEquals(Rect(0, 0, 640, 360), requireNotNull(panel.window).windowManager.currentWindowMetrics.bounds)
        }
        assertTrue(fullyVisible(named) && fullyVisible(title) && fullyVisible(cancel) && fullyVisible(choose))
        assertSame(layout, title.parent)
        assertSame(layout, footer.parent)
        assertSame(named, rows.getChildAt(0))
        val normalTopSpacing = title.top
        assertTrue("The ordinary dialog must initially have decorative top spacing", normalTopSpacing > 0)
        val titleHeight = title.height
        val actionHeights = cancel.height to choose.height
        val rowMargin = (named.layoutParams as ViewGroup.MarginLayoutParams).topMargin
        assertEquals(activity.dp(4), rowMargin)
        assertTrue(name.requestFocusFromTouch()) // Original editor only; no focus repair after inset dispatch.
        val input = requireNotNull(name.onCreateInputConnection(android.view.inputmethod.EditorInfo()))
        assertTrue(input.commitText("R24 draft", 1))
        assertTrue(input.setSelection(4, 9))
        var previousInk: Pair<Rect, Int>? = null
        var stableInk = 0
        await("The original valid Name and floating-label paint must settle") {
            val ink = upperLabelInk()
            stableInk = if (!ink.first.isEmpty && ink == previousInk) stableInk + 1 else 0
            previousInk = ink
            stableInk >= 4 && decor.findFocus() === name && name.text.toString() == "R24 draft" &&
                name.selectionStart == 4 && name.selectionEnd == 9
        }
        settle()
        assertTrue(fullyVisible(named))
        assertFalse(labeled.supportingView.isShown)
        capture("before-insets", "layout=${windowRect(layout)}, body=${windowRect(body)}, bodyY=${body.scrollY}, " +
            "named=${windowRect(named)}, labeled=${windowRect(labeled)}, editor=${windowRect(name)}, " +
            "rowMargin=$rowMargin, top=$normalTopSpacing, upperLabelInk=${upperLabelInk().first}")
        val originalInsets = requireNotNull(decor.rootWindowInsets)
        // 156px before native exterior-paint clearance: approximately the phone's
        // 152dp budget, with room to include the actual first-row 4dp margin.
        val topInset = 24
        val imeBottom = 180
        val crampedInsets = if (android.os.Build.VERSION.SDK_INT >= 30) {
            WindowInsets.Builder(originalInsets)
                .setInsets(WindowInsets.Type.systemBars(), Insets.of(0, topInset, 0, 0))
                .setInsets(WindowInsets.Type.ime(), Insets.of(0, 0, 0, imeBottom))
                .setVisible(WindowInsets.Type.systemBars() or WindowInsets.Type.ime(), true).build()
        } else {
            @Suppress("DEPRECATION")
            originalInsets.replaceSystemWindowInsets(0, topInset, 0, imeBottom)
        }
        val token = DialogRootInsetsShadow.model(decor, crampedInsets)
        var dispatches = 0
        try {
            // Persist on this actual decor only, forwarding through DecorView's normal
            // onApply path and the production descendants' inset/layout listeners.
            // The root-inset model supports API28 compat queries; it is not the reflow.
            decor.setOnApplyWindowInsetsListener { view, _ ->
                dispatches++
                view.onApplyWindowInsets(crampedInsets)
            }
            decor.dispatchApplyWindowInsets(crampedInsets)
            settle()
            // A later platform dispatch must not erase the fixture during ordinary frames.
            decor.dispatchApplyWindowInsets(originalInsets)
            settle()
            capture("insets-before-oracle", "layout=${windowRect(layout)}, title=${windowRect(title)}, " +
                "body=${windowRect(body)}, bodyY=${body.scrollY}, named=${windowRect(named)}, " +
                "labeled=${windowRect(labeled)}, editor=${windowRect(name)}, footer=${windowRect(footer)}, " +
                "rowMargin=$rowMargin, top=${title.top}, dispatches=$dispatches")
            assertTrue(dispatches >= 2)
            assertSame(panel, ShadowDialog.getLatestDialog())
            assertEquals(listOf(panel), ShadowDialog.getShownDialogs().filter { it.isShowing })
            assertEquals(640, decor.width)
            assertTrue(decor.height in 1..360)
            assertTrue(androidx.core.view.ViewCompat.getRootWindowInsets(name)?.isVisible(
                androidx.core.view.WindowInsetsCompat.Type.ime()) == true)
            assertTrue("Insets must reach the real bounded content, not just its getter: ${layout.height}",
                layout.height in 152..156)
            assertTrue(windowRect(layout).top >= topInset)
            assertTrue(windowRect(layout).bottom <= 360 - imeBottom)
            assertTrue("Title and both complete actions must fit before testing Name",
                fullyVisible(title) && fullyVisible(cancel) && fullyVisible(choose))
            assertEquals(titleHeight, title.height)
            assertEquals(actionHeights, cancel.height to choose.height)
            assertTrue((0 until requireNotNull(title.layout).lineCount).all { title.layout.getEllipsisCount(it) == 0 })
            assertTrue(windowRect(title).bottom <= windowRect(body).top)
            assertTrue(windowRect(body).bottom <= windowRect(footer).top)
            assertTrue(windowRect(cancel).bottom <= 360 - imeBottom && windowRect(choose).bottom <= 360 - imeBottom)
            val namedInRows = Rect(0, 0, named.width, named.height).also { rows.offsetDescendantRectToMyCoords(named, it) }
            assertEquals("Include the real first-row margin in the fit budget", rowMargin, namedInRows.top)
            val unreclaimedBody = layout.height - normalTopSpacing - title.height - footer.height
            assertTrue("The normal spacing must leave a genuine field deficit", unreclaimedBody < labeled.height)
            assertTrue("Reclaiming only top decoration must fit the field AND first-row margin: " +
                "row=$namedInRows, normalBody=$unreclaimedBody, top=$normalTopSpacing",
                namedInRows.bottom <= unreclaimedBody + normalTopSpacing)
            assertTrue(title.top in 0..normalTopSpacing)
            assertEquals(layout.height - title.top - title.height - footer.height, body.height)
            assertTrue(rows.height > body.height)
            assertSame(name, decor.findFocus())
            assertTrue(name.hasWindowFocus())
            assertEquals("R24 draft", name.text.toString())
            assertEquals(4, name.selectionStart)
            assertEquals(9, name.selectionEnd)
            assertTrue(mode(panel, SyncMode.SendReceive).isChecked)
            val beforeInputInk = upperLabelInk().first
            assertFalse("The floating label must paint before further input", beforeInputInk.isEmpty)
            val beforeInputPaint = Rect(beforeInputInk).apply {
                val location = IntArray(2).also(labeled::getLocationInWindow)
                offset(location[0], location[1])
            }
            val beforeInputVisible = Rect()
            assertTrue("Resizing around the IME must keep Name visible before typing: " +
                "paint=$beforeInputPaint, field=${windowRect(labeled)}, body=${windowRect(body)}, bodyY=${body.scrollY}",
                labeled.getGlobalVisibleRect(beforeInputVisible) && beforeInputVisible.contains(beforeInputPaint))
            assertTrue("The complete Name editor must remain visible before typing", fullyVisible(name))
            // Same live connection, no requestFocus, setSelection, manual layout or scrolling.
            assertTrue(input.commitText("notes", 1))
            await("Input must continue through the inset reflow without refocusing") { name.text.toString() == "R24 notes" }
            settle()
            assertSame(name, decor.findFocus())
            assertEquals(9, name.selectionStart)
            assertEquals(9, name.selectionEnd)
            assertTrue(choose.isEnabled && !labeled.supportingView.isShown)
            assertTrue(mode(panel, SyncMode.SendReceive).isChecked)
            assertNull(shadowOf(activity).nextStartedActivityForResult)
            val ink = upperLabelInk().first
            assertFalse("The real floating label must still paint above the editor", ink.isEmpty)
            val paintInWindow = Rect(ink).apply {
                val location = IntArray(2).also(labeled::getLocationInWindow)
                offset(location[0], location[1])
            }
            val visible = visibleRect(labeled)
            val geometry = "layout=${windowRect(layout)}, title=${windowRect(title)}, body=${windowRect(body)}, " +
                "bodyY=${body.scrollY}, normalBody=$unreclaimedBody, normalTop=$normalTopSpacing, top=${title.top}, " +
                "firstRow=$namedInRows, named=${windowRect(named)}, labeled=${windowRect(labeled)}, " +
                "editor=${windowRect(name)}, upperLabelInk=$paintInWindow, visible=$visible, dispatches=$dispatches"
            capture("after-reflow-input", geometry)
            assertTrue("Cramped landscape IME must keep actual floating Name label paint visible: $geometry",
                visible.contains(paintInWindow))
            assertTrue("The complete valid Name editor must remain visible", fullyVisible(name))
            assertTrue(fullyVisible(title) && fullyVisible(cancel) && fullyVisible(choose))
            click(decor, "Cancel")
            await("The ordinary Cancel action must close the draft") { !panel.isShowing }
            assertNull(shadowOf(activity).nextStartedActivityForResult)
        } finally {
            decor.setOnApplyWindowInsetsListener(null)
            DialogRootInsetsShadow.remove(token)
            if (decor.isAttachedToWindow) decor.dispatchApplyWindowInsets(originalInsets)
        }
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w400dp-h240dp-land-notnight-mdpi")
    fun oversizedInvalidNameKeepsCaretUsableAfterKeyboardReturn() {
        check(fontScaleToRestore == null)
        fontScaleToRestore = app.resources.configuration.fontScale
        RuntimeEnvironment.setFontScale(2f) // Existing @After restores this even on failure.
        val host = standalone()
        val activity = host.get()
        val root = activity.window.decorView
        fun emptyWorkspace() {
            assertNotNull(text(root, "Choose what stays together"))
            assertFalse(root.descendants().any { (it.tag as? String)?.startsWith("card:attached:") == true })
            assertNull("Local validation must not launch a chooser or result Activity",
                shadowOf(activity).nextStartedActivityForResult)
        }
        await("Large-font short-window Add action must be ready") {
            root.isAttachedToWindow && root.width == 400 && root.height == 240 &&
                button(root, "Add folder") != null && text(root, "Choose what stays together") != null
        }
        assertEquals(400, activity.resources.configuration.screenWidthDp)
        assertEquals(240, activity.resources.configuration.screenHeightDp)
        assertEquals(2f, activity.resources.configuration.fontScale, 0f)
        emptyWorkspace()
        click(root, "Add folder")
        host.windowFocusChanged(false)
        val panel = dialog()
        panel.awaitSettledPanel()
        assertEquals(400, panel.decor.width)
        assertTrue(panel.decor.height in 1..240)
        assertEquals(2f, panel.context.resources.configuration.fontScale, 0f)
        val name = editor(panel)
        val named = generateSequence(name.parent) { it.parent }.filterIsInstance<SyncNameField>().single()
        val labeled = generateSequence(name.parent) { it.parent }
            .filterIsInstance<smallthingz.ui.components.NativeLabeledTextField>().single()
        val body = generateSequence(name.parent) { it.parent }.filterIsInstance<android.widget.ScrollView>().first()
        val rows = generateSequence(name.parent) { it.parent }.filterIsInstance<SyncRows>().first()
        val sizeSp = rows.theme.appearance.joinedFields.fieldStyle.editorStyle.textStyle.sizeSp
        val expectedTextSize = with(smallthingz.ui.unit.Density(name.context)) { sizeSp.sp.toPx() }
        assertEquals("The displayed editor must use the enlarged font", expectedTextSize, name.textSize, .01f)
        assertTrue(name.textSize > sizeSp)
        val sendOnly = mode(panel, SyncMode.SendOnly)
        val sendReceive = mode(panel, SyncMode.SendReceive)
        val cancel = requireNotNull(button(panel.decor, "Cancel"))
        val choose = panel.decor.descendants().filterIsInstance<NativeMaterialButtonView>()
            .single { it.contentDescription == "Choose folder" }
        val keyboard = android.view.inputmethod.BaseInputConnection(panel.decor, false)
        fun fullyVisible(view: View): Boolean {
            val bounds = Rect()
            return view.isAttachedToWindow && view.hasWindowFocus() && view.isShown &&
                view.isLaidOut && !view.isLayoutRequested && view.width > 0 && view.height > 0 &&
                view.getGlobalVisibleRect(bounds) && bounds.width() == view.width && bounds.height() == view.height
        }
        fun settled(): Boolean = !body.isLayoutRequested && !body.getChildAt(0).isLayoutRequested &&
            generateSequence(body.parent) { it.parent }.filterIsInstance<View>()
                .all { it.isLaidOut && !it.isLayoutRequested }
        fun settleKeyboardScroll() {
            var previousY = body.scrollY
            var previousFocus = panel.decor.findFocus()
            var stableFrames = 0
            await("Large-font keyboard focus and scrolling must settle") {
                body.computeScroll()
                val nextFocus = panel.decor.findFocus()
                stableFrames = if (settled() && body.scrollY == previousY && nextFocus === previousFocus)
                    stableFrames + 1 else 0
                previousY = body.scrollY
                previousFocus = nextFocus
                stableFrames >= 4
            }
        }
        fun key(code: Int, backwards: Boolean = false) {
            assertTrue(panel.isShowing && panel.decor.hasWindowFocus())
            assertSame(panel, ShadowDialog.getLatestDialog())
            val down = android.os.SystemClock.uptimeMillis()
            val modifiers = if (backwards) android.view.KeyEvent.META_SHIFT_ON or
                android.view.KeyEvent.META_SHIFT_LEFT_ON else 0
            for (action in listOf(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.ACTION_UP)) {
                // ViewRoot delivery is asynchronous; semantic assertions, not this return value, prove handling.
                keyboard.sendKeyEvent(android.view.KeyEvent(down, android.os.SystemClock.uptimeMillis(),
                    action, code, 0, modifiers, android.view.KeyCharacterMap.VIRTUAL_KEYBOARD,
                    0, 0, android.view.InputDevice.SOURCE_KEYBOARD))
            }
        }
        fun tabTo(target: View, backwards: Boolean = false) {
            val visited = mutableSetOf<Triple<View?, Boolean, Int>>()
            while (panel.decor.findFocus() !== target) {
                val before = Triple(panel.decor.findFocus(), panel.decor.isInTouchMode, body.scrollY)
                assertTrue("Keyboard traversal cycled before ${target.javaClass.simpleName}", visited.add(before))
                key(android.view.KeyEvent.KEYCODE_TAB, backwards)
                await("Tab must make observable focus, input-mode or scroll progress") {
                    body.computeScroll()
                    panel.decor.findFocus() !== before.first || panel.decor.isInTouchMode != before.second ||
                        body.scrollY != before.third
                }
                settleKeyboardScroll()
            }
            settleKeyboardScroll()
            assertSame(target, panel.decor.findFocus())
            if (target !== name) assertTrue("The keyboard action target must be wholly visible", fullyVisible(target))
        }
        fun assertCaretUsable(stage: String) {
            assertSame(name, panel.decor.findFocus())
            assertTrue(name.isEnabled && name.hasWindowFocus())
            assertEquals(name.selectionStart, name.selectionEnd)
            val offset = name.selectionEnd
            assertTrue(offset in 0..name.length())
            val layout = requireNotNull(name.layout)
            val line = layout.getLineForOffset(offset)
            val location = IntArray(2).also(name::getLocationInWindow)
            val visible = Rect()
            assertTrue(name.getGlobalVisibleRect(visible))
            val caretX = location[0] + name.totalPaddingLeft + layout.getPrimaryHorizontal(offset) - name.scrollX
            val lineTop = location[1] + name.totalPaddingTop + layout.getLineTop(line) - name.scrollY
            val lineBottom = location[1] + name.totalPaddingTop + layout.getLineBottom(line) - name.scrollY
            val textLeft = location[0] + name.compoundPaddingLeft
            val textRight = location[0] + name.width - name.compoundPaddingRight
            val geometry = "caretX=$caretX, text=$textLeft..$textRight, line=$lineTop..$lineBottom, visible=$visible, " +
                "body=${body.width}x${body.height}, named=${named.width}x${named.height}, " +
                "editor=${name.width}x${name.height}, bodyY=${body.scrollY}, editorX=${name.scrollX}"
            System.getProperty("centeral.test.uiCaptureDir")?.let { directory ->
                val target = java.io.File(directory).apply { mkdirs() }
                val bitmap = android.graphics.Bitmap.createBitmap(panel.decor.width, panel.decor.height,
                    android.graphics.Bitmap.Config.ARGB_8888)
                try {
                    panel.decor.draw(android.graphics.Canvas(bitmap))
                    java.io.File(target, "oversized-$stage.png").outputStream().use {
                        assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                    }
                    val cursor = if (android.os.Build.VERSION.SDK_INT >= 29) name.textCursorDrawable?.bounds else null
                    java.io.File(target, "oversized-$stage.txt").writeText("$geometry, cursorDrawable=$cursor\n")
                } finally { bitmap.recycle() }
            }
            // Android paints an insertion endpoint at the content edge with an inward-clamped cursor.
            // Require the whole horizontal text area, not an arbitrary ancestor-clipped edge, to fit.
            assertTrue("The insertion position and its text line must remain usable: $geometry",
                textLeft < textRight && visible.left <= textLeft && visible.right >= textRight &&
                    caretX >= textLeft && caretX <= textRight && lineTop >= visible.top && lineBottom <= visible.bottom)
        }
        await("The initial editor, mode and footer must fit the natural short viewport") {
            settled() && name.isEnabled && sendOnly.isEnabled && sendReceive.isEnabled &&
                fullyVisible(body) && fullyVisible(name) && fullyVisible(cancel) && body.canScrollVertically(1) &&
                sendOnly.height in 1..body.height && sendOnly.width in 1..body.width
        }
        assertTrue(sendReceive.isChecked)
        assertFalse(sendOnly.isChecked)
        tabTo(name)
        val invalidName = "x".repeat(241) // Existing public validation rejects more than 240 UTF-8 bytes.
        val error = "Name is too long. Use a shorter name."
        assertTrue(requireNotNull(name.onCreateInputConnection(android.view.inputmethod.EditorInfo()))
            .commitText(invalidName, 1))
        await("Typing must retain the name and display its real local validation error") {
            name.text.toString() == invalidName && labeled.supportingView.isShown &&
                labeled.supportingView.text.toString() == error && !choose.isEnabled
        }
        settleKeyboardScroll()
        assertTrue("Coverage precondition: real supporting error must wrap at this font/window",
            requireNotNull(labeled.supportingView.layout).lineCount >= 2)
        assertTrue("Coverage precondition: complete named field must exceed the actual viewport; " +
            "field=${named.height}, editor=${name.height}, body=${body.height}", named.height > body.height)
        assertTrue("Coverage precondition: the editor itself must fit", name.height in 1..body.height && name.width <= body.width)
        assertFalse("The oversized whole field cannot be required to fit", fullyVisible(named))
        assertCaretUsable("initial-name")
        assertFalse("Coverage precondition: the lower mode chip must need keyboard reveal", fullyVisible(sendOnly))
        val beforeModeY = body.scrollY
        tabTo(sendOnly)
        assertTrue("Tab must actually scroll to the lower mode chip", body.scrollY > beforeModeY)
        key(android.view.KeyEvent.KEYCODE_SPACE)
        await("Keyboard mode activation must work with the invalid draft") { sendOnly.isChecked && !sendReceive.isChecked }
        settleKeyboardScroll()
        assertSame(sendOnly, panel.decor.findFocus())
        assertSame(sendOnly, mode(panel, SyncMode.SendOnly))
        assertSame(name, editor(panel))
        assertEquals(invalidName, name.text.toString())
        assertFalse("Coverage precondition: returning to Name must need a reveal", fullyVisible(name))
        val beforeNameY = body.scrollY
        tabTo(name, backwards = true)
        assertTrue("Shift+Tab must actually return toward the editor", body.scrollY < beforeNameY)
        assertTrue(named.height > body.height)
        assertCaretUsable("returned-name")
        assertTrue(sendOnly.isChecked)
        assertEquals(invalidName, name.text.toString())
        // Continue editing the real returned focus owner without refocus or selection repair.
        val returnedCaret = name.selectionEnd
        val continuedName = invalidName.substring(0, returnedCaret) + "!" + invalidName.substring(returnedCaret)
        assertTrue(requireNotNull(name.onCreateInputConnection(android.view.inputmethod.EditorInfo())).commitText("!", 1))
        await("Returned caret must accept unassisted continued input") { name.text.toString() == continuedName }
        settleKeyboardScroll()
        assertCaretUsable("continued-name")
        assertEquals(returnedCaret + 1, name.selectionEnd)
        assertTrue(named.height > body.height)
        assertSame(name, editor(panel))
        assertTrue(sendOnly.isChecked)
        assertEquals(error, labeled.supportingView.text.toString())
        assertFalse(choose.isEnabled)

        val validName = "Family notes"
        val recoveryInput = requireNotNull(name.onCreateInputConnection(android.view.inputmethod.EditorInfo()))
        assertTrue(recoveryInput.setSelection(0, name.length()))
        assertTrue(recoveryInput.commitText(validName, 1))
        await("Public replacement input must correct the retained Name") { name.text.toString() == validName }
        settleKeyboardScroll()
        assertSame(name, editor(panel))
        assertCaretUsable("corrected-name")
        assertEquals(validName.length, name.selectionStart)
        assertEquals(validName.length, name.selectionEnd)
        assertFalse("Correcting the name must remove its supporting error", labeled.supportingView.isShown)
        assertNull(text(panel.decor, error))
        assertSame(choose, button(panel.decor, "Choose folder"))
        assertTrue("A valid correction must reenable Choose folder without submitting", choose.isEnabled)
        assertSame(sendOnly, mode(panel, SyncMode.SendOnly))
        assertTrue(sendOnly.isChecked)
        assertFalse(sendReceive.isChecked)
        assertNull(shadowOf(activity).nextStartedActivityForResult)

        tabTo(cancel)
        assertSame(cancel, button(panel.decor, "Cancel"))
        key(android.view.KeyEvent.KEYCODE_SPACE)
        await("Keyboard Cancel must discard the corrected draft") { !panel.isShowing }
        host.focusAttachedWindow()
        emptyWorkspace()
        click(root, "Add folder")
        host.windowFocusChanged(false)
        val fresh = dialog()
        fresh.awaitSettledPanel()
        assertNotSame(panel, fresh)
        assertNotSame(name, editor(fresh))
        assertEquals("", editor(fresh).text.toString())
        assertTrue(mode(fresh, SyncMode.SendReceive).isChecked)
        assertFalse(mode(fresh, SyncMode.SendOnly).isChecked)
        assertNull(text(fresh.decor, error))
        click(fresh.decor, "Cancel")
        await("The fresh draft must also close without saving") { !fresh.isShowing }
        host.focusAttachedWindow()
        emptyWorkspace()
    }

    private fun withPendingFolderScroll(check: (SyncNativeDialog, android.widget.ScrollView) -> Unit) {
        val activity = standalone().get()
        val panel = SyncNativeDialog("add:test", activity.window.decorView, false,
            com.smallthingz.centeralsync.ui.theme.SyncTheme(activity), {}, {}, SyncDialogRoute.Add("test"), 37)
        try {
            panel.bindTestRows(ready = false, count = 60)
            dialog().awaitSettledPanel()
            val viewport = panel.body.parent as android.widget.ScrollView
            await("Initial placeholder rows must overflow") { viewport.canScrollVertically(1) }
            assertEquals(37, panel.bodyY)
            assertEquals(0, viewport.scrollY)
            check(panel, viewport)
        } finally {
            panel.close()
        }
    }

    private fun SyncNativeDialog.bindTestRows(ready: Boolean, count: Int) {
        bind("Folder draft", {}, true, ready, {
            repeat(count) { label("row-$it", "Folder option $it") }
        }, {})
    }

    @Test @Config(sdk = [28, 35])
    fun acceptedViewportAccessibilityScrollSupersedesScheduledDraftRestore() = withPendingFolderScroll { panel, viewport ->
        panel.bindTestRows(ready = true, count = 60)
        // No traversal between the eligible bind and the user's platform accessibility action.
        assertTrue(viewport.performAccessibilityAction(
            android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, null))
        assertEquals("Save must immediately follow the live viewport", viewport.scrollY, panel.bodyY)
        var previous = -1
        var stableFrames = 0
        await("Accepted platform scroll must settle beyond the saved offset") {
            // Robolectric's frame queue does not drive ScrollView's draw-time animation.
            viewport.computeScroll()
            val current = viewport.scrollY
            stableFrames = if (current > 37 && current == previous) stableFrames + 1 else 0
            previous = current
            stableFrames >= 4
        }
        val userY = viewport.scrollY
        assertTrue(userY > 37)
        panel.bindTestRows(ready = true, count = 61)
        await("Later ready rows must finish layout") { !panel.body.isLayoutRequested && !viewport.isLayoutRequested }
        assertEquals(userY, viewport.scrollY)
        assertEquals(userY, panel.bodyY)
    }

    @Test @Config(sdk = [28, 35])
    fun acceptedChildAccessibilityRevealSupersedesScheduledDraftRestore() = withPendingFolderScroll { panel, viewport ->
        val target = requireNotNull(text(panel.body, "Folder option 59"))
        await("The reveal target must have its original natural layout") {
            target.isLaidOut && !target.isLayoutRequested && !viewport.isLayoutRequested
        }
        assertFalse("The target must start outside the viewport", target.getGlobalVisibleRect(Rect()))
        panel.bindTestRows(ready = true, count = 60)
        assertSame(target, text(panel.body, "Folder option 59"))
        // No frame between scheduling restoration and the accepted public child reveal.
        assertTrue(target.performAccessibilityAction(android.R.id.accessibilityActionShowOnScreen, null))
        val userY = viewport.scrollY
        assertTrue("The child action must actually move the body beyond its old saved offset", userY > 37)
        fun fullyVisible(): Boolean {
            val bounds = Rect()
            return target.getGlobalVisibleRect(bounds) &&
                bounds.width() == target.width && bounds.height() == target.height
        }
        assertTrue("The accepted action must reveal the whole target", fullyVisible())
        assertEquals("Accepted child reveal must supersede the saved body offset", userY, panel.bodyY)
        await("The scheduled traversal must finish without undoing the child reveal") {
            !panel.body.isLayoutRequested && !viewport.isLayoutRequested
        }
        assertEquals("A pending layout must not jump back after accepted reveal", userY, viewport.scrollY)
        assertTrue(fullyVisible())
        panel.bindTestRows(ready = true, count = 61)
        await("Later rows must finish layout") { !panel.body.isLayoutRequested && !viewport.isLayoutRequested }
        assertSame(target, text(panel.body, "Folder option 59"))
        assertEquals("The retired restore callback must not return on another bind", userY, viewport.scrollY)
        assertEquals(userY, panel.bodyY)
        assertTrue(fullyVisible())
    }

    @Test @Config(sdk = [28, 35])
    fun rejectedChildAccessibilityRevealPreservesScheduledDraftRestore() = withPendingFolderScroll { panel, viewport ->
        val target = requireNotNull(text(panel.body, "Folder option 0"))
        await("The first row must already be fully visible") {
            val bounds = Rect()
            target.isLaidOut && !target.isLayoutRequested && !viewport.isLayoutRequested &&
                target.getGlobalVisibleRect(bounds) && bounds.width() == target.width && bounds.height() == target.height
        }
        assertEquals(0, viewport.scrollY)
        panel.bindTestRows(ready = true, count = 60)
        // A rectangle that is already visible does not require any platform scroll.
        assertFalse(target.performAccessibilityAction(android.R.id.accessibilityActionShowOnScreen, null))
        assertEquals(0, viewport.scrollY)
        assertEquals("Rejected reveal must not consume the pending offset", 37, panel.bodyY)
        await("The unchanged saved offset must still restore") { viewport.scrollY == 37 }
        assertEquals(37, panel.bodyY)
    }

    @Test @Config(sdk = [28, 35])
    fun acceptedChildRevealRestoresExactDelegateOutsideWorkspaceObserverTree() = withPendingFolderScroll { panel, viewport ->
        val activityRoot = requireNotNull(controller).get().window.decorView
        val target = requireNotNull(text(panel.body, "Folder option 59"))
        assertNotSame(activityRoot, target.rootView)
        assertFalse("The dialog body must not be a workspace descendant",
            activityRoot.descendants().any { it === panel.body || it === target })
        val original = object : androidx.core.view.AccessibilityDelegateCompat() {
            override fun onInitializeAccessibilityNodeInfo(host: View,
                info: androidx.core.view.accessibility.AccessibilityNodeInfoCompat) {
                super.onInitializeAccessibilityNodeInfo(host, info)
                info.contentDescription = "Retained folder option delegate"
            }
        }
        val importance = target.importantForAccessibility
        androidx.core.view.ViewCompat.setAccessibilityDelegate(target, original)
        target.importantForAccessibility = importance
        // Reconcile a legitimate replacement delegate while restoration is still pending.
        panel.bindTestRows(ready = false, count = 60)
        val bodyWrapper = requireNotNull(androidx.core.view.ViewCompat.getAccessibilityDelegate(target))
        assertNotSame("Pending reveal must observe this replacement delegate", original, bodyWrapper)
        assertEquals(importance, target.importantForAccessibility)
        val workspaceObserver = SyncSetupFocusInput { fail("Dialog reveal must not reach the workspace observer") }
        try {
            // This root is a superset of production's screen/toolbar roots, but a separate window.
            workspaceObserver.bind(activityRoot)
            assertSame(bodyWrapper, androidx.core.view.ViewCompat.getAccessibilityDelegate(target))
            workspaceObserver.clear()
            assertSame("Clearing the workspace owner must leave the body owner installed", bodyWrapper,
                androidx.core.view.ViewCompat.getAccessibilityDelegate(target))
            target.importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            panel.bindTestRows(ready = true, count = 60)
            assertTrue(target.performAccessibilityAction(android.R.id.accessibilityActionShowOnScreen, null))
            assertTrue(viewport.scrollY > 37)
            assertEquals(viewport.scrollY, panel.bodyY)
            assertSame("Accepted reveal must restore the exact replacement delegate", original,
                androidx.core.view.ViewCompat.getAccessibilityDelegate(target))
            assertEquals("Clear must preserve the current importance", View.IMPORTANT_FOR_ACCESSIBILITY_NO,
                target.importantForAccessibility)
            val info = requireNotNull(target.createAccessibilityNodeInfo())
            try { assertEquals("Retained folder option delegate", info.contentDescription.toString()) }
            finally { info.recycle() }
            panel.bindTestRows(ready = true, count = 61)
            assertSame("A later bind must not reinstall a retired wrapper", original,
                androidx.core.view.ViewCompat.getAccessibilityDelegate(target))
            assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_NO, target.importantForAccessibility)
        } finally {
            workspaceObserver.clear()
        }
    }

    @Test @Config(sdk = [28, 35])
    fun shorterUnreadyRowsCannotConsumeScheduledDraftRestore() = withPendingFolderScroll { panel, viewport ->
        panel.bindTestRows(ready = true, count = 60)
        panel.bindTestRows(ready = false, count = 1)
        await("Short unready body must finish layout") {
            !panel.body.isLayoutRequested && !viewport.isLayoutRequested && !viewport.canScrollVertically(1)
        }
        assertEquals(0, viewport.scrollY)
        assertEquals("Save must retain the unapplied offset", 37, panel.bodyY)
        panel.bindTestRows(ready = true, count = 60)
        await("Returning ready rows must consume the offset") { viewport.scrollY == 37 }
        viewport.scrollTo(0, 90)
        panel.bindTestRows(ready = true, count = 61)
        await("Rebound rows must finish layout") { !panel.body.isLayoutRequested && !viewport.isLayoutRequested }
        assertEquals("Restore must only run once", 90, viewport.scrollY)
        assertEquals(90, panel.bodyY)
    }

    private fun landscapeSetup(font: Float) {
        RuntimeEnvironment.setFontScale(font)
        val name = "Centeral-QA-Pair-${"1".repeat(32)}"
        lateinit var provider: AccountTestProvider
        val host = standalone {
            provider = it
            it.availableResources = syncFixtureResources(app, mapOf("e".repeat(32) to name))
            it.canWrite = false
        }
        val launcher = "Set up folder $name"
        click(host.get().window.decorView, launcher)
        val panel = dialog()
        val mutations = provider.mutations
        val reason = requireNotNull(text(panel.decor, "This account currently has read-only access."))
        val scroll = generateSequence(reason.parent) { it.parent }.filterIsInstance<android.widget.ScrollView>().first()
        fun rect(view: View): android.graphics.Rect {
            val bounds = android.graphics.Rect()
            assertTrue("Clipped ${view.tag}", view.getGlobalVisibleRect(bounds))
            assertEquals(view.height, bounds.height())
            assertEquals(view.width, bounds.width())
            return bounds
        }
        panel.awaitSettledPanel()
        await("Read-only guidance never became fully visible at the initial scroll position") {
            val bounds = Rect()
            reason.isLaidOut && !reason.isLayoutRequested && reason.getGlobalVisibleRect(bounds) &&
                bounds.width() == reason.width && bounds.height() == reason.height
        }
        val line = requireNotNull(reason.layout)
        assertEquals(reason.text.length, line.getLineEnd(line.lineCount - 1))
        assertEquals(0, scroll.scrollY)
        assertTrue(rect(reason).bottom <= IntArray(2).also(mode(panel, SyncMode.ReceiveOnly)::getLocationOnScreen)[1])
        for (choice in SyncMode.entries) {
            val chip = mode(panel, choice)
            assertEquals(!choice.publishes, chip.isEnabled)
            assertEquals(!choice.publishes, chip.isChecked)
            if (choice.publishes) assertFalse(chip.performClick())
        }
        fun actionBounds() = listOf("Choose local folder for $name", "Cancel").map {
            val action = requireNotNull(button(panel.decor, it))
            assertFalse(generateSequence(action.parent) { parent -> parent.parent }.any { parent -> parent === scroll })
            val target = rect(action.parent as View)
            assertTrue(target.width() >= action.context.dp(48) && target.height() >= action.context.dp(48))
            target
        }
        val before = actionBounds()
        assertFalse(Rect.intersects(before[0], before[1]))
        val receive = mode(panel, SyncMode.ReceiveOnly)
        if (font > 1f) receive.requestRectangleOnScreen(Rect(0, 0, receive.width, receive.height), true)
        assertTrue("Receive only must fit inside the body", rect(scroll).contains(rect(receive)))
        assertEquals(before, actionBounds())

        click(panel.decor, "Folder details for $name")
        val accountLabel = "Account ID: $TEST_SYNC_ACCOUNT"
        await("Expanded folder identity did not lay out inside the body") {
            text(panel.decor, accountLabel)?.let { it.isLaidOut && !it.isLayoutRequested } == true && !scroll.isLayoutRequested
        }
        val viewport = rect(scroll)
        val expandedActions = actionBounds()
        assertFalse(Rect.intersects(expandedActions[0], expandedActions[1]))
        assertTrue(expandedActions.all { it.top >= viewport.bottom })

        val body = scroll.getChildAt(0)
        val end = (body.height - scroll.height + scroll.paddingTop + scroll.paddingBottom).coerceAtLeast(0)
        scroll.scrollTo(0, end)
        assertEquals("The viewport must reach the end of the expanded details", end, scroll.scrollY)
        val account = requireNotNull(text(panel.decor, accountLabel))
        assertTrue("The whole final account ID must be visible", viewport.contains(rect(account)))
        val accountLayout = requireNotNull(account.layout)
        assertEquals(accountLabel.length, accountLayout.getLineEnd(accountLayout.lineCount - 1))
        repeat(accountLayout.lineCount) { assertEquals(0, accountLayout.getEllipsisCount(it)) }
        assertEquals(expandedActions, actionBounds())
        assertEquals(mutations, provider.mutations)
        assertFalse(PendingFolderPicker(prefs).hasPending())
        assertTrue(app.contentResolver.persistedUriPermissions.isEmpty())
    }

    @Test fun availableOfferRetainsDetailsAcrossSharingRefreshAndLossOfGroupAccess() {
        val id = "e".repeat(32)
        val name = "Shared project"
        fun group(key: String, label: String, grants: Int?) =
            JSONObject().put("id", key).put("name", label).apply {
                grants?.let { count ->
                    put("resources", JSONArray(listOf("files", "manifest", "entries").take(count).map {
                        JSONObject().put("app_id", CenteralClient.APP_ID).put("resource_id", "sync/$id/$it")
                    }))
                }
            }
        lateinit var provider: AccountTestProvider
        val host = standalone {
            provider = it
            it.canWrite = false
            it.availableResources = syncFixtureResources(app, mapOf(id to name))
            it.groups = JSONArray().put(group("z", "Zulu", 3)).put(group("b", "Beta   Team", 3))
                .put(group("zero", "Hidden", 0)).put(group("p", "Aardvark", 1))
                .put(group("a", "Alpha", 3)).put(group("missing", "Unknown scope", null))
        }
        val root = host.get().window.decorView
        val foreground = owner(host)
        val cardTag = "card:offer:$TEST_SYNC_ACCOUNT:$id"
        val initial = "Shared with 3 groups; sharing needs attention; other access unavailable"
        val preview = "$initial\nGroups: Alpha, Beta Team · +1 more"
        await("Collapsed available offer did not publish the complete-group preview") {
            val row = root.findViewWithTag<View>(cardTag)
            !foreground.state.value.busy && row != null && text(row, preview) != null &&
                button(row, "Set up folder $name") != null
        }
        val card = requireNotNull(root.findViewWithTag<View>(cardTag))
        val setup = requireNotNull(button(card, "Set up folder $name"))
        val details = requireNotNull(button(card, "Folder details for $name"))
        fun label(key: String): TextView? = card.findViewWithTag("text:$key")
        fun shownText(key: String): String? = label(key)?.takeIf { it.isShown }?.text?.toString()
        fun groupRows() = card.descendants().filterIsInstance<TextView>()
            .filter { (it.tag as? String)?.startsWith("text:group:") == true }.toList()
        fun sameOffer() {
            assertSame(card, root.findViewWithTag<View>(cardTag))
            assertSame(details, button(card, "Folder details for $name"))
            assertSame(setup, button(card, "Set up folder $name"))
            assertEquals("Folder access: Read only", shownText("access"))
        }
        sameOffer()
        assertEquals(preview, shownText("sharing"))
        assertNull(label("space"))
        assertNull(label("account"))
        assertNull(label("sharing-details"))
        assertTrue(groupRows().isEmpty())

        val beforeExpand = provider.mutations
        click(card, "Folder details for $name")
        await("Offer details did not open on the card") { shownText("sharing-details") == initial }
        sameOffer()
        assertEquals(preview, shownText("sharing"))
        assertEquals(initial, shownText("sharing-details"))
        assertEquals("Space ID: $id", shownText("space"))
        assertEquals("Access account ID: $TEST_SYNC_ACCOUNT", shownText("account"))
        val partial = "Group: Aardvark\nSharing needs attention\nGroup ID: p"
        val alpha = "Group: Alpha\nShared\nGroup ID: a"
        val beta = "Group: Beta   Team\nShared\nGroup ID: b"
        val zulu = "Group: Zulu\nShared\nGroup ID: z"
        assertEquals(listOf(partial, alpha, beta, zulu), groupRows().map { it.text.toString() })
        assertTrue(groupRows().all { it.isShown && it.isTextSelectable })
        assertEquals(beforeExpand, provider.mutations)

        provider.groups = JSONArray().put(group("b", "Beta   Team", 2)).put(group("p", "Aardvark", 3))
        click(root, "Refresh and sync")
        val changed = "Shared with 1 group; sharing needs attention"
        await("Expanded offer did not adopt the changed group grants") {
            !foreground.state.value.busy && shownText("sharing-details") == changed
        }
        sameOffer()
        assertEquals("$changed\nGroup: Aardvark", shownText("sharing"))
        assertEquals(listOf("Group: Aardvark\nShared\nGroup ID: p",
            "Group: Beta   Team\nSharing needs attention\nGroup ID: b"), groupRows().map { it.text.toString() })
        assertTrue(groupRows().all { it.isShown && it.isTextSelectable })

        provider.beforeRead = { operation ->
            if (operation == "list_groups") throw SecurityException("This operation is outside the app's approved permissions.")
        }
        click(root, "Refresh and sync")
        val unavailable = "Group sharing status unavailable"
        await("A group-only refusal did not update the still-expanded offer") {
            val state = foreground.state.value
            !state.busy && !state.snapshot.sharingProjectionAvailable && state.snapshot.availableAccessCurrent &&
                shownText("sharing") == unavailable && shownText("sharing-details") == unavailable
        }
        sameOffer()
        assertEquals(unavailable, shownText("sharing"))
        assertNotSame(label("sharing"), label("sharing-details"))
        assertEquals("Access account ID: $TEST_SYNC_ACCOUNT", shownText("account"))
        assertTrue(groupRows().isEmpty())
        click(card, "Folder details for $name")
        await("Collapsing the unavailable offer left expanded identity rows") { label("sharing-details") == null }
        sameOffer()
        assertEquals(unavailable, shownText("sharing"))
        assertNull(label("space"))
        assertNull(label("account"))

        provider.beforeRead = {}
        provider.groups = JSONArray()
        click(root, "Refresh and sync")
        await("A successful empty group read was treated as unavailable") {
            val state = foreground.state.value
            !state.busy && state.snapshot.sharingProjectionAvailable &&
                shownText("sharing") == "Not shared with a group"
        }
        sameOffer()
        assertNull(label("sharing-details"))
        assertTrue(groupRows().isEmpty())
        assertFalse(PendingFolderPicker(prefs).hasPending())
        assertTrue(SyncRepository(app).sets().isEmpty())
    }

    @Test fun catalogRenameInsertionAndBackRetainTheExactLauncherAndSetupChoice() {
        val id = "e".repeat(32)
        val neighbor = "d".repeat(32)
        lateinit var provider: AccountTestProvider
        val host = standalone {
            provider = it
            it.availableResources = syncFixtureResources(app, mapOf(id to "Original folder"))
        }
        val root = host.get().window.decorView
        val launcherLabel = "Set up folder Original folder"
        await("No catalog action") { button(root, launcherLabel) != null }
        val launcher = requireNotNull(button(root, launcherLabel))
        assertTrue(launcher.requestFocusFromTouch())
        click(root, launcherLabel)
        val first = dialog()
        val selected = mode(first, SyncMode.ReceiveOnly)
        assertTrue(selected.performClick())
        await("Mode did not update") { selected.isChecked }
        provider.availableResources = syncFixtureResources(app, linkedMapOf(neighbor to "Adjacent folder", id to "Renamed folder"))
        assertTrue(owner(host).submit(SyncForegroundAction.RefreshAndSync))
        await("Renamed catalog item replaced setup or lost the draft") {
            first.isShowing && !owner(host).state.value.busy && text(first.decor, "Set up folder · Renamed folder") != null &&
                button(first.decor, "Choose local folder for Renamed folder") != null && selected.isChecked
        }
        val mutations = provider.mutations
        owner(host).reportLocalFailure(IllegalStateException("Local setup feedback"))
        await("Refresh feedback replaced the open setup") {
            text(first.decor, "Local setup feedback") != null && mode(first, SyncMode.ReceiveOnly) === selected && selected.isChecked
        }
        click(first.decor, "Folder details for Renamed folder")
        await("Missing original folder identity after insertion") { text(first.decor, "Space ID: $id") != null }
        assertNull(text(first.decor, "Space ID: $neighbor"))
        (first as ComponentDialog).onBackPressedDispatcher.onBackPressed()
        await("Back left setup open") { !first.isShowing }
        host.focusAttachedWindow()
        await("Back did not return keyboard focus to the same renamed launcher") {
            button(root, "Set up folder Renamed folder") === launcher && launcher.hasFocus()
        }
        click(root, "Set up folder Renamed folder")
        val reopened = dialog()
        assertTrue(mode(reopened, SyncMode.ReceiveOnly).isChecked)
        assertNull(text(reopened.decor, "Space ID: $id"))
        click(reopened.decor, "Cancel")
        await("Cancel left setup open") { !reopened.isShowing }
        assertFalse(PendingFolderPicker(prefs).hasPending())
        assertTrue(app.contentResolver.persistedUriPermissions.isEmpty())
        assertTrue(SyncRepository(app).sets().isEmpty())
        assertEquals(mutations, provider.mutations)

        host.focusAttachedWindow()
        val folder = requireNotNull(root.findViewWithTag<View>("card:offer:$TEST_SYNC_ACCOUNT:$id"))
        val adjacent = requireNotNull(root.findViewWithTag<View>("card:offer:$TEST_SYNC_ACCOUNT:$neighbor"))
        val list = folder.parent as ViewGroup
        assertTrue(list.indexOfChild(adjacent) in 0 until list.indexOfChild(folder))
        val details = requireNotNull(button(folder, "Folder details for Renamed folder"))
        assertTrue(details.requestFocusFromTouch())
        provider.availableResources = syncFixtureResources(app, linkedMapOf(id to "Renamed folder", neighbor to "Adjacent folder"))
        assertTrue(owner(host).submit(SyncForegroundAction.RefreshAndSync))
        await("Reordering existing offers lost the focused details action") {
            !owner(host).state.value.busy && list.indexOfChild(folder) in 0 until list.indexOfChild(adjacent) &&
                root.findFocus() === details
        }
    }

    @Test @Config(sdk = [28, 35])
    fun setupBackBeforeExitFrameRestoresFocusToRenamedLauncherAfterRecreation() =
        assertSetupBackFocusAfterRecreation(newerInput = false)

    @Test @Config(sdk = [28, 35])
    fun newerFocusInputWinsAfterSetupBackBeforeExitFrameAndRecreation() =
        assertSetupBackFocusAfterRecreation(newerInput = true)

    private fun assertSetupBackFocusAfterRecreation(newerInput: Boolean) {
        val folderId = "e".repeat(32)
        val neighborId = "d".repeat(32)
        val launcherTag = "setup:$TEST_SYNC_ACCOUNT:$folderId"
        val originalLabel = "Set up folder Original folder"
        val renamedLabel = "Set up folder Renamed folder"
        lateinit var provider: AccountTestProvider
        val host = standalone {
            provider = it
            it.availableResources = syncFixtureResources(app,
                linkedMapOf(folderId to "Original folder", neighborId to "Adjacent folder"))
        }
        fun isBefore(root: View, firstId: String, secondId: String): Boolean {
            val first = root.findViewWithTag<View>("card:offer:$TEST_SYNC_ACCOUNT:$firstId") ?: return false
            val second = root.findViewWithTag<View>("card:offer:$TEST_SYNC_ACCOUNT:$secondId") ?: return false
            val parent = first.parent as ViewGroup
            return second.parent === parent && parent.indexOfChild(first) < parent.indexOfChild(second)
        }

        val originalActivity = host.get()
        val originalDecor = originalActivity.window.decorView
        await("Original Setup launcher and catalog order must be ready") {
            originalDecor.hasWindowFocus() && button(originalDecor, originalLabel) != null &&
                isBefore(originalDecor, folderId, neighborId)
        }
        val originalLauncher = requireNotNull(button(originalDecor, originalLabel))
        assertEquals(launcherTag, originalLauncher.tag)
        assertTrue(originalLauncher.requestFocusFromTouch())
        assertFalse(originalDecor.isInTouchMode)
        assertSame("The original folder launcher must own keyboard focus before opening", originalLauncher,
            originalDecor.findFocus())
        assertTrue(originalLauncher.performClick())
        val panel = dialog() as NativeFloatingDialog
        assertNotNull(text(panel.decor, "Set up folder · Original folder"))

        provider.availableResources = syncFixtureResources(app,
            linkedMapOf(neighborId to "Adjacent folder", folderId to "Renamed folder"))
        assertTrue(owner(host).submit(SyncForegroundAction.RefreshAndSync))
        await("The open Setup and its retained launcher must follow the rename and reorder") {
            panel.isShowing && text(panel.decor, "Set up folder · Renamed folder") != null &&
                button(originalDecor, renamedLabel) === originalLauncher && isBefore(originalDecor, neighborId, folderId)
        }
        panel.awaitSettledPanel()
        assertFalse(panel.isDismissalRequested)
        assertTrue(panel.decor.hasWindowFocus())
        assertTrue(panel.onBackPressedDispatcher.hasEnabledCallbacks())

        // Use the same unhandled configuration change and frame witness as the Add and Mode tests.
        val previous = Configuration(originalActivity.resources.configuration)
        val next = Configuration(previous).apply {
            hardKeyboardHidden = if (hardKeyboardHidden == Configuration.HARDKEYBOARDHIDDEN_YES)
                Configuration.HARDKEYBOARDHIDDEN_NO else Configuration.HARDKEYBOARDHIDDEN_YES
        }
        val changes = previous.diff(next)
        assertEquals(ActivityInfo.CONFIG_KEYBOARD_HIDDEN, changes)
        val metrics = android.util.DisplayMetrics().apply { setTo(originalActivity.resources.displayMetrics) }
        val choreographer = android.view.Choreographer.getInstance()
        var observedFrames = 0
        var framesAtRetirement: Int? = null
        var uptimeAtRetirement: Long? = null
        val frameWitness = android.view.Choreographer.FrameCallback { observedFrames++ }
        val retirementWitness = androidx.lifecycle.LifecycleEventObserver { _, event ->
            if (event == androidx.lifecycle.Lifecycle.Event.ON_DESTROY) {
                framesAtRetirement = observedFrames
                uptimeAtRetirement = android.os.SystemClock.uptimeMillis()
            }
        }
        originalActivity.lifecycle.addObserver(retirementWitness)
        choreographer.postFrameCallback(frameWitness)
        val inputTime = android.os.SystemClock.uptimeMillis()
        try {
            val down = KeyEvent(inputTime, inputTime, KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_BACK, 0)
            val up = KeyEvent(inputTime, inputTime, KeyEvent.ACTION_UP, KeyEvent.KEYCODE_BACK, 0)
            assertTrue(panel.dispatchKeyEvent(down))
            assertTrue(panel.dispatchKeyEvent(up))
            assertTrue("The framework must track and accept Back", up.isTracking && !up.isCanceled)
            assertTrue("Back must request dismissal before state is saved", panel.isDismissalRequested)
            assertTrue("The accepted exit must still have its original window",
                panel.isShowing && panel.decor.isAttachedToWindow && panel.decor.windowToken != null)
            assertEquals(0, observedFrames)
            host.configurationChange(next, metrics, changes).visible()
        } finally {
            choreographer.removeFrameCallback(frameWitness)
            originalActivity.lifecycle.removeObserver(retirementWitness)
        }
        assertEquals("The old Activity must retire before the first exit frame", 0, framesAtRetirement)
        assertEquals("No animation time may elapse before retirement", inputTime, uptimeAtRetirement)
        assertNotSame(originalActivity, host.get())
        assertEquals(next.hardKeyboardHidden, host.get().resources.configuration.hardKeyboardHidden)
        assertFalse(panel.isShowing)
        assertFalse(panel.decor.isAttachedToWindow)

        val replacementDecor = host.get().window.decorView
        // Deliver window focus after the replacement renders, so newer input can precede the deferred return.
        await("Replacement must lay out the reordered catalog before receiving window focus") {
            replacementDecor.isAttachedToWindow && replacementDecor.isLaidOut && !replacementDecor.isLayoutRequested &&
                !replacementDecor.hasWindowFocus() && button(replacementDecor, renamedLabel) != null &&
                isBefore(replacementDecor, neighborId, folderId)
        }
        assertFalse("Accepted Back must keep Setup closed on the replacement",
            ShadowDialog.getShownDialogs().any { it.isShowing })
        val replacementLauncher = requireNotNull(button(replacementDecor, renamedLabel))
        assertNotSame(originalLauncher, replacementLauncher)
        assertSame(replacementLauncher, replacementDecor.findViewWithTag<View>(launcherTag))
        // Robolectric creates API 35's replacement ViewRoot in touch mode. Admit keyboard
        // mode on the neutral page, without dispatching input or repairing launcher focus.
        val page = replacementDecor.findViewById<ViewGroup>(android.R.id.content).getChildAt(0)
        assertTrue(page.requestFocusFromTouch())
        assertSame(page, replacementDecor.findFocus())
        assertFalse(replacementDecor.isInTouchMode)
        assertFalse(replacementDecor.hasWindowFocus())
        host.windowFocusChanged(true)
        assertFalse("The replacement must be in keyboard mode before the focus return", replacementDecor.isInTouchMode)
        assertNotSame("The pending return must not already have run", replacementLauncher, replacementDecor.findFocus())

        if (newerInput) {
            val details = requireNotNull(button(replacementDecor, "Folder details for Adjacent folder"))
            assertTrue("Newer focus input must be accepted before the deferred return runs",
                details.performAccessibilityAction(AccessibilityNodeInfo.ACTION_FOCUS, null))
            assertSame(details, replacementDecor.findFocus())
            var frames = 0
            await("Replacement must regain window focus and process the deferred return") {
                ++frames >= 4 && replacementDecor.hasWindowFocus()
            }
            assertSame("Newer focus must win over the saved Setup return", details, replacementDecor.findFocus())
        } else {
            await("Back must return keyboard focus to the renamed launcher for the original folder after recreation") {
                replacementDecor.hasWindowFocus() && replacementDecor.findFocus() === replacementLauncher
            }
        }
        assertFalse("The replacement must remain in keyboard mode", replacementDecor.isInTouchMode)
        assertFalse("Setup must remain closed after the focus handoff", ShadowDialog.getShownDialogs().any { it.isShowing })
    }

    @Test @Config(sdk = [28, 35])
    fun cancellingSetupDuringLoadingReturnsFocusWhenTheLauncherIsReady() {
        val id = "e".repeat(32)
        lateinit var provider: AccountTestProvider
        val host = standalone {
            provider = it
            it.availableResources = syncFixtureResources(app, mapOf(id to "Archive"))
        }
        val root = host.get().window.decorView
        await("Missing setup launcher") { button(root, "Set up folder Archive") != null }
        val launcher = requireNotNull(button(root, "Set up folder Archive"))
        assertTrue(launcher.requestFocusFromTouch())
        click(root, "Set up folder Archive")
        val panel = dialog()
        panel.awaitSettledPanel()
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        provider.beforeScoped = {
            entered.countDown()
            check(release.await(20, TimeUnit.SECONDS))
        }
        try {
            assertTrue(owner(host).submit(SyncForegroundAction.RefreshAndSync))
            await("Loading must disable the retained launcher before cancellation") {
                entered.count == 0L && owner(host).state.value.busy && !launcher.isEnabled
            }
            assertFalse(launcher.hasFocus())
            click(panel.decor, "Cancel")
            await("Setup did not close while loading") { !panel.isShowing }
            host.focusAttachedWindow()
            await("Page must regain window focus while loading remains held") {
                root.hasWindowFocus() && owner(host).state.value.busy
            }
        } finally {
            release.countDown()
        }
        await("Loading did not settle with the original launcher enabled") {
            !owner(host).state.value.busy && launcher.isEnabled &&
                button(root, "Set up folder Archive") === launcher
        }
        assertTrue("Page lost window focus before the focus-return check", root.hasWindowFocus())
        assertFalse("The focus-return fixture must remain in keyboard mode", root.isInTouchMode)
        await("Ready launcher did not regain keyboard focus after Cancel during loading") {
            launcher.hasFocus()
        }
        assertSame(launcher, button(root, "Set up folder Archive"))
        assertFalse(panel.isShowing)
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-mdpi")
    fun standaloneAddNameKeepsEditingDuringHeldForegroundRefresh() {
        lateinit var provider: AccountTestProvider
        val host = standalone { provider = it }
        val activity = host.get()
        val root = activity.window.decorView
        val refreshOwner = owner(host)
        val folders = prefs.getString("sets", null)
        assertTrue(folders == null || JSONArray(folders).length() == 0)
        assertFalse(PendingFolderPicker(prefs).hasPending())
        await("Idle standalone catalog admits Add") {
            !refreshOwner.state.value.busy && button(root, "Add folder") != null
        }
        click(root, "Add folder")
        val panel = dialog()
        panel.awaitSettledPanel()
        val decor = panel.decor
        val token = requireNotNull(decor.windowToken)
        val name = editor(panel)
        assertNotNull(text(decor, "New sync space"))
        assertTrue(mode(panel, SyncMode.SendReceive).isChecked)
        assertEquals("", name.text.toString())
        assertTrue("One initial Name focus request is required", name.requestFocus())
        val draft = "R28 held draft"
        val edited = "$draft!"
        val input = requireNotNull(name.onCreateInputConnection(android.view.inputmethod.EditorInfo()))
        assertTrue("The real Name editor accepts the initial draft", input.commitText(draft, 1))

        // The usual button helper filters disabled buttons out. Retain the live control for both states.
        fun chooseButton() = decor.descendants().filterIsInstance<NativeMaterialButtonView>()
            .singleOrNull { it.isShown && it.contentDescription == "Choose folder" }
        await("Focused draft and enabled Choose are visible before refreshing") {
            name.isAttachedToWindow && name.isShown && name.isEnabled && name.hasFocus() &&
                decor.findFocus() === name && decor.hasWindowFocus() &&
                name.text.toString() == draft && name.selectionStart == draft.length && name.selectionEnd == draft.length &&
                chooseButton()?.isEnabled == true && !refreshOwner.state.value.busy
        }
        val choose = requireNotNull(chooseButton())
        val revision = refreshOwner.state.value.completionRevision
        val originalErrors = refreshOwner.state.value.snapshot.errors
        assertNull(shadowOf(activity).nextStartedActivityForResult)
        assertNull(provider.beforeScoped)

        fun requireSameEditor() {
            assertSame(activity, host.get())
            assertEquals(listOf(panel), ShadowDialog.getShownDialogs().filter { it.isShowing })
            assertSame(choose, chooseButton())
            assertSame(name, editor(panel))
            assertTrue(name.isAttachedToWindow && name.rootView === decor && decor.hasWindowFocus())
            assertEquals(token, decor.windowToken)
        }
        fun requireDraft(stage: String, expected: String) {
            assertEquals("$stage exact Name text", expected, name.text.toString())
            assertEquals("$stage Name caret start", expected.length, name.selectionStart)
            assertEquals("$stage Name caret end", expected.length, name.selectionEnd)
        }
        var firstDeparture: String? = null
        val focusTrace = android.view.ViewTreeObserver.OnGlobalFocusChangeListener { old, next ->
            if (firstDeparture == null && old === name && next !== name) {
                firstDeparture = "next=${next?.javaClass?.name}, Name enabled=${name.isEnabled}, Choose enabled=${choose.isEnabled}"
                println("R28 standalone held refresh first focus departure: $firstDeparture")
            }
        }
        val tree = decor.viewTreeObserver
        tree.addOnGlobalFocusChangeListener(focusTrace)
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        val providerHeld = java.util.concurrent.atomic.AtomicBoolean()
        provider.beforeScoped = {
            check(Looper.myLooper() != Looper.getMainLooper())
            providerHeld.set(true)
            entered.countDown()
            try { check(release.await(20, TimeUnit.SECONDS)) }
            finally { providerHeld.set(false) }
        }
        var firstFailure: Throwable? = null
        try {
            try {
                assertTrue("Admit one real foreground refresh", refreshOwner.submit(SyncForegroundAction.RefreshAndSync))
                await("Held scoped refresh renders the retained Choose control disabled") {
                    entered.count == 0L && providerHeld.get() && refreshOwner.state.value.busy &&
                        chooseButton() === choose && !choose.isEnabled
                }
                requireSameEditor()
                assertEquals(revision, refreshOwner.state.value.completionRevision)
                assertTrue("Scoped provider response is still held at the editor checkpoint", providerHeld.get())
                println("R28 standalone held refresh before release: Choose enabled=${choose.isEnabled}, " +
                    "Name enabled=${name.isEnabled}, focused=${name.hasFocus() && decor.findFocus() === name}, " +
                    "text=${name.text}, caret=${name.selectionStart}/${name.selectionEnd}")
                requireDraft("Held refresh", draft)
                assertTrue("Unrelated held refresh must keep Name enabled while Choose is disabled", name.isEnabled)
                assertTrue("Name must keep editing focus during held refresh", name.hasFocus() && decor.findFocus() === name)
                assertNull("Name must not depart focus during the held interval", firstDeparture)

                // Use the focus owner after the disabled-Choose bind; do not refocus or repair its caret.
                val focused = requireNotNull(decor.findFocus())
                assertSame(name, focused)
                val heldInput = requireNotNull(focused.onCreateInputConnection(android.view.inputmethod.EditorInfo()))
                fun held() = entered.count == 0L && release.count == 1L && providerHeld.get() &&
                    refreshOwner.state.value.busy && refreshOwner.state.value.completionRevision == revision &&
                    chooseButton() === choose && !choose.isEnabled && decor.findFocus() === name && name.isEnabled
                assertTrue("Provider must still be blocked at input dispatch", held())
                assertTrue("Focused Name accepts input during unrelated refresh", heldInput.commitText("!", 1))
                await("Held edit appears at the untouched insertion point while refresh still owns the response") {
                    held() && name.text.toString() == edited && name.selectionStart == edited.length &&
                        name.selectionEnd == edited.length
                }
                requireSameEditor()
                requireDraft("Edited before release", edited)
                assertNull(firstDeparture)
                assertEquals(folders, prefs.getString("sets", null))
                assertFalse(PendingFolderPicker(prefs).hasPending())
                assertNull(shadowOf(activity).peekNextStartedActivityForResult())
                assertTrue("Held edit was observed before releasing the provider", held())
            } catch (failure: Throwable) {
                firstFailure = failure
            } finally {
                release.countDown()
                provider.beforeScoped = null
            }

            try {
                await("Released refresh settles and re-enables the same Choose control") {
                    !refreshOwner.state.value.busy && chooseButton() === choose && choose.isEnabled
                }
                requireSameEditor()
                assertEquals("Exactly one owner operation completed", revision + 1L, refreshOwner.state.value.completionRevision)
                assertEquals(originalErrors, refreshOwner.state.value.snapshot.errors)
                assertEquals(folders, prefs.getString("sets", null))
                assertFalse(PendingFolderPicker(prefs).hasPending())
                assertNull(shadowOf(activity).nextStartedActivityForResult)
                println("R28 standalone held refresh after release: Choose enabled=${choose.isEnabled}, " +
                    "Name enabled=${name.isEnabled}, focused=${name.hasFocus() && decor.findFocus() === name}, " +
                    "text=${name.text}, caret=${name.selectionStart}/${name.selectionEnd}")
            } catch (failure: Throwable) {
                val original = firstFailure ?: throw failure
                original.addSuppressed(failure)
            }
            firstFailure?.let { throw it }

            requireDraft("Released refresh", edited)
            assertTrue("Selection and input must continue without focus repair", name.isEnabled && decor.findFocus() === name)
            val keyboard = android.view.inputmethod.BaseInputConnection(decor, false)
            val down = android.os.SystemClock.uptimeMillis()
            for (action in listOf(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.ACTION_UP)) {
                keyboard.sendKeyEvent(android.view.KeyEvent(down, android.os.SystemClock.uptimeMillis(), action,
                    android.view.KeyEvent.KEYCODE_Z, 0, 0, android.view.KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0,
                    android.view.InputDevice.SOURCE_KEYBOARD))
            }
            await("One unassisted key extends the same draft") { name.text.toString() == "${edited}z" }
            requireSameEditor()
            requireDraft("Unassisted continuation", "${edited}z")
            assertTrue(name.hasFocus() && decor.findFocus() === name)
            assertNull(firstDeparture)
        } finally {
            if (tree.isAlive) tree.removeOnGlobalFocusChangeListener(focusTrace)
        }
        click(decor, "Cancel")
        await("Cancel closes the existing Add draft") { !panel.isShowing }
        assertEquals(folders, prefs.getString("sets", null))
        assertFalse(PendingFolderPicker(prefs).hasPending())
        assertNull(shadowOf(activity).nextStartedActivityForResult)
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-mdpi")
    fun standaloneAddNameLocksForOwnPickerAndReturnsUnchangedAfterCancellation() {
        lateinit var provider: AccountTestProvider
        val host = standalone { provider = it }
        val activity = host.get()
        val root = activity.window.decorView
        val pickerOwner = owner(host)
        val journal = PendingFolderPicker(prefs)
        fun ownerIdle() = pickerOwner.state.value.let {
            !it.busy && !it.preparingFolderSelection && it.pickerLaunchRequest == null
        }
        await("Idle standalone catalog admits Add") { ownerIdle() && button(root, "Add folder") != null }
        click(root, "Add folder")
        val panel = dialog()
        panel.awaitSettledPanel()
        val decor = panel.decor
        val token = requireNotNull(decor.windowToken)
        val name = editor(panel)
        fun chooseButton() = decor.descendants().filterIsInstance<NativeMaterialButtonView>()
            .singleOrNull { it.isShown && it.contentDescription == "Choose folder" }

        assertEquals("", name.text.toString())
        assertTrue(name.requestFocus())
        val draft = "R28 picker draft"
        val caret = 5
        val input = requireNotNull(name.onCreateInputConnection(android.view.inputmethod.EditorInfo()))
        assertTrue(input.commitText(draft, 1))
        assertTrue(input.setSelection(caret, caret))
        await("Same-window focused draft with an interior caret and enabled Choose") {
            ownerIdle() && decor.hasWindowFocus() && decor.findFocus() === name && name.isEnabled &&
                name.text.toString() == draft && name.selectionStart == caret && name.selectionEnd == caret &&
                chooseButton()?.isEnabled == true
        }
        val choose = requireNotNull(chooseButton())
        val folders = prefs.getString("sets", null)
        val mutations = provider.mutations
        val errors = pickerOwner.state.value.snapshot.errors
        assertTrue(folders == null || JSONArray(folders).length() == 0)
        assertTrue(app.contentResolver.persistedUriPermissions.isEmpty())
        assertFalse(journal.hasPending())
        assertNull(shadowOf(activity).nextStartedActivityForResult)
        assertNull(provider.beforeScoped)

        fun requireSameDraft(stage: String) {
            assertSame(activity, host.get())
            assertEquals(listOf(panel), ShadowDialog.getShownDialogs().filter { it.isShowing })
            assertSame(choose, chooseButton())
            assertSame(name, editor(panel))
            assertTrue(name.isAttachedToWindow && name.isShown && name.rootView === decor)
            assertEquals(token, decor.windowToken)
            assertEquals("$stage Name text", draft, name.text.toString())
            assertEquals("$stage Name selection start", caret, name.selectionStart)
            assertEquals("$stage Name selection end", caret, name.selectionEnd)
        }
        var requestCode: Int? = null
        fun captureTreeLaunch(): Boolean {
            val launch = shadowOf(activity).nextStartedActivityForResult ?: return false
            assertEquals(Intent.ACTION_OPEN_DOCUMENT_TREE, launch.intent.action)
            assertNull("Only one document-tree picker should launch", requestCode)
            requestCode = launch.requestCode
            return true
        }
        var firstFailure: Throwable? = null
        fun checkStage(checks: () -> Unit) {
            try {
                checks()
            } catch (failure: Throwable) {
                val original = firstFailure
                if (original == null) firstFailure = failure else original.addSuppressed(failure)
            }
        }

        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        val providerHeld = java.util.concurrent.atomic.AtomicBoolean()
        provider.beforeScoped = {
            check(Looper.myLooper() != Looper.getMainLooper())
            providerHeld.set(true)
            entered.countDown()
            try { check(release.await(20, TimeUnit.SECONDS)) }
            finally { providerHeld.set(false) }
        }
        try {
            checkStage {
                assertTrue("Perform the enabled Add Choose folder action", choose.performClick())
                await("Background scoped callback holds real preparation and the same Choose is disabled") {
                    entered.count == 0L && providerHeld.get() && pickerOwner.state.value.preparingFolderSelection &&
                        chooseButton() === choose && !choose.isEnabled
                }
                assertFalse("No Android picker launch before releasing preparation", captureTreeLaunch())
                assertNull(pickerOwner.state.value.pickerLaunchRequest)
                assertFalse(journal.hasPending())
                assertTrue(decor.hasWindowFocus())
                requireSameDraft("Held preparation")
                assertFalse("Own held preparation disables the retained Name", name.isEnabled)
                assertTrue("The scoped callback was still held at the UI checkpoint", providerHeld.get())
            }
        } finally {
            release.countDown()
            provider.beforeScoped = null
        }

        try {
            checkStage {
                await("Released preparation launches the Android document-tree picker") {
                    requestCode != null || captureTreeLaunch()
                }
                await("The launched picker retains its journal and the owner acknowledges the launch") {
                    !providerHeld.get() && journal.hasPending() && ownerIdle()
                }
                requireSameDraft("Launched picker")
                assertFalse("Name stays disabled while its document-tree picker is pending", name.isEnabled)
                assertFalse("Choose stays disabled while its document-tree picker is pending", choose.isEnabled)
            }
        } finally {
            requestCode?.let { code ->
                checkStage {
                    assertTrue("Deliver RESULT_CANCELED to the launched picker registration",
                        activity.activityResultRegistry.dispatchResult(code, Activity.RESULT_CANCELED, null))
                }
            }
        }
        checkStage {
            await("The picker cancellation settles its journal and re-enables the same form") {
                ownerIdle() && !journal.hasPending() && chooseButton() === choose && choose.isEnabled && name.isEnabled
            }
            requireSameDraft("Picker canceled")
            assertEquals(errors, pickerOwner.state.value.snapshot.errors)
        }
        checkStage {
            click(decor, "Cancel")
            await("Cancel closes the original Add form with no pending picker") {
                !panel.isShowing && ownerIdle() && !journal.hasPending()
            }
            assertEquals(folders, prefs.getString("sets", null))
            assertEquals(provider.mutationDiagnostics(), mutations, provider.mutations)
            assertTrue(app.contentResolver.persistedUriPermissions.isEmpty())
            assertNull(shadowOf(activity).nextStartedActivityForResult)
        }
        firstFailure?.let { throw it }
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-mdpi")
    fun addNameStaysLockedUntilOwnPickerCompletionAcrossPresentationReplacement() {
        AppInitializer.getInstance(app).initializeComponent(WorkManagerInitializer::class.java)
        val journal = PendingFolderPicker(prefs)
        val grants = PickerGrants()
        val draft = "R28 submitted draft"
        val caret = 5
        val folders = prefs.getString("sets", null)
        val publishCompletion = kotlinx.coroutines.CompletableDeferred<Unit>()
        var submitted: PendingFolderOperation? = null
        var consumptionStarted = false
        var consumedRevision = 0L
        val backend = object : SyncForegroundBackend {
            override fun observe(changed: () -> Unit) = AutoCloseable { }
            override fun snapshot() = SyncForegroundSnapshot(
                accountId = TEST_SYNC_ACCOUNT, consumedPickerRevision = consumedRevision,
            )
            override fun hasPendingPicker() = journal.hasPending()
            override suspend fun execute(action: SyncForegroundAction) {
                when (action) {
                    is SyncForegroundAction.PrepareFolderSelection -> {
                        check(submitted == null)
                        submitted = action.operation
                        journal.begin(action.operation, action.preparationId)
                    }
                    SyncForegroundAction.RefreshAndSync -> {
                        if (journal.hasPending()) {
                            // Model adoption at the fake boundary. This journal has no tree URI.
                            journal.adopt(grants) { error("The fixture must not look up real folder ownership") }
                            consumptionStarted = true
                            publishCompletion.await()
                            consumedRevision++
                        }
                    }
                    else -> error("Unexpected action in the handoff fixture: $action")
                }
            }
        }
        val store = androidx.lifecycle.ViewModelStore()
        val holder = object : androidx.lifecycle.ViewModelStoreOwner { override val viewModelStore = store }
        val factory = object : androidx.lifecycle.ViewModelProvider.Factory {
            @Suppress("UNCHECKED_CAST")
            override fun <T : androidx.lifecycle.ViewModel> create(modelClass: Class<T>): T =
                SyncForegroundOwner(backend) as T
        }
        val pickerOwner = androidx.lifecycle.ViewModelProvider(holder, factory)[SyncForegroundOwner::class.java]
        var host: ActivityController<ComponentActivity>? = null
        var mounted: NativeSyncScreen? = null
        fun mount(saved: Bundle? = null): NativeSyncScreen {
            val next = Robolectric.buildActivity(ComponentActivity::class.java).create()
            host = next
            pickerOwner.embeddedPresentationAttached()
            return NativeSyncScreen(next.get(), pickerOwner, saved, embedded = true).also { screen ->
                mounted = screen
                next.get().setContentView(screen.view)
                screen.bind(true, TEST_SYNC_ACCOUNT, 1L, enabled = true)
                next.start().postCreate(null).resume().visible().focusAttachedWindow()
                screen.onResume()
            }
        }
        fun unmount() {
            mounted?.onPause()
            mounted?.close()
            mounted = null
            host?.pause()?.stop()?.destroy()
            host = null
        }
        fun requireHeldHandoff(panel: Dialog, name: EditText) {
            val state = pickerOwner.state.value
            assertTrue("The fake adopter has cleared the journal and withheld completion",
                consumptionStarted && state.busy && !publishCompletion.isCompleted && !journal.hasPending())
            assertNull(state.pickerCompletionToken)
            assertEquals(listOf(panel), ShadowDialog.getShownDialogs().filter { it.isShowing })
            assertSame(name, editor(panel))
            assertTrue(name.isShown && name.isAttachedToWindow && name.rootView === panel.decor)
            assertFalse("The submitted Name stays disabled until its own completion", name.isEnabled)
            assertEquals(draft, name.text.toString())
            assertEquals(caret, name.selectionStart)
            assertEquals(caret, name.selectionEnd)
        }

        try {
            assertFalse(journal.hasPending())
            val screen = mount()
            click(screen.view, "Add folder")
            val panel = dialog()
            panel.awaitSettledPanel()
            val name = editor(panel)
            assertTrue(name.requestFocus())
            val input = requireNotNull(name.onCreateInputConnection(android.view.inputmethod.EditorInfo()))
            assertTrue(input.commitText(draft, 1))
            assertTrue(input.setSelection(caret, caret))
            await("The embedded Add draft admits Choose with the interior caret") {
                name.isEnabled && panel.decor.findFocus() === name &&
                    name.text.toString() == draft && name.selectionStart == caret && name.selectionEnd == caret &&
                    button(panel.decor, "Choose folder") != null
            }
            click(panel.decor, "Choose folder")
            val activity = requireNotNull(host).get()
            await("The production screen launches the document-tree picker") {
                shadowOf(activity).nextStartedActivityForResult?.let { launch ->
                    assertEquals(Intent.ACTION_OPEN_DOCUMENT_TREE, launch.intent.action)
                    true
                } ?: false
            }
            await("The pending journal renders Close on the same Add form") {
                journal.hasPending() && button(panel.decor, "Close") != null
            }
            assertSame(name, editor(panel))
            assertFalse(name.isEnabled)
            assertEquals(draft, requireNotNull(submitted).name)

            // Supply readiness at the owner boundary. The real Android URI result
            // handler is covered by other fixtures and is deliberately outside this case.
            pickerOwner.pickerReady()
            await("The journal clears and the same form renders Cancel before completion") {
                consumptionStarted && !journal.hasPending() && button(panel.decor, "Cancel") != null
            }
            requireHeldHandoff(panel, name)

            val saved = screen.save()
            unmount()
            mount(saved)
            assertNotSame(activity, requireNotNull(host).get())
            val restoredPanel = dialog()
            restoredPanel.awaitSettledPanel()
            val restoredName = editor(restoredPanel)
            assertFalse(panel.isShowing)
            assertNotSame(name, restoredName)
            requireHeldHandoff(restoredPanel, restoredName)

            publishCompletion.complete(Unit)
            await("The real owner delivers completion and retires the restored Add route") {
                pickerOwner.state.value.pickerCompletionToken != null && !pickerOwner.state.value.busy &&
                    !restoredPanel.isShowing
            }
            assertEquals(1L, consumedRevision)
            assertFalse(journal.hasPending())
            assertEquals(folders, prefs.getString("sets", null))
            assertTrue(grants.taken.isEmpty() && grants.released.isEmpty())
            assertTrue(app.contentResolver.persistedUriPermissions.isEmpty())
            assertNull(shadowOf(requireNotNull(host).get()).nextStartedActivityForResult)
        } finally {
            publishCompletion.complete(Unit)
            try { unmount() } finally { store.clear() }
        }
    }

    @Test @Config(sdk = [28, 35], application = SetupFocusHostApplication::class)
    fun acceptedAccessibilityFocusSupersedesDeferredSetupReturn() =
        withDeferredSetupReturn { _, details ->
            assertFalse("The accessibility focus action must change the focused target", details.hasFocus())
            assertTrue("Folder details must accept ACTION_FOCUS while Setup remains disabled",
                details.performAccessibilityAction(android.view.accessibility.AccessibilityNodeInfo.ACTION_FOCUS, null))
            assertTrue("Accepted ACTION_FOCUS must actually focus Folder details", details.hasFocus())
        }

    @Test @Config(sdk = [28, 35], application = SetupFocusHostApplication::class)
    fun presentationGenerationChangeRetiresDeferredSetupReturnForTheSameFolder() =
        withDeferredSetupReturn { host, details ->
            // Deliberately do not send accessibility, touch or key input in this case:
            // only the presentation generation must retire the pending return.
            assertTrue(details.requestFocusFromTouch())
            assertTrue(details.hasFocus())
            host.get().files.bind(true, TEST_SYNC_ACCOUNT, 2, enabled = true)
            assertEquals(View.VISIBLE, host.get().files.view.visibility)
            assertTrue("Generation rebinding must not itself remove the comparison focus", details.hasFocus())
        }

    private fun withDeferredSetupReturn(
        supersede: (ActivityController<FilesActivity>, NativeMaterialButtonView) -> Unit,
    ) {
        val id = "e".repeat(32)
        val provider = installAccountTestProvider(app).also {
            it.availableResources = syncFixtureResources(app, mapOf(id to "Archive"))
            (app as SetupFocusHostApplication).provider = it
        }
        shadowOf(app.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(app).grantPermissions(ProviderAccess.PERMISSION)
        AppInitializer.getInstance(app).initializeComponent(WorkManagerInitializer::class.java)
        val host = Robolectric.buildActivity(FilesActivity::class.java).also { controller = it }
            .create().start().postCreate(null).resume().visible()
        host.focusAttachedWindow()
        val foreground = androidx.lifecycle.ViewModelProvider(host.get(), SyncForegroundOwner.Factory(app))
            .get("centeral.embedded.files", SyncForegroundOwner::class.java)
        val root = host.get().window.decorView
        val label = "Set up folder Archive"
        try {
            await("Round8 Setup launcher is not ready") { !foreground.state.value.busy && button(root, label) != null }
        } catch (failure: AssertionError) {
            val shown = root.descendants().filter { it.isShown }.mapNotNull { node ->
                when (node) {
                    is NativeMaterialButtonView -> "action=${node.contentDescription}, enabled=${node.isEnabled}"
                    is smallthingz.ui.text.view.ParagraphView -> node.getText()
                    is android.widget.TextView -> node.text.toString()
                    else -> null
                }
            }.filter { it.isNotBlank() }.distinct().toList()
            throw AssertionError("Round8 Setup fixture did not become ready; busy=${foreground.state.value.busy}; visible=$shown", failure)
        }
        val launcher = requireNotNull(button(root, label))
        assertEquals("setup:$TEST_SYNC_ACCOUNT:$id", launcher.tag)
        assertTrue(launcher.requestFocusFromTouch())
        click(root, label)
        val panel = dialog()
        panel.awaitSettledPanel()
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        provider.beforeScoped = {
            entered.countDown()
            check(release.await(20, TimeUnit.SECONDS))
        }
        lateinit var details: NativeMaterialButtonView
        try {
            assertTrue(foreground.submit(SyncForegroundAction.RefreshAndSync))
            await("Round8 held loading did not disable and defocus the launcher") {
                entered.count == 0L && foreground.state.value.busy && !launcher.isEnabled && !launcher.hasFocus()
            }
            click(panel.decor, "Cancel")
            await("Round8 Cancel did not close Setup") { !panel.isShowing }
            host.focusAttachedWindow()
            await("Round8 page did not regain window focus during held loading") {
                root.hasWindowFocus() && foreground.state.value.busy
            }
            details = requireNotNull(button(root, "Folder details for Archive"))
            assertTrue("Folder details must remain enabled during loading", details.isEnabled)
            // Establish a different initial focus without synthesizing user input.
            assertTrue(host.get().files.view.requestFocusFromTouch())
            assertFalse(details.hasFocus())
            supersede(host, details)
            assertTrue("The newer focus choice must be visible before release", details.hasFocus())
        } finally {
            release.countDown()
        }
        await("Round8 held operation did not settle") { !foreground.state.value.busy }
        await("Round8 original launcher did not become ready in the same visible folder") {
            !foreground.state.value.busy && launcher.isEnabled && button(root, label) === launcher &&
                button(root, "Folder details for Archive") === details
        }
        assertTrue("Round8 page lost window focus", root.hasWindowFocus())
        assertFalse("Round8 fixture left keyboard mode", root.isInTouchMode)
        var frames = 0
        await("Round8 posted focus frames did not drain") { ++frames >= 4 }
        assertTrue("Round8 launcher readiness changed before the final focus assertion",
            !foreground.state.value.busy && launcher.isEnabled && button(root, label) === launcher)
        assertEquals("setup:$TEST_SYNC_ACCOUNT:$id", launcher.tag)
        assertTrue(root.hasWindowFocus())
        assertFalse(root.isInTouchMode)
        assertSame("Deferred Setup return overwrote the newer focus choice", details, root.findFocus())
        assertFalse(launcher.hasFocus())
        assertSame(launcher, button(root, label))
        assertFalse(panel.isShowing)
    }

    @Test fun signedOutAndPendingDiscoveryShowMismatchOnlyAfterTheNewAccountIsKnown() {
        saveFolders(listOf("Saved account fixture"))
        lateinit var provider: AccountTestProvider
        val host = standalone { provider = it; it.account = null }
        val root = host.get().window.decorView
        val warning = "Switch to this folder's account and retry discovery before syncing."
        await("Missing signed-out saved folder") {
            text(root, "Saved account fixture") != null && !owner(host).state.value.busy &&
                owner(host).state.value.snapshot.errors.contains("Centeral is not signed in")
        }
        assertNull(text(root, warning))
        assertNull(text(root, "Another account"))
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        provider.account = TEST_OTHER_ACCOUNT
        provider.beforeScoped = {
            entered.countDown()
            check(release.await(20, TimeUnit.SECONDS))
        }
        try {
            click(root, "Refresh and sync")
            await("Discovery did not reach the held scoped call") { entered.count == 0L && owner(host).state.value.busy }
            assertNull(text(root, warning))
            assertNull(text(root, "Another account"))
        } finally { release.countDown() }
        await("Missing warning for a verified foreign account") {
            text(root, warning) != null && text(root, "Another account") != null && !owner(host).state.value.busy
        }
        assertNull(button(root, "Resume sync for Saved account fixture"))
        assertNull(button(root, "Sync now: Saved account fixture"))
    }

    @Test fun standaloneHeaderKeepsItsGutterAcrossWindowInsets() {
        val activity = standalone().get()
        val root = activity.findViewById<ViewGroup>(android.R.id.content).getChildAt(0) as ViewGroup
        await("Standalone workspace did not lay out") {
            text(root, BuildConfig.APP_DISPLAY_NAME)?.isLaidOut == true && text(root, "Theme")?.isLaidOut == true
        }
        val title = requireNotNull(text(root, BuildConfig.APP_DISPLAY_NAME))
        val section = requireNotNull(text(root, "Theme"))
        val gutter = activity.dp(12)
        fun bounds(view: View) = Rect(0, 0, view.width, view.height).also {
            root.offsetDescendantRectToMyCoords(view, it)
        }

        fun verify(cutoutLeft: Int, navRight: Int, imeBottom: Int) {
            val insets = WindowInsets.Builder()
                .setInsets(WindowInsets.Type.statusBars(), Insets.of(0, 24, 0, 0))
                .setInsets(WindowInsets.Type.navigationBars(), Insets.of(0, 0, navRight, 20))
                .setInsets(WindowInsets.Type.displayCutout(), Insets.of(cutoutLeft, 0, 0, 0))
                .setInsets(WindowInsets.Type.ime(), Insets.of(0, 0, 0, imeBottom))
                .setVisible(WindowInsets.Type.ime(), imeBottom > 0)
                .build()
            repeat(2) { root.dispatchApplyWindowInsets(insets) }
            await("Standalone inset layout did not settle") { !root.isLayoutRequested && !title.isLayoutRequested }
            assertEquals(cutoutLeft, root.paddingLeft)
            assertEquals(24, root.paddingTop)
            assertEquals(navRight, root.paddingRight)
            assertEquals(maxOf(20, imeBottom), root.paddingBottom)
            val header = bounds(title)
            assertEquals(cutoutLeft + gutter, header.left)
            assertEquals(root.width - navRight - gutter, header.right)
            assertTrue(header.top >= root.paddingTop)
            assertEquals(bounds(section).left, header.left)
        }

        verify(cutoutLeft = 0, navRight = 0, imeBottom = 0)
        verify(cutoutLeft = 31, navRight = 17, imeBottom = 160)
        verify(cutoutLeft = 0, navRight = 0, imeBottom = 0)
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-night-mdpi")
    fun savedLightThemeColdStartKeepsLightPaintInNightConfiguration() =
        assertColdSavedTheme(NativeThemeMode.LIGHT, dark = false)

    @Test @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-night-mdpi")
    fun savedSystemThemeColdStartKeepsNightPaint() =
        assertColdSavedTheme(NativeThemeMode.SYSTEM, dark = true)

    private fun assertColdSavedTheme(mode: NativeThemeMode, dark: Boolean) {
        val appearance = app.getSharedPreferences("centeralsync.appearance", Context.MODE_PRIVATE)
        val previous = appearance.getString("theme", null)
        // Persist before constructing the Activity; no saved state or theme click repairs its first binding.
        assertTrue(appearance.edit().putString("theme", mode.name).commit())
        try {
            val host = standalone()
            val activity = host.get()
            assertEquals(Configuration.UI_MODE_NIGHT_YES,
                activity.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK)
            val root = activity.findViewById<ViewGroup>(android.R.id.content).getChildAt(0)
            val decor = activity.window.decorView
            await("Cold theme workspace did not attach") {
                root.isAttachedToWindow && root.isLaidOut && decor.hasWindowFocus() &&
                    root.findViewWithTag<View>("appearance-selector") != null
            }
            val label = when (mode) {
                NativeThemeMode.SYSTEM -> "System"
                NativeThemeMode.LIGHT -> "Light"
                NativeThemeMode.DARK -> "Dark"
            }
            val selected = root.descendants().filterIsInstance<NativeChip>()
                .single { it.text.toString() == label }
            assertTrue(selected.isChecked)
            val expected = NativeUiAppearance.Default.resolveColorScheme(activity, dark)
            val expectedBackdrop = NativeUiAppearance.Default.backdrops.pageBackground(expected)
            assertEquals(expectedBackdrop.paintedTextSurface, (root.background as NoiseDrawable).paintedTextSurface)
            assertEquals(expected.onSurface, requireNotNull(text(root, BuildConfig.APP_DISPLAY_NAME)).currentTextColor)
            assertEquals(!dark,
                androidx.core.view.WindowCompat.getInsetsController(activity.window, decor).isAppearanceLightStatusBars)
            if (Build.VERSION.SDK_INT >= 29 && mode == NativeThemeMode.LIGHT) {
                // The native renderer does not emulate hardware Force Dark: assert the platform handoff contract.
                assertFalse(root.isForceDarkAllowed)
            }
        } finally {
            val editor = appearance.edit()
            if (previous == null) editor.remove("theme") else editor.putString("theme", previous)
            assertTrue(editor.commit())
        }
    }

    @Test fun standaloneThemeRebindsSelectorAndSurvivesRecreation() {
        val host = standalone()
        val activity = host.get()
        val root = activity.window.decorView
        fun choice(view: View, label: String) = view.descendants().filterIsInstance<NativeChip>()
            .single { it.text.toString() == label }
        await("Theme selector missing") { root.findViewWithTag<View>("appearance-selector") != null && root.hasWindowFocus() }
        val selector = root.findViewWithTag<View>("appearance-selector")
        assertTrue(choice(root, "System").isChecked)
        assertTrue(choice(root, "Dark").performClick())
        await("Dark theme was not applied") { choice(root, "Dark").isChecked }
        assertSame(selector, root.findViewWithTag<View>("appearance-selector"))
        assertFalse(androidx.core.view.WindowCompat.getInsetsController(activity.window, root).isAppearanceLightStatusBars)
        host.configurationChange(Configuration(activity.resources.configuration).apply {
            orientation = Configuration.ORIENTATION_LANDSCAPE
        }).visible().focusAttachedWindow()
        val restored = host.get().window.decorView
        await("Dark preference did not survive recreation") {
            restored.findViewWithTag<View>("appearance-selector") != null && choice(restored, "Dark").isChecked
        }
        assertTrue(choice(restored, "Light").performClick())
        await("Light system bars not applied") {
            androidx.core.view.WindowCompat.getInsetsController(host.get().window, restored).isAppearanceLightStatusBars
        }
    }

    @Test fun configuredFolderKeepsItsControlsDuringModeChangeResumeAndPause() {
        val set = JSONObject().put("id", "c".repeat(32)).put("name", "Local archive")
            .put("tree_uri", "content://test.documents/tree/root").put("group_ids", JSONArray())
            .put("account_id", TEST_SYNC_ACCOUNT).put("enabled", false)
        assertTrue(prefs.edit().putString("sets", JSONArray().put(set).toString()).commit())
        val host = standalone()
        val root = host.get().window.decorView
        click(root, "Details & sharing")
        click(root, "Sync mode: Send and receive")
        val change = dialog()
        assertTrue(mode(change, SyncMode.SendOnly).performClick())
        await("Mode draft did not change") { mode(change, SyncMode.SendOnly).isChecked }
        click(change.decor, "Save mode")
        val repository = SyncRepository(app)
        await("Saved folder did not adopt Send only") {
            repository.sets().single().mode == SyncMode.SendOnly && !change.isShowing && button(root, "Resume sync for Local archive") != null
        }
        val resume = requireNotNull(button(root, "Resume sync for Local archive"))
        assertTrue(resume.performClick())
        await("Folder did not resume") { repository.sets().single().enabled && button(root, "Pause sync for Local archive") === resume }
        click(root, "Pause sync for Local archive")
        await("Folder did not pause") { !repository.sets().single().enabled && button(root, "Resume sync for Local archive") === resume }
    }

    @Test fun admittedFolderSyncRetainsLongNameSharingAndHistoryAtNormalText() = heldFolder(1f)

    @Test fun admittedFolderSyncRetainsLongNameSharingAndHistoryAtLargeText() = heldFolder(2f)

    private fun heldFolder(font: Float) {
        RuntimeEnvironment.setFontScale(font)
        val name = "Shared research notes and reference material retained on this device"
        val id = saveFolders(listOf(name)).single()
        val key = LOCAL_RESULT_PREFIX + id
        val rows = JSONArray(prefs.getString("sets", null))
        rows.getJSONObject(0).put("last_sync_ms", 123456789L).put("last_conflict_count", 2).put("last_conflict_ms", 123456789L)
        val recorded = JSONObject().put("version", 1).put("set_id", id).put("account_id", TEST_SYNC_ACCOUNT)
            .put("tree_authority", "test.documents").put("tree_document_id", id).put("completed_at_ms", 123456789L)
            .put("outgoing_changes", 2).put("incoming_changes", 1).put("conflicts", 2)
            .put("mode", "send_receive").put("provider_generation", "historical-owner").toString()
        val error = "Owned cleanup remains unresolved"
        assertTrue(prefs.edit().putString("sets", rows.toString()).putString(key, recorded).putString("last_error", error).commit())
        lateinit var provider: AccountTestProvider
        val host = standalone {
            provider = it
            it.availableResources = syncFixtureResources(app)
            fun group(label: String, grants: Int?) = JSONObject().put("id", label).put("name", label).apply {
                grants?.let { put("resources", JSONArray(syncResourceKinds(id).keys.take(it).map { resource ->
                    JSONObject().put("app_id", CenteralClient.APP_ID).put("resource_id", resource)
                })) }
            }
            it.groups = JSONArray().put(group("Archive", 3)).put(group("Family", 3)).put(group("Work", 3))
                .put(group("Partial", 1)).put(group("Unknown", null))
        }
        val root = host.get().window.decorView
        val repo = SyncRepository(app)
        val initial = repo.sets().single()
        val result = "2 outgoing changes · 1 incoming change"
        val groups = "Shared with 3 groups; sharing needs attention; other access unavailable\nGroups: Archive, Family · +1 more"
        await("Collapsed folder history and sharing were lost") {
            !owner(host).state.value.busy && text(root, result) != null && text(root, groups) != null && text(root, error) != null
        }
        assertNull(text(root, "Folder URI: ${initial.treeUri}"))
        click(root, "Details & sharing")
        await("Expanded folder did not expose its location and saved count explanation") {
            text(root, "Folder URI: ${initial.treeUri}") != null && text(root, "Counts include removals; other devices may still need to sync.") != null
        }
        val location = requireNotNull(root.findViewWithTag<TextView>("text:location"))
        assertEquals(1, location.maxLines)
        click(root, "Hide details & sharing")
        click(root, "Resume sync for $name")
        await("Folder did not become eligible to sync") { button(root, "Sync now: $name") != null && repo.sets().single().enabled }
        val sync = requireNotNull(button(root, "Sync now: $name"))
        val pause = requireNotNull(button(root, "Pause sync for $name"))
        val selected = repo.sets().single()
        val entered = java.util.concurrent.CountDownLatch(1)
        val release = java.util.concurrent.CountDownLatch(1)
        val observed = java.util.concurrent.atomic.AtomicReference<SyncFolderActivity?>()
        val mutations = provider.mutations
        val revision = owner(host).state.value.completionRevision
        lateinit var hold: () -> Unit
        hold = {
            val active = repo.folderActivity(listOf(selected), TEST_SYNC_ACCOUNT, TEST_SYNC_PROVIDER_GENERATION)
            if (active == null) provider.beforeScoped = hold
            else {
                observed.set(active)
                entered.countDown()
                check(release.await(20, TimeUnit.SECONDS))
                throw kotlinx.coroutines.CancellationException("Release test sync")
            }
        }
        try {
            provider.beforeScoped = hold
            assertTrue(sync.performClick())
            await("Real foreground sync did not publish its admitted session") {
                entered.count == 0L && owner(host).state.value.snapshot.folderActivity == observed.get() &&
                    text(root, "Syncing on this device") != null
            }
            val active = requireNotNull(observed.get())
            assertNull(active.progress.plannedChanges)
            assertTrue(active.token.isNotBlank())
            assertNotNull(text(root, active.progress.summary()))
            assertEquals(2, location.maxLines)
            assertFalse(sync.isEnabled)
            assertFalse(pause.isEnabled)
            assertFalse(sync.performClick())
            assertFalse(pause.performClick())
            assertTrue(root.descendants().any { it is smallthingz.ui.components.NativeIndeterminateLinearProgress && it.isShown })
            assertEquals(revision, owner(host).state.value.completionRevision)
            assertEquals(mutations, provider.mutations)
            assertEquals(recorded, prefs.getString(key, null))
        } finally {
            release.countDown()
            provider.beforeScoped = null
        }
        await("Owned operation did not settle after release") {
            !repo.busy.value && !owner(host).state.value.busy && text(root, "Syncing on this device") == null &&
                owner(host).state.value.completionRevision == revision + 1 && button(root, "Pause sync for $name") === pause
        }
        click(root, "Pause sync for $name")
        await("Pause did not restore the original folder configuration") { repo.sets().single() == initial }
        assertEquals(recorded, prefs.getString(key, null))
        assertEquals(error, prefs.getString("last_error", null))
        assertEquals(mutations, provider.mutations)
        assertFalse(PendingFolderPicker(prefs).hasPending())
        assertTrue(app.contentResolver.persistedUriPermissions.isEmpty())
    }

    @Test @Config(sdk = [28, 35])
    fun expandedBackupAtNormalText() = expandedBackup(1f)

    @Test @Config(sdk = [28, 35])
    fun expandedBackupAtLargeText() = expandedBackup(2f)

    private fun expandedBackup(scale: Float) {
        check(fontScaleToRestore == null)
        fontScaleToRestore = app.resources.configuration.fontScale
        RuntimeEnvironment.setFontScale(scale)
        val backups = JSONArray().apply {
            repeat(8) { i -> put(JSONObject().put("path", "notes/project-$i/review-and-restoration-details.txt")
                .put("name", ".centeralsync-backup-render-$i").put("tree", "content://test.documents/tree/root")
                .put("id", "render-$i")) }
        }
        fun openCatalog() = BackupCatalog.open(app, prefs) { keys ->
            val edit = prefs.edit()
            keys.forEach(edit::remove)
            assertTrue(edit.commit())
        }
        openCatalog().use { catalog ->
            for (index in 0 until backups.length()) catalog.retain(backups.getJSONObject(index).toString())
        }
        val host = standalone()
        var root = host.get().window.decorView
        click(root, "Show backup details")
        await("Full backup snapshot did not load") { text(root, "8 backups in this snapshot") != null }
        val originalDetails = requireNotNull(root.findViewWithTag<TextView>("text:backup-text")).text.toString()
        val scroll = root.findViewWithTag<View>("card:empty")
        await("Expanded backup panel disappeared") { button(root, "Hide backup details") != null }
        await("Folder creation actions did not become ready") {
            button(root, "Add a folder") != null && button(root, "Add folder") != null
        }
        val add = requireNotNull(button(root, "Add a folder"))
        add.requestRectangleOnScreen(android.graphics.Rect(0, 0, add.width, add.height), true)
        val pinned = requireNotNull(button(root, "Add folder"))
        val rowBounds = android.graphics.Rect()
        val pinnedBounds = android.graphics.Rect()
        await("Expanded content overlaps or clips the add actions") {
            scroll.isShown && add.getGlobalVisibleRect(rowBounds) && pinned.getGlobalVisibleRect(pinnedBounds) &&
                rowBounds.height() == add.height && !android.graphics.Rect.intersects(rowBounds, pinnedBounds)
        }
        openCatalog().use { catalog ->
            catalog.retain(JSONObject(backups.getJSONObject(0).toString()).put("id", "render-later").toString())
        }
        // A catalog write in a different owner becomes visible on the next recovery observation.
        assertTrue(prefs.edit().putString("sets", "[ ]").commit())
        await("Snapshot changed before explicit refresh") {
            text(root, "New backup details are available. Refresh to view them.") != null &&
                text(root, "8 backups in this snapshot") != null
        }
        val originalActivity = host.get()
        rotate(host)
        assertNotSame(originalActivity, host.get())
        root = host.get().window.decorView
        await("Replacement backup panel did not finish binding its snapshot") {
            button(root, "Hide backup details") != null && button(root, "Refresh details") != null &&
                root.findViewWithTag<TextView>("text:backup-count") != null
        }
        assertEquals("Configuration recreation must not refresh the displayed backup snapshot",
            "8 backups in this snapshot", requireNotNull(root.findViewWithTag<TextView>("text:backup-count")).text.toString())
        assertEquals(originalDetails, requireNotNull(root.findViewWithTag<TextView>("text:backup-text")).text.toString())
        assertNotNull(text(root, "New backup details are available. Refresh to view them."))
        click(root, "Refresh details")
        await("Refresh did not replace the retained catalog snapshot") { text(root, "9 backups in this snapshot") != null }
        assertNull(text(root, "New backup details are available. Refresh to view them."))

        click(root, "Hide backup details")
        await("Backup details did not collapse") { button(root, "Show backup details") != null }
        val collapsedActivity = host.get()
        rotate(host)
        assertNotSame(collapsedActivity, host.get())
        root = host.get().window.decorView
        await("Replacement backup summary did not bind") { button(root, "Show backup details") != null }
        assertNull(button(root, "Hide backup details"))
        assertNull(root.findViewWithTag<TextView>("text:backup-count"))
        assertNull(root.findViewWithTag<TextView>("text:backup-text"))
    }

    private fun owner(host: ActivityController<MainActivity>) =
        androidx.lifecycle.ViewModelProvider(host.get(), SyncForegroundOwner.Factory(app))[SyncForegroundOwner::class.java]

    private fun rotate(host: ActivityController<MainActivity>) {
        val before = host.get()
        host.configurationChange(Configuration(before.resources.configuration).apply {
            orientation = if (orientation == Configuration.ORIENTATION_LANDSCAPE)
                Configuration.ORIENTATION_PORTRAIT else Configuration.ORIENTATION_LANDSCAPE
        }).visible().focusAttachedWindow()
        assertNotSame(before, host.get())
    }

    private fun saveFolders(names: List<String>): List<String> {
        val ids = names.indices.map { ('a' + it).toString().repeat(32) }
        val folders = JSONArray(names.mapIndexed { index, name ->
            JSONObject().put("id", ids[index]).put("name", name)
                .put("tree_uri", "content://test.documents/tree/${ids[index]}")
                .put("group_ids", JSONArray()).put("account_id", TEST_SYNC_ACCOUNT).put("enabled", false)
        })
        assertTrue(prefs.edit().putString("sets", folders.toString()).commit())
        return ids
    }

    @Test fun catalogHistoryFollowsFoldersAndRecoveryWarningPrecedesThem() {
        val id = saveFolders(listOf("Local research")).single()
        val records = JSONArray().put(JSONObject().put("path", "notes.txt").put("name", ".centeralsync-backup-notes")
            .put("tree", "content://test.documents/tree/root").put("id", "document"))
        assertTrue(prefs.edit().putString("retained_backups", records.toString()).commit())
        val host = standalone { it.availableResources = syncFixtureResources(app) }
        val root = host.get().window.decorView
        val folderTag = "card:attached:$TEST_SYNC_ACCOUNT:$id"
        await("Quiet history did not follow the configured folder") {
            val folder = root.findViewWithTag<View>(folderTag) ?: return@await false
            val summary = text(root, "1 sync backup retained.") ?: return@await false
            folder.parent === summary.parent && (folder.parent as ViewGroup).indexOfChild(folder) <
                (summary.parent as ViewGroup).indexOfChild(summary)
        }
        click(root, "Show backup details")
        await("Legacy backup information is incomplete") {
            root.descendants().filterIsInstance<android.widget.TextView>().any { it.text.contains("notes.txt") }
        }
        val warning = "Folder access needs review."
        assertTrue(prefs.edit().putString("last_info", warning).commit())
        await("Recovery warning still ordered as quiet history") {
            val summary = root.findViewWithTag<android.widget.TextView>("text:backup-summary") ?: return@await false
            val folder = root.findViewWithTag<View>(folderTag) ?: return@await false
            val list = folder.parent as ViewGroup
            summary.text.startsWith(warning) && summary.parent === list && list.indexOfChild(summary) < list.indexOfChild(folder)
        }
        assertNull(button(root, "Hide backup details"))
        assertNull(button(root, "Show backup details"))
        assertEquals(records.toString(), prefs.getString("retained_backups", null))
        assertFalse(PendingFolderPicker(prefs).hasPending())
    }

    @Test fun reviewFilterRestoresAndKeyboardFocusTracksResolvedIssues() {
        val names = listOf("Healthy folder", "First review folder", "Focused review folder")
        val ids = saveFolders(names)
        fun issues(vararg indexes: Int) {
            val change = prefs.edit()
            if (indexes.isEmpty()) change.remove(FOLDER_SYNC_NOTICE_KEY)
            else change.putString(FOLDER_SYNC_NOTICE_KEY, FolderSyncNotice(null, indexes.map {
                FolderSyncIssue(ids[it], "remote_unavailable", names[it], "Retry when available.")
            }).json())
            assertTrue(change.commit())
        }
        issues(1, 2)
        val host = standalone()
        fun root() = host.get().window.decorView
        fun enter() {
            for (action in listOf(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.ACTION_UP))
                assertTrue(host.get().dispatchKeyEvent(android.view.KeyEvent(action, android.view.KeyEvent.KEYCODE_ENTER)))
        }
        click(root(), "Show folders needing review")
        await("Healthy row remained in the filtered list") { text(root(), names[0]) == null }
        rotate(host)
        await("Filter did not survive recreation") {
            button(root(), "Show all folders") != null && text(root(), names[0]) == null && text(root(), names[2]) != null
        }
        val card = requireNotNull(root().findViewWithTag<View>("card:attached:$TEST_SYNC_ACCOUNT:${ids[2]}"))
        val details = requireNotNull(button(card, "Details & sharing"))
        val other = requireNotNull(root().findViewWithTag<View>("card:attached:$TEST_SYNC_ACCOUNT:${ids[1]}"))
        val list = card.parent as ViewGroup
        assertTrue(list.indexOfChild(other) in 0 until list.indexOfChild(card))
        assertTrue(details.requestFocusFromTouch())
        val saved = JSONArray(prefs.getString("sets", null))
        val reordered = JSONArray().put(saved.getJSONObject(0)).put(saved.getJSONObject(2)).put(saved.getJSONObject(1))
        assertTrue(prefs.edit().putString("sets", reordered.toString()).commit())
        await("Reordering both filtered folders lost the focused details action") {
            list.indexOfChild(card) in 0 until list.indexOfChild(other) && root().findFocus() === details
        }
        issues(2)
        await("Resolving the other issue lost the surviving folder's focus") {
            text(root(), names[1]) == null && root().findFocus() === details
        }
        issues()
        await("Resolving the focused issue did not focus the filter") {
            text(root(), "No folders need review.") != null && root().findFocus() === button(root(), "Show all folders")
        }
        enter()
        await("Enter did not restore the complete list") {
            text(root(), names[0]) != null && root().findFocus() === button(root(), "Show folders needing review")
        }
    }

    @Test fun coldFolderDiscoveryKeepsTheChooserAndReportsUnavailableSharing() {
        val reason = "This operation is outside the app's approved permissions."
        val warning = "Group sharing is unavailable. $reason"
        lateinit var provider: AccountTestProvider
        val host = standalone {
            provider = it
            it.beforeRead = { operation -> if (operation == "list_groups") throw SecurityException(reason) }
        }
        val root = host.get().window.decorView
        val foreground = owner(host)
        click(root, "Add a folder")
        val add = dialog()
        await("Local folder chooser did not show the group warning") {
            button(add.decor, "Choose folder") != null && text(add.decor, warning) != null
        }
        val partial = foreground.state.value.snapshot
        assertEquals(TEST_SYNC_ACCOUNT, partial.accountId)
        assertEquals(TEST_SYNC_PROVIDER_GENERATION, partial.providerGeneration)
        assertTrue(partial.availableAccessCurrent)
        assertFalse(partial.sharingProjectionAvailable)
        assertTrue(partial.groups.isEmpty())
        click(add.decor, "Cancel")

        provider.beforeRead = {}
        assertTrue(foreground.submit(SyncForegroundAction.RefreshAndSync))
        await("A successful empty group catalog did not clear its warning") {
            val state = foreground.state.value
            !state.busy && state.snapshot.sharingProjectionAvailable && state.snapshot.groups.isEmpty() &&
                warning !in state.snapshot.errors && text(root, warning) == null
        }

        provider.beforeRead = { operation ->
            if (operation == "list_groups") throw SecurityException(reason)
            if (operation == "list_resources") error("Folder catalog failed")
        }
        assertTrue(foreground.submit(SyncForegroundAction.RefreshAndSync))
        await("A failed mandatory folder read retained chooser readiness") {
            val state = foreground.state.value
            !state.busy && state.snapshot.accountId == null && !state.snapshot.availableAccessCurrent &&
                !state.snapshot.sharingProjectionAvailable && text(root, "Folder catalog failed") != null &&
                button(root, "Add a folder") == null
        }
    }

    @Test fun unavailableGroupCatalogRequiresClearingADraftGroupBeforeChoosing() {
        lateinit var provider: AccountTestProvider
        val host = standalone {
            provider = it
            it.groups = JSONArray().put(JSONObject().put("id", "group").put("name", "Family")
                .put("members", JSONArray().put(JSONObject().put("public_key", TEST_SYNC_ACCOUNT).put("role", "admin"))))
        }
        click(host.get().window.decorView, "Add folder")
        val add = dialog()
        fun chip(name: String) = add.decor.descendants().filterIsInstance<NativeChip>()
            .singleOrNull { it.text.toString() == name && it.isShown }
        requireNotNull(chip("Family")).performClick()
        await("Group selection did not settle") { chip("Family")?.isChecked == true }
        provider.beforeRead = { operation ->
            if (operation == "list_groups") throw CenteralRequestRejected("permission_denied", "Cannot list groups", operation, null)
        }
        assertTrue(owner(host).submit(SyncForegroundAction.RefreshAndSync))
        await("The draft kept its old group available") {
            !owner(host).state.value.busy && chip("Family") == null && chip("Unavailable group")?.isChecked == true &&
                text(add.decor, "Group sharing is unavailable. Cannot list groups") != null &&
                button(add.decor, "Choose folder") == null
        }
        requireNotNull(chip("Unavailable group")).performClick()
        await("Clearing the draft group did not enable local selection") { button(add.decor, "Choose folder") != null }
    }

    @Test fun changedAccountCannotEditOrLaunchRestoredDraft() {
        lateinit var provider: AccountTestProvider
        val host = standalone {
            provider = it
            it.groups = JSONArray().put(JSONObject().put("id", "group-original").put("name", "Original")
                .put("members", JSONArray().put(JSONObject().put("public_key", TEST_SYNC_ACCOUNT).put("role", "admin"))))
        }
        click(host.get().window.decorView, "Add folder")
        val first = dialog()
        val name = editor(first)
        name.setText("Original account draft")
        name.setSelection(2, 8)
        fun group(d: Dialog) = d.decor.descendants().filterIsInstance<NativeChip>().single { it.text.toString() == "Original" }
        first.awaitSettledPanel()
        val chip = group(first)
        assertTrue(chip.isEnabled)
        assertFalse(chip.isChecked)
        chip.requestRectangleOnScreen(Rect(0, 0, chip.width, chip.height), true)
        val bounds = Rect()
        await("Original group chip was clipped") {
            chip.getGlobalVisibleRect(bounds) && bounds.width() == chip.width && bounds.height() == chip.height
        }
        tapFinger(first.decor, chip, chip.height / 2)
        await("Tapping the original group did not select it") { group(first).isChecked }
        assertTrue(mode(first, SyncMode.SendOnly).performClick())
        rotate(host)
        val second = dialog()
        await("Selected group, mode and name range did not restore") {
            editor(second).isEnabled && group(second).isChecked && mode(second, SyncMode.SendOnly).isChecked &&
                editor(second).selectionStart == 2 && editor(second).selectionEnd == 8
        }
        val unscoped = provider.unscopedRequests
        val mutations = provider.mutations
        provider.account = TEST_OTHER_ACCOUNT
        assertTrue(owner(host).submit(SyncForegroundAction.RefreshAndSync))
        await("Original owner did not reject the stale refresh") {
            val state = owner(host).state.value
            !state.busy && state.snapshot.accountId == null && !editor(second).isEnabled &&
                state.snapshot.errors.contains("The Centeral account changed. Return to the intended account and retry.")
        }
        assertEquals(unscoped, provider.unscopedRequests)
        assertEquals(mutations, provider.mutations)
        assertTrue(owner(host).submit(SyncForegroundAction.RefreshAndSync))
        await("Replacement account did not settle") {
            owner(host).state.value.snapshot.accountId == TEST_OTHER_ACCOUNT && !owner(host).state.value.busy
        }
        rotate(host)
        val changed = dialog()
        await("Changed-account editor remained available") {
            !editor(changed).isEnabled && !editor(changed).hasFocus() &&
                text(changed.decor, "The current account changed or is unavailable. Close this dialog and retry discovery before choosing a folder.") != null
        }
        assertEquals("Original account draft", editor(changed).text.toString())
        assertTrue(mode(changed, SyncMode.SendOnly).isChecked)
        assertNull(button(changed.decor, "Choose folder"))
        assertTrue(changed.decor.descendants().filterIsInstance<NativeChip>().none { it.text.toString() == "Original" })
        assertFalse(PendingFolderPicker(prefs).hasPending())
        click(changed.decor, "Cancel")
        await("Changed-account draft did not close") { !changed.isShowing }
        click(host.get().window.decorView, "Add folder")
        assertEquals("", editor(dialog()).text.toString())
    }

    @Test @Config(shadows = [DialogRootInsetsShadow::class])
    fun freshAndHiddenKeyboardDraftsStayUnfocusedAfterRecreation() = inactiveEditor(false)

    @Test @Config(shadows = [DialogRootInsetsShadow::class])
    fun deliberatelyFocusedViewportKeepsEditingInactiveAfterRecreation() = inactiveEditor(true)

    private fun inactiveEditor(moveFocus: Boolean) {
        val host = standalone()
        click(host.get().window.decorView, "Add folder")
        val first = dialog()
        assertFalse(editor(first).hasFocus())
        rotate(host)
        val second = dialog()
        val source = editor(second)
        await("Fresh field did not restore without editing") { source.isEnabled && !source.hasFocus() }
        assertTrue(source.requestFocus())
        source.setText("Keep this draft")
        val ime = android.view.WindowInsets.Type.ime()
        val insets = android.view.WindowInsets.Builder(requireNotNull(second.decor.rootWindowInsets))
            .setVisible(ime, moveFocus)
            .setInsets(ime, if (moveFocus) android.graphics.Insets.of(0, 0, 0, 160) else android.graphics.Insets.NONE)
            .build()
        val token = DialogRootInsetsShadow.model(second.decor, insets)
        try {
            if (moveFocus) {
                val viewport = generateSequence(source.parent) { it.parent }.filterIsInstance<android.widget.ScrollView>().first()
                assertTrue(viewport.requestFocusFromTouch())
                assertFalse(source.hasFocus())
            }
            val keyboard = host.get().getSystemService(android.view.inputmethod.InputMethodManager::class.java)
            keyboard.hideSoftInputFromWindow(source.windowToken, 0)
            rotate(host)
            val after = dialog()
            await("Recreated draft was lost or requested editing") {
                editor(after).isEnabled && editor(after).text.toString() == "Keep this draft" && !editor(after).hasFocus()
            }
            assertFalse(shadowOf(keyboard).isSoftInputVisible)
        } finally { DialogRootInsetsShadow.remove(token) }
    }

    @Test fun detachedFolderRemainsVisibleBesideScrollableError() {
        val id = saveFolders(listOf("Research notes")).single()
        val host = standalone()
        val root = host.get().window.decorView
        val warning = (1..45).joinToString(" ") { "Recovery detail $it." }
        await("Folder not ready for removal") { button(root, "Details & sharing") != null && !owner(host).state.value.busy }
        assertTrue(prefs.edit().putString(PICKER_ERROR_KEY, warning).commit())
        await("Missing retained error") { text(root, warning) != null }
        val error = requireNotNull(text(root, warning))
        val viewport = generateSequence(error.parent) { it.parent }.filterIsInstance<SyncScroll>().first()
        await("Long error cannot be scrolled") { viewport.canScrollVertically(1) }
        viewport.scrollTo(0, Int.MAX_VALUE / 2)
        assertTrue(viewport.scrollY > 0)
        click(root, "Details & sharing")
        click(root, "Remove from this device")
        await("Missing visible named detachment") { text(root, "Detached local folder: Research notes") != null }
        val notice = requireNotNull(text(root, "Detached local folder: Research notes"))
        val bounds = android.graphics.Rect()
        assertTrue(notice.getGlobalVisibleRect(bounds))
        assertEquals(notice.height, bounds.height())
        assertEquals(View.ACCESSIBILITY_LIVE_REGION_POLITE, notice.accessibilityLiveRegion)
        assertEquals(View.ACCESSIBILITY_LIVE_REGION_POLITE, error.accessibilityLiveRegion)
        assertEquals(0, viewport.scrollY)
        assertTrue(viewport.canScrollVertically(1))
        assertSame(error, text(root, warning))
        assertFalse(SyncRepository(app).sets().any { it.id == id })
    }

    /** Supply the embedded UI host hook using the existing in-process catalog fixture.
     * Host generations in these tests belong to presentation binding; no host policy is modeled. */
    class SetupFocusHostApplication : android.app.Application(), SyncFeatureHost {
        internal lateinit var provider: AccountTestProvider
        override val syncProviderTransport: SyncProviderTransport = object : SyncProviderTransport {
            override val providerGeneration: String = TEST_SYNC_PROVIDER_GENERATION
            override fun request(requestJson: String, expectedAccount: String?): String? =
                provider.call(if (expectedAccount == null) "request" else "request_for_owner", null, Bundle().apply {
                    putString("app_id", CenteralClient.APP_ID)
                    putString("request", requestJson)
                    putString("expected_account", expectedAccount)
                    putString("expected_provider_generation", TEST_SYNC_PROVIDER_GENERATION)
                }).getString("response")
        }
    }

    class FilesActivity : ComponentActivity() {
        lateinit var files: EmbeddedFilesController
        override fun onCreate(savedInstanceState: Bundle?) {
            super.onCreate(savedInstanceState)
            files = EmbeddedFilesController(this, savedInstanceState)
            setContentView(files.view)
            files.bind(true, "a".repeat(64), 1)
        }
        override fun onResume() { super.onResume(); files.onResume() }
        override fun onPause() { files.onPause(); super.onPause() }
        override fun onDestroy() { files.close(); super.onDestroy() }
        override fun onSaveInstanceState(outState: Bundle) { files.save(outState); super.onSaveInstanceState(outState) }
    }

    @Test @Config(application = EmbeddedSyncGenerationTest.HostApplication::class)
    fun hiddenFilesReceivesCancellationForTheLaunchedTreePicker() {
        AppInitializer.getInstance(app).initializeComponent(WorkManagerInitializer::class.java)
        val host = Robolectric.buildActivity(FilesActivity::class.java).also { controller = it }.setup().visible().get()
        click(host.files.view, "Add folder")
        val add = dialog()
        editor(add).setText("Archive")
        click(add.decor, "Choose folder")
        var requestCode: Int? = null
        await("Document-tree picker did not launch") {
            shadowOf(host).nextStartedActivityForResult?.let { launch ->
                assertEquals(Intent.ACTION_OPEN_DOCUMENT_TREE, launch.intent.action)
                requestCode = launch.requestCode
            }
            requestCode != null
        }
        assertTrue(PendingFolderPicker(prefs).hasPending())
        host.files.bind(false, "a".repeat(64), 1)
        assertEquals(View.GONE, host.files.view.visibility)
        assertFalse(add.isShowing)
        assertTrue(host.activityResultRegistry.dispatchResult(requireNotNull(requestCode), Activity.RESULT_CANCELED, null))
        await("Hidden picker cancellation did not settle the saved operation") { !PendingFolderPicker(prefs).hasPending() }
        host.files.bind(true, "a".repeat(64), 1)
        assertEquals("Archive", editor(dialog()).text.toString())
        assertTrue(SyncRepository(app).sets().isEmpty())
        assertTrue(app.contentResolver.persistedUriPermissions.isEmpty())
    }
}

internal fun ActivityController<out Activity>.focusAttachedWindow() {
    val decor = get().window.decorView
    await("Activity decor did not attach") { decor.isAttachedToWindow && decor.parent != null && decor.windowToken != null }
    windowFocusChanged(true)
}

internal fun await(message: String, condition: () -> Boolean) {
    val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
    val looper = Looper.getMainLooper()
    val queue = shadowOf(looper)
    val handler = Handler.createAsync(looper)
    val interval = java.time.Duration.ofMillis(16)
    do {
        ShadowSystemClock.advanceBy(interval)
        var reached = false
        val marker = Runnable { reached = true }
        check(handler.post(marker))
        try {
            for (turn in 0 until 1024) {
                if (reached) break
                queue.runOneTask()
            }
            check(reached) { "Main queue did not reach the frame marker while waiting: $message" }
        } finally { handler.removeCallbacks(marker) }
        if (condition()) return
        Thread.sleep(2)
    } while (System.nanoTime() < deadline)
    fail(message)
}

internal fun View.descendants(): Sequence<View> = sequence {
    yield(this@descendants)
    if (this@descendants is ViewGroup) for (index in 0 until childCount) yieldAll(getChildAt(index).descendants())
}

internal fun button(root: View, description: String) = root.descendants().filterIsInstance<NativeMaterialButtonView>()
    .singleOrNull { it.contentDescription == description && it.isShown && it.isEnabled }

internal fun click(root: View, description: String) {
    await("Missing enabled action $description") { button(root, description) != null }
    assertTrue(requireNotNull(button(root, description)).performClick())
}


internal fun text(root: View, label: String) = root.descendants().filterIsInstance<android.widget.TextView>()
    .firstOrNull { it.text.toString() == label && it.isShown }

/** Keep a held provider operation bounded to a single UI frame per polling step,
 * including while a native indeterminate progress indicator is running. */
abstract class NativeSyncFrameTest {
    private var previousPaused = false
    private lateinit var previousDelay: java.time.Duration

    @org.junit.Before fun configureFrames() {
        previousPaused = org.robolectric.shadows.ShadowChoreographer.isPaused()
        previousDelay = org.robolectric.shadows.ShadowChoreographer.getFrameDelay()
        org.robolectric.shadows.ShadowChoreographer.setPaused(true)
        org.robolectric.shadows.ShadowChoreographer.setFrameDelay(java.time.Duration.ofMillis(16))
    }

    @org.junit.After fun restoreFrames() {
        org.robolectric.shadows.ShadowChoreographer.setFrameDelay(previousDelay)
        org.robolectric.shadows.ShadowChoreographer.setPaused(previousPaused)
    }
}
