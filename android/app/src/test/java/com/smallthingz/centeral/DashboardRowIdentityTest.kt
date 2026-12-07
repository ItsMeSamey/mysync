package com.smallthingz.centeral

import android.content.Context
import android.content.SharedPreferences
import androidx.activity.BackEventCompat
import smallthingz.ui.components.NativeChip
import smallthingz.ui.components.NativeThemeMode
import smallthingz.ui.components.NativeThemeSelector
import smallthingz.ui.reverb.ReverbDesign
import smallthingz.ui.reverb.ReverbSettingsTopBar
import smallthingz.ui.reverb.ReverbToolbarActionView
import android.app.Activity
import android.app.Application
import android.app.Dialog
import android.os.Bundle
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.graphics.Insets
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import android.view.InputDevice
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.WindowInsets
import android.view.accessibility.AccessibilityNodeInfo
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.widget.CheckBox
import android.widget.EditText
import android.widget.ScrollView
import android.widget.TextView
import androidx.test.platform.app.InstrumentationRegistry
import androidx.core.view.ViewCompat
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat
import androidx.core.view.doOnPreDraw
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.transfer.SharedFileActivity
import smallthingz.ui.common.NativeSurfaceInputAdmission
import smallthingz.ui.components.NativeGroupLayout
import smallthingz.ui.components.NativeLabeledTextField
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeToggleRow
import smallthingz.ui.geometry.Rect
import smallthingz.ui.geometry.Offset
import smallthingz.ui.scroll.NativeVerticalViewport
import smallthingz.ui.text.Paragraph
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.unit.IntSize
import smallthingz.ui.unit.sp
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryGateway
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryModel
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryOwner
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryRow
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoverySubmission
import java.time.Duration
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.ExecutorService
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.job
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.android.controller.ActivityController
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.LooperMode
import org.robolectric.shadow.api.Shadow
import org.robolectric.shadows.ShadowChoreographer
import org.robolectric.shadows.ShadowDialog
import org.robolectric.util.ReflectionHelpers

/** Real Activity/View focus and callbacks with a local, synthetic JNI snapshot. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w480dp-h800dp-mdpi", shadows = [DashboardRowIdentityTest.NoNativeLibrary::class])
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class DashboardRowIdentityTest {
    @Test
    @Config(shadows = [NoNativeLibrary::class, MainRootEmptyRecipientsFixture::class])
    fun sendShortcutsKeepContentAndPrimarySelectionTogether() {
        withEmptyRecipientsDashboard { controller, owner ->
            val activityShadow = shadowOf(controller.get())
            val startupIntent = activityShadow.peekNextStartedActivity()
            val startupPermission = activityShadow.lastRequestedPermission
            fun navigation(label: String): View? = activityNodes(controller).singleOrNull {
                hasText(it, label) && it.isTab
            }
            fun shortcut(label: String): View? = activityNodes(controller).singleOrNull {
                hasText(it, label) && it.actionable &&
                    !it.isTab
            }
            fun assertSelection(expected: String) {
                val labels = mobileDestinations.filter { it.primary }.map { it.label }
                for (label in labels) {
                    val item = requireNotNull(navigation(label)) { "Missing primary navigation: $label" }
                    assertEquals("Primary selection must agree with visible $expected content: $label",
                        label == expected, item.isSelected)
                }
            }
            fun assertNoMutation() {
                assertTrue("Navigation must not send a request", NoNativeLibrary.requests.isEmpty())
                assertNull(owner.snapshot().dashboard.operation)
                assertSame("Navigation must not open a picker", startupIntent, activityShadow.peekNextStartedActivity())
                assertSame("Navigation must not request permissions", startupPermission, activityShadow.lastRequestedPermission)
            }
            for ((destination, content) in listOf("People" to "Connect another account", "Devices" to "Your devices")) {
                awaitFrame(controller, "Files primary navigation") { navigation("Files") != null }
                click(requireNotNull(navigation("Files")))
                awaitFrame(controller, "Files content") { button(activityNodes(controller), "Send files") != null }
                assertSelection("Files")
                click(requireNotNull(button(activityNodes(controller), "Send files")))
                awaitFrame(controller, "Send empty-recipient $destination shortcut") { shortcut(destination) != null }
                click(requireNotNull(shortcut(destination)))
                // Wait for content, never for the selection being asserted: a stale bar must fail.
                awaitFrame(controller, "$destination content after Send shortcut") {
                    activityNodes(controller).any { hasText(it, content) }
                }
                assertSelection(destination)
                assertNoMutation()
                // The physical observation frame was captured near the start of the Material animation.
                // Pump a bounded 512ms of fixture frames, then keep semantics and rendered evidence separate.
                repeat(32) { awaitFrame(controller, "settled shortcut frame") { true } }
                assertTrue(activityNodes(controller).any { hasText(it, content) })
                assertSelection(destination)
                assertNoMutation()
                if (destination == "Devices") {
                    assertTrue(activityNodes(controller).any { hasText(it, "No linked devices") })
                    assertFalse(activityNodes(controller).any { hasText(it, "Add another device to connect your devices.") })
                }
                val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")
                if (!captureDirectory.isNullOrBlank()) {
                    val decor = controller.get().window.decorView
                    check(decor.width in 1..480 && decor.height in 1..800)
                    val image = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                        android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        decor.draw(android.graphics.Canvas(image))
                        val directory = java.io.File(captureDirectory).toPath()
                        check(java.nio.file.Files.isDirectory(directory))
                        val output = directory.resolve("send-shortcut-${destination.lowercase()}-settled-480x800.png")
                        java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                            java.nio.file.StandardOpenOption.WRITE).use {
                            check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                        }
                        println("Owned Send shortcut PNG: $output")
                    } finally { image.recycle() }
                }
            }
            // The same live page shows one first-use instruction once a current device exists.
            NoNativeLibrary.snapshot.set(JSONObject(snapshot()).put("devices", JSONArray().put(
                JSONObject().put("id", "a".repeat(64)).put("name", "This phone")
                    .put("platform", "android").put("current", true).put("revoked", false),
            )).toString())
            awaitFrame(controller, "current device connection guidance") {
                activityNodes(controller).any { hasText(it, "Add another device to share files and app settings between your devices.") }
            }
            assertFalse(activityNodes(controller).any { hasText(it, "Add another device to connect your devices.") })
            assertTrue(activityNodes(controller).any { hasText(it, "Other accounts receive only the access you share.") })
            assertFalse(activityNodes(controller).any { hasText(it, "No linked devices") })
            assertSelection("Devices")
            assertNoMutation()
        }
    }

    @Test
    @Config(qualifiers = "w960dp-h480dp-land-mdpi")
    fun embeddedSyncTransportFailureUsesSafeFeedbackAndKeepsRecoveryControls() {
        val injected = IllegalStateException("IPC protocol error: fixture-private-payload")
        check(NoNativeLibrary.syncIdentityFailure.compareAndSet(null, injected))
        NoNativeLibrary.syncIdentityCalls.set(0)
        try {
            withDashboard(snapshot(), initializeSyncScheduler = true) { controller, owner ->
                val activityShadow = shadowOf(controller.get())
                val originalIntent = activityShadow.peekNextStartedActivity()
                val originalPermission = activityShadow.lastRequestedPermission
                val originalGeneration = owner.snapshot().accountGeneration
                fun filesNavigation() = activityNodes(controller).singleOrNull {
                    hasText(it, "Files") && it.actionable &&
                        it.isTab
                }
                awaitFrame(controller, "Files navigation for sync failure") { filesNavigation() != null }
                click(requireNotNull(filesNavigation()))
                val message = BuiltinSyncFailureKind.Unavailable.presentation
                fun feedbackReady(): Boolean {
                    val nodes = activityNodes(controller)
                    val refresh = button(nodes, "Refresh and sync")
                    val add = button(nodes, "Add folder")
                    return nodes.any { hasText(it, message) } && refresh != null && add != null &&
                        refresh.isEnabled &&
                        !add.isEnabled
                }
                awaitFrame(controller, "safe built-in transport failure and recovery controls", ::feedbackReady)
                assertTrue("The real built-in owner capture must reach the synthetic JNI failure",
                    NoNativeLibrary.syncIdentityCalls.get() > 0)
                // Match the existing fixture's bounded Material draw settlement, not a new deadline.
                repeat(32) { awaitFrame(controller, "settled sync failure frame", ::feedbackReady) }
                val nodes = activityNodes(controller)
                assertFalse(nodes.any { node -> viewLabels(node).isNotEmpty() &&
                    viewLabels(node).any { text ->
                        text.contains("fixture-private") || text.contains("IPC protocol error") ||
                            text.contains("parseBuiltinSyncOwner")
                    }
                })
                val decor = controller.get().window.decorView
                val feedback = nodes.single { hasText(it, message) }.boundsInRoot
                assertTrue(feedback.width > 0f && feedback.height > 0f && feedback.left >= 0f &&
                    feedback.top >= 0f && feedback.right <= decor.width && feedback.bottom <= decor.height)
                assertTrue(requireNotNull(filesNavigation()).isSelected)
                assertTrue("Failure presentation must not mutate provider state", NoNativeLibrary.requests.isEmpty())
                assertNull(owner.snapshot().dashboard.operation)
                assertEquals(originalGeneration, owner.snapshot().accountGeneration)
                assertSame(originalIntent, activityShadow.peekNextStartedActivity())
                assertSame(originalPermission, activityShadow.lastRequestedPermission)
                val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")
                if (!captureDirectory.isNullOrBlank()) {
                    check(decor.width == 960 && decor.height == 480)
                    val image = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                        android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        decor.draw(android.graphics.Canvas(image))
                        val directory = java.io.File(captureDirectory).toPath()
                        check(java.nio.file.Files.isDirectory(directory))
                        val output = directory.resolve("files-sync-unavailable-landscape.png")
                        java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                            java.nio.file.StandardOpenOption.WRITE).use {
                            check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                        }
                        println("Owned synthetic Sync failure PNG: $output")
                    } finally { image.recycle() }
                }
            }
        } finally {
            check(NoNativeLibrary.syncIdentityFailure.compareAndSet(injected, null))
            NoNativeLibrary.syncIdentityCalls.set(0)
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w960dp-h640dp-land-mdpi",
        shadows = [NoNativeLibrary::class])
    fun newerKeyInputCancelsPendingNavigationRestoration() {
        check(!mainSyncNaturalFrames)
        mainSyncNaturalFrames = true
        try {
            withDashboard(snapshot()) { controller, _ ->
                val activity = controller.get()
                val decor = activity.window.decorView
                var readyChrome: WorkspaceChrome? = null
                awaitFrame(controller, "Main navigation is ready before the newer-key control") {
                    val all = activityNodes(controller)
                    val chrome = all.filterIsInstance<WorkspaceChrome>().singleOrNull()
                    val files = all.singleOrNull { it.isTab && hasText(it, "Files") }
                    val ready = chrome != null && chrome.isShown && chrome.hasWindowFocus() &&
                        chrome.isLaidOut && !chrome.isLayoutRequested && files != null &&
                        files.isShown && files.isEnabled && files.isFocusable && files.isLaidOut
                    if (ready) readyChrome = chrome
                    ready
                }
                val chrome = requireNotNull(readyChrome)
                val content = requireNotNull(activity.findViewById<ViewGroup>(android.R.id.content))
                assertEquals(1, content.childCount)
                val fallback = content.getChildAt(0)
                assertTrue(fallback.requestFocusFromTouch())
                assertSame(fallback, decor.findFocus())
                assertFalse(fallback.isInTouchMode)
                chrome.restoreNavigationFocus(MobileTab.Files, MobileTab.Overview, fallback)
                // A real Activity key dispatch must cancel restoration even when this modifier
                // neither moves focus nor activates a route. Do not pump a frame between events.
                try {
                    activity.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_SHIFT_LEFT))
                } finally {
                    activity.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_SHIFT_LEFT))
                }
                assertSame("The modifier must not change the fixture's focus owner", fallback, decor.findFocus())
                repeat(32) { awaitFrame(controller, "settled navigation after newer key input") { true } }
                assertSame("Newer key input supersedes saved navigation without needing a focus change", fallback, decor.findFocus())
                val all = activityNodes(controller)
                val devices = all.single { it.isTab && hasText(it, "Devices") }
                val files = all.single { it.isTab && hasText(it, "Files") }
                assertTrue(devices.isSelected)
                assertFalse(files.isSelected)
                assertTrue(all.any { hasText(it, "Your devices") })
                assertTrue(ShadowDialog.getShownDialogs().none { it.isShowing })
            }
        } finally {
            mainSyncNaturalFrames = false
        }
    }


    @Test
    @Config(sdk = [28, 35], qualifiers = "w960dp-h640dp-land-mdpi",
        shadows = [NoNativeLibrary::class])
    fun activityRecreationKeepsKeyboardFocusOnUnselectedFilesDestination() {
        check(!mainSyncNaturalFrames)
        // Reuse the qualified WindowManager frame pump, without changing display geometry.
        mainSyncNaturalFrames = true
        try {
            withDashboard(snapshot()) { controller, _ ->
                fun navigation(label: String): View? = activityNodes(controller).singleOrNull {
                    it.isTab && hasText(it, label)
                }
                fun ready(target: View?): Boolean {
                    target ?: return false
                    val decor = controller.get().window.decorView
                    val visible = android.graphics.Rect()
                    return target.rootView === decor && decor.isAttachedToWindow && decor.windowToken != null &&
                        target.isAttachedToWindow && target.isShown && target.isEnabled && target.isFocusable &&
                        target.hasWindowFocus() && target.isLaidOut && !target.isLayoutRequested &&
                        target.width > 0 && target.height > 0 && target.getGlobalVisibleRect(visible) &&
                        visible.width() == target.width && visible.height() == target.height &&
                        ancestors(target).filterIsInstance<NativeSurfaceInputAdmission>().all { it.admitsSurfaceInput(target) }
                }
                fun awaitNavigation(description: String) {
                    // Do not gate readiness on selected destination or the focus result under test.
                    awaitFrame(controller, description) {
                        ready(navigation("Devices")) && ready(navigation("Files"))
                    }
                }
                fun assertDevicesSelected() {
                    val all = activityNodes(controller)
                    val devices = requireNotNull(navigation("Devices"))
                    assertSame("Devices must remain the only selected destination", devices,
                        all.filter { it.isTab && it.isSelected }.singleOrNull())
                    assertFalse("Keyboard focus alone must not select Files", requireNotNull(navigation("Files")).isSelected)
                    assertTrue("Devices content must remain visible", all.any { hasText(it, "Your devices") })
                    assertTrue("No section chooser or other dialog is involved", ShadowDialog.getShownDialogs().none { it.isShowing })
                }

                awaitNavigation("original Devices and Files navigation admits keyboard focus")
                val original = controller.get()
                val originalDecor = original.window.decorView
                assertTrue("Original geometry fixture requires a laid-out decor", originalDecor.isLaidOut)
                val originalWidth = originalDecor.width
                val originalHeight = originalDecor.height
                assertTrue("Original geometry fixture requires positive measured decor dimensions",
                    originalWidth > 0 && originalHeight > 0)
                val originalConfiguration = Configuration(original.resources.configuration)
                val originalFiles = requireNotNull(navigation("Files"))
                assertDevicesSelected()
                // Public focus setup is confined to the original window; Files is never activated.
                focus(controller, originalFiles)
                assertSame(originalFiles, originalDecor.findFocus())
                assertTrue(originalFiles.isFocused)
                assertDevicesSelected()

                // The existing helper changes only CONFIG_KEYBOARD_HIDDEN, saves/restores state,
                // destroys the old Activity, and admits window focus after replacement traversal.
                // It never requests focus on a replacement navigation control.
                recreateDashboard(controller)
                val replacement = controller.get()
                val replacementDecor = replacement.window.decorView
                assertNotSame("A retained chrome resize is not this regression", original, replacement)
                assertEquals(androidx.lifecycle.Lifecycle.State.DESTROYED, original.lifecycle.currentState)
                assertFalse(originalDecor.isAttachedToWindow)
                assertFalse(originalFiles.isAttachedToWindow)
                assertNotSame(originalDecor, replacementDecor)
                val replacementConfiguration = replacement.resources.configuration
                assertEquals(originalConfiguration.screenWidthDp, replacementConfiguration.screenWidthDp)
                assertEquals(originalConfiguration.screenHeightDp, replacementConfiguration.screenHeightDp)
                assertEquals(originalConfiguration.orientation, replacementConfiguration.orientation)
                awaitNavigation("replacement Devices and Files navigation is attached and ready")
                // Let posted restore work and native window frames finish without further input.
                repeat(32) { awaitFrame(controller, "settled replacement navigation frame") { true } }
                assertSame(replacement, controller.get())
                assertTrue("Replacement geometry fixture requires a laid-out decor", replacementDecor.isLaidOut)
                assertEquals("Recreation fixture must preserve measured decor width", originalWidth, replacementDecor.width)
                assertEquals("Recreation fixture must preserve measured decor height", originalHeight, replacementDecor.height)
                assertDevicesSelected()
                val replacementFiles = requireNotNull(navigation("Files"))
                assertNotSame(originalFiles, replacementFiles)
                assertTrue("Replacement Files still meets navigation readiness", ready(replacementFiles))
                assertFalse("Replacement input-mode fixture requires Files outside touch mode before assessing focus restoration",
                    replacementFiles.isInTouchMode)
                assertSame("Activity recreation must restore keyboard focus to unselected Files while Devices stays selected",
                    replacementFiles, replacementDecor.findFocus())
                assertTrue(replacementFiles.isFocused)
            }
        } finally {
            mainSyncNaturalFrames = false
        }
    }


    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h800dp-port-mdpi")
    fun compactSectionChooserRestoresPendingKeyboardChoiceAcrossActivityRecreation() {
        withFocusedCompactSectionChoice { controller, original ->
            val originalDecor = requireNotNull(original.window).decorView
            val originalApps = originalDecor.findFocus()
            // The helper delivers window focus only. No replacement row receives test input until Enter.
            recreateDashboard(controller, expectedSheet = "Choose section")
            assertFalse(original.isShowing)
            assertFalse(originalDecor.isAttachedToWindow)
            val (restored, choices) = requireNotNull(removeDialog("Choose section"))
            assertSame(restored, ShadowDialog.getShownDialogs().single { it.isShowing })
            val decor = requireNotNull(restored.window).decorView
            val apps = requireNotNull(button(choices, "Apps"))
            assertNotSame(originalApps, apps)
            awaitFrame(controller, "replacement chooser buttons accept keyboard input") {
                decor.hasWindowFocus() && apps.isLaidOut && apps.isShown && apps.isEnabled &&
                    ancestors(apps).filterIsInstance<NativeSurfaceInputAdmission>().all { it.admitsSurfaceInput(apps) }
            }
            repeat(32) { awaitFrame(controller, "settled replacement chooser") { true } }
            assertSame(requireNotNull(button(choices, "People")), choices.filter { it.isTab && it.isSelected }.single())
            assertTrue(activityNodes(controller).any { hasText(it, "Connect another account") })
            assertFalse(apps.isInTouchMode)
            assertSame("Apps must regain keyboard focus before the first key", apps, decor.findFocus())

            assertTrue(restored.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER)))
            assertTrue(restored.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER)))
            awaitFrame(controller, "Enter opens Apps and closes the chooser") {
                val all = activityNodes(controller)
                ShadowDialog.getShownDialogs().none { it.isShowing } &&
                    button(all, "Apps · Choose section")?.nativeStateDescription == "Current section: Apps" &&
                    all.any { hasText(it, "Saved integrations") }
            }
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h800dp-port-mdpi")
    fun acceptedCompactSectionChooserCancelStaysDismissedAcrossActivityRecreation() {
        withFocusedCompactSectionChoice { controller, original ->
            val decor = requireNotNull(original.window).decorView
            val sheet = original as smallthingz.ui.components.NativeActionSheet
            val cancel = requireNotNull(button(nodes(decor), "Cancel"))
            assertTrue(sheet.acceptsContentActions)
            assertTrue(cancel.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
            // Save while the accepted animated dismissal still owns the window.
            assertTrue(original.isShowing && decor.isAttachedToWindow)
            assertFalse(sheet.acceptsContentActions)
            recreateDashboard(controller)
            awaitFrame(controller, "replacement Main displays the People page") {
                activityNodes(controller).any { hasText(it, "Connect another account") }
            }
            repeat(32) { awaitFrame(controller, "settled replacement after Cancel") { true } }
            assertFalse(original.isShowing)
            assertFalse(decor.isAttachedToWindow)
            assertTrue("An accepted Cancel must retire the chooser before state is saved",
                ShadowDialog.getShownDialogs().none { it.isShowing })
            val opener = requireNotNull(button(activityNodes(controller), "People · Choose section"))
            assertEquals("Current section: People", opener.nativeStateDescription)
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h800dp-port-mdpi")
    fun newerAccessibilityFocusWinsOverRestoredCompactSectionChooserFocus() {
        withFocusedCompactSectionChoice { controller, original ->
            lateinit var focusedFiles: View
            var sawFocusedFrame = false
            recreateDashboard(controller, expectedSheet = "Choose section") { restored, focusSheetWindow ->
                val decor = requireNotNull(restored.window).decorView
                val choices = nodes(decor)
                val files = requireNotNull(button(choices, "Files"))
                val apps = requireNotNull(button(choices, "Apps"))
                assertFalse("Keep the sheet unfocused while its choices become accessible", decor.hasWindowFocus())
                awaitFrame(controller, "Files exposes keyboard focus before the sheet gains window focus") {
                    !decor.hasWindowFocus() && files.isLaidOut && !files.isLayoutRequested &&
                        files.createAccessibilityNodeInfo()?.let { info ->
                            info.isVisibleToUser && info.actionList.any { it.id == AccessibilityNodeInfo.ACTION_FOCUS }
                        } == true
                }

                fun recordFirstFocusedFrame() {
                    decor.doOnPreDraw {
                        if (decor.hasWindowFocus()) sawFocusedFrame = true else recordFirstFocusedFrame()
                    }
                }
                recordFirstFocusedFrame()
                val observer = decor.viewTreeObserver
                val onFocus = object : android.view.ViewTreeObserver.OnWindowFocusChangeListener {
                    override fun onWindowFocusChanged(hasFocus: Boolean) {
                        if (!hasFocus) return
                        observer.removeOnWindowFocusChangeListener(this)
                        assertTrue(decor.hasWindowFocus())
                        assertFalse("The accessibility action must precede the first focused traversal", sawFocusedFrame)
                        assertNotSame("The saved Apps focus must still be pending", apps, decor.findFocus())
                        assertTrue("Files must accept the public keyboard focus action",
                            files.performAccessibilityAction(AccessibilityNodeInfo.ACTION_FOCUS, null))
                        assertSame(files, decor.findFocus())
                        focusedFiles = files
                        decor.invalidate()
                    }
                }
                observer.addOnWindowFocusChangeListener(onFocus)
                focusSheetWindow()
            }

            awaitFrame(controller, "the replacement chooser draws after Files receives focus") { sawFocusedFrame }
            val (restored, choices) = requireNotNull(removeDialog("Choose section"))
            assertFalse(original.isShowing)
            assertSame(restored, ShadowDialog.getShownDialogs().single { it.isShowing })
            assertSame("Saved Apps focus must yield to the accepted action on Files", focusedFiles,
                requireNotNull(restored.window).decorView.findFocus())
            assertSame(requireNotNull(button(choices, "People")), choices.filter { it.isTab && it.isSelected }.single())
            assertTrue(activityNodes(controller).any { hasText(it, "Connect another account") })
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h800dp-port-mdpi")
    fun cancelScreenReaderFocusSupersedesSavedChooserPlacement() = checkChooserScreenReaderFocus(true)

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h800dp-port-mdpi")
    fun rejectedChooserFocusActionsPreserveSavedAppsPlacement() = checkChooserScreenReaderFocus(false)

    private fun checkChooserScreenReaderFocus(explore: Boolean) {
        withFocusedCompactSectionChoice { controller, _ ->
            val manager = checkNotNull(controller.get().getSystemService(android.view.accessibility.AccessibilityManager::class.java))
            val enabled = manager.isEnabled
            val exploration = manager.isTouchExplorationEnabled
            try {
                shadowOf(manager).setEnabled(true)
                shadowOf(manager).setTouchExplorationEnabled(explore)
                var drewAfterAction = false
                recreateDashboard(controller, expectedSheet = "Choose section") { restored, focusSheetWindow ->
                    val decor = requireNotNull(restored.window).decorView
                    val choices = nodes(decor)
                    val files = requireNotNull(button(choices, "Files"))
                    val cancel = requireNotNull(button(choices, "Cancel"))
                    val apps = requireNotNull(button(choices, "Apps"))
                    val viewport = ancestors(files).filterIsInstance<NativeVerticalViewport>().first()
                    val rows = listOf("Files" to files, "People" to requireNotNull(button(choices, "People")), "Cancel" to cancel)
                    awaitFrame(controller, "the unfocused chooser exposes its action nodes") {
                        !decor.hasWindowFocus() && rows.all { (_, row) -> row.createAccessibilityNodeInfo()?.isVisibleToUser == true }
                    }
                    for ((name, row) in rows) {
                        val info = requireNotNull(row.createAccessibilityNodeInfo())
                        assertEquals(name, info.contentDescription?.toString())
                        assertEquals("android.widget.Button", info.className.toString())
                        val role = if (row === cancel) null else row.context.getString(smallthingz.ui.R.string.tab)
                        assertEquals(role, AccessibilityNodeInfoCompat.wrap(info).roleDescription?.toString())
                        assertEquals(name == "People", info.isSelected)
                        assertTrue(info.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK })
                    }
                    var drewWithFocus = false
                    decor.doOnPreDraw { drewWithFocus = decor.hasWindowFocus() }
                    focusSheetWindow()
                    assertTrue(decor.hasWindowFocus())
                    assertFalse("Dispatch must precede the first focused draw", drewWithFocus)
                    assertEquals(explore, manager.isTouchExplorationEnabled)
                    val keyboard = decor.findFocus()
                    assertNotSame("Saved Apps placement must still be pending", apps, keyboard)
                    val scroll = viewport.saveScrollPosition()
                    val generation = viewport.accessibilityScrollGeneration
                    for (row in if (explore) listOf(cancel) else listOf(files, cancel)) {
                        assertFalse(requireNotNull(row.createAccessibilityNodeInfo()).isAccessibilityFocused)
                        assertEquals(explore, row.performAccessibilityAction(AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS, null))
                        assertEquals(explore, requireNotNull(row.createAccessibilityNodeInfo()).isAccessibilityFocused)
                        assertSame(keyboard, decor.findFocus())
                    }
                    if (!explore) {
                        assertEquals(scroll, viewport.saveScrollPosition())
                        assertEquals(generation, viewport.accessibilityScrollGeneration)
                    }
                    decor.doOnPreDraw { drewAfterAction = true }
                    decor.invalidate()
                }
                awaitFrame(controller, "restored chooser draws after focus dispatch") { drewAfterAction }
                val (restored, choices) = requireNotNull(removeDialog("Choose section"))
                val apps = requireNotNull(button(choices, "Apps"))
                val focus = requireNotNull(restored.window).decorView.findFocus()
                if (explore) {
                    val cancel = requireNotNull(button(choices, "Cancel"))
                    assertTrue(cancel.isAccessibilityFocused)
                    assertNotSame("Accepted Cancel focus supersedes saved placement", apps, focus)
                } else assertSame("Rejected requests leave saved placement intact", apps, focus)
            } finally {
                shadowOf(manager).setTouchExplorationEnabled(exploration)
                shadowOf(manager).setEnabled(enabled)
            }
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h800dp-port-mdpi")
    fun acceptedAccessibilityPagePreemptsRestoredCompactChooserFocus() =
        checkRestoredCompactChooserPaging(forward = true)

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h800dp-port-mdpi")
    fun rejectedAccessibilityPagePreservesRestoredCompactChooserFocus() =
        checkRestoredCompactChooserPaging(forward = false)

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h800dp-port-mdpi")
    fun immediateSaveAfterAcceptedChooserPageDoesNotRestoreOldAppsFocus() =
        checkRestoredCompactChooserPaging(forward = true, saveDuringDispatch = true)

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h800dp-port-mdpi")
    fun immediateSaveAfterRejectedChooserPageRestoresOldAppsFocus() =
        checkRestoredCompactChooserPaging(forward = false, saveDuringDispatch = true)

    private fun checkRestoredCompactChooserPaging(forward: Boolean, saveDuringDispatch: Boolean = false) {
        fun assertPeopleSelected(controller: ActivityController<MainActivity>, rows: List<View>) {
            val buttons = rows.filterIsInstance<NativeMaterialButtonView>()
            val people = buttons.single { it.label.getText() == "People" }
            assertEquals(listOf(people), buttons.filter { it.isSelected })
            val opener = requireNotNull(button(activityNodes(controller), "People · Choose section"))
            assertEquals("Current section: People", opener.nativeStateDescription)
        }
        val originalQualifiers = org.robolectric.RuntimeEnvironment.getQualifiers()
        try {
            withFocusedCompactSectionChoice { controller, original ->
                // The tall original exposes Apps. The short replacement exposes a page action at the top.
                val resources = controller.get().resources
                val short = Configuration(resources.configuration)
                val metrics = android.util.DisplayMetrics().apply { setTo(resources.displayMetrics) }
                val qualifiers = "w360dp-h320dp-land-mdpi"
                org.robolectric.android.Bootstrap.applyQualifiers("+$qualifiers",
                    org.robolectric.RuntimeEnvironment.getApiLevel(), short, metrics)
                org.robolectric.shadows.ShadowDisplayManager.changeDisplay(android.view.Display.DEFAULT_DISPLAY, qualifiers)

                var dispatched = false
                var drewWithFocus = false
                val captured = if (saveDuringDispatch) Bundle() else null
                recreateDashboard(controller, expectedSheet = "Choose section", configuration = short,
                    displayMetrics = metrics) { restored, focusSheetWindow ->
                    val decor = requireNotNull(restored.window).decorView
                    val apps = requireNotNull(button(nodes(decor), "Apps"))
                    val viewport = ancestors(apps).filterIsInstance<NativeVerticalViewport>().first()
                    assertFalse(decor.hasWindowFocus())
                    awaitFrame(controller, "the unfocused replacement lays out an overflowing chooser") {
                        viewport.isLaidOut && !viewport.isLayoutRequested && viewport.canScrollVertically(1)
                    }
                    fun witnessFirstFocusedDraw() {
                        decor.doOnPreDraw {
                            if (decor.hasWindowFocus()) drewWithFocus = true else witnessFirstFocusedDraw()
                        }
                    }
                    witnessFirstFocusedDraw()
                    val observer = decor.viewTreeObserver
                    val listener = object : android.view.ViewTreeObserver.OnWindowFocusChangeListener {
                        override fun onWindowFocusChanged(hasFocus: Boolean) {
                            if (!hasFocus) return
                            observer.removeOnWindowFocusChangeListener(this)
                            assertTrue(decor.hasWindowFocus())
                            assertFalse(drewWithFocus)
                            assertNotSame("Apps placement must still be pending", apps, decor.findFocus())
                            assertEquals(0, viewport.saveScrollPosition())
                            assertTrue(viewport.canScrollVertically(1))
                            assertFalse(viewport.canScrollVertically(-1))
                            val actions = requireNotNull(viewport.createAccessibilityNodeInfo()).actionList
                            assertTrue(actions.any { it.id == AccessibilityNodeInfo.ACTION_SCROLL_FORWARD })
                            assertFalse(actions.any { it.id == AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD })
                            val action = if (forward) AccessibilityNodeInfo.ACTION_SCROLL_FORWARD
                                else AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD
                            assertEquals("Only forward paging is accepted at the top", forward,
                                viewport.performAccessibilityAction(action, null))
                            assertEquals("Dispatch precedes the first animated movement", 0, viewport.saveScrollPosition())
                            if (captured != null) {
                                InstrumentationRegistry.getInstrumentation().callActivityOnSaveInstanceState(controller.get(), captured)
                                assertFalse("Save must finish before any focused pre-draw", drewWithFocus)
                                assertEquals("No animated movement during save", 0, viewport.saveScrollPosition())
                            }
                            dispatched = true
                            if (captured == null) decor.invalidate()
                        }
                    }
                    observer.addOnWindowFocusChangeListener(listener)
                    focusSheetWindow()
                }

                if (captured == null) {
                    awaitFrame(controller, "replacement draws after the accessibility paging decision") {
                        dispatched && drewWithFocus
                    }
                }
                val (restored, choices) = requireNotNull(removeDialog("Choose section"))
                assertFalse(original.isShowing)
                if (captured != null) {
                    assertTrue("The focus callback must capture the second save", dispatched)
                    assertFalse("The Activity must have populated the captured state", captured.isEmpty)
                    val previousActivity = controller.get()
                    retireLauncher(controller)
                    assertFalse(restored.isShowing)
                    // A new controller receives only the Bundle captured in the focus callback.
                    val next = Robolectric.buildActivity(MainActivity::class.java)
                    AutoCloseable { retireLauncher(next) }.use {
                        next.create(captured).start().restoreInstanceState(captured).postCreate(captured)
                            .resume().visible().topActivityResumed(true)
                        assertNotSame(previousActivity, next.get())
                        val nextDecor = next.get().window.decorView
                        awaitFrame(next, "the fresh Activity attaches before receiving window focus") {
                            nextDecor.isAttachedToWindow && nextDecor.parent != null && nextDecor.windowToken != null
                        }
                        focusRestoredDashboardWindow(next, "Choose section")
                        val (chooser, rows) = requireNotNull(removeDialog("Choose section"))
                        assertNotSame(restored, chooser)
                        val window = requireNotNull(chooser.window).decorView
                        val nextApps = requireNotNull(button(rows, "Apps"))
                        var drew = false
                        window.doOnPreDraw { drew = true }
                        window.invalidate()
                        awaitFrame(next, "the chooser restored from the immediate save draws with window focus") {
                            drew && window.hasWindowFocus() && nextApps.isLaidOut
                        }
                        if (forward) assertNotSame("The immediate save must retire old Apps focus after accepted paging",
                            nextApps, window.findFocus())
                        else assertSame("The immediate save must retain old Apps focus after rejected paging",
                            nextApps, window.findFocus())
                        assertPeopleSelected(next, rows)
                    }
                    return@withFocusedCompactSectionChoice
                }
                val apps = requireNotNull(button(choices, "Apps"))
                val decor = requireNotNull(restored.window).decorView
                if (forward) {
                    assertNotSame("Accepted paging must supersede the saved Apps focus", apps, decor.findFocus())
                    val viewport = ancestors(apps).filterIsInstance<NativeVerticalViewport>().first()
                    awaitFrame(controller, "the accepted forward page visibly moves the chooser") {
                        viewport.saveScrollPosition() > 0
                    }
                    assertNotSame(apps, decor.findFocus())
                } else {
                    assertSame("Rejected paging must leave the saved Apps focus intact", apps, decor.findFocus())
                }
                assertPeopleSelected(controller, choices)
            }
        } finally {
            org.robolectric.shadows.ShadowDisplayManager.changeDisplay(android.view.Display.DEFAULT_DISPLAY, originalQualifiers)
        }
    }

    private fun withFocusedCompactSectionChoice(block: (ActivityController<MainActivity>, Dialog) -> Unit) {
        check(!mainSyncNaturalFrames)
        val previousScale = org.robolectric.RuntimeEnvironment.getApplication().resources.configuration.fontScale
        mainSyncNaturalFrames = true
        try {
            org.robolectric.RuntimeEnvironment.setFontScale(2f)
            withDashboard(snapshot()) { controller, _ ->
                openMeasuredPrimary(controller, "People")
                fun opener() = button(activityNodes(controller), "People · Choose section")
                awaitFrame(controller, "People page and its compact navigation opener") {
                    ShadowDialog.getShownDialogs().none { it.isShowing } && opener()?.isLaidOut == true &&
                        activityNodes(controller).any { hasText(it, "Connect another account") }
                }
                if (!controller.get().hasWindowFocus()) controller.windowFocusChanged(true)
                click(requireNotNull(opener()))
                awaitFrame(controller, "original section chooser window attaches") {
                    removeDialog("Choose section")?.first?.window?.decorView?.isAttachedToWindow == true
                }
                val (original, choices) = requireNotNull(removeDialog("Choose section"))
                val decor = requireNotNull(original.window).decorView
                controller.windowFocusChanged(false)
                if (!decor.hasWindowFocus()) {
                    val root = requireNotNull(decor.parent)
                    check(root.javaClass.name == "android.view.ViewRootImpl")
                    Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(root).callWindowFocusChanged(true)
                }
                val apps = requireNotNull(button(choices, "Apps"))
                awaitFrame(controller, "Apps choice is visible in the original focused dialog") {
                    decor.hasWindowFocus() && apps.isLaidOut && apps.height > 0 && apps.boundsInRoot.height == apps.height.toFloat() &&
                        ancestors(apps).filterIsInstance<NativeSurfaceInputAdmission>().all { it.admitsSurfaceInput(apps) }
                }
                focus(controller, apps)
                repeat(32) { awaitFrame(controller, "settled original chooser") { true } }
                assertSame(apps, decor.findFocus())
                assertFalse(apps.isSelected)
                assertTrue(requireNotNull(button(choices, "People")).isSelected)
                block(controller, original)
            }
        } finally {
            try { org.robolectric.RuntimeEnvironment.setFontScale(previousScale) }
            finally { mainSyncNaturalFrames = false }
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w960dp-h640dp-land-mdpi",
        shadows = [NoNativeLibrary::class, MainSyncDraftRootInsetsShadow::class])
    fun mainHostedSyncDraftSurvivesActivityRecreationAndCancelResetsIt() {
        assertMainHostedSyncDraftRecreation(rotateToLandscape = false)
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-mdpi",
        shadows = [NoNativeLibrary::class, MainSyncDraftRootInsetsShadow::class])
    fun mainHostedSyncDraftSurvivesPortraitToLandscapeAndCancelResetsIt() {
        check(!mainSyncNaturalFrames)
        val originalQualifiers = org.robolectric.RuntimeEnvironment.getQualifiers()
        mainSyncNaturalFrames = true
        try {
            assertMainHostedSyncDraftRecreation(rotateToLandscape = true)
        } finally {
            try {
                org.robolectric.shadows.ShadowDisplayManager.changeDisplay(android.view.Display.DEFAULT_DISPLAY,
                    originalQualifiers)
            } finally { mainSyncNaturalFrames = false }
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-mdpi",
        shadows = [NoNativeLibrary::class, MainSyncDraftRootInsetsShadow::class])
    fun mainHostedSyncLargeFontDraftRotatesAndModesRemainReachable() {
        check(!mainSyncNaturalFrames)
        val originalQualifiers = org.robolectric.RuntimeEnvironment.getQualifiers()
        val originalFontScale = org.robolectric.RuntimeEnvironment.getApplication().resources.configuration.fontScale
        mainSyncNaturalFrames = true
        try {
            org.robolectric.RuntimeEnvironment.setFontScale(2f)
            assertMainHostedSyncDraftRecreation(rotateToLandscape = true, largeFont = true)
        } finally {
            try {
                org.robolectric.shadows.ShadowDisplayManager.changeDisplay(android.view.Display.DEFAULT_DISPLAY,
                    originalQualifiers)
            } finally {
                try { org.robolectric.RuntimeEnvironment.setFontScale(originalFontScale) }
                finally { mainSyncNaturalFrames = false }
            }
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-mdpi", shadows = [NoNativeLibrary::class])
    fun mainHostedSyncNameKeepsFocusAfterVirtualKeyboardText() {
        assertMainHostedSyncNameContinuity(updateTimestamp = false)
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-mdpi", shadows = [NoNativeLibrary::class])
    fun mainHostedSyncNameKeepsFocusAfterTimestampOnlyUpdate() {
        assertMainHostedSyncNameContinuity(updateTimestamp = true)
    }

    private fun assertMainHostedSyncNameContinuity(updateTimestamp: Boolean) {
        check(!mainSyncNaturalFrames && NoNativeLibrary.syncUiCatalogCalls.isEmpty())
        val application = org.robolectric.RuntimeEnvironment.getApplication()
        val prefs = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val originalSets = prefs.getString("sets", null)
        assertTrue(originalSets == null || JSONArray(originalSets).length() == 0)
        val permission = android.Manifest.permission.POST_NOTIFICATIONS
        val grantNotification = android.os.Build.VERSION.SDK_INT >= 33 &&
            application.checkSelfPermission(permission) != android.content.pm.PackageManager.PERMISSION_GRANTED
        check(NoNativeLibrary.syncUiCatalogEnabled.compareAndSet(false, true))
        mainSyncNaturalFrames = true
        try {
            if (grantNotification) shadowOf(application).grantPermissions(permission)
            withDashboard(snapshot(), initializeSyncScheduler = true) { controller, owner ->
                val activity = controller.get()
                val account = requireNotNull(owner.snapshot().identity).publicId
                val generation = owner.snapshot().accountGeneration
                val folderName = "Paused local archive"
                val oldTimestamp = 1_700_000_000_000L
                val newTimestamp = oldTimestamp + 60_000L
                val row = JSONObject().put("id", "c".repeat(32)).put("name", folderName)
                    .put("tree_uri", "content://test.documents/tree/root").put("group_ids", JSONArray())
                    .put("account_id", account).put("enabled", false)
                    .put("mode", com.smallthingz.centeralsync.SyncMode.SendReceive.wireName)
                    .put("last_sync_ms", oldTimestamp)
                val seededSets = if (updateTimestamp) JSONArray().put(row).toString() else originalSets
                if (updateTimestamp) assertTrue(prefs.edit().putString("sets", seededSets).commit())

                fun timestampLabel(value: Long): String {
                    val locale = activity.resources.configuration.locales[0]
                    val format = java.text.DateFormat.getDateTimeInstance(
                        java.text.DateFormat.SHORT, java.text.DateFormat.SHORT, locale)
                    return "Last sync activity: ${format.format(java.util.Date(value))}"
                }
                fun workspaceShows(label: String) = activityNodes(controller).filterIsInstance<TextView>().any {
                    it.text.toString() == label && it.isAttachedToWindow && it.isShown &&
                        it.isLaidOut && !it.isLayoutRequested
                }
                fun addButton() = button(activityNodes(controller), "Add folder")
                openMeasuredPrimary(controller, "Files")
                awaitFrame(controller, "real Main Folder sync workspace is ready") {
                    val content = if (updateTimestamp) workspaceShows(folderName) && workspaceShows(timestampLabel(oldTimestamp))
                    else workspaceShows("Choose what stays together")
                    content && addButton()?.let { it.isEnabled && it.isAttachedToWindow && it.isLaidOut } == true
                }
                assertTrue(NoNativeLibrary.syncUiCatalogCalls.contains("list_resources"))
                assertNull(shadowOf(activity).nextStartedActivityForResult)
                click(requireNotNull(addButton()))
                fun form() = removeDialog("New sync space")
                awaitFrame(controller, "ordinary portrait Add lays out empty Name and its actions") {
                    val current = form() ?: return@awaitFrame false
                    val decor = requireNotNull(current.first.window).decorView
                    val name = current.second.filterIsInstance<EditText>().singleOrNull() ?: return@awaitFrame false
                    val visible = android.graphics.Rect()
                    decor.isAttachedToWindow && decor.windowToken != null && name.isAttachedToWindow &&
                        name.isEnabled && name.isShown && name.isLaidOut && !name.isLayoutRequested &&
                        name.getGlobalVisibleRect(visible) && visible.width() == name.width && visible.height() == name.height &&
                        button(current.second, "Choose folder")?.isEnabled == true && button(current.second, "Cancel")?.isEnabled == true
                }
                val (dialog, fields) = requireNotNull(form())
                val decor = requireNotNull(dialog.window).decorView
                val token = requireNotNull(decor.windowToken)
                val name = fields.filterIsInstance<EditText>().single()
                assertEquals("", name.text.toString())
                assertTrue(fields.filterIsInstance<NativeChip>().single { it.text.toString() == "Send and receive" }.isChecked)
                controller.windowFocusChanged(false)
                val windowRoot = requireNotNull(decor.parent)
                check(windowRoot.javaClass.name == "android.view.ViewRootImpl")
                Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(windowRoot).callWindowFocusChanged(true)
                awaitFrame(controller, "Add dialog owns its window input") { decor.hasWindowFocus() }
                // Use the existing Main dialog fixture's single initial focus operation.
                // From this point forward, all editing must retain that focus unaided.
                focus(controller, name)
                assertTrue("Name and Add must own the same focused window before input",
                    decor.hasWindowFocus() && name.hasWindowFocus() && decor.findFocus() === name)

                // Use the same public window-directed path as dispatchWindowTab, with the
                // Android virtual keyboard's printable keycodes and no text/selection assignment.
                val input = BaseInputConnection(decor, false)
                fun sendKey(code: Int, modifiers: Int = 0) {
                    val start = android.os.SystemClock.uptimeMillis()
                    for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
                        input.sendKeyEvent(
                            KeyEvent(start, android.os.SystemClock.uptimeMillis(), action, code, 0, modifiers,
                                KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD))
                    }
                }
                fun afterFrames(stage: String) {
                    val hostDecor = activity.window.decorView
                    var frames = 0
                    val frame = object : Runnable {
                        override fun run() {
                            if (++frames == 1) hostDecor.postOnAnimation(this)
                        }
                    }
                    hostDecor.postOnAnimation(frame)
                    try { awaitFrame(controller, stage) { frames == 2 } }
                    finally { hostDecor.removeCallbacks(frame) }
                }
                fun state(): String = "uptime=${android.os.SystemClock.uptimeMillis()}, " +
                    "focused=${decor.findFocus()?.javaClass?.simpleName}, nameFocused=${name.hasFocus()}, " +
                    "enabled=${name.isEnabled}, attached=${name.isAttachedToWindow}, " +
                    "windowFocus=${decor.hasWindowFocus()}, touchMode=${name.isInTouchMode}, " +
                    "imeInsets=${ViewCompat.getRootWindowInsets(name)?.isVisible(androidx.core.view.WindowInsetsCompat.Type.ime())}, " +
                    "text=${name.text}, caret=${name.selectionStart}/${name.selectionEnd}"
                var firstFocusDeparture: String? = null
                var firstDisabledSample: String? = null
                fun sampleEnabled(stage: String) {
                    if (!name.isEnabled && firstDisabledSample == null) {
                        firstDisabledSample = "$stage: ${state()}"
                        println("R28 Name first disabled sample: $firstDisabledSample")
                    }
                }
                fun assertDraft(stage: String, expected: String) {
                    sampleEnabled(stage)
                    println("R28 Name $stage: ${state()}")
                    assertSame("$stage: same Main Activity", activity, controller.get())
                    val current = requireNotNull(form()) { "$stage: Add must still be showing" }
                    assertSame("$stage: same showing Add dialog", dialog, current.first)
                    assertSame("$stage: same Name editor", name, current.second.filterIsInstance<EditText>().singleOrNull())
                    assertTrue("$stage: Name stays attached, enabled and in the same window",
                        name.isAttachedToWindow && name.isEnabled && name.rootView === decor &&
                            decor.windowToken == token && decor.hasWindowFocus())
                    assertNull("$stage: no observed Name disablement", firstDisabledSample)
                    assertEquals("$stage: exact text delivery", expected, name.text.toString())
                    assertSame("$stage: Name must retain editing focus", name, decor.findFocus())
                    assertTrue("$stage: Name remains focused", name.hasFocus())
                    assertNull("$stage: no observed Name focus departure", firstFocusDeparture)
                    assertEquals("$stage: caret start", expected.length, name.selectionStart)
                    assertEquals("$stage: caret end", expected.length, name.selectionEnd)
                    assertTrue("$stage: Choose is enabled at the settled checkpoint",
                        button(current.second, "Choose folder")?.isEnabled == true)
                }
                val focusTrace = android.view.ViewTreeObserver.OnGlobalFocusChangeListener { old, next ->
                    sampleEnabled("focus callback")
                    if (firstFocusDeparture == null && old === name && next !== name) {
                        firstFocusDeparture = "to ${next?.javaClass?.simpleName}: ${state()}"
                        println("R28 Name first focus departure $firstFocusDeparture")
                    }
                }
                val enabledTrace = android.view.ViewTreeObserver.OnPreDrawListener {
                    sampleEnabled("pre-draw")
                    true
                }
                val tree = decor.viewTreeObserver
                tree.addOnGlobalFocusChangeListener(focusTrace)
                tree.addOnPreDrawListener(enabledTrace)
                try {
                    assertStaysAttached(name) {
                        assertDraft("before input", "")
                        val draft = "R24-main-draft"
                        if (updateTimestamp) {
                            // Seed through the editor without making the refresh case depend on
                            // the virtual-key burst whose behavior the other case is investigating.
                            val editorInput = requireNotNull(name.onCreateInputConnection(EditorInfo()))
                            assertTrue("Name accepts the timestamp fixture's initial draft", editorInput.commitText(draft, 1))
                            afterFrames("initial editor commit crosses natural Main frames")
                            assertDraft("before the timestamp-only update", draft)
                        } else {
                            sendKey(KeyEvent.KEYCODE_R, KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_LEFT_ON)
                            listOf(KeyEvent.KEYCODE_2, KeyEvent.KEYCODE_4, KeyEvent.KEYCODE_MINUS,
                                KeyEvent.KEYCODE_M, KeyEvent.KEYCODE_A, KeyEvent.KEYCODE_I, KeyEvent.KEYCODE_N,
                                KeyEvent.KEYCODE_MINUS, KeyEvent.KEYCODE_D, KeyEvent.KEYCODE_R, KeyEvent.KEYCODE_A,
                                KeyEvent.KEYCODE_F, KeyEvent.KEYCODE_T).forEach { sendKey(it) }
                            afterFrames("public virtual-keyboard text crosses natural Main frames")
                            assertDraft("after virtual-keyboard text", draft)
                        }
                        assertEquals("Typing leaves the stored folders unchanged", seededSets, prefs.getString("sets", null))
                        val expectedSets = if (updateTimestamp) {
                            val updated = JSONArray().put(row.put("last_sync_ms", newTimestamp)).toString()
                            assertTrue("Publish one fixture timestamp change", prefs.edit().putString("sets", updated).commit())
                            awaitFrame(controller, "observed sets change renders the new timestamp beneath Add") {
                                workspaceShows(timestampLabel(newTimestamp)) && !workspaceShows(timestampLabel(oldTimestamp))
                            }
                            afterFrames("timestamp-only update crosses natural Main frames")
                            assertDraft("after the observed timestamp-only update", draft)
                            updated
                        } else seededSets
                        sendKey(KeyEvent.KEYCODE_Z)
                        afterFrames("unassisted continuation crosses natural Main frames")
                        assertDraft("after unassisted continuation", "${draft}z")
                        assertEquals(account, owner.snapshot().identity?.publicId)
                        assertEquals(generation, owner.snapshot().accountGeneration)
                        assertEquals(expectedSets, prefs.getString("sets", null))
                        assertNull(shadowOf(activity).nextStartedActivityForResult)
                        assertFalse(prefs.contains("pending_folder_picker"))
                    }
                } finally {
                    if (tree.isAlive) {
                        tree.removeOnGlobalFocusChangeListener(focusTrace)
                        tree.removeOnPreDrawListener(enabledTrace)
                    }
                }

                click(requireNotNull(button(requireNotNull(form()).second, "Cancel")))
                awaitFrame(controller, "Cancel closes the original draft") { !dialog.isShowing && form() == null }
                assertNull(shadowOf(activity).nextStartedActivityForResult)
            }
        } finally {
            try {
                if (updateTimestamp) assertTrue(prefs.edit().putString("sets", originalSets).commit())
                if (grantNotification) shadowOf(application).denyPermissions(permission)
            } finally {
                check(NoNativeLibrary.syncUiCatalogEnabled.compareAndSet(true, false))
                NoNativeLibrary.syncUiCatalogCalls.clear()
                mainSyncNaturalFrames = false
            }
        }
    }

    private var mainSyncNaturalFrames = false

    private fun assertMainHostedSyncDraftRecreation(rotateToLandscape: Boolean, largeFont: Boolean = false) {
        if (largeFont) check(rotateToLandscape && mainSyncNaturalFrames)
        check(NoNativeLibrary.syncUiCatalogCalls.isEmpty())
        check(NoNativeLibrary.syncUiCatalogEnabled.compareAndSet(false, true))
        val application = org.robolectric.RuntimeEnvironment.getApplication()
        val notificationPermission = android.Manifest.permission.POST_NOTIFICATIONS
        val notificationWasGranted = application.checkSelfPermission(notificationPermission) ==
            android.content.pm.PackageManager.PERMISSION_GRANTED
        val grantNotificationForFixture = android.os.Build.VERSION.SDK_INT >= 33 && !notificationWasGranted
        try {
            // Keep the ordinary startup notification prompt outside this folder-draft lifecycle check.
            // Establish the platform permission before either Activity is created; do not drain result intents.
            if (grantNotificationForFixture) shadowOf(application).grantPermissions(notificationPermission)
            withDashboard(snapshot(), initializeSyncScheduler = true) { controller, owner ->
                if (largeFont) assertEquals(2f, controller.get().resources.configuration.fontScale, 0f)
                val account = requireNotNull(owner.snapshot().identity).publicId
                val generation = owner.snapshot().accountGeneration
                fun stableAccount() {
                    assertEquals(account, owner.snapshot().identity?.publicId)
                    assertEquals(generation, owner.snapshot().accountGeneration)
                }
                fun filesRouteSelected(): Boolean {
                    val all = activityNodes(controller)
                    // Narrow portrait navigation may expose the public section chooser instead of tabs.
                    // Keep the established wide test's selected-tab predicate unchanged.
                    val filesChooser = if (rotateToLandscape) button(all, "Files · Choose section") else null
                    return listOf("Files", "Folder sync").all { label ->
                        if (label == "Files" && filesChooser != null)
                            filesChooser.nativeStateDescription == "Current section: Files"
                        else all.count { hasText(it, label) && it.isSelected } == 1
                    }
                }
                fun draft() = removeDialog("New sync space")
                fun name() = draft()?.second?.filterIsInstance<EditText>()?.singleOrNull()
                fun mode(label: String) = draft()?.second?.filterIsInstance<NativeChip>()
                    ?.singleOrNull { it.text.toString() == label }
                fun settledDraft(): Dialog {
                    awaitFrame(controller, "Main-hosted Sync draft attaches with ready controls") {
                        val current = draft() ?: return@awaitFrame false
                        val decor = current.first.window?.decorView ?: return@awaitFrame false
                        val field = name() ?: return@awaitFrame false
                        val surface = current.second.filterIsInstance<smallthingz.ui.components.NativeFloatingPanelSurface>()
                            .singleOrNull() ?: return@awaitFrame false
                        val visible = android.graphics.Rect()
                        decor.isAttachedToWindow && decor.windowToken != null && field.isEnabled &&
                            field.isLaidOut && field.width > 0 && field.height > 0 &&
                            surface.isLaidOut && !surface.isLayoutRequested && surface.alpha == 1f &&
                            surface.translationX == 0f && surface.translationY == 0f &&
                            surface.getGlobalVisibleRect(visible) &&
                            visible.width() == surface.width && visible.height() == surface.height &&
                            button(current.second, "Cancel")?.isEnabled == true && mode("Send only")?.isEnabled == true
                    }
                    return requireNotNull(draft()).first
                }
                fun assertEmptyWorkspace() {
                    val all = activityNodes(controller)
                    assertTrue("Main must retain Files / Folder sync", filesRouteSelected())
                    assertTrue("The original empty Sync workspace must remain", all.any { hasText(it, "Choose what stays together") })
                    assertFalse("No saved folder row may appear", all.any { (it.tag as? String)?.startsWith("card:attached:") == true })
                }
                fun assertNoChooser(activity: MainActivity) {
                    if (android.os.Build.VERSION.SDK_INT >= 33) {
                        assertEquals("Both Activity owners use the granted startup-notification fixture",
                            android.content.pm.PackageManager.PERMISSION_GRANTED,
                            activity.checkSelfPermission(notificationPermission))
                    }
                    assertNull("Draft editing must not launch a chooser or other result Activity",
                        shadowOf(activity).nextStartedActivityForResult)
                }
                fun admitDraftWindow(dialog: Dialog) {
                    val decor = requireNotNull(dialog.window).decorView
                    assertTrue(decor.isAttachedToWindow)
                    controller.windowFocusChanged(false)
                    val root = requireNotNull(decor.parent)
                    check(root.javaClass.name == "android.view.ViewRootImpl")
                    Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(root).callWindowFocusChanged(true)
                    awaitFrame(controller, "Sync dialog window owns input") { decor.hasWindowFocus() }
                }

                if (largeFont) openMeasuredPrimary(controller, "Files") else openPrimary(controller, "Files")
                try {
                    awaitFrame(controller, "Main Files admits the stable empty Sync catalog") {
                        filesRouteSelected() && button(activityNodes(controller), "Add folder")?.isEnabled == true &&
                            activityNodes(controller).any { hasText(it, "Choose what stays together") }
                    }
                } catch (failure: Throwable) {
                    val all = activityNodes(controller)
                    println("sync-catalog-readiness[route=${filesRouteSelected()}," +
                        "addEnabled=${button(all, "Add folder")?.isEnabled}," +
                        "empty=${all.any { hasText(it, "Choose what stays together") }}," +
                        "catalogCalls=${NoNativeLibrary.syncUiCatalogCalls}," +
                        "nodes=${all.filter { viewLabels(it).isNotEmpty() }.map {
                            "${it.javaClass.simpleName}:${viewLabels(it)}:selected=${it.isSelected}:enabled=${it.isEnabled}:tab=${it.isTab}"
                        }}]")
                    throw failure
                }
                assertTrue("The real embedded host must read the fixture catalog",
                    NoNativeLibrary.syncUiCatalogCalls.contains("list_resources"))
                stableAccount()
                assertEmptyWorkspace()
                val originalActivity = controller.get()
                assertNoChooser(originalActivity)
                click(requireNotNull(button(activityNodes(controller), "Add folder")))
                val originalDialog = settledDraft()
                assertEquals(listOf(originalDialog), ShadowDialog.getShownDialogs().filter { it.isShowing })
                val originalDecor = requireNotNull(originalDialog.window).decorView
                // Model only window admission, as in the existing real-dashboard dialog tests.
                admitDraftWindow(originalDialog)
                if (largeFont) assertMainHostedSyncLargeFont(originalDialog)
                if (rotateToLandscape) assertMainHostedSyncDraftGeometry(controller, originalDialog, 360, 640,
                    requireFooterVisible = !largeFont)
                if (largeFont) assertMainHostedSyncFooterReachable(controller, originalDialog)
                if (largeFont) revealMainHostedSyncControl(controller, originalDialog, requireNotNull(mode("Send only")))
                click(requireNotNull(mode("Send only")))
                awaitFrame(controller, "original Sync draft records its chosen mode") { mode("Send only")?.isChecked == true }
                val originalName = requireNotNull(name())
                focus(controller, originalName)
                if (largeFont) settleMainHostedSyncScroll(controller, ancestors(originalName).filterIsInstance<ScrollView>().first())
                val originalInput = requireNotNull(originalName.onCreateInputConnection(EditorInfo()))
                assertTrue(originalInput.commitText("Family archive", 1))
                originalName.setSelection(7, 14)
                awaitFrame(controller, "original draft owns editing focus and the selected word") {
                    originalName.hasWindowFocus() && originalDecor.findFocus() === originalName &&
                        originalName.text.toString() == "Family archive" &&
                        originalName.selectionStart == 7 && originalName.selectionEnd == 14 &&
                        mode("Send only")?.isChecked == true
                }
                stableAccount()
                assertNoChooser(originalActivity)
                if (largeFont) assertMainHostedSyncDraftGeometry(controller, originalDialog, 360, 640,
                    requireFooterVisible = false)

                // Existing helper performs real save/destroy/create/restore on an unhandled
                // configuration change, and grants the replacement dialog window focus only.
                val modeledRoot = MainSyncDraftRootInsetsShadow.showIme(originalDecor)
                try {
                    assertSame("Original editor must still own focus before saving", originalName, originalDecor.findFocus())
                    assertTrue("Original editing ownership requires visible public root IME insets",
                        ViewCompat.getRootWindowInsets(originalName)?.isVisible(
                            androidx.core.view.WindowInsetsCompat.Type.ime()) == true)
                    if (rotateToLandscape) {
                        val landscape = Configuration(originalActivity.resources.configuration).apply {
                            orientation = Configuration.ORIENTATION_LANDSCAPE
                            screenWidthDp = 640
                            screenHeightDp = 360
                        }
                        val landscapeMetrics = android.util.DisplayMetrics().apply {
                            setTo(originalActivity.resources.displayMetrics)
                            widthPixels = 640
                            heightPixels = 360
                        }
                        org.robolectric.android.Bootstrap.applyQualifiers("+w640dp-h360dp-land-mdpi",
                            org.robolectric.RuntimeEnvironment.getApiLevel(), landscape, landscapeMetrics)
                        assertEquals(originalActivity.resources.configuration.fontScale, landscape.fontScale, 0f)
                        assertEquals(360, landscape.smallestScreenWidthDp)
                        val changes = Configuration(originalActivity.resources.configuration).diff(landscape)
                        assertTrue("Rotation must change orientation", changes and ActivityInfo.CONFIG_ORIENTATION != 0)
                        assertTrue("Rotation must change the available dp size", changes and ActivityInfo.CONFIG_SCREEN_SIZE != 0)
                        // Update WindowManager's display before delivering the copied configuration.
                        // Do not manually lay out the old window or alter RuntimeEnvironment qualifiers.
                        org.robolectric.shadows.ShadowDisplayManager.changeDisplay(android.view.Display.DEFAULT_DISPLAY,
                            "w640dp-h360dp-land-mdpi")
                        recreateDashboard(controller, expectedSheet = "New sync space",
                            configuration = landscape, displayMetrics = landscapeMetrics)
                    } else {
                        recreateDashboard(controller, expectedSheet = "New sync space")
                    }
                } finally {
                    MainSyncDraftRootInsetsShadow.remove(modeledRoot)
                }
                val replacementActivity = controller.get()
                val replacementDialog = settledDraft()
                val replacementName = requireNotNull(name())
                assertNotSame(originalActivity, replacementActivity)
                assertEquals(androidx.lifecycle.Lifecycle.State.DESTROYED, originalActivity.lifecycle.currentState)
                assertNotSame(originalDialog, replacementDialog)
                assertFalse(originalDialog.isShowing)
                assertFalse(originalName.isAttachedToWindow)
                assertNotSame(originalName, replacementName)
                assertEquals("Exactly one restored dialog may remain",
                    listOf(replacementDialog), ShadowDialog.getShownDialogs().filter { it.isShowing })
                stableAccount()
                assertEmptyWorkspace()
                assertNoChooser(replacementActivity)
                assertEquals("Main-hosted recreation must preserve the draft name", "Family archive", replacementName.text.toString())
                assertTrue("Main-hosted recreation must preserve the draft mode", requireNotNull(mode("Send only")).isChecked)
                assertEquals("Main-hosted recreation must preserve selection start", 7,
                    minOf(replacementName.selectionStart, replacementName.selectionEnd))
                assertEquals("Main-hosted recreation must preserve selection end", 14,
                    maxOf(replacementName.selectionStart, replacementName.selectionEnd))
                assertTrue("Replacement dialog must own window input", replacementName.hasWindowFocus())
                assertSame("Main-hosted recreation must preserve editing focus", replacementName,
                    requireNotNull(replacementDialog.window).decorView.findFocus())
                // Keep the original keyboard fixture check; real display reconfiguration may
                // change system touch mode. Editing restoration below must work in either mode.
                if (!rotateToLandscape) assertFalse(replacementName.isInTouchMode)
                if (largeFont) assertMainHostedSyncLargeFont(replacementDialog)
                if (rotateToLandscape) assertMainHostedSyncDraftGeometry(controller, replacementDialog, 640, 360,
                    requireFooterVisible = !largeFont)

                // No focus request, tap, setText or setSelection after recreation.
                val replacementInput = requireNotNull(replacementName.onCreateInputConnection(EditorInfo()))
                assertTrue(replacementInput.commitText("notes", 1))
                awaitFrame(controller, "replacement input replaces the restored selected word") {
                    replacementName.text.toString() == "Family notes"
                }
                assertSame(replacementDialog, requireNotNull(draft()).first)
                assertTrue(replacementName.hasFocus())
                assertEquals(12, replacementName.selectionStart)
                assertEquals(12, replacementName.selectionEnd)
                if (rotateToLandscape) assertMainHostedSyncDraftGeometry(controller, replacementDialog, 640, 360,
                    requireFooterVisible = !largeFont)

                if (largeFont) {
                    assertMainHostedSyncFooterReachable(controller, replacementDialog)
                    val body = ancestors(replacementName).filterIsInstance<ScrollView>().first()
                    assertTrue("Large-font Add body must overflow the short viewport",
                        body.getChildAt(0).height + body.paddingTop + body.paddingBottom > body.height)
                    assertTrue("The restored Name position must leave forward-scrolling content", body.canScrollVertically(1))
                    val beforeScroll = body.scrollY
                    assertTrue("The public body scroll action must be accepted", body.performAccessibilityAction(
                        android.view.accessibility.AccessibilityNodeInfo.ACTION_SCROLL_FORWARD, null))
                    settleMainHostedSyncScroll(controller, body)
                    assertTrue("Accepted accessibility scroll must advance the live body", body.scrollY > beforeScroll)
                    fun unchangedDraft() {
                        assertSame(replacementDialog, requireNotNull(draft()).first)
                        assertSame(replacementName, name())
                        assertEquals("Family notes", replacementName.text.toString())
                        assertEquals(12, replacementName.selectionStart)
                        assertEquals(12, replacementName.selectionEnd)
                        stableAccount()
                        assertNoChooser(replacementActivity)
                        assertMainHostedSyncLargeFont(replacementDialog)
                        assertMainHostedSyncDraftGeometry(controller, replacementDialog, 640, 360,
                            requireNameVisible = false, requireFooterVisible = false)
                        assertMainHostedSyncFooterReachable(controller, replacementDialog)
                    }
                    unchangedDraft()
                    // Add offers these two modes only. Restore Send only before Cancel so the
                    // existing reopen/default-mode assertion still proves that the choice was reset.
                    for (label in listOf("Send and receive", "Send only")) {
                        val target = requireNotNull(mode(label))
                        unchangedDraft()
                        revealMainHostedSyncControl(controller, replacementDialog, target)
                        click(target)
                        awaitFrame(controller, "large-font mode action selects $label") { mode(label)?.isChecked == true }
                        settleMainHostedSyncScroll(controller, body)
                        unchangedDraft()
                        assertTrue(requireNotNull(mode(label)).isChecked)
                        assertFalse(requireNotNull(mode(if (label == "Send only") "Send and receive" else "Send only")).isChecked)
                    }
                }

                click(requireNotNull(button(requireNotNull(draft()).second, "Cancel")))
                awaitFrame(controller, "Cancel closes the restored Sync draft") { !replacementDialog.isShowing }
                controller.windowFocusChanged(true)
                awaitFrame(controller, "Main Files returns to the empty workspace") {
                    filesRouteSelected() && button(activityNodes(controller), "Add folder")?.isEnabled == true
                }
                assertEmptyWorkspace()
                click(requireNotNull(button(activityNodes(controller), "Add folder")))
                val reopened = settledDraft()
                admitDraftWindow(reopened)
                if (largeFont) assertMainHostedSyncLargeFont(reopened)
                if (rotateToLandscape) assertMainHostedSyncDraftGeometry(controller, reopened, 640, 360,
                    requireFooterVisible = !largeFont)
                if (largeFont) assertMainHostedSyncFooterReachable(controller, reopened)
                assertNotSame(originalDialog, reopened)
                assertNotSame(replacementDialog, reopened)
                assertEquals(listOf(reopened), ShadowDialog.getShownDialogs().filter { it.isShowing })
                assertEquals("Cancel must reset the name before reopening", "", requireNotNull(name()).text.toString())
                assertTrue("Cancel must restore the default mode", requireNotNull(mode("Send and receive")).isChecked)
                assertFalse(requireNotNull(mode("Send only")).isChecked)
                stableAccount()
                assertNoChooser(replacementActivity)
                click(requireNotNull(button(requireNotNull(draft()).second, "Cancel")))
                awaitFrame(controller, "The fresh draft also closes without saving") { !reopened.isShowing }
                controller.windowFocusChanged(true)
                assertTrue(ShadowDialog.getShownDialogs().none { it.isShowing })
                assertEmptyWorkspace()
                assertNoChooser(replacementActivity)
            }
        } finally {
            if (grantNotificationForFixture) shadowOf(application).denyPermissions(notificationPermission)
            check(NoNativeLibrary.syncUiCatalogEnabled.compareAndSet(true, false))
            NoNativeLibrary.syncUiCatalogCalls.clear()
        }
    }

    /** Observe the measured windows and clipped control bounds; never scroll or refocus a target. */
    private fun assertMainHostedSyncDraftGeometry(
        controller: ActivityController<MainActivity>, dialog: Dialog, width: Int, height: Int,
        requireNameVisible: Boolean = true,
        requireFooterVisible: Boolean = true,
    ) {
        val activity = controller.get()
        val decor = requireNotNull(dialog.window).decorView
        val orientation = if (width > height) Configuration.ORIENTATION_LANDSCAPE else Configuration.ORIENTATION_PORTRAIT
        val display = requireNotNull(activity.getSystemService(android.hardware.display.DisplayManager::class.java)
            .getDisplay(android.view.Display.DEFAULT_DISPLAY))
        val displaySize = android.graphics.Point()
        @Suppress("DEPRECATION")
        display.getRealSize(displaySize)
        assertEquals("The actual display width must change with the resources", width, displaySize.x)
        assertEquals("The actual display height must change with the resources", height, displaySize.y)
        if (android.os.Build.VERSION.SDK_INT >= 30) {
            for ((label, manager) in listOf("Main" to activity.windowManager,
                "Sync dialog" to requireNotNull(dialog.window).windowManager)) {
                val bounds = manager.currentWindowMetrics.bounds
                assertEquals("$label WindowMetrics must match the display", android.graphics.Rect(0, 0, width, height), bounds)
            }
        }
        for ((label, root) in listOf("Main" to activity.window.decorView, "Sync dialog" to decor)) {
            val configuration = root.resources.configuration
            val metrics = root.resources.displayMetrics
            val actual = "$label config=${configuration.orientation}:${configuration.screenWidthDp}x${configuration.screenHeightDp}dp," +
                " metrics=${metrics.widthPixels}x${metrics.heightPixels}, decor=${root.width}x${root.height}"
            assertEquals(actual, orientation, configuration.orientation)
            assertEquals(actual, width, configuration.screenWidthDp)
            assertEquals(actual, height, configuration.screenHeightDp)
            assertEquals(actual, 1f, metrics.density, 0.001f)
            assertEquals(actual, width, metrics.widthPixels)
            assertEquals(actual, height, metrics.heightPixels)
            assertEquals(actual, width, root.width)
            // Floating dialogs wrap their content; require a naturally measured window within
            // the real viewport rather than forcing short portrait content to fill the screen.
            if (root === activity.window.decorView) assertEquals(actual, height, root.height)
            else assertTrue(actual, root.height in 1..height)
            val location = IntArray(2).also(root::getLocationOnScreen)
            assertTrue("$actual location=${location.contentToString()}",
                location[0] >= 0 && location[1] >= 0 &&
                    location[0] + root.width <= width && location[1] + root.height <= height)
        }
        val all = nodes(decor)
        val editor = all.filterIsInstance<EditText>().single()
        val field = ancestors(editor).filterIsInstance<NativeLabeledTextField>().first()
        val bodyViewport = ancestors(editor).filterIsInstance<ScrollView>().first()
        val cancel = requireNotNull(button(all, "Cancel"))
        val choose = requireNotNull(button(all, "Choose folder"))
        val footerViewport = ancestors(cancel).filterIsInstance<ScrollView>().first()
        assertSame("Both footer actions must share the measured footer", footerViewport,
            ancestors(choose).filterIsInstance<ScrollView>().first())
        assertNotSame("The body and footer retain separate viewports", bodyViewport, footerViewport)
        val geometry = "window=${decor.nativeLocalBounds()}, body=${bodyViewport.nativeLocalBounds()}, " +
            "footer=${footerViewport.nativeLocalBounds()}, name=${field.nativeLocalBounds()}, " +
            "editor=${editor.nativeLocalBounds()}, cancel=${cancel.nativeLocalBounds()}, choose=${choose.nativeLocalBounds()}"
        for ((label, control) in listOf("Cancel" to cancel, "Choose folder" to choose)) {
            assertTrue("$label must remain enabled: $geometry", control.isEnabled)
            if (requireFooterVisible) {
                assertTrue("$label must be fully visible: $geometry",
                    control.nativeLocalFullyVisibleIn(footerViewport) && control.nativeLocalFullyVisibleIn(decor))
            }
        }
        if (requireNameVisible) {
            assertTrue("The complete Name field and editor must be visible without a reveal: $geometry",
                field.nativeLocalFullyVisibleIn(bodyViewport) && field.nativeLocalFullyVisibleIn(decor) &&
                    editor.nativeLocalFullyVisibleIn(bodyViewport) && editor.nativeLocalFullyVisibleIn(decor))
        }
        assertTrue("The footer must not overlap the body: $geometry",
            bodyViewport.nativeLocalBounds().bottom <= footerViewport.nativeLocalBounds().top)
        assertFalse("Cancel and Choose folder must not overlap: $geometry",
            android.graphics.Rect.intersects(cancel.nativeLocalBounds(), choose.nativeLocalBounds()))
    }

    private fun assertMainHostedSyncLargeFont(dialog: Dialog) {
        val decor = requireNotNull(dialog.window).decorView
        assertEquals("The dialog must retain font scale 2", 2f, decor.resources.configuration.fontScale, 0f)
        val editor = nodes(decor).filterIsInstance<EditText>().single()
        // SyncTheme uses this public joined-field recipe; it uses nonlinear Density conversion
        // on both APIs, so the current 16sp editor is 28px here rather than a hardcoded 2x size.
        val editorSp = smallthingz.ui.components.NativeUiAppearance.Default.joinedFields.fieldStyle.editorStyle.textStyle.sizeSp
        val editorPx = with(smallthingz.ui.unit.Density(editor.context)) { editorSp.sp.toPx() }
        assertEquals("Name must actually render its scaled recipe font", editorPx, editor.textSize, 0.5f)
        assertTrue("Name must be larger than its scale-1 font", editor.textSize > editorSp * editor.resources.displayMetrics.density)
        val field = ancestors(editor).filterIsInstance<NativeLabeledTextField>().first()
        val body = ancestors(editor).filterIsInstance<ScrollView>().first()
        val availableWidth = body.width - body.paddingLeft - body.paddingRight
        val availableHeight = body.height - body.paddingTop - body.paddingBottom
        assertTrue("Name cannot fit its allocated viewport; this is a sizing failure, not a missed focus reveal: " +
            "field=${field.nativeLocalBounds()}, editor=${editor.nativeLocalBounds()}, " +
            "body=${body.nativeLocalBounds()}, content=${availableWidth}x$availableHeight, scroll=${body.scrollY}",
            field.width in 1..availableWidth && field.height in 1..availableHeight &&
                editor.width in 1..availableWidth && editor.height in 1..availableHeight)
        for (label in listOf("Send and receive", "Send only")) {
            val chip = nodes(decor).filterIsInstance<NativeChip>().single { it.text.toString() == label }
            val style = chip.choiceStyle
            val typography = if (chip.isChecked) style.selectedTextStyle ?: style.textStyle else style.textStyle
            val sizeSp = typography?.sizeSp ?: style.textSizeSp
            val expected = with(smallthingz.ui.unit.Density(chip.context)) { sizeSp.sp.toPx() }
            assertEquals("$label must actually render the scaled choice font", expected, chip.textSize, 0.5f)
            assertTrue("$label must be larger than its scale-1 font", chip.textSize > sizeSp * chip.resources.displayMetrics.density)
            val layout = requireNotNull(chip.layout) { "$label must have a measured text layout" }
            assertTrue(layout.lineCount > 0)
            assertEquals(label, layout.text.toString())
        }
    }

    private fun revealMainHostedSyncControl(controller: ActivityController<MainActivity>, dialog: Dialog, target: View) {
        val decor = requireNotNull(dialog.window).decorView
        val body = ancestors(target).filterIsInstance<ScrollView>().first()
        fun visible() = target.nativeLocalFullyVisibleIn(body) && target.nativeLocalFullyVisibleIn(decor)
        assertTrue(target.isEnabled && target.isAttachedToWindow && target.hasWindowFocus())
        assertTrue("The complete control cannot fit its allocated viewport: " +
            "target=${target.nativeLocalBounds()}, body=${body.nativeLocalBounds()}, scroll=${body.scrollY}",
            target.width in 1..(body.width - body.paddingLeft - body.paddingRight) &&
                target.height in 1..(body.height - body.paddingTop - body.paddingBottom))
        if (!visible()) {
            assertTrue("The target must accept its public accessibility reveal", target.performAccessibilityAction(
                android.R.id.accessibilityActionShowOnScreen, null))
            settleMainHostedSyncScroll(controller, body)
        }
        assertTrue("The complete target must be visible before activation: " +
            "target=${target.nativeLocalBounds()}, body=${body.nativeLocalBounds()}, window=${decor.nativeLocalBounds()}", visible())
    }

    private fun assertMainHostedSyncFooterReachable(controller: ActivityController<MainActivity>, dialog: Dialog) {
        // The footer scrolls independently. Reveal without activating Choose, and leave Cancel usable.
        for (label in listOf("Choose folder", "Cancel")) {
            val control = requireNotNull(button(nodes(requireNotNull(dialog.window).decorView), label))
            revealMainHostedSyncControl(controller, dialog, control)
        }
    }

    /** Drive pending public ScrollView animation after accessibility or original focus, with a fixed frame budget. */
    private fun settleMainHostedSyncScroll(controller: ActivityController<MainActivity>, body: ScrollView) {
        var previous = body.scrollY
        var stableFrames = 0
        repeat(48) { frame ->
            awaitFrame(controller, "large-font accessibility scroll frame") {
                // Match the existing standalone fixture: Robolectric does not drive draw-time computeScroll.
                body.computeScroll()
                stableFrames = if (body.scrollY == previous && !body.isLayoutRequested) stableFrames + 1 else 0
                previous = body.scrollY
                true
            }
            if (frame >= 20 && stableFrames >= 4) return
        }
        fail("Accessibility scroll did not settle in 48 frames: offset=${body.scrollY}, stable=$stableFrames")
    }

    @Test
    @Config(qualifiers = "w960dp-h480dp-land-mdpi")
    fun filesToolbarKeepsActualTabsAndFocusAcrossEmbeddedModeChanges() {
        withDashboard(snapshot(), initializeSyncScheduler = true) { controller, owner ->
            val initialIntent = shadowOf(controller.get()).peekNextStartedActivity()
            val initialPermission = shadowOf(controller.get()).lastRequestedPermission
            val initialBootstrap = NoNativeLibrary.bootstrapCalls.get()
            val labels = listOf("Folder sync", "Send files", "App folders")
            fun tabs() = labels.associateWith { label -> activityNodes(controller).single {
                hasText(it, label) && it.actionable &&
                    it.isTab
            } }
            fun focused(node: View) = node.isFocused
            // The expanded rail labels its selectable item with Text, unlike the compact bar's description.
            fun filesNavigation() = activityNodes(controller).singleOrNull {
                hasText(it, "Files") && it.actionable &&
                    it.isTab
            }
            awaitFrame(controller, "actual landscape Files navigation") { filesNavigation() != null }
            click(requireNotNull(filesNavigation()))
            awaitFrame(controller, "actual Files toolbar contributes all tabs and Sync actions") {
                button(activityNodes(controller), "Refresh and sync") != null && button(activityNodes(controller), "Add folder") != null
            }
            val originalTabs = tabs()
            val refresh = requireNotNull(button(activityNodes(controller), "Refresh and sync"))
            val controls = tabs().values.toList() + refresh + requireNotNull(button(activityNodes(controller), "Add folder"))
            val viewport = controller.get().window.decorView.boundsInRoot
            controls.forEach { control ->
                assertTrue("Measured complete landscape controls share a row", kotlin.math.abs(control.boundsInRoot.center.y - refresh.boundsInRoot.center.y) < 1f)
                val target = control.touchBoundsInRoot
                assertTrue(target.width >= 48f && target.height >= 48f && target.left >= viewport.left &&
                    target.top >= viewport.top && target.right <= viewport.right && target.bottom <= viewport.bottom)
                val text = textGeometry(control)
                assertEquals(text.source.length, text.getLineEnd(text.lineCount - 1))
                repeat(text.lineCount) { assertFalse(text.isLineEllipsized(it)) }
            }
            val toolbarDecor = controller.get().window.decorView

            // Admit this actual Activity window once, as in the shared toolbar fixture.
            // This never selects a semantic target or restores focus after a route change.
            controller.windowFocusChanged(true)
            awaitFrame(controller, "actual Files toolbar window has focus") {
                toolbarDecor.hasWindowFocus()
            }
            fun tabObservation(stage: String, expected: String) {
                val all = activityNodes(controller)
                val observed = labels.joinToString { label ->
                    val matches = all.filter { hasText(it, label) && it.actionable &&
                        it.isTab }
                    "$label=" + matches.joinToString { "id=${it},selected=${it.isSelected},focused=${focused(it)}" }
                }
                val target = all.singleOrNull { hasText(it, expected) && it.actionable &&
                    it.isTab }
                println("toolbar[$stage;expected=$expected;$observed;" +
                    "selected=${target?.isSelected},focused=${target?.let(::focused)}," +
                    "syncActions=${button(all, "Refresh and sync") != null}," +
                    "peopleActions=${all.count { hasText(it, "People") && it.actionable }}," +
                    "windowFocus=${toolbarDecor.hasWindowFocus()}]")
            }
            for (selected in listOf("Send files", "Folder sync", "App folders", "Folder sync")) {
                val tab = tabs().getValue(selected)
                focus(controller, tab)
                awaitFrame(controller, "explicit $selected keyboard focus") { focused(tabs().getValue(selected)) }
                tabObservation("before-enter", selected)
                var keyFailure: Throwable? = null
                try {
                    assertTrue(controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER)))
                } catch (failure: Throwable) { keyFailure = failure; throw failure }
                finally {
                    try { assertTrue(controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                    catch (failure: Throwable) { keyFailure?.addSuppressed(failure) ?: throw failure }
                }
                try {
                    // Preserve the original one-deadline compound acceptance condition.
                    awaitFrame(controller, "actual $selected route keeps its selected focused tab") {
                        val current = tabs()
                        current.getValue(selected).isSelected && focused(current.getValue(selected)) &&
                            (selected != "Folder sync" || button(activityNodes(controller), "Refresh and sync") != null)
                    }
                } catch (failure: Throwable) {
                    try {
                        tabObservation("failed-after-enter", selected)
                        System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                            val image = android.graphics.Bitmap.createBitmap(toolbarDecor.width, toolbarDecor.height,
                                android.graphics.Bitmap.Config.ARGB_8888)
                            try {
                                toolbarDecor.draw(android.graphics.Canvas(image))
                                java.nio.file.Files.newOutputStream(java.io.File(directory).toPath().resolve(
                                    "files-toolbar-composed-landscape-failure.png"), java.nio.file.StandardOpenOption.CREATE_NEW,
                                    java.nio.file.StandardOpenOption.WRITE).use { check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                            } finally { image.recycle() }
                        }
                    } catch (diagnosticFailure: Throwable) { failure.addSuppressed(diagnosticFailure) }
                    throw failure
                }
                tabObservation("after-enter", selected)
                val current = tabs()
                assertEquals("The same three tabs move without duplicate composition", originalTabs, current)
                labels.forEach { assertEquals(it == selected, current.getValue(it).isSelected) }
                assertTrue(NoNativeLibrary.requests.isEmpty())
                assertNull(owner.snapshot().dashboard.operation)
                assertEquals(initialBootstrap, NoNativeLibrary.bootstrapCalls.get())
                assertSame(initialIntent, shadowOf(controller.get()).peekNextStartedActivity())
                assertSame(initialPermission, shadowOf(controller.get()).lastRequestedPermission)
            }
            val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }
            if (captureDirectory != null) {
                val decor = controller.get().window.decorView
                val image = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                try {
                    decor.draw(android.graphics.Canvas(image))
                    java.nio.file.Files.newOutputStream(java.io.File(captureDirectory).toPath().resolve("files-toolbar-composed-landscape.png"),
                        java.nio.file.StandardOpenOption.CREATE_NEW, java.nio.file.StandardOpenOption.WRITE).use {
                        check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                    }
                } finally { image.recycle() }
            }
            fun activateSendBeforePlacement() {
                val tab = tabs().getValue("Send files")
                focus(controller, tab)
                awaitFrame(controller, "Send tab focused before cancellation scenario") { focused(tabs().getValue("Send files")) }
                var primary: Throwable? = null
                try { assertTrue(controller.get().dispatchKeyEvent(android.view.KeyEvent(
                    android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))) }
                catch (failure: Throwable) { primary = failure; throw failure }
                finally {
                    try { assertTrue(controller.get().dispatchKeyEvent(android.view.KeyEvent(
                        android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                    catch (failure: Throwable) { primary?.addSuppressed(failure) ?: throw failure }
                }
            }
            fun restoreSyncWithoutFocusRepair() {
                click(tabs().getValue("Folder sync"))
                awaitFrame(controller, "Sync restored after cancellation scenario") {
                    tabs().getValue("Folder sync").isSelected &&
                        button(activityNodes(controller), "Refresh and sync") != null
                }
                assertEquals(originalTabs, tabs())
            }
            // Input delivered after activation but before layout owns the next choice.
            // Do not request the expected tab's focus after either route change.
            activateSendBeforePlacement()
            dispatchWindowTab(toolbarDecor)
            // Deliver queued window input without advancing to the next layout frame.
            shadowOf(Looper.getMainLooper()).idle()
            val newerFocusedTab = tabs().values.single(::focused)
            assertTrue("Tab must choose a newer control before the pending move",
                newerFocusedTab != tabs().getValue("Send files"))
            println("toolbar[newer-key-choice;id=${newerFocusedTab};selectedSend=${tabs().getValue("Send files").isSelected}]")
            awaitFrame(controller, "Send route preserves the actual newer Tab focus choice") {
                val current = tabs()
                current.getValue("Send files").isSelected &&
                    current.values.singleOrNull { it == newerFocusedTab }?.let(::focused) == true
            }
            assertEquals("A newer keyboard choice must survive the same tab movement", originalTabs, tabs())
            assertFalse("An older tab move must not override later keyboard input", focused(tabs().getValue("Send files")))
            restoreSyncWithoutFocusRepair()
            activateSendBeforePlacement()
            val send = originalTabs.getValue("Send files")
            val focusObserver = toolbarDecor.viewTreeObserver
            var sendRegainedFocus = false
            val recordFocus = android.view.ViewTreeObserver.OnGlobalFocusChangeListener { old, new ->
                if (old !== send && new === send) sendRegainedFocus = true
            }
            focusObserver.addOnGlobalFocusChangeListener(recordFocus)
            try {
                controller.windowFocusChanged(false)
                awaitFrame(controller, "Send route while original window loses focus") {
                    !toolbarDecor.hasWindowFocus() && send.isSelected
                }
                // Android can retain the focused child of an inactive window. Give a stale
                // focus request an observable destination change without sending another input
                // event, activating a route, or advancing the activity's input epoch.
                if (send.isFocused) {
                    val filesRailItem = requireNotNull(filesNavigation())
                    assertTrue("Files rail item can hold local focus", filesRailItem.requestFocus())
                    assertSame(filesRailItem, toolbarDecor.findFocus())
                }
                assertFalse("Send has relinquished local focus before window return", send.isFocused)
                controller.windowFocusChanged(true)
                awaitFrame(controller, "Owned window returns without replaying old tab focus") {
                    toolbarDecor.hasWindowFocus()
                }
                assertEquals(originalTabs, tabs())
                assertTrue("Send remains selected across window return", send.isSelected)
                assertFalse("Window return must not replay an expired tab move", sendRegainedFocus || send.isFocused)
            } finally {
                focusObserver.removeOnGlobalFocusChangeListener(recordFocus)
            }
            restoreSyncWithoutFocusRepair()
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
            assertEquals(initialBootstrap, NoNativeLibrary.bootstrapCalls.get())
            assertSame(initialIntent, shadowOf(controller.get()).peekNextStartedActivity())
            assertSame(initialPermission, shadowOf(controller.get()).lastRequestedPermission)
        }
    }

    @Test
    @Config(qualifiers = "w360dp-h480dp-mdpi")
    fun deviceSearchKeepsInventorySelectionAndRecoveryAtCompactSize() = inspectDeviceSearch(1f, "font-1")

    @Test
    @Config(qualifiers = "w360dp-h480dp-mdpi")
    fun deviceSearchKeepsInventorySelectionAndRecoveryAtLargeText() = inspectDeviceSearch(2f, "font-2")

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-notnight-mdpi")
    fun acceptedRenameCancelDoesNotRestoreDraftDuringActivityRecreation() {
        check(!mainSyncNaturalFrames)
        mainSyncNaturalFrames = true
        val id = publicId("a")
        val initial = JSONObject(snapshot()).put("devices", JSONArray().put(JSONObject()
            .put("id", id).put("name", "This phone").put("platform", "android")
            .put("current", true).put("revoked", false))).toString()
        try {
            withDashboard(initial) { controller, _ ->
                fun details() = activityNodes(controller).singleOrNull { it.contentDescription == "Details for This phone" }
                fun rename() = button(activityNodes(controller), "Rename device")?.takeIf { it.isShown }
                fun panel() = removeDialog("Rename device")
                fun editor() = panel()?.second?.filterIsInstance<EditText>()?.singleOrNull()
                fun admitted(target: View?, root: View): Boolean {
                    target ?: return false
                    val visible = android.graphics.Rect()
                    return target.rootView === root && root.isAttachedToWindow && root.hasWindowFocus() &&
                        root.isLaidOut && !root.isLayoutRequested && ancestors(target).none { it.isLayoutRequested } &&
                        target.isShown && target.isEnabled && target.isClickable && target.isLaidOut &&
                        !target.isLayoutRequested && target.width > 0 && target.height > 0 &&
                        target.getGlobalVisibleRect(visible) && visible.width() == target.width &&
                        visible.height() == target.height &&
                        ancestors(target).filterIsInstance<NativeSurfaceInputAdmission>().all { it.admitsSurfaceInput(target) }
                }
                val oldActivity = controller.get()
                val oldDecor = oldActivity.window.decorView
                awaitFrame(controller, "visible device Details action") { admitted(details(), oldDecor) }
                click(requireNotNull(details()))
                awaitFrame(controller, "visible Rename device action") { admitted(rename(), oldDecor) }
                val trigger = requireNotNull(rename())
                focus(controller, trigger)
                awaitFrame(controller, "focused original Rename device action") {
                    rename() === trigger && oldDecor.findFocus() === trigger && admitted(trigger, oldDecor)
                }
                click(trigger)
                awaitFrame(controller, "original Rename dialog and current name") {
                    panel()?.first?.window?.decorView?.isAttachedToWindow == true &&
                        editor()?.text?.toString() == "This phone"
                }
                val originalDialog = requireNotNull(panel()).first
                val originalSheet = originalDialog as smallthingz.ui.components.NativeActionSheet
                val originalDialogDecor = requireNotNull(originalDialog.window).decorView
                val originalEditor = requireNotNull(editor())
                controller.windowFocusChanged(false)
                val root = requireNotNull(originalDialogDecor.parent)
                check(root.javaClass.name == "android.view.ViewRootImpl")
                Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(root).callWindowFocusChanged(true)
                focus(controller, originalEditor)
                originalEditor.selectAll()
                val input = requireNotNull(originalEditor.onCreateInputConnection(EditorInfo()))
                val discardedDraft = "Canceled local draft"
                assertTrue(input.commitText(discardedDraft, 1))
                awaitFrame(controller, "edited local draft with admitted Cancel") {
                    originalEditor.text.toString() == discardedDraft &&
                        button(requireNotNull(panel()).second, "Save")?.isEnabled == true &&
                        admitted(button(requireNotNull(panel()).second, "Cancel"), originalDialogDecor)
                }
                repeat(16) { awaitFrame(controller, "original Rename animation frames") { true } }
                awaitFrame(controller, "original Rename Cancel is ready after animation and reflow") {
                    panel()?.first === originalDialog && originalEditor.text.toString() == discardedDraft &&
                        originalSheet.acceptsContentActions &&
                        admitted(button(requireNotNull(panel()).second, "Cancel"), originalDialogDecor)
                }
                val cancel = requireNotNull(button(requireNotNull(panel()).second, "Cancel"))
                assertTrue(admitted(cancel, originalDialogDecor))
                assertTrue(originalSheet.acceptsContentActions)
                assertTrue(NoNativeLibrary.requests.isEmpty())
                val originalWidth = oldDecor.width
                val originalHeight = oldDecor.height
                assertEquals(360, originalWidth)
                assertEquals(640, originalHeight)

                click(cancel)
                // No frame/looper advance between accepted Cancel and real save/destroy/create.
                assertTrue("Fixture: the accepted Cancel exit must still have its original window", originalDialog.isShowing)
                assertTrue(originalDialogDecor.isAttachedToWindow)
                assertFalse("Fixture: Cancel must have entered the sheet's public input-blocked exit",
                    originalSheet.acceptsContentActions)
                recreateDashboard(controller)
                awaitFrame(controller, "replacement dashboard has rebound the original device") {
                    controller.get().lifecycle.currentState == androidx.lifecycle.Lifecycle.State.RESUMED &&
                        details()?.isAttachedToWindow == true && controller.get().window.decorView.isLaidOut
                }
                repeat(16) { awaitFrame(controller, "settled replacement local dialog routes") { true } }
                assertNotSame(oldActivity, controller.get())
                assertEquals(androidx.lifecycle.Lifecycle.State.DESTROYED, oldActivity.lifecycle.currentState)
                assertFalse(oldDecor.isAttachedToWindow)
                assertFalse(originalDialog.isShowing)
                assertFalse(originalDialogDecor.isAttachedToWindow)
                assertEquals(originalWidth, controller.get().window.decorView.width)
                assertEquals(originalHeight, controller.get().window.decorView.height)
                assertTrue(NoNativeLibrary.requests.isEmpty())
                assertFalse("Accepted Cancel must not restore the discarded Rename draft in a replacement Activity",
                    ShadowDialog.getShownDialogs().any { dialog ->
                        dialog.isShowing && dialog.window?.decorView?.let { decor ->
                            nodes(decor).any { hasText(it, "Rename device") }
                        } == true
                    })

                // A fresh public opening must take its name from the unchanged device row.
                val replacementDecor = controller.get().window.decorView
                assertTrue(replacementDecor.hasWindowFocus())
                if (rename() == null) {
                    awaitFrame(controller, "replacement device Details action") { admitted(details(), replacementDecor) }
                    click(requireNotNull(details()))
                }
                awaitFrame(controller, "fresh Rename device action") { admitted(rename(), replacementDecor) }
                click(requireNotNull(rename()))
                awaitFrame(controller, "fresh Rename draft uses the original name") {
                    editor()?.text?.toString() == "This phone"
                }
                assertNotSame(originalDialog, requireNotNull(panel()).first)
                assertNotSame(originalEditor, requireNotNull(editor()))
                assertFalse(requireNotNull(button(requireNotNull(panel()).second, "Save")).isEnabled)
                assertTrue(NoNativeLibrary.requests.isEmpty())
            }
        } finally {
            mainSyncNaturalFrames = false
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-notnight-mdpi")
    fun openConnectDraftSurvivesActivityRecreation() = inspectConnectDraftRecreation(cancelBeforeRecreation = false)

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-notnight-mdpi")
    fun connectDraftRestorationRespectsAcceptedCancelBeforeRecreation() =
        inspectConnectDraftRecreation(cancelBeforeRecreation = true)

    private fun inspectConnectDraftRecreation(cancelBeforeRecreation: Boolean) {
        check(!mainSyncNaturalFrames)
        mainSyncNaturalFrames = true
        try {
            withDashboard(snapshot()) { controller, _ ->
                val title = "Connect to an account"
                fun opener() = button(activityNodes(controller), "Connect another account")
                fun panel() = removeDialog(title)
                fun editor() = panel()?.second?.filterIsInstance<EditText>()?.singleOrNull()
                fun admitted(target: View?, root: View): Boolean {
                    target ?: return false
                    val visible = android.graphics.Rect()
                    return target.rootView === root && root.isAttachedToWindow && root.hasWindowFocus() &&
                        root.isLaidOut && !root.isLayoutRequested && ancestors(target).none { it.isLayoutRequested } &&
                        target.isShown && target.isEnabled && target.isClickable && target.isLaidOut &&
                        !target.isLayoutRequested && target.width > 0 && target.height > 0 &&
                        target.getGlobalVisibleRect(visible) && visible.width() == target.width &&
                        visible.height() == target.height &&
                        ancestors(target).filterIsInstance<NativeSurfaceInputAdmission>().all { it.admitsSurfaceInput(target) }
                }
                openMeasuredPrimary(controller, "People")
                awaitFrame(controller, "People destination from measured primary navigation") {
                    ShadowDialog.getShownDialogs().none { it.isShowing } && opener() != null
                }
                val oldActivity = controller.get()
                val oldDecor = oldActivity.window.decorView
                awaitFrame(controller, "visible Connect another account action") { admitted(opener(), oldDecor) }
                click(requireNotNull(opener()))
                awaitFrame(controller, "original local Connect form") {
                    panel()?.first?.window?.decorView?.isAttachedToWindow == true && editor() != null
                }
                val originalDialog = requireNotNull(panel()).first
                val originalSheet = originalDialog as smallthingz.ui.components.NativeActionSheet
                val originalDialogDecor = requireNotNull(originalDialog.window).decorView
                val originalEditor = requireNotNull(editor())
                controller.windowFocusChanged(false)
                val root = requireNotNull(originalDialogDecor.parent)
                check(root.javaClass.name == "android.view.ViewRootImpl")
                Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(root).callWindowFocusChanged(true)
                focus(controller, originalEditor)
                val localDraft = "Local draft before recreation"
                val input = requireNotNull(originalEditor.onCreateInputConnection(EditorInfo()))
                assertTrue(input.commitText(localDraft, 1))
                awaitFrame(controller, "local Connect draft is retained") {
                    editor() === originalEditor && originalEditor.text.toString() == localDraft
                }
                repeat(16) { awaitFrame(controller, "original Connect animation frames") { true } }
                awaitFrame(controller, "Connect Cancel is admitted after animation and reflow") {
                    panel()?.first === originalDialog && originalEditor.text.toString() == localDraft &&
                        originalSheet.acceptsContentActions &&
                        admitted(button(requireNotNull(panel()).second, "Cancel"), originalDialogDecor)
                }
                assertTrue(NoNativeLibrary.requests.isEmpty())
                if (cancelBeforeRecreation) {
                    click(requireNotNull(button(requireNotNull(panel()).second, "Cancel")))
                    // No frame/looper advance before real save/destroy/create below.
                    assertTrue(originalDialog.isShowing && originalDialogDecor.isAttachedToWindow)
                    assertFalse("Accepted Cancel enters the sheet's public input-blocked exit",
                        originalSheet.acceptsContentActions)
                } else {
                    assertTrue(originalSheet.acceptsContentActions)
                }
                recreateDashboard(controller, expectedSheet = if (cancelBeforeRecreation) null else title)
                awaitFrame(controller, "replacement Main has rebound the People page") {
                    controller.get().lifecycle.currentState == androidx.lifecycle.Lifecycle.State.RESUMED &&
                        opener()?.isAttachedToWindow == true && controller.get().window.decorView.isLaidOut
                }
                repeat(16) { awaitFrame(controller, "settled replacement local Connect route") { true } }
                assertNotSame(oldActivity, controller.get())
                assertEquals(androidx.lifecycle.Lifecycle.State.DESTROYED, oldActivity.lifecycle.currentState)
                assertFalse(oldDecor.isAttachedToWindow)
                assertFalse(originalDialog.isShowing)
                assertFalse(originalDialogDecor.isAttachedToWindow)
                assertTrue(NoNativeLibrary.requests.isEmpty())
                if (cancelBeforeRecreation) {
                    // Observe absence directly; never wait for or dismiss an incorrectly restored form.
                    assertNull("Accepted Cancel must not restore the discarded Connect draft", panel())
                    val replacementDecor = controller.get().window.decorView
                    awaitFrame(controller, "fresh Connect another account action") {
                        admitted(opener(), replacementDecor)
                    }
                    click(requireNotNull(opener()))
                    awaitFrame(controller, "fresh Connect form attaches") {
                        panel()?.first?.window?.decorView?.isAttachedToWindow == true && editor() != null
                    }
                    assertEquals("A fresh Connect form starts empty", "", requireNotNull(editor()).text.toString())
                } else {
                    val restored = requireNotNull(panel())
                    assertNotSame(originalDialog, restored.first)
                    assertNotSame(originalEditor, requireNotNull(editor()))
                    assertEquals("An open Connect draft must survive recreation", localDraft,
                        requireNotNull(editor()).text.toString())
                }
                // No Send request activation: this fixture observes only local form lifetime.
                assertTrue(NoNativeLibrary.requests.isEmpty())
            }
        } finally {
            mainSyncNaturalFrames = false
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h480dp-mdpi")
    fun renameEditorRestoresSelectionFocusAndBodyScrollInReplacementActivity() =
        verifyRenameWindowRecreation()

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h480dp-mdpi")
    fun acceptedAccessibilityPagePreemptsRestoredRenamePlacement() =
        verifyRenameWindowRecreation(pageForward = true)

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h480dp-mdpi")
    fun immediateSaveAfterAcceptedRenamePagePreservesNewPosition() =
        verifyRenameWindowRecreation(pageForward = true, saveBeforeFocus = true)

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h480dp-mdpi")
    fun rejectedAccessibilityPageKeepsRestoredRenamePlacement() =
        verifyRenameWindowRecreation(pageForward = false)

    private fun verifyRenameWindowRecreation(pageForward: Boolean? = null, saveBeforeFocus: Boolean = false) {
        val id = publicId("a")
        val initial = JSONObject(snapshot()).put("devices", JSONArray().put(JSONObject()
            .put("id", id).put("name", "This phone").put("platform", "android")
            .put("current", true).put("revoked", false))).toString()
        // Keep the actual body scrollable without changing the window or inserting fixture views.
        val rejection = (1..24).joinToString("\n") { "Name review detail $it." }
        NoNativeLibrary.renameRejection.set(rejection)
        try {
            withDashboard(initial) { controller, owner ->
                fun editor() = removeDialog("Rename device")?.second?.filterIsInstance<EditText>()?.singleOrNull()
                fun bodyViewport(field: EditText) = ancestors(field).filterIsInstance<NativeVerticalViewport>().first()
                fun details() = activityNodes(controller).singleOrNull { it.contentDescription == "Details for This phone" }
                fun rename() = button(activityNodes(controller), "Rename device")
                awaitFrame(controller, "linked device details") { details() != null }
                click(requireNotNull(details()))
                awaitFrame(controller, "rename action available") { rename()?.isEnabled == true }
                click(requireNotNull(rename()))
                awaitFrame(controller, "original rename sheet") { editor()?.text?.toString() == "This phone" }
                val originalActivity = controller.get()
                val originalDialog = requireNotNull(removeDialog("Rename device")).first
                val original = requireNotNull(editor())
                val draft = "  Conference phone  "
                val originalDecor = requireNotNull(originalDialog.window).decorView
                controller.windowFocusChanged(false)
                val originalRoot = requireNotNull(originalDecor.parent)
                check(originalRoot.javaClass.name == "android.view.ViewRootImpl")
                Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(originalRoot).callWindowFocusChanged(true)
                focus(controller, original)
                original.setText(draft)
                val save = requireNotNull(button(requireNotNull(removeDialog("Rename device")).second, "Save"))
                awaitFrame(controller, "focused rename sheet exposes enabled Save") {
                    val node = save.createAccessibilityNodeInfo()
                    save.hasWindowFocus() && save.isEnabled && node?.isVisibleToUser == true &&
                        node.actionList.any { it.id == android.view.accessibility.AccessibilityNodeInfo.ACTION_CLICK }
                }
                click(save)
                awaitFrame(controller, "scrollable rename rejection") {
                    val nodes = removeDialog("Rename device")?.second.orEmpty()
                    owner.snapshot().dashboard.operation == null && nodes.any { hasText(it, rejection) } &&
                        bodyViewport(original).state.let { it.viewportSize > 0 && it.maxValue > 24 }
                }
                val generation = owner.snapshot().accountGeneration
                val session = owner.snapshot().sessionGeneration
                focus(controller, original)
                original.setSelection(12, 3)
                val viewport = bodyViewport(original)
                val offset = 24
                viewport.state.scrollBy((offset - viewport.state.value).toFloat())
                awaitFrame(controller, "active editor with reversed selection and scrolled body") {
                    original.isFocused && original.selectionStart == 12 && original.selectionEnd == 3 &&
                        viewport.saveScrollPosition() == offset
                }
                val submitted = NoNativeLibrary.requests.toList()
                assertEquals("rename_device", JSONObject(submitted.single()).getString("operation"))

                var newerScroll: Int? = null
                var immediateState: Bundle? = null
                var drewWithFocus = false
                fun captureLiveRename(): Bundle = Bundle().also { saved ->
                    InstrumentationRegistry.getInstrumentation().callActivityOnSaveInstanceState(controller.get(), saved)
                    val route = requireNotNull(saved.getBundle("main.dashboard")
                        ?.getBundle("main.root.dashboard.dialogs"))
                    assertEquals(id, route.getString("renameId"))
                    assertEquals(draft, route.getString("draft"))
                    assertEquals(rejection, route.getString("error"))
                    assertEquals(generation, route.getLong("generation", -1L))
                    assertEquals(session, route.getLong("session", -1L))
                    assertEquals("Saving must retain the newer accepted page", checkNotNull(newerScroll).toInt(),
                        requireNotNull(route.getBundle("renameWindow")).getInt("scroll", -1))
                    assertEquals(submitted, NoNativeLibrary.requests.toList())
                }

                fun recreateRename(retired: EditText, start: Int, end: Int, scroll: Int): EditText {
                    val previous = controller.get()
                    var saved: Bundle? = null
                    val recorder = object : Application.ActivityLifecycleCallbacks {
                        override fun onActivitySaveInstanceState(activity: Activity, state: Bundle) {
                            if (activity === previous) saved = state.getBundle("main.dashboard")
                                ?.getBundle("main.root.dashboard.dialogs")?.deepCopy()
                        }
                        override fun onActivityCreated(a: Activity, state: Bundle?) = Unit
                        override fun onActivityStarted(a: Activity) = Unit
                        override fun onActivityResumed(a: Activity) = Unit
                        override fun onActivityPaused(a: Activity) = Unit
                        override fun onActivityStopped(a: Activity) = Unit
                        override fun onActivityDestroyed(a: Activity) = Unit
                    }
                    previous.application.registerActivityLifecycleCallbacks(recorder)
                    try {
                        val beforePlacement: ((Dialog, () -> Unit) -> Unit)? =
                            if (retired !== original || pageForward == null) null else { restored, focusSheetWindow ->
                                val decor = requireNotNull(restored.window).decorView
                                val field = requireNotNull(editor())
                                val replacementViewport = bodyViewport(field)
                                assertFalse(decor.hasWindowFocus())
                                fun witnessFocusedDraw() {
                                    decor.doOnPreDraw {
                                        if (decor.hasWindowFocus()) drewWithFocus = true else witnessFocusedDraw()
                                    }
                                }
                                witnessFocusedDraw()
                                awaitFrame(controller, "visible overflowing Rename before pending focused placement") {
                                    val node = replacementViewport.createAccessibilityNodeInfo()
                                    (restored as smallthingz.ui.components.NativeActionSheet).acceptsContentActions &&
                                        replacementViewport.isAttachedToWindow && replacementViewport.isShown &&
                                        replacementViewport.isLaidOut && !replacementViewport.isLayoutRequested &&
                                        replacementViewport.height > offset && replacementViewport.state.maxValue > offset &&
                                        node?.isVisibleToUser == true && node.actionList.any {
                                            it.id == AccessibilityNodeInfo.ACTION_SCROLL_FORWARD
                                        }
                                }
                                assertFalse(decor.hasWindowFocus())
                                assertFalse(drewWithFocus)
                                assertEquals(0, replacementViewport.saveScrollPosition())
                                val initialGeneration = replacementViewport.accessibilityScrollGeneration
                                val action = if (pageForward) AccessibilityNodeInfo.ACTION_SCROLL_FORWARD
                                    else AccessibilityNodeInfo.ACTION_SCROLL_BACKWARD
                                assertEquals("Only forward paging is accepted at the top", pageForward,
                                    replacementViewport.performAccessibilityAction(action, null))
                                assertEquals(initialGeneration + if (pageForward) 1L else 0L,
                                    replacementViewport.accessibilityScrollGeneration)
                                if (pageForward) {
                                    awaitFrame(controller, "accepted Rename page actually moves before focused placement") {
                                        replacementViewport.state.value > offset &&
                                            !replacementViewport.state.isScrollInProgress
                                    }
                                    newerScroll = replacementViewport.saveScrollPosition()
                                    assertFalse(decor.hasWindowFocus())
                                    assertFalse(drewWithFocus)
                                    assertEquals(draft, field.text.toString())
                                    assertEquals(submitted, NoNativeLibrary.requests.toList())
                                    if (saveBeforeFocus) {
                                        immediateState = captureLiveRename()
                                        captureLiveRename() // A second save must not resurrect the old placement.
                                        assertFalse(drewWithFocus)
                                        assertEquals(checkNotNull(newerScroll).toInt(), replacementViewport.saveScrollPosition())
                                    }
                                }
                                focusSheetWindow()
                            }
                        recreateDashboard(controller, expectedSheet = "Rename device",
                            beforeFirstFocusedSheetFrame = beforePlacement)
                        val route = requireNotNull(saved) { "Rename route was absent from onSaveInstanceState" }
                        assertEquals(id, route.getString("renameId"))
                        assertEquals(draft, route.getString("draft"))
                        assertEquals(rejection, route.getString("error"))
                        assertEquals(generation, route.getLong("generation", -1L))
                        assertEquals(session, route.getLong("session", -1L))
                        val window = requireNotNull(route.getBundle("renameWindow"))
                        assertEquals("editor", window.getString("focus"))
                        assertEquals(start, window.getInt("start", -1))
                        assertEquals(end, window.getInt("end", -1))
                        assertEquals(scroll, window.getInt("scroll", -1))

                        if (newerScroll != null && retired === original) {
                            awaitFrame(controller, "Rename draws after the accepted page") { drewWithFocus }
                            val field = requireNotNull(editor())
                            assertNotSame(retired, field)
                            assertTrue(field.isAttachedToWindow && field.hasWindowFocus())
                            assertEquals(draft, field.text.toString())
                            repeat(3) {
                                awaitFrame(controller, "later Rename frame after accepted paging") { true }
                                assertEquals("Pending placement must not overwrite accepted paging",
                                    checkNotNull(newerScroll).toInt(), bodyViewport(field).saveScrollPosition())
                            }
                            return field
                        }
                        awaitFrame(controller, "replacement Rename window restores editor, range and body offset") {
                            val field = editor() ?: return@awaitFrame false
                            field !== retired && field.isAttachedToWindow && field.hasWindowFocus() &&
                                field.rootView.findFocus() === field && field.text.toString() == draft &&
                                field.selectionStart == start && field.selectionEnd == end &&
                                bodyViewport(field).saveScrollPosition() == scroll
                        }
                        repeat(3) {
                            awaitFrame(controller, "later ordinary Rename restoration frame") { true }
                            val field = requireNotNull(editor())
                            assertSame(field, field.rootView.findFocus())
                            assertEquals(start, field.selectionStart)
                            assertEquals(end, field.selectionEnd)
                            assertEquals(scroll, bodyViewport(field).saveScrollPosition())
                        }
                        return requireNotNull(editor())
                    } catch (failure: AssertionError) {
                        val route = saved
                        val field = editor()
                        val viewport = field?.let { ancestors(it).filterIsInstance<NativeVerticalViewport>().firstOrNull() }
                        val dialogs = ShadowDialog.getShownDialogs().filter { it.isShowing }
                        throw AssertionError("Rename recreation: savedId=${route?.getString("renameId")}, " +
                            "savedWindow=${route?.getBundle("renameWindow")}, savedDraftMatches=${route?.getString("draft") == draft}, " +
                            "shownDialogs=${dialogs.size}, newEditor=${field != null && field !== retired}, " +
                            "attached=${field?.isAttachedToWindow}, windowFocus=${field?.hasWindowFocus()}, " +
                            "focused=${field?.rootView?.findFocus()?.javaClass?.simpleName}, draftMatches=${field?.text?.toString() == draft}, " +
                            "selection=${field?.selectionStart}..${field?.selectionEnd}, fieldBounds=${field?.boundsInWindow}, " +
                            "scroll=${viewport?.state?.value}/${viewport?.state?.maxValue}, height=${viewport?.height}", failure)
                    } finally {
                        previous.application.unregisterActivityLifecycleCallbacks(recorder)
                    }
                }

                val replacement = recreateRename(original, 12, 3, offset)
                assertNotSame(originalActivity, controller.get())
                val replacementDialog = requireNotNull(removeDialog("Rename device"))
                assertNotSame(originalDialog, replacementDialog.first)
                assertFalse(original.isAttachedToWindow)
                assertTrue(replacementDialog.second.any { hasText(it, rejection) })
                assertEquals(generation, owner.snapshot().accountGeneration)
                assertEquals(session, owner.snapshot().sessionGeneration)
                assertEquals(submitted, NoNativeLibrary.requests.toList())

                if (newerScroll != null) {
                    val afterPlacement = captureLiveRename()
                    captureLiveRename()
                    val roundTrip = immediateState ?: afterPlacement
                    val retiredViewport = bodyViewport(replacement)
                    retireLauncher(controller)
                    assertFalse(replacementDialog.first.isShowing)
                    assertFalse(retiredViewport.isAttachedToWindow)
                    val next = Robolectric.buildActivity(MainActivity::class.java)
                    AutoCloseable { retireLauncher(next) }.use {
                        next.create(roundTrip).start().restoreInstanceState(roundTrip).postCreate(roundTrip)
                            .resume().visible().topActivityResumed(true)
                        awaitFrame(next, "Activity restored only from the captured Rename save attaches") {
                            next.get().window.decorView.isAttachedToWindow
                        }
                        focusRestoredDashboardWindow(next, "Rename device")
                        awaitFrame(next, "captured Rename page survives recreation") {
                            val field = editor() ?: return@awaitFrame false
                            field !== replacement && field.hasWindowFocus() && field.text.toString() == draft &&
                                bodyViewport(field).saveScrollPosition() == newerScroll
                        }
                        val nextField = requireNotNull(editor())
                        assertNotSame(retiredViewport, bodyViewport(nextField))
                        repeat(3) {
                            awaitFrame(next, "later frame of the captured Rename page") { true }
                            assertEquals(checkNotNull(newerScroll).toInt(), bodyViewport(nextField).saveScrollPosition())
                        }
                        assertEquals(submitted, NoNativeLibrary.requests.toList())
                    }
                    return@withDashboard
                }

                // A later recreation must capture the live caret and its current body position.
                replacement.setSelection(5)
                recreateRename(replacement, 5, 5, bodyViewport(replacement).saveScrollPosition())
                assertEquals(submitted, NoNativeLibrary.requests.toList())
            }
        } finally {
            NoNativeLibrary.renameRejection.set(null)
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w480dp-h1000dp-port-notnight-mdpi")
    fun renameCancelKeepsNewerSearchFocusAfterWindowReturn() = verifyRenameCancelFocus(newerSearchChoice = true)

    @Test
    @Config(sdk = [28, 35], qualifiers = "w480dp-h1000dp-port-notnight-mdpi")
    fun renameCancelReturnsFocusFromUnchangedUnderlyingSearch() = verifyRenameCancelFocus(newerSearchChoice = false)

    private fun verifyRenameCancelFocus(newerSearchChoice: Boolean) {
        check(!mainSyncNaturalFrames)
        mainSyncNaturalFrames = true
        val initial = JSONObject(snapshot()).put("devices", JSONArray().put(JSONObject()
            .put("id", publicId("a")).put("name", "This phone").put("platform", "android")
            .put("current", true).put("revoked", false))).toString()
        try {
            withDashboard(initial) { controller, owner ->
                val decor = controller.get().window.decorView
                fun details() = activityNodes(controller).singleOrNull { it.contentDescription == "Details for This phone" }
                fun rename() = button(activityNodes(controller), "Rename device")
                fun panel() = removeDialog("Rename device")
                fun admittedClick(target: View?, root: View): Boolean {
                    target ?: return false
                    return target.rootView === root && root.isAttachedToWindow && root.hasWindowFocus() &&
                        target.isAttachedToWindow && target.isShown && target.isEnabled && target.isClickable &&
                        target.isLaidOut && !target.isLayoutRequested && target.nativeLocalFullyVisibleIn(root) &&
                        ancestors(target).filterIsInstance<NativeSurfaceInputAdmission>().all { it.admitsSurfaceInput(target) } &&
                        target.createAccessibilityNodeInfo()?.let { info ->
                            info.isVisibleToUser && info.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK }
                        } == true
                }
                awaitFrame(controller, "public current-device Details action") { admittedClick(details(), decor) }
                assertTrue(requireNotNull(details()).performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
                awaitFrame(controller, "public Rename action and visible Search alternative") {
                    admittedClick(rename(), decor) && activityNodes(controller).filterIsInstance<EditText>()
                        .singleOrNull()?.nativeLocalFullyVisibleIn(decor) == true
                }
                val trigger = requireNotNull(rename())
                val search = activityNodes(controller).filterIsInstance<EditText>().single()
                val underlyingFocus = if (newerSearchChoice) trigger else search
                focus(controller, underlyingFocus)
                awaitFrame(controller, "Rename accepts an accessible click without moving the underlying focus") {
                    decor.findFocus() === underlyingFocus && admittedClick(trigger, decor) &&
                        search.nativeLocalFullyVisibleIn(decor)
                }
                assertTrue(trigger.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
                awaitFrame(controller, "Rename sheet attaches with its current synthetic name") {
                    panel()?.first?.window?.decorView?.isAttachedToWindow == true &&
                        panel()?.second?.filterIsInstance<EditText>()?.singleOrNull()?.text?.toString() == "This phone"
                }
                val sheet = requireNotNull(panel()).first as smallthingz.ui.components.NativeActionSheet
                val sheetDecor = requireNotNull(sheet.window).decorView
                controller.windowFocusChanged(false)
                val sheetRoot = requireNotNull(sheetDecor.parent)
                check(sheetRoot.javaClass.name == "android.view.ViewRootImpl")
                Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(sheetRoot).callWindowFocusChanged(true)
                awaitFrame(controller, "Rename owns input and admits public Cancel") {
                    !decor.hasWindowFocus() && sheet.acceptsContentActions &&
                        admittedClick(button(panel()?.second.orEmpty(), "Cancel"), sheetDecor)
                }
                assertSame("Accessible opening must retain the previous Main focus owner", underlyingFocus, decor.findFocus())
                assertTrue(NoNativeLibrary.requests.isEmpty())
                assertNull(owner.snapshot().dashboard.operation)

                var returnedWindowFocus = false
                var acceptedNewChoice = false
                val observer = decor.viewTreeObserver
                val onReturn = object : android.view.ViewTreeObserver.OnWindowFocusChangeListener {
                    override fun onWindowFocusChanged(hasFocus: Boolean) {
                        if (!hasFocus || returnedWindowFocus) return
                        assertFalse("No Main input while the Rename sheet is attached", sheetDecor.isAttachedToWindow)
                        assertFalse(sheet.isShowing)
                        assertTrue(decor.hasWindowFocus())
                        returnedWindowFocus = true
                        if (newerSearchChoice) {
                            assertNotSame("The competing choice must change the Main focus owner", search, decor.findFocus())
                            assertTrue(search.isAttachedToWindow && search.isShown && search.isEnabled &&
                                search.nativeLocalFullyVisibleIn(decor))
                            val info = requireNotNull(search.createAccessibilityNodeInfo())
                            assertTrue(info.isVisibleToUser)
                            assertTrue("Search must advertise keyboard focus", info.actionList.any {
                                it.id == AccessibilityNodeInfo.ACTION_FOCUS
                            })
                            assertTrue("Search must accept the public newer focus choice",
                                search.performAccessibilityAction(AccessibilityNodeInfo.ACTION_FOCUS, null))
                            assertSame("The public action must focus Search immediately", search, decor.findFocus())
                            acceptedNewChoice = true
                        }
                    }
                }
                val returnWindowFocus = Runnable {
                    assertFalse(sheetDecor.isAttachedToWindow)
                    assertFalse(sheet.isShowing)
                    if (!decor.hasWindowFocus()) controller.windowFocusChanged(true)
                }
                val onDetach = object : View.OnAttachStateChangeListener {
                    override fun onViewAttachedToWindow(view: View) = Unit
                    override fun onViewDetachedFromWindow(view: View) {
                        // Window release precedes the owner's dismissal callback. Queue the normal
                        // Main focus event here, without invoking or replacing that callback.
                        assertTrue(decor.post(returnWindowFocus))
                    }
                }
                observer.addOnWindowFocusChangeListener(onReturn)
                sheetDecor.addOnAttachStateChangeListener(onDetach)
                try {
                    val cancel = requireNotNull(button(requireNotNull(panel()).second, "Cancel"))
                    assertTrue(admittedClick(cancel, sheetDecor))
                    assertTrue(cancel.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
                    awaitFrame(controller, "released Rename window and observed Main window-focus return") {
                        !sheetDecor.isAttachedToWindow && !sheet.isShowing && returnedWindowFocus && decor.hasWindowFocus()
                    }
                    assertEquals(newerSearchChoice, acceptedNewChoice)
                    // Drain the deferred return through natural frames; never wait for the expected focus.
                    repeat(16) { awaitFrame(controller, "natural frames after Rename dismissal") { true } }
                    assertTrue(NoNativeLibrary.requests.isEmpty())
                    assertNull(owner.snapshot().dashboard.operation)
                    assertSame(trigger, rename())
                    val actual = decor.findFocus()
                    val actualName = when (actual) {
                        trigger -> "Rename device"
                        search -> "Search devices"
                        else -> actual?.javaClass?.simpleName ?: "none"
                    }
                    assertSame(if (newerSearchChoice) "Accepted Search focus must survive; actual=$actualName"
                        else "Without a newer choice, Cancel must return from Search to Rename; actual=$actualName",
                        if (newerSearchChoice) search else trigger, actual)
                } finally {
                    sheetDecor.removeOnAttachStateChangeListener(onDetach)
                    decor.removeCallbacks(returnWindowFocus)
                    if (observer.isAlive) observer.removeOnWindowFocusChangeListener(onReturn)
                }
            }
        } finally {
            mainSyncNaturalFrames = false
        }
    }

    @Test
    @Config(qualifiers = "w360dp-h640dp-mdpi")
    fun renameDeviceEditorValidatesCancelsAndKeepsARejectedDraftAtLargeText() {
        val priorScale = org.robolectric.RuntimeEnvironment.getApplication().resources.configuration.fontScale
        org.robolectric.RuntimeEnvironment.setFontScale(2f)
        val deviceId = publicId("a")
        val original = "This phone"
        val rejection = "The provider could not save this name."
        val initial = JSONObject(snapshot()).put("devices", JSONArray().put(JSONObject()
            .put("id", deviceId).put("name", original).put("platform", "android")
            .put("current", true).put("revoked", false))).toString()
        NoNativeLibrary.renameRejection.set(rejection)
        try {
            withDashboard(initial) { controller, owner ->
                assertEquals(2f, controller.get().resources.configuration.fontScale, 0.001f)
                fun rename() = button(activityNodes(controller), "Rename device")
                fun dialog() = removeDialog("Rename device")
                fun dialogButton(label: String) = button(dialog()?.second.orEmpty(), label)
                fun field() = dialog()?.second.orEmpty().filterIsInstance<EditText>().singleOrNull()
                fun edit(value: String) {
                    requireNotNull(field()).setText(value)
                    awaitFrame(controller, "renaming draft updated") {
                        field()?.text?.toString() == value
                    }
                }
                fun deviceDetails() = activityNodes(controller).singleOrNull {
                    it.actionable &&
                        it.contentDescription != null && it.contentDescription == "Details for $original"
                }
                awaitFrame(controller, "current device details") { deviceDetails() != null }
                click(requireNotNull(deviceDetails()))
                awaitFrame(controller, "eligible rename action") {
                    rename()?.let { it.isEnabled } == true
                }
                val trigger = requireNotNull(rename())
                focus(controller, trigger)
                fun open() {
                    click(requireNotNull(rename()))
                    awaitFrame(controller, "rename editor with current name") {
                        field()?.text?.toString() == original
                    }
                    val decor = requireNotNull(dialog()?.first?.window).decorView
                    assertEquals(360, decor.width)
                    assertEquals(640, decor.height)
                    focus(controller, requireNotNull(field()))
                    awaitFrame(controller, "device name field focused") { field()?.let(::isFocused) == true }
                }
                fun cancel() {
                    click(requireNotNull(dialogButton("Cancel")))
                    awaitFrame(controller, "rename dialog closed") { dialog() == null }
                    controller.windowFocusChanged(true)
                    awaitFrame(controller, "focus returns to the same rename action") {
                        rename()?.let { it == trigger && isFocused(it) } == true
                    }
                }
                open()
                edit("  ")
                awaitFrame(controller, "inline blank device name error") {
                    dialog()?.second.orEmpty().any { hasText(it, "Enter a device name.") } &&
                        dialogButton("Save")?.isEnabled == false
                }
                cancel()
                assertTrue(NoNativeLibrary.requests.isEmpty())

                open()
                val draft = "  Work phone  "
                edit(draft)
                val save = requireNotNull(dialogButton("Save"))
                val queuedSave = capturedClick(controller, save)
                click(save)
                queuedSave()
                awaitFrame(controller, "one rejection with the original draft") {
                    owner.snapshot().dashboard.operation == null && dialog()?.second.orEmpty().any { hasText(it, rejection) }
                }
                assertEquals(draft, requireNotNull(field()).text.toString())
                val request = JSONObject(NoNativeLibrary.requests.single())
                assertEquals("rename_device", request.getString("operation"))
                assertEquals(deviceId, request.getString("device_id"))
                assertEquals("Work phone", request.getString("name"))
                System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                    val decor = requireNotNull(dialog()?.first?.window).decorView
                    val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        decor.draw(android.graphics.Canvas(bitmap))
                        val path = java.nio.file.Path.of(directory).resolve("device-rename-rejected-font-2-360x640.png")
                        java.nio.file.Files.newOutputStream(path, java.nio.file.StandardOpenOption.CREATE_NEW).use {
                            assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                        }
                    } finally { bitmap.recycle() }
                }
                cancel()
                assertEquals(1, NoNativeLibrary.requests.size)
                assertTrue(activityNodes(controller).any { hasText(it, original) })
            }
        } finally {
            NoNativeLibrary.renameRejection.set(null)
            org.robolectric.RuntimeEnvironment.setFontScale(priorScale)
        }
    }

    @Test
    @Config(qualifiers = "w360dp-h480dp-mdpi")
    fun confirmedLocalAddressIsReadableAtLargeText() {
        val priorScale = org.robolectric.RuntimeEnvironment.getApplication().resources.configuration.fontScale
        org.robolectric.RuntimeEnvironment.setFontScale(2f)
        val deviceId = publicId("a")
        val initial = JSONObject(snapshot()).put("devices", JSONArray().put(JSONObject()
            .put("id", deviceId).put("name", "Studio laptop").put("platform", "linux"))).toString()
        val endpoint = "192.0.2.3:4242"
        val response = JSONObject().put("result", "connection_metrics")
            .put("provider_generation", NoNativeLibrary.renderProviderGeneration)
            .put("data", JSONArray().put(JSONObject().put("account_public_key", publicId("f"))
                .put("device_id", deviceId).put("route", "direct").put("remote_endpoint", endpoint)
                .put("selected_local_candidate", JSONObject().put("endpoint", endpoint))))
        try {
            check(NoNativeLibrary.renderConnectionMetrics.compareAndSet(null, response.toString()))
            withDashboard(initial) { controller, _ ->
                val decor = controller.get().window.decorView
                val label = "Linux · Connected · Direct · local address"
                fun status() = activityNodes(controller).filterIsInstance<ParagraphView>().singleOrNull {
                    it.contentDescription == label || it.getText() == label
                }
                awaitFrame(controller, "generation-bound confirmed local address") { status() != null }
                val node = requireNotNull(status())
                val card = ancestors(node).first { it.tag == "device:$deviceId" }
                fun fullId() = nodes(card).filterIsInstance<TextView>().singleOrNull { it.text.toString() == deviceId }
                assertEquals("Connected · Direct · local address", node.getText())
                assertEquals(label, node.contentDescription?.toString())
                assertNull(fullId())
                fun scrollFor(item: View) = ancestors(item).first {
                    it.isScroll
                }
                val scroll = scrollFor(node)
                val range = scroll.scrollRange
                val marker = activityNodes(controller).filterIsInstance<ParagraphView>().single { it.getText() == "Studio laptop" }
                val delta = (marker.positionInRoot.y - scroll.boundsInRoot.top)
                    .coerceIn(-range.offset, range.maximum - range.offset)
                if (delta != 0f) {
                    val destination = java.lang.Math.round(range.offset + delta).toFloat()
                    assertTrue(scroll.scrollByPixels(delta))
                    awaitFrame(controller, "ordinary scroll settles on local address") {
                        status()?.let { scrollFor(it).scrollRange.offset == destination } == true
                    }
                }
                val shown = requireNotNull(status())
                val text = textGeometry(shown)
                assertEquals(360, decor.width)
                assertEquals(480, decor.height)
                assertEquals(2f, text.fontScale, 0.001f)
                val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                try {
                    decor.draw(android.graphics.Canvas(bitmap))
                    val x = marker.positionInRoot.x.toInt() + 3 // mdpi, LTR fixture
                    val y = marker.positionInRoot.y.toInt() + 16
                    val ink = android.graphics.Color.luminance(bitmap.getPixel(x, y))
                    val surface = android.graphics.Color.luminance(bitmap.getPixel(x, y + 5))
                    assertTrue("Live mark contrasts against the subtitle gutter at 2×",
                        (maxOf(ink, surface) + 0.05f) / (minOf(ink, surface) + 0.05f) >= 3f)
                    System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                        val path = java.nio.file.Path.of(directory).resolve("device-confirmed-local-address-font-2-360x480.png")
                        java.nio.file.Files.newOutputStream(path, java.nio.file.StandardOpenOption.CREATE_NEW).use {
                            assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                        }
                    }
                } finally { bitmap.recycle() }
                assertFalse("Full status must wrap within the row", (text.didOverflowWidth || text.didOverflowHeight))
                assertEquals(shown.getText().length, text.getLineEnd(text.lineCount - 1, visibleEnd = true))
                val viewport = scrollFor(shown).boundsInRoot
                for (line in 0 until text.lineCount) {
                    assertFalse("Status line $line must not be ellipsized", text.isLineEllipsized(line))
                    val left = shown.positionInRoot.x + text.getLineLeft(line)
                    val right = shown.positionInRoot.x + text.getLineRight(line)
                    val top = shown.positionInRoot.y + text.getLineTop(line)
                    val bottom = shown.positionInRoot.y + text.getLineBottom(line)
                    assertTrue("Status line $line ($left, $top, $right, $bottom) must fit $viewport",
                        left >= viewport.left - 0.5f && right <= viewport.right + 0.5f &&
                            top >= viewport.top - 0.5f && bottom <= viewport.bottom + 0.5f)
                }
                val disclosure = nodes(card).single { it.actionable && it.contentDescription == "Details for Studio laptop" }
                click(disclosure)
                awaitFrame(controller, "this device expands its full status and selected ID text") {
                    ViewCompat.getStateDescription(disclosure) == "Expanded" &&
                        status()?.getText() == label && fullId()?.layout != null
                }
                val idText = requireNotNull(fullId())
                assertTrue(idText.isTextSelectable)
                val page = scrollFor(idText)
                assertTrue(page.scrollByPixels(idText.positionInRoot.y - page.boundsInRoot.top - page.paddingTop))
                awaitFrame(controller, "the whole ID for this device is visible on its page") {
                    fullId() === idText && idText.nativeLocalFullyVisibleIn(page) && idText.nativeLocalFullyVisibleIn(decor)
                }
                val geometry = textGeometry(idText)
                assertEquals(deviceId, geometry.source)
                assertTrue(geometry.lineCount > 0)
                assertFalse(geometry.didExceedMaxLines || geometry.didOverflowHeight || geometry.didOverflowWidth)
                assertEquals(deviceId.length, geometry.getLineEnd(geometry.lineCount - 1, visibleEnd = true))
                assertTrue("Renderer fixture must not invoke a native mutation", NoNativeLibrary.requests.isEmpty())
            }
        } finally {
            NoNativeLibrary.renderConnectionMetrics.set(null)
            org.robolectric.RuntimeEnvironment.setFontScale(priorScale)
        }
    }

    private fun inspectDeviceSearch(fontScale: Float, captureName: String) {
        val priorScale = org.robolectric.RuntimeEnvironment.getApplication().resources.configuration.fontScale
        org.robolectric.RuntimeEnvironment.setFontScale(fontScale)
        try {
            val initial = JSONObject(snapshot()).put("devices", JSONArray().apply {
                fun device(id: String, name: String, platform: String, current: Boolean = false, revoked: Boolean = false) =
                    JSONObject().put("id", id.repeat(64)).put("name", name).put("platform", platform)
                        .put("current", current).put("revoked", revoked)
                put(device("a", "This phone", "android", current = true))
                put(device("b", "Work laptop", "linux"))
                put(device("c", "Work laptop", "windows"))
                repeat(8) { index -> put(device(index.toString(), "Studio $index", if (index % 2 == 0) "linux" else "android")) }
                put(device("9", "Retired tablet", "android", revoked = true))
            }).toString()
            val recoveryScanFailure = "Saved integration removal records could not be read.\n\n" +
                "The previous removal may still need attention. Its saved request and files have been retained. " +
                "No integration was removed again, and no cleanup has been marked complete.\n\n" +
                "Check again to read the original records when they are available. " +
                "Do not create another removal request for the same integration while this check is unresolved."
            withDashboard(initial, recoveryScanFailure = recoveryScanFailure) { controller, owner ->
                assertEquals(fontScale, controller.get().resources.configuration.fontScale, 0.001f)
                val activityShadow = shadowOf(controller.get())
                val startupIntent = activityShadow.peekNextStartedActivity()
                val startupPermission = activityShadow.lastRequestedPermission
                fun field() = activityNodes(controller).filterIsInstance<EditText>().single()
                fun details() = activityNodes(controller).filter { node ->
                    node.actionable && node.contentDescription != null && node.contentDescription.toString().startsWith("Details for ")
                }
                fun clearActions() = activityNodes(controller).filter { node ->
                    node.actionable && node.contentDescription != null && node.contentDescription == "Clear device search"
                }
                fun selection(id: String) = activityNodes(controller).single { node ->
                    node.checkable && node.contentDescription == "Select Work laptop, ID ${id.repeat(12)}"
                }
                fun assertNoSideEffects() {
                    assertTrue("Search and selection must not invoke a native mutation", NoNativeLibrary.requests.isEmpty())
                    assertSame(startupIntent, activityShadow.peekNextStartedActivity())
                    assertSame(startupPermission, activityShadow.lastRequestedPermission)
                    assertNull(owner.snapshot().operation)
                    assertNull(owner.snapshot().dashboard.operation)
                }
                val nextStep = "Add another device to share files and app settings between your devices."
                awaitFrame(controller, "all eleven active device rows") { details().size == 11 }
                val fieldId = field()
                fun query(value: String, count: Int) {
                    focus(controller, field())
                    field().setText(value)
                    awaitFrame(controller, "filtered device rows for $value") {
                        details().size == count && field().text.toString() == value
                    }
                    assertEquals("Filtering must retain the input node", fieldId, field())
                    assertTrue("Filtering must retain keyboard focus", isFocused(field()))
                    assertNoSideEffects()
                }
                fun unmergedText(label: String): View = activityNodes(controller).single {
                    hasText(it, label) && hasTextLayout(it)
                }
                fun fullBounds(node: View) = Rect(
                    node.positionInRoot.x, node.positionInRoot.y,
                    node.positionInRoot.x + node.size.width, node.positionInRoot.y + node.size.height,
                )
                fun scrollingAncestor(node: View) = ancestors(node).first {
                    it.isScroll
                }
                fun assertVisibleSelection(id: String, expected: Boolean) {
                    val toggle = selection(id)
                    awaitFrame(controller, "selection row laid out before checking its state") {
                        toggle.isAttachedToWindow && toggle.width > 0 && toggle.height > 0
                    }
                    val page = scrollingAncestor(toggle)
                    val originalOffset = page.scrollRange.offset
                    try {
                        if (toggle.boundsInRoot.height == 0f) {
                            val delta = toggle.positionInRoot.y - page.boundsInRoot.top
                            assertTrue(page.scrollByPixels(delta))
                        }
                        var checked: Boolean? = null
                        awaitFrame(controller, "visible checkable selection for device $id") {
                            val info = toggle.createAccessibilityNodeInfo() ?: return@awaitFrame false
                            checked = info.isChecked
                            info.isCheckable && toggle.boundsInRoot.height > 0f
                        }
                        assertEquals(expected, requireNotNull(checked))
                    } finally {
                        assertTrue(page.scrollByPixels(originalOffset - page.scrollRange.offset))
                        awaitFrame(controller, "restore page after reading selection") {
                            page.scrollRange.offset == originalOffset
                        }
                    }
                }
                fun assertInside(label: String, bounds: Rect,
                    viewport: Rect) {
                    assertTrue("$label full geometry $bounds must be inside $viewport", bounds.width > 0f && bounds.height > 0f &&
                        bounds.left >= viewport.left - 0.5f && bounds.right <= viewport.right + 0.5f &&
                        bounds.top >= viewport.top - 0.5f && bounds.bottom <= viewport.bottom + 0.5f)
                }
                fun assertTextVisible(label: String, viewport: Rect) {
                    val node = unmergedText(label)
                    assertInside(label, fullBounds(node), viewport)
                    val layout = textGeometry(node)
                    assertEquals(label, layout.source)
                    // Paragraph allocation can exceed a wrap-content node even when every line fits.
                    assertFalse("$label must not overflow vertically", layout.didOverflowHeight)
                    assertFalse("$label must not omit lines", layout.didExceedMaxLines)
                    assertTrue(layout.lineCount > 0)
                    assertEquals(0, layout.getLineStart(0))
                    assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1, visibleEnd = false))
                    assertEquals(label.trimEnd().length, layout.getLineEnd(layout.lineCount - 1, visibleEnd = true))
                    for (line in 0 until layout.lineCount) {
                        assertFalse("$label must not be ellipsized", layout.isLineEllipsized(line))
                        val glyphs = Rect(
                            node.positionInRoot.x + layout.getLineLeft(line), node.positionInRoot.y + layout.getLineTop(line),
                            node.positionInRoot.x + layout.getLineRight(line), node.positionInRoot.y + layout.getLineBottom(line),
                        )
                        assertInside("$label line $line in text node", glyphs, fullBounds(node))
                        assertInside("$label line $line in viewport", glyphs, viewport)
                    }
                }
                fun awaitSettledSearch() {
                    var previous: List<Float>? = null
                    var stable = 0
                    awaitFrame(controller, "settled search focus, label and page scrolling") {
                        val input = field()
                        val label = unmergedText("Search devices")
                        val page = scrollingAncestor(input)
                        val geometry = listOf(fullBounds(input), fullBounds(label), page.boundsInRoot)
                            .flatMap { listOf(it.left, it.top, it.right, it.bottom) } +
                            page.scrollRange.offset
                        stable = if (geometry == previous) stable + 1 else 0
                        previous = geometry
                        stable >= 3 && isFocused(input)
                    }
                }
                fun revealText(label: String) {
                    var previous: List<Float>? = null
                    var stable = 0
                    awaitFrame(controller, "settled text before scrolling") {
                        val current = unmergedText(label)
                        val scrolling = scrollingAncestor(current)
                        val geometry = listOf(fullBounds(current), scrolling.boundsInRoot)
                            .flatMap { listOf(it.left, it.top, it.right, it.bottom) } +
                            scrolling.scrollRange.offset
                        stable = if (geometry == previous) stable + 1 else 0
                        previous = geometry
                        stable >= 3
                    }
                    val errorNode = unmergedText(label)
                    val scrolling = scrollingAncestor(errorNode)
                    val range = scrolling.scrollRange
                    val delta = errorNode.positionInRoot.y - scrolling.boundsInRoot.top
                    val destination = java.lang.Math.round((range.offset + delta).coerceIn(0f, range.maximum)).toFloat()
                    assertTrue(scrolling.scrollByPixels(delta))
                    awaitFrame(controller, "text scroll destination") {
                        scrollingAncestor(unmergedText(label)).scrollRange.offset == destination
                    }
                    assertTextVisible(label, scrollingAncestor(unmergedText(label)).boundsInRoot)
                    assertTrue("Revealing feedback must retain search focus", isFocused(field()))
                    assertTrue("Do not clear synthetic cleanup to make room", activityNodes(controller).any {
                        hasText(it, "Review cleanup")
                    })
                }
                fun writeSearchCapture(decor: View, state: String) {
                    System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                        val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                        try {
                            decor.draw(android.graphics.Canvas(bitmap))
                            val path = java.nio.file.Path.of(directory).resolve("device-search-$captureName-$state-360x480.png")
                            java.nio.file.Files.newOutputStream(path, java.nio.file.StandardOpenOption.CREATE_NEW).use {
                                assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                            }
                        } finally { bitmap.recycle() }
                    }
                }
                fun capture(state: String, visibleError: String? = null, visibleGuidance: String? = null) {
                    awaitSettledSearch()
                    val decor = controller.get().window.decorView
                    val input = field()
                    val viewport = scrollingAncestor(input).boundsInRoot
                    try {
                        assertInside("Focused search", fullBounds(input), viewport)
                        assertTextVisible("Search devices", viewport)
                        if (input.text.toString().isEmpty()) {
                            assertTrue("Empty search has no Clear control", clearActions().isEmpty())
                        } else {
                            val clear = clearActions().single()
                            assertTrue(clear.isEnabled)
                            assertInside("Clear layout", fullBounds(clear), viewport)
                            assertInside("Clear touch target", clear.touchBoundsInRoot, viewport)
                            val density = controller.get().resources.displayMetrics.density
                            assertTrue(clear.touchBoundsInRoot.width >= 48f * density && clear.touchBoundsInRoot.height >= 48f * density)
                        }
                        visibleError?.let { assertTextVisible(it, scrollingAncestor(unmergedText(it)).boundsInRoot) }
                        // Search was checked at its ordinary focused position.
                        // The affected guidance frame shows its own full text;
                        // the whole search/header need not remain onscreen.
                        visibleGuidance?.let {
                            assertTrue("Guidance follows the search field", fullBounds(unmergedText(it)).top >= fullBounds(input).bottom)
                            if (fontScale == 2f) {
                                assertTrue("Focused search capture retains keyboard focus", isFocused(input))
                                writeSearchCapture(decor, "$state-focused-search")
                            }
                            revealText(it)
                        }
                    } catch (failure: Throwable) {
                        runCatching {
                            val page = scrollingAncestor(input)
                            val range = page.scrollRange
                            val label = unmergedText("Search devices")
                            println("Search $state at $fontScale; input=${fullBounds(input)}; " +
                                "page=${page.boundsInRoot}; scroll=${range.offset}/${range.maximum}; " +
                                "label=${fullBounds(label)}; focused=${input.isFocused}")
                        }.exceptionOrNull()?.let { failure.addSuppressed(it) }
                        // Keep the image attempt independent of semantic diagnostics.
                        runCatching {
                            System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                                val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                                try {
                                    decor.draw(android.graphics.Canvas(bitmap))
                                    val path = java.nio.file.Path.of(directory)
                                        .resolve("device-search-$captureName-$state-layout-failure-360x480.png")
                                    java.nio.file.Files.newOutputStream(path, java.nio.file.StandardOpenOption.CREATE_NEW).use {
                                        check(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                                    }
                                } finally { bitmap.recycle() }
                            }
                        }.exceptionOrNull()?.let { failure.addSuppressed(it) }
                        throw failure
                    }
                    writeSearchCapture(decor, state)
                }
                query("  work LAPTOP  ", 2)
                assertTrue(details().all { it.contentDescription == "Details for Work laptop" })
                query("B".repeat(64), 1)
                assertFalse(activityNodes(controller).any { hasText(it, nextStep) })
                query("a".repeat(64), 1)
                assertFalse("A single local match must not hide the rest of the inventory",
                    activityNodes(controller).any { hasText(it, nextStep) })
                query("B".repeat(64), 1)
                assertTrue(activityNodes(controller).any { node -> viewLabels(node).isNotEmpty() &&
                    viewLabels(node).any { it.contains("ID " + "b".repeat(12)) } })
                awaitFrame(controller, "ordinary selection admission") { selection("b").isEnabled }
                focus(controller, selection("b"))
                controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_SPACE))
                controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_SPACE))
                awaitFrame(controller, "selected matching device") {
                    selection("b").checked
                }
                query(" linux ", 5)
                assertTrue(details().any { it.contentDescription == "Details for Studio 6" })
                query("c".repeat(64), 1)
                assertEquals(false, selection("c").checked)
                assertNotNull(button(activityNodes(controller), "Review selected devices (1)"))
                query("  work LAPTOP  ", 2)
                assertEquals(true, selection("b").checked)
                capture("duplicate-results")
                query("not-a-device", 0)
                assertTrue(activityNodes(controller).any { hasText(it, "No matching devices. Try a different name, platform or device ID.") })
                assertFalse(activityNodes(controller).any { hasText(it, "No linked devices") })
                assertFalse(activityNodes(controller).any { node -> viewLabels(node).isNotEmpty() &&
                    viewLabels(node).any { it.startsWith("Selected device unavailable") } })
                assertNotNull(button(activityNodes(controller), "Review selected devices (1)"))
                capture("no-results")
                // Fail only the owned synthetic snapshot read. Existing feedback
                // must remain visible alongside no-results, then recover in place.
                NoNativeLibrary.snapshot.set(null)
                try {
                    awaitFrame(controller, "provider read error with an active filter") {
                        activityNodes(controller).any { hasText(it, "Snapshot fixture is not installed") }
                    }
                    assertTrue(activityNodes(controller).any { hasText(it,
                        "No matching devices. Try a different name, platform or device ID.") })
                    assertEquals("not-a-device", field().text.toString())
                    assertEquals(fieldId, field())
                    assertTrue(isFocused(field()))
                    assertEquals(0, details().size)
                    revealText("Snapshot fixture is not installed")
                    capture("no-results-refresh-error", visibleError = "Snapshot fixture is not installed")
                    assertNoSideEffects()
                } finally { NoNativeLibrary.snapshot.set(initial) }
                awaitFrame(controller, "provider read recovery preserves filter") {
                    activityNodes(controller).none { hasText(it, "Snapshot fixture is not installed") } &&
                        field().text.toString() == "not-a-device"
                }
                assertEquals(fieldId, field())
                assertEquals(0, details().size)
                assertTrue(isFocused(field()))
                val clear = clearActions().single()
                focus(controller, clear)
                controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))
                controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))
                awaitFrame(controller, "clear restores all rows") { details().size == 11 && field().text.toString().isEmpty() }
                assertEquals(fieldId, field())
                assertTrue("Clear restores input focus", isFocused(field()))
                assertTrue("Keyboard clearing removes the Clear control", clearActions().isEmpty())
                assertVisibleSelection("b", true)
                assertNoSideEffects()
                val currentOnly = JSONObject(initial).apply {
                    put("devices", JSONArray().put(getJSONArray("devices").getJSONObject(0)))
                }.toString()
                assertTrue("Search is already focused before the inventory changes", isFocused(field()))
                assertTrue(field().text.toString().isEmpty())
                NoNativeLibrary.snapshot.set(currentOnly)
                awaitFrame(controller, "accepted current-only inventory offers the existing Add device next step") {
                    details().size == 1 && activityNodes(controller).any { hasText(it, nextStep) }
                }
                assertEquals("Inventory guidance retains the original search node", fieldId, field())
                assertTrue("Inventory guidance retains search focus", isFocused(field()))
                assertTrue("Inventory guidance retains the empty query", field().text.toString().isEmpty())
                assertFalse(activityNodes(controller).any { hasText(it, "Add another device to connect your devices.") })
                capture("current-only", visibleGuidance = nextStep)
                assertEquals(1, activityNodes(controller).count { hasText(it, "Add device") &&
                    it.actionable })
                assertNoSideEffects()
                val recovery = (controller.get().application as CenteralApplication).managedRemovalRecovery
                awaitFrame(controller, "saved recovery failure settled before presentation") {
                    !recovery.state.value.scanning && recovery.state.value.error != null
                }
                val retainedRecovery = recovery.state.value
                val recoveryError = requireNotNull(retainedRecovery.error)
                assertEquals(recoveryScanFailure, recoveryError)
                val review = requireNotNull(button(activityNodes(controller), "Review cleanup"))
                val screen = Rect(0f, 0f, 360f, 480f)
                assertEquals("Cleanup needs review", review.nativeStateDescription)
                assertTextVisible("Review cleanup", screen)
                assertInside("Review cleanup", fullBounds(review), screen)
                assertInside("Review cleanup target", review.touchBoundsInRoot, screen)
                assertTrue(review.touchBoundsInRoot.height >= 48f)
                assertTrue("Review is outside both independent scroll regions",
                    ancestors(review).none {
                        it.isScroll
                    })
                focus(controller, review)
                click(review)
                awaitFrame(controller, "owned recovery details with original failure") {
                    removeDialog("Integration cleanup")?.second?.any { hasText(it, recoveryError) } == true
                }
                fun recoveryDialog() = requireNotNull(removeDialog("Integration cleanup"))
                fun recoveryScroll() = recoveryDialog().second.single {
                    it.isScroll
                }
                fun recoveryErrorLayout(): TextGeometry {
                    val node = recoveryDialog().second.single { hasText(it, recoveryError) }
                    val measured = textGeometry(node)
                    return measured
                }
                fun captureRecovery(state: String) {
                    System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                        val decor = requireNotNull(recoveryDialog().first.window).decorView
                        val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                        try {
                            decor.draw(android.graphics.Canvas(bitmap))
                            val path = java.nio.file.Path.of(directory)
                                .resolve("device-search-$captureName-$state-${decor.width}x${decor.height}.png")
                            java.nio.file.Files.newOutputStream(path, java.nio.file.StandardOpenOption.CREATE_NEW).use {
                                assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                            }
                        } finally { bitmap.recycle() }
                    }
                }
                fun assertRecoveryFooter() {
                    val scroll = recoveryScroll()
                    val decor = requireNotNull(recoveryDialog().first.window).decorView
                    val viewport = decor.boundsInRoot
                    for (label in listOf("Check again", "Close")) {
                        val control = requireNotNull(button(recoveryDialog().second, label))
                        assertTrue(control.isEnabled)
                        assertInside(label, fullBounds(control), viewport)
                        assertInside("$label target", control.touchBoundsInRoot, viewport)
                        assertTrue(control.touchBoundsInRoot.height >= 48f)
                        assertTrue("$label remains outside the scrolling details",
                            ancestors(control).none { it == scroll })
                    }
                }
                var previousRecoveryGeometry: List<Float>? = null
                var stableRecoveryFrames = 0
                try {
                    awaitFrame(controller, "settled owned recovery dialog measurement") {
                        val decor = requireNotNull(recoveryDialog().first.window).decorView
                        val scroll = recoveryScroll()
                        val range = scroll.scrollRange
                        val layout = recoveryErrorLayout()
                        val geometry = listOf(
                            decor.boundsInRoot,
                            scroll.boundsInRoot,
                            fullBounds(recoveryDialog().second.single { hasText(it, recoveryError) }),
                            fullBounds(requireNotNull(button(recoveryDialog().second, "Check again"))),
                            fullBounds(requireNotNull(button(recoveryDialog().second, "Close"))),
                        ).flatMap { listOf(it.left, it.top, it.right, it.bottom) } + listOf(
                            decor.width.toFloat(), decor.height.toFloat(), range.offset, range.maximum,
                            layout.density, layout.fontScale, layout.size.height.toFloat(),
                        )
                        stableRecoveryFrames = if (geometry == previousRecoveryGeometry) stableRecoveryFrames + 1 else 0
                        previousRecoveryGeometry = geometry
                        stableRecoveryFrames >= 3 && geometry.all { it.isFinite() } &&
                            scroll.boundsInRoot.width > 0f && scroll.boundsInRoot.height > 0f
                    }
                    assertEquals("Recovery dialog effective text font scale", fontScale,
                        recoveryErrorLayout().fontScale, .001f)
                    assertRecoveryFooter()
                    val measured = recoveryScroll().scrollRange
                    if (fontScale == 2f) assertTrue("Large-text details must exercise actual scrolling", measured.maximum > 0f)
                } catch (failure: Throwable) {
                    runCatching {
                        val decor = requireNotNull(recoveryDialog().first.window).decorView
                        val scroll = recoveryScroll()
                        val range = scroll.scrollRange
                        val layout = recoveryErrorLayout()
                        println("Recovery dialog layout failure: expectedFontScale=$fontScale; " +
                            "resourceFontScale=${decor.resources.configuration.fontScale}; " +
                            "textFontScale=${layout.fontScale}; density=${layout.density}; " +
                            "decor=${decor.width}x${decor.height}; scrollBounds=${scroll.boundsInRoot}; " +
                            "scroll=${range.offset}; max=${range.maximum}; textSize=${layout.size}; " +
                            "lines=${layout.lineCount}; error=$recoveryError; geometry=$previousRecoveryGeometry")
                    }.exceptionOrNull()?.let { failure.addSuppressed(it) }
                    runCatching { captureRecovery("recovery-details-layout-failure") }
                        .exceptionOrNull()?.let { failure.addSuppressed(it) }
                    throw failure
                }
                val range = recoveryScroll().scrollRange
                if (range.maximum > range.offset) {
                    assertTrue(recoveryScroll().scrollByPixels(range.maximum - range.offset))
                    awaitFrame(controller, "end of original recovery failure") {
                        val current = recoveryScroll().scrollRange
                        current.maximum - current.offset <= .5f
                    }
                }
                val visibleFailure = recoveryDialog().second.single { hasText(it, recoveryError) }
                val measured = textGeometry(visibleFailure)
                assertEquals(recoveryError, measured.source)
                assertFalse(measured.didOverflowHeight)
                assertFalse(measured.didExceedMaxLines)
                assertTrue((0 until measured.lineCount).none(measured::isLineEllipsized))
                assertTrue("The final error line can be reached by scrolling",
                    fullBounds(visibleFailure).bottom <= recoveryScroll().boundsInRoot.bottom + .5f)
                assertRecoveryFooter()
                val recoveryDecor = requireNotNull(recoveryDialog().first.window).decorView
                assertEquals("Owned fixture dialog capture width", 360, recoveryDecor.width)
                assertEquals("Owned fixture dialog capture height", 480, recoveryDecor.height)
                captureRecovery("recovery-details")
                val close = requireNotNull(button(recoveryDialog().second, "Close"))
                focus(controller, close)
                awaitFrame(controller, "keyboard-focusable normal Close") {
                    button(recoveryDialog().second, "Close")?.let(::isFocused) == true
                }
                click(requireNotNull(button(recoveryDialog().second, "Close")))
                awaitFrame(controller, "ordinary recovery dialog close") { removeDialog("Integration cleanup") == null }
                controller.windowFocusChanged(true)
                awaitFrame(controller, "same Review control retains focus") {
                    button(activityNodes(controller), "Review cleanup")?.let { it == review && isFocused(it) } == true
                }
                assertEquals("Disclosure/Close must not retry or clear recovery", retainedRecovery, recovery.state.value)
                assertNoSideEffects()
                focus(controller, field())
                NoNativeLibrary.snapshot.set(null)
                try {
                    awaitFrame(controller, "failed refresh invalidates current-only guidance") {
                        activityNodes(controller).any { hasText(it, "Snapshot fixture is not installed") }
                    }
                    assertEquals("The retained current row still renders", 1, details().size)
                    assertFalse(activityNodes(controller).any { hasText(it, nextStep) })
                    assertNoSideEffects()
                } finally { NoNativeLibrary.snapshot.set(currentOnly) }
                awaitFrame(controller, "successful current read restores guidance") {
                    activityNodes(controller).any { hasText(it, nextStep) }
                }
                NoNativeLibrary.snapshot.set(JSONObject(currentOnly).apply {
                    getJSONArray("devices").getJSONObject(0).put("current", false)
                }.toString())
                awaitFrame(controller, "remote-only inventory does not offer current-only guidance") {
                    details().size == 1 && activityNodes(controller).none { hasText(it, nextStep) }
                }
                assertNoSideEffects()
                NoNativeLibrary.snapshot.set(initial)
                awaitFrame(controller, "restore original full inventory") { details().size == 11 }
                query("Retired tablet", 0)
                click(requireNotNull(button(activityNodes(controller), "Review cleanup")))
                awaitFrame(controller, "reopen recovery before owner replacement") {
                    removeDialog("Integration cleanup") != null
                }
                val oldSession = owner.snapshot().sessionGeneration
                NoNativeLibrary.snapshot.set(JSONObject(initial).put("local_public_key", "e".repeat(64)).toString())
                // Exercise the real owner/identity key with a synthetic bootstrap
                // result; no credential operation or JNI mutation is invoked.
                assertTrue(owner.submit(AccountOperation.Bootstrap) { Identity(true, "e".repeat(64)) })
                awaitFrame(controller, "replacement account has a fresh query") {
                    owner.snapshot().operation == null && owner.snapshot().sessionGeneration > oldSession &&
                        activityNodes(controller).any { it is EditText } &&
                        field().text.toString().isEmpty() && details().size == 11
                }
                assertEquals("e".repeat(64), requireNotNull(owner.snapshot().identity).publicId)
                assertNull("Recovery disclosure cannot cross account/session replacement", removeDialog("Integration cleanup"))
                assertVisibleSelection("b", false)
                assertNoSideEffects()
            }
        } finally { org.robolectric.RuntimeEnvironment.setFontScale(priorScale) }
    }

    @Test
    fun deviceDetailsOfferSendOnlyForAnotherDeviceWithoutOpeningAPicker() {
        val initial = JSONObject(snapshot()).put("devices", JSONArray().apply {
            put(JSONObject().put("id", "a".repeat(64)).put("name", "This phone")
                .put("platform", "android").put("current", true).put("revoked", false))
            put(JSONObject().put("id", "b".repeat(64)).put("name", "Other phone")
                .put("platform", "android").put("current", false).put("revoked", false))
        }).toString()
        fun details(nodes: List<View>, title: String) = nodes.singleOrNull {
            it.actionable && it.contentDescription != null && it.contentDescription == "Details for $title"
        }
        withDashboard(initial) { controller, _ ->
            // Fresh Activity startup requests notifications before any device action. Observe, do not consume or grant it.
            val activityShadow = shadowOf(controller.get())
            val startupIntent = requireNotNull(activityShadow.peekNextStartedActivity())
            assertEquals("android.content.pm.action.REQUEST_PERMISSIONS", startupIntent.action)
            assertEquals("org.robolectric.permissioncontroller", startupIntent.`package`)
            val startupIntentContents = startupIntent.toUri(0)
            val startupPermission = requireNotNull(activityShadow.lastRequestedPermission)
            assertEquals(1001, startupPermission.requestCode)
            val notificationPermission = arrayOf(android.Manifest.permission.POST_NOTIFICATIONS)
            assertArrayEquals(notificationPermission, startupPermission.requestedPermissions)
            fun assertNoNewActivity(phase: String) {
                assertSame("$phase must not start a picker or another activity", startupIntent,
                    activityShadow.peekNextStartedActivity())
                assertEquals("$phase must preserve the startup intent", startupIntentContents, startupIntent.toUri(0))
                assertSame("$phase must not request permissions again", startupPermission,
                    activityShadow.lastRequestedPermission)
                assertArrayEquals(notificationPermission, startupPermission.requestedPermissions)
            }
            awaitFrame(controller, "device disclosures") { details(activityNodes(controller), "This phone") != null }
            click(requireNotNull(details(activityNodes(controller), "This phone")))
            awaitFrame(controller, "current device details expanded") {
                details(activityNodes(controller), "This phone")?.nativeStateDescription == "Expanded"
            }
            assertNull(button(activityNodes(controller), "Send files"))
            assertNoNewActivity("Opening current device details")
            click(requireNotNull(details(activityNodes(controller), "This phone")))
            awaitFrame(controller, "current device details collapsed") {
                details(activityNodes(controller), "This phone")?.nativeStateDescription == "Collapsed"
            }
            click(requireNotNull(details(activityNodes(controller), "Other phone")))
            awaitFrame(controller, "other device contextual Send action") { button(activityNodes(controller), "Send files") != null }
            val send = requireNotNull(button(activityNodes(controller), "Send files"))
            val density = controller.get().resources.displayMetrics.density
            val viewport = ancestors(send).firstOrNull {
                it.isScroll
            }?.boundsInRoot
            fun finite(bounds: Rect): Boolean =
                listOf(bounds.left, bounds.top, bounds.right, bounds.bottom).all { it.isFinite() }
            fun inside(bounds: Rect): Boolean = viewport?.let {
                finite(it) && finite(bounds) && bounds.width > 0f && bounds.height > 0f &&
                    bounds.left >= it.left && bounds.top >= it.top &&
                    bounds.right <= it.right && bounds.bottom <= it.bottom
            } == true
            // Material may draw a 40dp container while retaining the required 48dp touch target.
            val visualLayout = Rect(send.positionInRoot.x, send.positionInRoot.y,
                send.positionInRoot.x + send.size.width, send.positionInRoot.y + send.size.height)
            val targetValid = density.isFinite() && density > 0f &&
                send.touchBoundsInRoot.width >= 48f * density && send.touchBoundsInRoot.height >= 48f * density &&
                inside(visualLayout) && inside(send.boundsInRoot) && inside(send.touchBoundsInRoot)
            var targetDiagnostic = ""
            var targetEvidenceFailure: Throwable? = null
            if (!targetValid) {
                try {
                    val decor = controller.get().window.decorView
                    val scrolling = activityNodes(controller).filter {
                        it.isScroll
                    }.take(4).joinToString("; ") {
                        val range = it.scrollRange
                        "viewport=${it.boundsInRoot},offset=${range.offset},max=${range.maximum}"
                    }
                    targetDiagnostic = "bounds=${send.boundsInRoot},window=${send.boundsInWindow}," +
                        "touch=${send.touchBoundsInRoot},position=${send.positionInRoot},size=${send.size}," +
                        "density=$density,ownViewport=$viewport,decor=${decor.width}x${decor.height},scroll=[$scrolling]"
                    println("Device Send target: $targetDiagnostic")
                    val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")
                    if (!captureDirectory.isNullOrBlank()) {
                        check(decor.width in 1..480 && decor.height in 1..800)
                        val image = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                            android.graphics.Bitmap.Config.ARGB_8888)
                        try {
                            decor.draw(android.graphics.Canvas(image))
                            val directory = java.io.File(captureDirectory).toPath()
                            check(java.nio.file.Files.isDirectory(directory))
                            val output = directory.resolve("device-send-target-failure-480x800.png")
                            java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                                java.nio.file.StandardOpenOption.WRITE).use {
                                check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                            }
                            println("Owned Device Send target PNG: $output")
                        } finally { image.recycle() }
                    }
                } catch (failure: Throwable) { targetEvidenceFailure = failure }
            }
            try { assertTrue("Send retains a fully visible 48dp touch target: $targetDiagnostic", targetValid) }
            catch (failure: Throwable) { targetEvidenceFailure?.let(failure::addSuppressed); throw failure }
            awaitFrame(controller, "current snapshot enables device Send before keyboard activation") {
                button(activityNodes(controller), "Send files")?.let {
                    it.isEnabled
                } == true
            }
            focus(controller, requireNotNull(button(activityNodes(controller), "Send files")))
            assertTrue(isFocused(requireNotNull(button(activityNodes(controller), "Send files"))))
            assertNoNewActivity("Opening other device details and focusing Send")
            assertTrue("Opening details must not send an offer or mutate a device", NoNativeLibrary.requests.isEmpty())
            // This fixture has no legitimate transfer foreground owner. Exercise rejection, not a forged ready route.
            assertNull(com.smallthingz.centeral.transfer.FileTransferRuntime.get(controller.get()).snapshot().transfer?.owner)
            click(requireNotNull(button(activityNodes(controller), "Send files")))
            awaitFrame(controller, "unavailable transfer owner rejected without leaving Devices") {
                activityNodes(controller).any { hasText(it,
                    "This device or file sending is not ready. Refresh Devices before trying again.") }
            }
            assertNotNull(details(activityNodes(controller), "Other phone"))
            assertNoNewActivity("Rejected Send")
            assertTrue("Rejected Send must not send an offer", NoNativeLibrary.requests.isEmpty())
        }
    }

    @Test
    fun connectionRowFocusSurvivesSnapshotChangesAndClearsWhenRemoved() =
        withDashboard(snapshot(people = listOf("b", "c"), peopleStatuses = mapOf("b" to "connected", "c" to "pending_outgoing"))) { controller, owner ->
            openPeople(controller)
            awaitRows(controller, "Details", listOf("Connection b", "Connection c"))
            val original = rowButtons(controller, "Details").first()
            assertTrue("Accepted relationship is saved, not live presence", hasText(original, "Connection saved"))
            assertFalse(hasText(original, "Connected"))
            assertTrue(activityNodes(controller).any { hasText(it, "Waiting for approval") })
            focus(controller, original)

            NoNativeLibrary.snapshot.set(snapshot(people = listOf("a", "b", "c"), peopleStatuses = mapOf("a" to "pending_incoming", "b" to "connected", "c" to "blocked")))
            awaitRows(controller, "Details", listOf("Connection a", "Connection b", "Connection c"))
            assertFocusedRow(controller, "Details", 1, original)
            assertTrue(activityNodes(controller).any { hasText(it, "Connection request received") })
            assertTrue(activityNodes(controller).any { hasText(it, "Connection blocked") })

            NoNativeLibrary.snapshot.set(snapshot(people = listOf("b", "c"), peopleStatuses = mapOf("b" to "connected", "c" to "future_state")))
            awaitRows(controller, "Details", listOf("Connection b", "Connection c"))
            assertFalse(activityNodes(controller).any { hasText(it, "Connection a") })
            assertFocusedRow(controller, "Details", 0, original)
            assertTrue(activityNodes(controller).any { hasText(it, "Connection status unavailable") })

            assertStaysAttached(original) {
                for (order in listOf(listOf("c", "b"), listOf("b", "c"))) {
                    NoNativeLibrary.snapshot.set(snapshot(people = order,
                        peopleStatuses = mapOf("b" to "connected", "c" to "future_state")))
                    awaitRows(controller, "Details", order.map { "Connection $it" })
                    assertFocusedRow(controller, "Details", order.indexOf("b"), original)
                }
            }

            click(requireNotNull(rowButtons(controller, "Details").singleOrNull(::isFocused)))
            awaitFrame(controller, "selected person detail surface") {
                removeDialog("Configured sharing")?.second?.let { detail ->
                    detail.any { hasText(it, "Connection b") } && button(detail, "Remove connection…") != null
                } == true
            }
            assertTrue(NoNativeLibrary.requests.isEmpty())
            val detail = requireNotNull(removeDialog("Configured sharing")).second
            assertTrue(detail.any { hasText(it, "Connection saved") })
            assertFalse(detail.any { hasText(it, "Connected") })
            click(requireNotNull(button(detail, "Remove connection…")))
            awaitFrame(controller, "same connection confirmation without stacked person dialog") {
                removeDialog("Configured sharing") == null &&
                removeDialog()?.second?.any { hasText(it, "Account ID\n" + publicId("b")) } == true
            }
            val confirmation = requireNotNull(removeDialog())
            assertTrue("A real connection name remains visible",
                confirmation.second.any { hasText(it, "Connection b") })
            assertFalse(confirmation.second.any { hasText(it, "Account ID\n" + publicId("a")) })
            assertTrue(NoNativeLibrary.requests.isEmpty())
            click(requireNotNull(button(confirmation.second, "Cancel")))
            var returnedClose: View? = null
            awaitFrame(controller, "returned person b sheet accepts its visible Close action") {
                val (dialog, rows) = removeDialog("Configured sharing") ?: return@awaitFrame false
                val close = button(rows, "Close") ?: return@awaitFrame false
                val ready = removeDialog() == null && rows.any { hasText(it, "Connection b") } &&
                    close.rootView === dialog.window?.decorView && close.isAttachedToWindow && close.isShown &&
                    close.isEnabled && close.hasOnClickListeners() && close.boundsInRoot.height > 0f &&
                    ancestors(close).filterIsInstance<NativeSurfaceInputAdmission>().all { it.admitsSurfaceInput(close) }
                if (ready) returnedClose = close
                ready
            }
            click(requireNotNull(returnedClose))
            awaitFrame(controller, "detail dismissal restores the original person focus") {
                removeDialog("Configured sharing") == null && rowButtons(controller, "Details").any {
                    it == original && isFocused(it)
                }
            }

            val restored = rowButtons(controller, "Details").first()
            focus(controller, restored)
            NoNativeLibrary.snapshot.set(snapshot(people = listOf("c")))
            awaitRows(controller, "Details", listOf("Connection c"))
            assertFalse(activityNodes(controller).any { hasText(it, "Connection b") })
            assertFalse("Removing the focused entity must not focus its replacement",
                rowButtons(controller, "Details").any(::isFocused))
            assertFalse("Removed entity's semantic node must be retired",
                rowButtons(controller, "Details").any { it == restored })
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
        }

    @Test
    fun expandedPersonIdentityShowsKeyboardFocusWithoutAddingAnActionOrMovingText() =
        withDashboard(snapshot(people = listOf("b"))) { controller, owner ->
            openPeople(controller)
            awaitRows(controller, "Details", listOf("Connection b"))
            click(rowButtons(controller, "Details").single())
            awaitFrame(controller, "person details") { removeDialog("Configured sharing") != null }
            fun shown() = requireNotNull(removeDialog("Configured sharing"))
            fun identity() = shown().second.single { hasText(it, publicId("b")) }
            fun dispatchTab(shift: Boolean = false) =
                dispatchWindowTab(requireNotNull(shown().first.window).decorView, shift)
            fun visibleIdentityBounds(): Rect? {
                val node = identity()
                val bounds = node.boundsInWindow
                val window = requireNotNull(shown().first.window).decorView.boundsInWindow
                return bounds.takeIf {
                    node.isAttachedToWindow && it.width > 0f && it.height > 0f && it == node.boundsInRoot &&
                        it.left >= window.left && it.top >= window.top && it.right <= window.right && it.bottom <= window.bottom
                }
            }
            fun outlinePixels(): List<Int>? {
                val decor = requireNotNull(shown().first.window).decorView
                val bounds = visibleIdentityBounds() ?: return null
                val origin = decor.positionInRoot
                val density = controller.get().resources.displayMetrics.density
                // Sample the straight left border, outside the selectable text's fixed padding.
                val x = (bounds.left - origin.x + density).toInt()
                val image = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                    android.graphics.Bitmap.Config.ARGB_8888)
                return try {
                    decor.draw(android.graphics.Canvas(image))
                    listOf(0.25f, 0.5f, 0.75f).map { fraction ->
                        image.getPixel(x, (bounds.top - origin.y + bounds.height * fraction).toInt())
                    }
                } finally { image.recycle() }
            }
            val focusColor = ReflectionHelpers.getField<CenteralNativeUi>(controller.get(), "ui").environment.palette.primary
            fun showsOutline(expected: Boolean) = outlinePixels()?.let { pixels -> pixels.all { it == focusColor } == expected } == true
            click(requireNotNull(button(shown().second, "Identity details")))
            awaitFrame(controller, "full selectable identity") {
                shown().second.any { hasText(it, publicId("b")) }
            }
            val toggle = requireNotNull(button(shown().second, "Hide identity"))
            val dialogDecor = requireNotNull(shown().first.window).decorView
            awaitFrame(controller, "attached person detail input window") {
                dialogDecor.isAttachedToWindow && dialogDecor.isLaidOut && dialogDecor.windowToken != null
            }
            if (!dialogDecor.hasWindowFocus()) {
                val root = requireNotNull(dialogDecor.parent)
                check(root.javaClass.name == "android.view.ViewRootImpl")
                Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(root).callWindowFocusChanged(true)
            }
            awaitFrame(controller, "person detail window receives keyboard events") {
                dialogDecor.hasWindowFocus() && toggle.hasWindowFocus()
            }
            focus(controller, toggle)
            var previous: Rect? = null
            var stableFrames = 0
            awaitFrame(controller, "identity and footer visible in the settled person sheet") {
                val bounds = visibleIdentityBounds()
                val close = requireNotNull(button(shown().second, "Close"))
                stableFrames = if (bounds != null && bounds == previous && close.height > 0 &&
                    close.boundsInRoot == close.boundsInWindow) stableFrames + 1 else 0
                previous = bounds
                stableFrames >= 3 && toggle.isFocused
            }
            val beforeBounds = identity().boundsInWindow
            assertTrue(showsOutline(false))
            assertFalse(identity().hasOnClickListeners())
            assertTrue(identity() is TextView && (identity() as TextView).isTextSelectable)
            dispatchTab()
            awaitFrame(controller, "visible account ID keyboard focus") { identity().isFocused && showsOutline(true) }
            assertEquals("Focus indication must not shift or rewrap identity text", beforeBounds, identity().boundsInWindow)
            assertFalse(requireNotNull(button(shown().second, "Hide identity")).let(::isFocused))
            assertFalse(requireNotNull(button(shown().second, "Remove connection…")).let(::isFocused))
            dispatchTab()
            awaitFrame(controller, "next Tab reaches existing removal action once") {
                button(shown().second, "Remove connection…")?.let(::isFocused) == true && showsOutline(false)
            }
            dispatchTab(shift = true)
            awaitFrame(controller, "Shift-Tab returns to visible identity focus") { identity().isFocused && showsOutline(true) }
            dispatchTab(shift = true)
            awaitFrame(controller, "previous Tab reaches existing identity toggle once") {
                button(shown().second, "Hide identity")?.let(::isFocused) == true && showsOutline(false)
            }
            click(requireNotNull(button(shown().second, "Hide identity")))
            awaitFrame(controller, "identity collapsed") { shown().second.none { hasText(it, publicId("b")) } }
            click(requireNotNull(button(shown().second, "Identity details")))
            awaitFrame(controller, "identity reopens without stale focus") {
                shown().second.any { hasText(it, publicId("b")) } && showsOutline(false)
            }
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
            click(requireNotNull(button(shown().second, "Close")))
            awaitFrame(controller, "ordinary person dialog close") { removeDialog("Configured sharing") == null }
        }

    @Test
    fun requestRowFocusKeepsTheSameActivationTargetAcrossSnapshotChanges() =
        withDashboard(snapshot(requests = listOf("b", "c"))) { controller, owner ->
            openPeople(controller)
            awaitRows(controller, "Accept", listOf("Request b", "Request c"))
            val original = rowButtons(controller, "Accept").first()
            focus(controller, original)

            NoNativeLibrary.snapshot.set(snapshot(requests = listOf("a", "b", "c")))
            awaitRows(controller, "Accept", listOf("Request a", "Request b", "Request c"))
            assertFocusedRow(controller, "Accept", 1, original)

            NoNativeLibrary.snapshot.set(snapshot(requests = listOf("b", "c")))
            awaitRows(controller, "Accept", listOf("Request b", "Request c"))
            assertFalse(activityNodes(controller).any { hasText(it, "Request a") })
            assertFocusedRow(controller, "Accept", 0, original)

            assertStaysAttached(original) {
                for (order in listOf(listOf("c", "b"), listOf("b", "c"))) {
                    NoNativeLibrary.snapshot.set(snapshot(requests = order))
                    awaitRows(controller, "Accept", order.map { "Request $it" })
                    assertFocusedRow(controller, "Accept", order.indexOf("b"), original)
                }
            }

            val focused = rowButtons(controller, "Accept").single(::isFocused)
            assertTrue(focused.isEnabled)
            click(focused)
            awaitFrame(controller, "same request dispatched and completed") {
                NoNativeLibrary.requests.size == 1 && owner.snapshot().dashboard.operation == null
            }
            val request = JSONObject(NoNativeLibrary.requests.single())
            assertEquals("respond_to_connection", request.getString("operation"))
            assertEquals("request-b", request.getString("request_id"))
            assertTrue(request.getBoolean("accept"))
            assertEquals("Only one explicit response must be dispatched", 1, NoNativeLibrary.requests.size)
        }


    @Test
    fun staleAcceptCallbackShowsFeedbackWithoutSendingAndFreshExplicitRetrySucceeds() =
        withDashboard(snapshot(requests = listOf("b"))) { controller, owner ->
            openPeople(controller)
            awaitRows(controller, "Accept", listOf("Request b"))
            val identity = requireNotNull(owner.snapshot().identity)
            val ui = ReflectionHelpers.getField<Map<Any, Long>>(owner, "dashboardViews").keys.single()
            assertTrue(owner.submitDashboard(identity, ui, DashboardRequest.Mutation) {
                error("Earlier request failed")
            })
            awaitFrame(controller, "earlier failure and freshly enabled request") {
                owner.snapshot().dashboard.operation == null &&
                    activityNodes(controller).any { hasText(it, "Earlier request failed") } &&
                    rowButtons(controller, "Accept").singleOrNull()?.let {
                        it.isEnabled
                    } == true
            }
            val original = rowButtons(controller, "Accept").single()
            val staleClick = capturedClick(controller, original)
            val rendered = ReflectionHelpers.getField<Map<Any, DashboardSnapshot<*>>>(owner, "dashboardSnapshots").getValue(ui)
            assertTrue(owner.requestResponsesReady(identity, ui, rendered))
            val preservedFeedback = owner.snapshot().dashboard
            // A real accepted read retires the rendered ticket, even with identical rows.
            val readOwner = SupervisorJob()
            val replacementRead = CoroutineScope(readOwner + Dispatchers.Default).async {
                withTimeout(3_000) {
                    owner.readDashboardSnapshot(identity, ui, JSONObject::incomingRequestRows) {
                        JSONObject(checkNotNull(NoNativeLibrary.snapshot.get()))
                    }
                }
            }
            var readFailure: Throwable? = null
            val replacement = try {
                // Pump Main while another read may hold admission awaiting its Main continuation.
                awaitFrame(controller, "controlled replacement snapshot completed") { replacementRead.isCompleted }
                runBlocking { replacementRead.await() }!!.getOrThrow()
            } catch (failure: Throwable) {
                readFailure = failure
                throw failure
            } finally {
                readOwner.cancel()
                try {
                    runBlocking { withTimeout(3_000) { readOwner.join() } }
                } catch (cleanupFailure: Throwable) {
                    readFailure?.addSuppressed(cleanupFailure) ?: throw cleanupFailure
                }
            }
            assertNotSame(rendered, replacement)
            assertFalse(owner.requestResponsesReady(identity, ui, rendered))
            staleClick()
            assertTrue("Rejected callback must not invoke JNI", NoNativeLibrary.requests.isEmpty())
            assertEquals("Admission feedback must not replace an earlier operation failure",
                preservedFeedback, owner.snapshot().dashboard)
            val feedback = "This response was not sent. Requests changed or the account is busy. Wait for the list to refresh, then try again."
            awaitFrame(controller, "visible stale-response feedback") {
                activityNodes(controller).any { hasText(it, feedback) && it.boundsInRoot.height > 0f } &&
                    activityNodes(controller).any { hasText(it, "Earlier request failed") }
            }
            assertTrue("Refreshing must not retry the rejected action", NoNativeLibrary.requests.isEmpty())
            awaitFrame(controller, "fresh request ready for an explicit retry") {
                rowButtons(controller, "Accept").singleOrNull()?.let {
                    it.isEnabled
                } == true
            }
            click(rowButtons(controller, "Accept").single())
            awaitFrame(controller, "one explicit fresh response and admission feedback cleared") {
                NoNativeLibrary.requests.size == 1 && owner.snapshot().dashboard.operation == null &&
                    activityNodes(controller).none { hasText(it, feedback) }
            }
            val request = JSONObject(NoNativeLibrary.requests.single())
            assertEquals("respond_to_connection", request.getString("operation"))
            assertEquals("request-b", request.getString("request_id"))
            assertTrue(request.getBoolean("accept"))
        }

    @Test
    fun outgoingRequestCancelRequiresConfirmationAndDispatchesOneDisconnect() =
        withDashboard(snapshot(outgoing = listOf("pending-b" to "b"))) { controller, owner ->
            openPeople(controller)
            awaitFrame(controller, "pending row has an enabled Cancel request") {
                rowButtons(controller, "Cancel request").singleOrNull()?.let {
                    it.isEnabled
                } == true
            }
            click(rowButtons(controller, "Cancel request").single())
            awaitFrame(controller, "outgoing request confirmation") {
                removeDialog("Cancel connection request?") != null
            }
            val first = requireNotNull(removeDialog("Cancel connection request?"))
            assertTrue(first.second.any { hasText(it, "Account ID\n" + publicId("b")) })
            val fallbackName = publicId("b").chunked(8).joinToString("\u200B")
            assertFalse("The labelled account ID must not be repeated as a fallback name",
                first.second.any { hasText(it, fallbackName) || hasText(it, publicId("b")) })
            assertFalse(first.second.any { hasText(it, "Remove connection?") })
            assertTrue(NoNativeLibrary.requests.isEmpty())
            click(requireNotNull(button(first.second, "Keep request")))
            awaitFrame(controller, "Keep request dismisses without mutation") {
                removeDialog("Cancel connection request?") == null
            }
            assertTrue(NoNativeLibrary.requests.isEmpty())
            click(rowButtons(controller, "Cancel request").single())
            awaitFrame(controller, "fresh outgoing cancellation consent") {
                removeDialog("Cancel connection request?") != null
            }
            val confirm = requireNotNull(button(requireNotNull(removeDialog("Cancel connection request?")).second, "Cancel request"))
            val retained = capturedClick(controller, confirm)
            click(confirm)
            retained()
            awaitFrame(controller, "one normal disconnect completed") {
                NoNativeLibrary.requests.size == 1 && owner.snapshot().dashboard.operation == null
            }
            val request = JSONObject(NoNativeLibrary.requests.single())
            assertEquals("disconnect", request.getString("operation"))
            assertEquals(publicId("b"), request.getString("public_key"))
            assertFalse("Normal disconnect has no invented request-id API", request.has("request_id"))
            assertEquals(1, NoNativeLibrary.requests.size)
        }

    @Test
    fun outgoingCancellationDialogRejectsReplacedPendingOrNowConnectedTarget() {
        val original = snapshot(outgoing = listOf("pending-b" to "b"))
        withDashboard(original) { controller, owner ->
            openPeople(controller)
            val replacements = listOf(snapshot(outgoing = listOf("replacement-b" to "b")), snapshot(people = listOf("b")))
            for ((index, replacement) in replacements.withIndex()) {
                if (index > 0) {
                    val review = requireNotNull(removeDialog("Cancel connection request?"))
                    click(requireNotNull(button(review.second, "Keep request")))
                    NoNativeLibrary.snapshot.set(snapshot())
                    awaitFrame(controller, "previous review and outgoing row have retired") {
                        removeDialog("Cancel connection request?") == null && rowButtons(controller, "Cancel request").isEmpty()
                    }
                    NoNativeLibrary.snapshot.set(original)
                }
                awaitFrame(controller, "original outgoing cancellation control") {
                    rowButtons(controller, "Cancel request").size == 1
                }
                click(rowButtons(controller, "Cancel request").single())
                awaitFrame(controller, "original request consent") {
                    removeDialog("Cancel connection request?") != null
                }
                val oldConfirm = requireNotNull(button(requireNotNull(removeDialog("Cancel connection request?")).second, "Cancel request"))
                val queued = capturedClick(controller, oldConfirm)
                NoNativeLibrary.snapshot.set(replacement)
                awaitFrame(controller, "stale pending consent disabled after fresh snapshot") {
                    removeDialog("Cancel connection request?")?.second?.let { all ->
                        button(all, "Cancel request")?.isEnabled == false &&
                            all.any { hasText(it, "This request is no longer pending. Close this dialog and refresh.") }
                    } == true
                }
                // Even an already queued click from the formerly enabled button revalidates.
                queued()
                assertNull(owner.snapshot().dashboard.operation)
                assertTrue(NoNativeLibrary.requests.isEmpty())
            }
        }
    }

    @Test
    @Config(qualifiers = "w360dp-h480dp-mdpi")
    fun personMembershipScrollSurvivesActivityRecreation() = verifyPeopleDetailScroll(person = true)

    @Test
    @Config(qualifiers = "w360dp-h480dp-mdpi")
    fun groupResourceScrollSurvivesActivityRecreation() = verifyPeopleDetailScroll(person = false)

    private fun verifyPeopleDetailScroll(person: Boolean) {
        val groups = JSONArray()
        for (index in 0 until 10) {
            val resources = JSONArray()
            if (index == 0) repeat(10) { resource ->
                resources.put(JSONObject().put("app_id", "com.example.folder").put("resource_id", "Folder $resource"))
            }
            groups.put(JSONObject().put("id", index.toString(16).padStart(64, '0')).put("name", "Team $index")
                .put("members", JSONArray().put(JSONObject().put("public_key", publicId("b")).put("role", "member")))
                .put("resources", resources))
        }
        val initial = JSONObject(snapshot(people = listOf("b"))).put("groups", groups)
        withDashboard(initial.toString()) { controller, owner ->
            val title = if (person) "Connection details" else "Group details"
            val marker = if (person) "Configured sharing" else "Shared resources"
            val description = if (person) "View Connection b" else "View details for Team 0"
            fun viewport(): NativeVerticalViewport? = removeDialog(title)?.second
                ?.filterIsInstance<ParagraphView>()?.singleOrNull { it.getText() == marker }
                ?.let { ancestors(it).filterIsInstance<NativeVerticalViewport>().firstOrNull() }

            openPeople(controller)
            awaitFrame(controller, "requested People Details row") {
                rowButtons(controller, "Details").any { it.contentDescription == description }
            }
            click(rowButtons(controller, "Details").single { it.contentDescription == description })
            awaitFrame(controller, "measured scrollable $title") {
                viewport()?.state?.let { it.viewportSize > 0 && it.maxValue >= 240 } == true
            }
            val oldViewport = requireNotNull(viewport())
            val savedY = 137
            oldViewport.state.scrollBy((savedY - oldViewport.state.value).toFloat())
            awaitFrame(controller, "scroll $title before recreation") { oldViewport.state.value == savedY }

            val oldActivity = controller.get()
            val oldDecor = oldActivity.window.decorView
            val oldDialog = requireNotNull(removeDialog(title)).first
            val oldUi = ReflectionHelpers.getField<CenteralNativeUi>(oldActivity, "ui")
            recreateDashboard(controller)
            assertNotSame(oldActivity, controller.get())
            assertEquals(androidx.lifecycle.Lifecycle.State.DESTROYED, oldActivity.lifecycle.currentState)
            assertFalse(oldDecor.isAttachedToWindow)
            assertFalse(oldDialog.isShowing)
            assertFalse(oldViewport.isAttachedToWindow)
            awaitFrame(controller, "retired window and restored $title at its saved position") {
                val oldJob = oldUi.scope.coroutineContext.job
                val current = viewport()
                oldJob.isCancelled && oldJob.isCompleted && current != null && current !== oldViewport &&
                    current.isAttachedToWindow && current.state.viewportSize > 0 && current.state.value == savedY
            }
            val restored = requireNotNull(viewport())
            restored.state.scrollBy(37f)
            groups.getJSONObject(0).put("name", "Renamed team")
            NoNativeLibrary.snapshot.set(initial.toString())
            awaitFrame(controller, "same detail after a fresh snapshot") {
                removeDialog(title)?.second?.any { hasText(it, "Renamed team") } == true
            }
            assertSame(restored, viewport())
            assertEquals("A later bind must preserve the reader's new position", savedY + 37, restored.state.value)
            assertNull(owner.snapshot().dashboard.operation)
            assertTrue(NoNativeLibrary.requests.isEmpty())
        }
    }

    @Test
    @Config(qualifiers = "w320dp-h480dp-mdpi")
    fun groupDetailsShowsExactPublicFieldsWithoutMutationAndDropsRemovedGroup() {
        val groupId = "a1".repeat(32)
        val memberId = "b2".repeat(32)
        val appId = "com.example.public.group"
        val resourceId = "public-resource/" + "c3".repeat(80)
        val group = JSONObject().put("id", groupId).put("name", "Shared project").put("created_at", 1)
            .put("members", JSONArray()
                .put(JSONObject().put("public_key", publicId("f")).put("role", "admin"))
                .put(JSONObject().put("public_key", memberId).put("role", "spectator")))
            .put("resources", JSONArray().put(JSONObject().put("app_id", appId).put("resource_id", resourceId)))
        val initial = JSONObject(snapshot()).put("groups", JSONArray().put(group)).toString()
        withDashboard(initial) { controller, owner ->
            openPeople(controller)
            assertEquals("Measured minimum-layout fixture width", 320, controller.get().window.decorView.measuredWidth)
            assertEquals("Measured minimum-layout fixture height", 480, controller.get().window.decorView.measuredHeight)
            awaitFrame(controller, "read-only group Details action") {
                rowButtons(controller, "Details").size == 1
            }
            val action = rowButtons(controller, "Details").single()
            assertEquals("View details for Shared project", action.contentDescription)
            click(action)
            awaitFrame(controller, "current group details") { removeDialog("Group details") != null }
            val detail = requireNotNull(removeDialog("Group details")).second
            val resourceText = "App ID\n$appId\nResource ID\n$resourceId"
            for (text in listOf(groupId, publicId("f"), memberId, resourceText, "Admin", "Spectator")) {
                assertTrue("Complete public field remains visible in semantics: $text", detail.any { hasText(it, text) })
            }
            for (text in listOf(groupId, memberId, resourceText)) {
                val node = detail.first { hasText(it, text) && hasTextLayout(it) }
                val layout = textGeometry(node)
                assertEquals("Selectable text retains the exact raw public value", text, layout.source)
                assertFalse("Long public identifiers must not overflow horizontally", layout.didOverflowWidth)
                assertTrue("Long public identifiers must wrap", layout.lineCount > 1)
            }
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
            click(requireNotNull(button(detail, "Close")))
            awaitFrame(controller, "ordinary Details dismissal") { removeDialog("Group details") == null }
            assertTrue(NoNativeLibrary.requests.isEmpty())

            click(rowButtons(controller, "Details").single())
            awaitFrame(controller, "reopened group details") { removeDialog("Group details") != null }
            NoNativeLibrary.snapshot.set(snapshot())
            awaitFrame(controller, "removed group no longer exposes cached public fields") {
                removeDialog("Group details")?.second?.let { nodes ->
                    nodes.any { hasText(it, "This group is no longer available in the current account view.") } &&
                        nodes.none { hasText(it, groupId) || hasText(it, memberId) || hasText(it, resourceText) }
                } == true
            }
            click(requireNotNull(button(requireNotNull(removeDialog("Group details")).second, "Close")))
            awaitFrame(controller, "missing group Details dismissal") { removeDialog("Group details") == null }
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
        }
    }

    @Test
    @Config(sdk = [28, 35])
    fun appResourcesStaySubordinateAndFollowTheirCurrentRegistration() = verifyAppResources(recreateExpanded = false)

    @Test
    @Config(sdk = [28, 35])
    fun appResourceExpansionSurvivesVisibleAndHiddenActivityRecreation() {
        check(!mainSyncNaturalFrames)
        mainSyncNaturalFrames = true
        try {
            verifyAppResources(recreateExpanded = true)
        } finally {
            mainSyncNaturalFrames = false
        }
    }

    private fun verifyAppResources(recreateExpanded: Boolean) {
        val alpha = "fixture.alpha"
        val beta = "fixture.beta"
        val firstId = "resource-alpha-" + "a".repeat(64)
        val secondId = "resource-alpha-" + "b".repeat(64)
        val betaId = "resource-beta-" + "c".repeat(64)
        fun appSnapshot(includeAlpha: Boolean = true, alphaResourceName: String = "Alpha files"): String = JSONObject(snapshot()).apply {
            put("apps", JSONArray().apply {
                if (includeAlpha) put(JSONObject().put("id", alpha).put("display_name", "Alpha integration"))
                put(JSONObject().put("id", beta).put("display_name", "Beta integration"))
            })
            put("resources", JSONArray().apply {
                fun resource(app: String, id: String, name: String) = JSONObject()
                    .put("key", JSONObject().put("app_id", app).put("resource_id", id))
                    .put("display_name", name).put("kind", "key_value")
                if (includeAlpha) {
                    put(resource(alpha, firstId, alphaResourceName))
                    put(resource(alpha, secondId, "Alpha manifest"))
                }
                put(resource(beta, betaId, "Beta data"))
            })
        }.toString()
        fun detailsAction(nodes: List<View>, title: String): View? = nodes.singleOrNull {
            it.actionable && it.contentDescription != null && it.contentDescription == "Details for $title"
        }
        withDashboard(appSnapshot()) { controller, owner ->
            fun awaitRegistrations() {
                // Wait for current registration controls, never for the expansion under test.
                awaitFrame(controller, "current Alpha and Beta registration controls") {
                    listOf("Alpha integration", "Beta integration").all { title ->
                        detailsAction(activityNodes(controller), title)?.let {
                            it.isAttachedToWindow && it.isShown && it.isLaidOut && !it.isLayoutRequested
                        } == true
                    }
                }
            }
            fun reveal(node: View) {
                awaitFrame(controller, "measured saved-app control or resource") {
                    node.isLaidOut && !node.isLayoutRequested && node.width > 0 && node.height > 0
                }
                node.requestRectangleOnScreen(android.graphics.Rect(0, 0, node.width, node.height), true)
                awaitFrame(controller, "complete saved-app control or resource in the current window") {
                    node.isShown && node.nativeLocalFullyVisibleIn(controller.get().window.decorView)
                }
            }
            if (recreateExpanded) openMeasuredPrimary(controller, "Apps") else openPrimary(controller, "Apps")
            awaitRegistrations()
            assertFalse(activityNodes(controller).any { hasText(it, "Alpha files") || hasText(it, "Beta data") })
            val toggle = requireNotNull(detailsAction(activityNodes(controller), "Alpha integration"))
            reveal(toggle)
            assertEquals("Collapsed", toggle.nativeStateDescription)
            assertTrue("Details retains a 48dp visible target in the mdpi fixture", toggle.boundsInRoot.height >= 48f)
            assertTrue(activityNodes(controller).any { hasText(it, "1 resource") })
            assertFalse(activityNodes(controller).any { hasText(it, "Remove saved integration data…") })
            focus(controller, toggle)
            click(toggle)
            awaitFrame(controller, "only Alpha resource names and full selectable identities expanded") {
                detailsAction(activityNodes(controller), "Alpha integration") != null &&
                    activityNodes(controller).any { hasText(it, firstId) }
            }
            val expanded = requireNotNull(detailsAction(activityNodes(controller), "Alpha integration"))
            assertEquals(toggle, expanded)
            assertTrue(isFocused(expanded))
            assertEquals("Expanded", expanded.nativeStateDescription)
            assertTrue(activityNodes(controller).any { hasText(it, secondId) })
            assertTrue(activityNodes(controller).any { hasText(it, alpha) })
            val remove = requireNotNull(button(activityNodes(controller), "Remove saved integration data…"))
            if (!recreateExpanded) {
                val palette = ReflectionHelpers.getField<CenteralNativeUi>(controller.get(), "ui").environment.palette
                assertTrue("Fixture must distinguish removal from ordinary actions", palette.error != palette.primary)
                awaitFrame(controller, "only the enabled removal action publishes error ink") {
                    remove === button(activityNodes(controller), "Remove saved integration data…") && remove.isEnabled &&
                        ReflectionHelpers.getField<Int>(remove, "displayedInk") == palette.error &&
                        ReflectionHelpers.getField<Int>(expanded, "displayedInk") == palette.primary
                }
            }
            assertFalse(activityNodes(controller).any { hasText(it, betaId) || hasText(it, "Beta data") })
            val identity = activityNodes(controller).first { hasText(it, firstId) && hasTextLayout(it) }
            val measured = textGeometry(identity)
            assertEquals(firstId, measured.source)
            assertFalse(measured.didOverflowWidth)
            if (recreateExpanded) {
                for (hideApps in listOf(false, true)) {
                    if (hideApps) openMeasuredPrimary(controller, "People")
                    // The second hidden recreation saves a dashboard whose Apps page has never bound.
                    repeat(if (hideApps) 2 else 1) {
                        if (hideApps) awaitFrame(controller, "People route keeps Apps unbound") {
                            button(activityNodes(controller), "Connect another account") != null &&
                                detailsAction(activityNodes(controller), "Alpha integration") == null
                        }
                        recreateDashboard(controller)
                    }
                    if (hideApps) openMeasuredPrimary(controller, "Apps")
                    awaitRegistrations()
                    val restored = requireNotNull(detailsAction(activityNodes(controller), "Alpha integration"))
                    assertNotSame(toggle, restored)
                    assertEquals("Activity recreation must retain the chosen Apps disclosure", "Expanded",
                        restored.nativeStateDescription)
                    assertEquals("Collapsed", requireNotNull(detailsAction(activityNodes(controller), "Beta integration"))
                        .nativeStateDescription)
                    assertTrue(activityNodes(controller).any { hasText(it, secondId) })
                    assertFalse(activityNodes(controller).any { hasText(it, betaId) || hasText(it, "Beta data") })
                    val restoredIdentity = activityNodes(controller).first { hasText(it, firstId) && hasTextLayout(it) }
                    assertNotSame(identity, restoredIdentity)
                    reveal(restored)
                    reveal(restoredIdentity)
                }
            }
            val collapse = requireNotNull(detailsAction(activityNodes(controller), "Alpha integration"))
            reveal(collapse)
            click(collapse)
            awaitFrame(controller, "resource details collapse without changing saved data") {
                detailsAction(activityNodes(controller), "Alpha integration") != null &&
                    activityNodes(controller).none { hasText(it, firstId) }
            }
            recreateDashboard(controller)
            awaitRegistrations()
            for (title in listOf("Alpha integration", "Beta integration")) {
                assertEquals("Explicitly collapsed details must stay collapsed", "Collapsed",
                    requireNotNull(detailsAction(activityNodes(controller), title)).nativeStateDescription)
            }
            assertFalse(activityNodes(controller).any { hasText(it, firstId) || hasText(it, betaId) })
            click(requireNotNull(detailsAction(activityNodes(controller), "Alpha integration")))
            awaitFrame(controller, "Alpha details reopened") { activityNodes(controller).any { hasText(it, firstId) } }
            NoNativeLibrary.snapshot.set(appSnapshot(includeAlpha = false))
            awaitFrame(controller, "removed app cannot leave details attached to another app") {
                activityNodes(controller).none { hasText(it, "Alpha integration") || hasText(it, firstId) || hasText(it, secondId) } &&
                    detailsAction(activityNodes(controller), "Beta integration") != null
            }
            assertFalse(activityNodes(controller).any { hasText(it, betaId) })
            recreateDashboard(controller)
            awaitFrame(controller, "replacement dashboard observes the removed registration") {
                detailsAction(activityNodes(controller), "Beta integration") != null &&
                    detailsAction(activityNodes(controller), "Alpha integration") == null
            }
            NoNativeLibrary.snapshot.set(appSnapshot(alphaResourceName = "Current Alpha files"))
            awaitRegistrations()
            for (title in listOf("Alpha integration", "Beta integration")) {
                assertEquals("A removed registration must not recover stale expansion", "Collapsed",
                    requireNotNull(detailsAction(activityNodes(controller), title)).nativeStateDescription)
            }
            assertFalse(activityNodes(controller).any { hasText(it, firstId) || hasText(it, betaId) })
            val readded = requireNotNull(detailsAction(activityNodes(controller), "Alpha integration"))
            reveal(readded)
            click(readded)
            awaitFrame(controller, "readded registration shows its current synthetic resource") {
                activityNodes(controller).any { hasText(it, "Current Alpha files") }
            }
            reveal(activityNodes(controller).first { hasText(it, "Current Alpha files") && hasTextLayout(it) })
            assertFalse(activityNodes(controller).any { hasText(it, "Alpha files") || hasText(it, "Beta data") })
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w320dp-h480dp-port-notnight-mdpi",
        shadows = [NoNativeLibrary::class, AppearanceSystemBarsRootInsetsShadow::class])
    fun appearanceNavigationGuidanceKeepsThemeChoicesReachableWithSystemBarsAtLargeFont() {
        check(!mainSyncNaturalFrames)
        val priorScale = org.robolectric.RuntimeEnvironment.getApplication().resources.configuration.fontScale
        var modeledInsetsRoot: Any? = null
        mainSyncNaturalFrames = true
        try {
            org.robolectric.RuntimeEnvironment.setFontScale(2f)
            withDashboard(snapshot()) { controller, _ ->
                val activity = controller.get()
                val decor = activity.window.decorView
                val content = activity.findViewById<ViewGroup>(android.R.id.content).getChildAt(0)
                val preferences = activity.getPreferences(Context.MODE_PRIVATE)
                val preference = "appearance_theme"
                val originalPreference = preferences.getString(preference, null)
                val originallyPresent = preferences.contains(preference)
                val warning = "Press Back again to discard appearance changes."
                val guidance = "Apply or Undo first. Press Back twice to discard."
                var body: ScrollView? = null
                fun option(mode: NativeThemeMode): NativeChip? {
                    val selector = activityNodes(controller).filterIsInstance<NativeThemeSelector>().singleOrNull()
                        ?: return null
                    return nodes(selector).filterIsInstance<NativeChip>().singleOrNull {
                        it.text.toString() == activity.getString(mode.labelRes)
                    }
                }
                fun action(label: String) = activityNodes(controller).filterIsInstance<ReverbSettingsTopBar>()
                    .singleOrNull()?.let { bar -> nodes(bar).filterIsInstance<ReverbToolbarActionView>()
                        .singleOrNull { it.accessibilityAction.tooltipText == label }?.accessibilityAction }
                fun chooser() = activityNodes(controller).filterIsInstance<NativeMaterialButtonView>()
                    .singleOrNull { it.label.getText() == "Settings · Choose section" }
                fun message(text: String) = activityNodes(controller).filterIsInstance<ParagraphView>()
                    .singleOrNull { it.isShown && it.getText() == text }
                fun whole(target: View?): Boolean {
                    target ?: return false
                    val visible = android.graphics.Rect()
                    return target.isAttachedToWindow && target.isShown && target.isLaidOut &&
                        !target.isLayoutRequested && target.width > 0 && target.height > 0 &&
                        target.getGlobalVisibleRect(visible) && visible.width() == target.width &&
                        visible.height() == target.height
                }
                fun admitted(target: View?, root: View = decor): Boolean = target != null &&
                    target.rootView === root && target.hasWindowFocus() && target.isEnabled &&
                    target.isClickable && whole(target) &&
                    ancestors(target).filterIsInstance<NativeSurfaceInputAdmission>().all { it.admitsSurfaceInput(target) }
                fun settle() {
                    repeat(16) { awaitFrame(controller, "natural appearance layout and scroll frame") {
                        body?.computeScroll()
                        true
                    } }
                }
                fun reveal(target: NativeChip, stage: String) {
                    if (!whole(target)) {
                        assertTrue("$stage: public theme-choice reveal must be accepted",
                            target.performAccessibilityAction(android.R.id.accessibilityActionShowOnScreen, null))
                        settle()
                    }
                    assertTrue("$stage: full theme choice must be visible and input-admitted", admitted(target))
                }
                fun unchanged() {
                    assertSame(activity, controller.get())
                    assertSame(decor, activity.window.decorView)
                    assertEquals(androidx.lifecycle.Lifecycle.State.RESUMED, activity.lifecycle.currentState)
                    assertTrue(decor.isAttachedToWindow && decor.hasWindowFocus())
                    assertEquals("Status bar inset must remain applied", 24, content.paddingTop)
                    assertEquals("Navigation bar inset must remain applied", 48, content.paddingBottom)
                    assertTrue(ShadowDialog.getShownDialogs().none { it.isShowing })
                    assertEquals(originalPreference, preferences.getString(preference, null))
                    assertEquals(originallyPresent, preferences.contains(preference))
                    assertTrue(NoNativeLibrary.requests.isEmpty())
                }
                fun assertCompleteMessage(view: ParagraphView, stage: String) {
                    val text = textGeometry(view)
                    assertEquals("$stage: actual paragraph font scale", 2f, text.fontScale, 0.001f)
                    assertTrue("$stage: the scaled line must exceed its scale-1 20sp height",
                        text.getLineBottom(0) - text.getLineTop(0) > 20f * text.density)
                    assertFalse("$stage: message text must not overflow its measured height", text.didOverflowHeight)
                    assertFalse("$stage: message text must not overflow its measured width", text.didOverflowWidth)
                    val paint = view.originalAccessibilityBoundsInView()
                    assertTrue("$stage: message needs a positive measured paint viewport", paint.width > 0f && paint.height > 0f)
                    assertTrue("$stage: first line must fit the padded paint viewport: $paint", text.getLineTop(0) >= paint.top - 0.5f)
                    assertTrue("$stage: last line must fit the padded paint viewport: $paint",
                        text.getLineBottom(text.lineCount - 1) <= paint.bottom + 0.5f)
                    assertTrue("$stage: every line must fit the padded paint viewport width: $paint",
                        (0 until text.lineCount).all {
                            text.getLineLeft(it) >= paint.left - 0.5f && text.getLineRight(it) <= paint.right + 0.5f
                        })
                    assertFalse("$stage: message must not truncate lines", text.didExceedMaxLines)
                    assertEquals("$stage: complete message text must be laid out", text.source.length,
                        text.getLineEnd(text.lineCount - 1))
                    assertTrue("$stage: complete message view must be visible", whole(view))
                }

                awaitFrame(controller, "natural 320x480 Main window at font scale 2") {
                    decor.isLaidOut && !decor.isLayoutRequested && decor.width > 0 && decor.height > 0 &&
                        activityNodes(controller).filterIsInstance<WorkspaceChrome>().singleOrNull()?.let { whole(it) } == true
                }
                assertEquals(320, activity.resources.configuration.screenWidthDp)
                assertEquals(480, activity.resources.configuration.screenHeightDp)
                assertEquals(320, activity.resources.displayMetrics.widthPixels)
                assertEquals(480, activity.resources.displayMetrics.heightPixels)
                assertEquals(320, decor.width)
                assertEquals(480, decor.height)
                assertEquals(2f, activity.resources.configuration.fontScale, 0.001f)
                val chrome = activityNodes(controller).filterIsInstance<WorkspaceChrome>().single()
                assertTrue("Fixture: naturally laid-out chrome must be fully inside the window", whole(chrome))
                // Public inset delivery models a 24dp status bar and 48dp navigation bar.
                // Production's window binding owns the resulting padding and natural remeasure.
                val bars = if (android.os.Build.VERSION.SDK_INT == 28) {
                    modeledInsetsRoot = AppearanceSystemBarsRootInsetsShadow.install(decor)
                    requireNotNull(decor.rootWindowInsets)
                } else requireNotNull(androidx.core.view.WindowInsetsCompat.Builder()
                    .setInsets(androidx.core.view.WindowInsetsCompat.Type.statusBars(),
                        androidx.core.graphics.Insets.of(0, 24, 0, 0))
                    .setInsets(androidx.core.view.WindowInsetsCompat.Type.navigationBars(),
                        androidx.core.graphics.Insets.of(0, 0, 0, 48))
                    .setVisible(androidx.core.view.WindowInsetsCompat.Type.systemBars(), true)
                    .build().toWindowInsets())
                assertTrue(content.dispatchApplyWindowInsets(bars).isConsumed)
                awaitFrame(controller, "natural layout after public system bar insets") {
                    content.paddingTop == 24 && content.paddingBottom == 48 &&
                        content.isLaidOut && !content.isLayoutRequested && whole(chrome)
                }
                fun settingsEntry() = activityNodes(controller).filterIsInstance<ReverbToolbarActionView>()
                    .singleOrNull {
                        it.isShown && it.accessibilityAction.createAccessibilityNodeInfo()
                            ?.contentDescription?.toString() == "Settings"
                    }?.accessibilityAction
                awaitFrame(controller, "fully visible compact Settings action") { admitted(settingsEntry()) }
                click(requireNotNull(settingsEntry()))
                awaitFrame(controller, "real clean Settings theme selector") {
                    option(NativeThemeMode.SYSTEM)?.isChecked == true && option(NativeThemeMode.DARK)?.isLaidOut == true &&
                        action("Apply")?.isEnabled == false && chooser() != null
                }
                val dark = requireNotNull(option(NativeThemeMode.DARK))
                body = ancestors(dark).filterIsInstance<ScrollView>().first()
                reveal(dark, "Fixture before the preview")
                click(dark)
                awaitFrame(controller, "Dark draft and enabled appearance actions") {
                    dark.isChecked && admitted(action("Undo")) && admitted(action("Apply"))
                }
                val light = requireNotNull(option(NativeThemeMode.LIGHT))
                val choiceTypography = light.choiceStyle.textStyle
                val choiceSp = choiceTypography?.sizeSp ?: light.choiceStyle.textSizeSp
                assertEquals("Theme choice must render its actual large-font recipe",
                    with(smallthingz.ui.unit.Density(light.context)) { choiceSp.sp.toPx() }, light.textSize, 0.5f)
                assertTrue(light.textSize > choiceSp * light.resources.displayMetrics.density)
                unchanged()

                activity.onBackPressedDispatcher.onBackPressed()
                awaitFrame(controller, "existing dirty Back warning is laid out") {
                    message(warning)?.let { it.isLaidOut && !it.isLayoutRequested } == true
                }
                settle()
                val oldMessage = requireNotNull(message(warning))
                assertCompleteMessage(oldMessage, "Fixture existing Back warning")
                reveal(light, "Fixture existing Back warning")
                assertTrue("Fixture: old warning leaves navigation usable", admitted(chooser()))
                assertTrue("Fixture: old warning leaves Undo and Apply usable",
                    admitted(action("Undo")) && admitted(action("Apply")))
                val viewport = requireNotNull(body)
                val oldViewportHeight = viewport.height - viewport.paddingTop - viewport.paddingBottom
                val oldMessageHeight = oldMessage.height
                val oldLineCount = textGeometry(oldMessage).lineCount
                assertTrue("Fixture: a whole theme choice fits below the old warning", oldViewportHeight >= light.height)
                assertTrue(dark.isChecked && !light.isChecked)
                unchanged()

                // Only real compact navigation: open its dialog and activate the visible Devices row.
                click(requireNotNull(chooser()))
                awaitFrame(controller, "current section chooser attaches") {
                    removeDialog("Choose section")?.first?.window?.decorView?.isAttachedToWindow == true
                }
                val dialog = requireNotNull(removeDialog("Choose section")).first
                val dialogDecor = requireNotNull(dialog.window).decorView
                // Existing Robolectric window-focus model only; no control focus or layout is manufactured.
                controller.windowFocusChanged(false)
                if (!dialogDecor.hasWindowFocus()) {
                    val windowRoot = requireNotNull(dialogDecor.parent)
                    check(windowRoot.javaClass.name == "android.view.ViewRootImpl")
                    Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(windowRoot).callWindowFocusChanged(true)
                }
                fun devices() = button(nodes(dialogDecor), "Devices")
                awaitFrame(controller, "visible Devices choice in the current focused dialog") {
                    dialog.isShowing && admitted(devices(), dialogDecor)
                }
                click(requireNotNull(devices()))
                awaitFrame(controller, "section chooser dismissed after its one activation") { !dialog.isShowing }
                controller.windowFocusChanged(true)
                settle()
                unchanged()
                assertNotNull("Rejected navigation must keep the Settings route", chooser())
                assertSame(dark, option(NativeThemeMode.DARK))
                assertSame(light, option(NativeThemeMode.LIGHT))
                assertTrue("Rejected navigation must retain Dark without saving", dark.isChecked && !light.isChecked)
                val guidanceMessage = requireNotNull(message(guidance))
                val newViewportHeight = viewport.height - viewport.paddingTop - viewport.paddingBottom
                val newText = textGeometry(guidanceMessage)
                println("Appearance guidance layout: window=${decor.width}x${decor.height}; " +
                    "font=${newText.fontScale}; messageHeight=$oldMessageHeight->${guidanceMessage.height}; " +
                    "lines=$oldLineCount->${newText.lineCount}; body=$oldViewportHeight->$newViewportHeight; " +
                    "choice=${light.nativeLocalBounds()}; bodyBounds=${viewport.nativeLocalBounds()}; " +
                    "chrome=${chrome.width}x${chrome.height}; insets=${content.paddingTop}/${content.paddingBottom}")
                assertCompleteMessage(guidanceMessage, "Navigation guidance")
                assertTrue("Navigation guidance must leave Undo and Apply fully usable",
                    admitted(action("Undo")) && admitted(action("Apply")))
                assertTrue("Navigation guidance must leave compact navigation fully usable", admitted(chooser()))
                assertTrue("Navigation guidance must leave room to reveal a complete appearance choice: " +
                    "oldBody=$oldViewportHeight, newBody=$newViewportHeight, choiceHeight=${light.height}",
                    light.height in 1..newViewportHeight &&
                        light.width in 1..(viewport.width - viewport.paddingLeft - viewport.paddingRight))
                reveal(light, "Navigation guidance")
                click(light)
                awaitFrame(controller, "reachable Light choice accepts one public click") { light.isChecked && !dark.isChecked }
                unchanged()
            }
        } finally {
            modeledInsetsRoot?.let(AppearanceSystemBarsRootInsetsShadow::remove)
            try { org.robolectric.RuntimeEnvironment.setFontScale(priorScale) }
            finally { mainSyncNaturalFrames = false }
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w900dp-h640dp-land-notnight-mdpi")
    fun nonBackNavigationCannotConsumeAppearanceDiscardConfirmation() {
        withDashboard(snapshot()) { controller, _ ->
            val activity = controller.get()
            val decor = activity.window.decorView
            val appearance = ReflectionHelpers.getField<MainRootAppearance>(activity, "appearance")
            val originalClock = ReflectionHelpers.getField<() -> Long>(appearance, "now")
            var now = 100L
            val preferences = activity.getPreferences(Context.MODE_PRIVATE)
            val preference = "appearance_theme"
            val initialPreference = preferences.getString(preference, null)
            val initiallyPresent = preferences.contains(preference)
            val warning = "Press Back again to discard appearance changes."
            fun navigation(label: String) = activityNodes(controller).singleOrNull {
                it.isTab && hasText(it, label)
            }
            fun option(mode: NativeThemeMode): NativeChip? {
                val selector = activityNodes(controller).filterIsInstance<NativeThemeSelector>().singleOrNull()
                    ?: return null
                val label = activity.getString(mode.labelRes)
                return nodes(selector).filterIsInstance<NativeChip>().singleOrNull { it.text.toString() == label }
            }
            fun settingsAction(label: String): View? = activityNodes(controller)
                .filterIsInstance<ReverbSettingsTopBar>().singleOrNull()?.let { bar ->
                    nodes(bar).filterIsInstance<ReverbToolbarActionView>()
                        .singleOrNull { it.accessibilityAction.tooltipText == label }?.accessibilityAction
                }
            fun admitted(target: View?): Boolean {
                target ?: return false
                val visible = android.graphics.Rect()
                return target.rootView === decor && target.isAttachedToWindow && target.isShown &&
                    target.hasWindowFocus() && target.isEnabled && target.isClickable &&
                    target.isLaidOut && !target.isLayoutRequested && target.width > 0 && target.height > 0 &&
                    target.getGlobalVisibleRect(visible) && visible.width() == target.width &&
                    visible.height() == target.height &&
                    ancestors(target).filterIsInstance<NativeSurfaceInputAdmission>().all { it.admitsSurfaceInput(target) }
            }
            fun assertPreferenceUnchanged() {
                assertEquals(initialPreference, preferences.getString(preference, null))
                assertEquals(initiallyPresent, preferences.contains(preference))
            }
            fun assertSameActiveWindow() {
                assertSame(activity, controller.get())
                assertSame(decor, controller.get().window.decorView)
                assertEquals(androidx.lifecycle.Lifecycle.State.RESUMED, activity.lifecycle.currentState)
                assertTrue(decor.isAttachedToWindow && decor.hasWindowFocus())
                assertTrue(ShadowDialog.getShownDialogs().none { it.isShowing })
            }

            // Only the clock is injected. Draft edits, Back and navigation use real public UI.
            ReflectionHelpers.setField(appearance, "now", { now })
            try {
                awaitFrame(controller, "visible Settings rail control") { admitted(navigation("Settings")) }
                assertTrue(requireNotNull(navigation("Devices")).isSelected)
                click(requireNotNull(navigation("Settings")))
                awaitFrame(controller, "clean System Settings and an admitted Dark choice") {
                    navigation("Settings")?.isSelected == true && option(NativeThemeMode.SYSTEM)?.isChecked == true &&
                        settingsAction("Apply")?.isEnabled == false && admitted(option(NativeThemeMode.DARK))
                }
                assertFalse(appearance.dirty)
                assertFalse(appearance.saving)
                assertPreferenceUnchanged()
                val dark = requireNotNull(option(NativeThemeMode.DARK))
                click(dark)
                awaitFrame(controller, "public Dark preview with Undo and Apply available") {
                    option(NativeThemeMode.DARK) === dark && dark.isChecked &&
                        settingsAction("Undo")?.isEnabled == true && settingsAction("Apply")?.isEnabled == true
                }
                assertTrue(appearance.dirty)
                assertFalse(appearance.saving)
                assertFalse(activityNodes(controller).any { hasText(it, warning) })
                assertSameActiveWindow()
                assertPreferenceUnchanged()

                // Exactly one actual Back, followed by a different kind of action in the same window.
                activity.onBackPressedDispatcher.onBackPressed()
                awaitFrame(controller, "first dirty Back warns and Devices navigation is admitted") {
                    activityNodes(controller).any { it.isShown && hasText(it, warning) } &&
                        admitted(navigation("Devices"))
                }
                assertTrue(requireNotNull(navigation("Settings")).isSelected)
                val devices = requireNotNull(navigation("Devices"))
                assertFalse(devices.isSelected)
                assertSame(dark, option(NativeThemeMode.DARK))
                assertTrue(dark.isChecked && appearance.dirty)
                assertEquals(ThemeMode.Dark, appearance.mode)
                assertFalse(appearance.saving)
                assertTrue(requireNotNull(settingsAction("Apply")).isEnabled)
                assertTrue(requireNotNull(settingsAction("Undo")).isEnabled)
                assertSameActiveWindow()
                assertPreferenceUnchanged()
                assertTrue(NoNativeLibrary.requests.isEmpty())

                now = 200L // Within the two-second interval regardless of fixture-frame duration.
                click(devices)
                // Do not await the expected Settings result or repair focus/navigation after input.
                repeat(8) { awaitFrame(controller, "settled frame after ordinary Devices navigation") { true } }
                assertSameActiveWindow()
                assertPreferenceUnchanged()
                assertFalse(appearance.saving)
                assertTrue(NoNativeLibrary.requests.isEmpty())
                assertTrue("Ordinary destination navigation must not consume Back-to-discard confirmation",
                    requireNotNull(navigation("Settings")).isSelected)
                assertFalse(requireNotNull(navigation("Devices")).isSelected)
                assertSame("The existing Dark draft control must remain mounted", dark, option(NativeThemeMode.DARK))
                assertTrue(dark.isChecked && appearance.dirty)
                assertEquals(ThemeMode.Dark, appearance.mode)
                assertTrue(requireNotNull(settingsAction("Undo")).isEnabled)
                assertTrue(requireNotNull(settingsAction("Apply")).isEnabled)

                val guidance = "Apply or Undo first. Press Back twice to discard."
                val guidanceView = activityNodes(controller).singleOrNull { hasText(it, guidance) }
                val guidanceBounds = android.graphics.Rect()
                assertTrue("Rejected destination selection must display the navigation guidance",
                    guidanceView != null && guidanceView.isShown && guidanceView.width > 0 && guidanceView.height > 0 &&
                        guidanceView.getGlobalVisibleRect(guidanceBounds) && guidanceBounds.width() == guidanceView.width &&
                        guidanceBounds.height() == guidanceView.height)
                assertFalse("Navigation guidance must replace the old Back warning",
                    activityNodes(controller).any { it.isShown && hasText(it, warning) })
                assertNull("Ordinary navigation must leave no armed Back warning", appearance.backWarning)

                // Dirty Settings exposes Undo in the toolbar. The two-Back action here is Android system Back.
                now = 300L
                activity.onBackPressedDispatcher.onBackPressed()
                repeat(8) { awaitFrame(controller, "settled frame after the fresh system Back") { true } }
                assertSameActiveWindow()
                assertPreferenceUnchanged()
                assertFalse(appearance.saving)
                assertTrue(NoNativeLibrary.requests.isEmpty())
                assertTrue("The next system Back must start a fresh confirmation and retain Settings",
                    requireNotNull(navigation("Settings")).isSelected)
                assertFalse(requireNotNull(navigation("Devices")).isSelected)
                assertTrue(admitted(navigation("Devices")))
                assertSame(dark, option(NativeThemeMode.DARK))
                assertTrue(dark.isChecked && appearance.dirty)
                assertEquals(ThemeMode.Dark, appearance.mode)
                assertTrue(requireNotNull(settingsAction("Undo")).isEnabled)
                assertTrue(requireNotNull(settingsAction("Apply")).isEnabled)
                val freshWarningView = activityNodes(controller).singleOrNull { hasText(it, warning) }
                val warningBounds = android.graphics.Rect()
                assertTrue("The first system Back after navigation must show a fresh visible Back warning",
                    freshWarningView != null && freshWarningView.isShown && freshWarningView.width > 0 && freshWarningView.height > 0 &&
                        freshWarningView.getGlobalVisibleRect(warningBounds) && warningBounds.width() == freshWarningView.width &&
                        warningBounds.height() == freshWarningView.height)
                assertNotNull(appearance.backWarning)
                assertFalse(activityNodes(controller).any { it.isShown && hasText(it, guidance) })

                now = 400L
                activity.onBackPressedDispatcher.onBackPressed()
                repeat(8) { awaitFrame(controller, "settled frame after the confirming system Back") { true } }
                assertSameActiveWindow()
                assertPreferenceUnchanged()
                assertFalse(appearance.saving)
                assertTrue(NoNativeLibrary.requests.isEmpty())
                assertTrue("The second explicit system Back must discard and return to Devices",
                    requireNotNull(navigation("Devices")).isSelected)
                assertFalse(requireNotNull(navigation("Settings")).isSelected)
                assertTrue(admitted(navigation("Devices")))
                assertTrue(activityNodes(controller).any { it.isShown && hasText(it, "Your devices") })
                assertNull(option(NativeThemeMode.DARK))
                assertFalse(appearance.dirty)
                assertEquals(ThemeMode.System, appearance.mode)
                assertNull(appearance.backWarning)
                assertNull(appearance.message)
            } finally {
                ReflectionHelpers.setField(appearance, "now", originalClock)
            }
        }
    }


    @Test
    @Config(sdk = [28, 35], qualifiers = "w900dp-h640dp-land-notnight-mdpi")
    fun settingsBackConsentEndsWhenTheWindowLosesFocus() = settingsBackConsentEnds { controller ->
        controller.get().onWindowFocusChanged(false)
        controller.get().onWindowFocusChanged(true)
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w900dp-h640dp-land-notnight-mdpi")
    fun settingsBackConsentEndsWhenTheSameActivityPauses() = settingsBackConsentEnds { controller ->
        controller.pause().resume()
    }

    private fun settingsBackConsentEnds(interrupt: (ActivityController<MainActivity>) -> Unit) {
        withDashboard(snapshot()) { controller, _ ->
            val appearance = ReflectionHelpers.getField<MainRootAppearance>(controller.get(), "appearance")
            // Keep the second Back inside the two-second interval, independent of fixture frames.
            ReflectionHelpers.setField(appearance, "now", { 100L })
            openPrimary(controller, "Settings")
            appearance.edit(ThemeMode.Dark)
            assertFalse(appearance.leave())
            assertNotNull(appearance.backWarning)
            interrupt(controller)
            assertNull("Window interruption must disarm the old Back warning", appearance.backWarning)
            assertNull(appearance.message)
            assertTrue(appearance.dirty)
            assertEquals(ThemeMode.Dark, appearance.mode)
            assertFalse("The first Back after returning must warn again", appearance.leave())
            assertTrue("A second deliberate Back may discard", appearance.leave())
            assertEquals(ThemeMode.System, appearance.mode)
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w900dp-h640dp-land-notnight-mdpi")
    fun settingsThemeChoicesRejectInputUntilApplyFinishes() {
        withDashboard(snapshot()) { controller, _ ->
            val appearance = ReflectionHelpers.getField<MainRootAppearance>(controller.get(), "appearance")
            val store = ReflectionHelpers.getField<MainAppearanceStore>(appearance, "store")
            val writer = ReflectionHelpers.getField<(ThemeMode, () -> Boolean, (Boolean?) -> Unit) -> Unit>(store, "write")
            var receipt: ((Boolean?) -> Unit)? = null
            val delayed: (ThemeMode, () -> Boolean, (Boolean?) -> Unit) -> Unit = { _, _, complete -> receipt = complete }
            fun option(mode: NativeThemeMode): NativeChip = activityNodes(controller)
                .filterIsInstance<NativeThemeSelector>().single().let { selector ->
                    nodes(selector).filterIsInstance<NativeChip>()
                        .single { it.text.toString() == controller.get().getString(mode.labelRes) }
                }
            fun applyEnabled() = activityNodes(controller).filterIsInstance<ReverbSettingsTopBar>().single()
                .let { bar -> nodes(bar).filterIsInstance<ReverbToolbarActionView>()
                    .single { it.accessibilityAction.tooltipText == "Apply" }.accessibilityAction.isEnabled }
            openPrimary(controller, "Settings")
            appearance.edit(ThemeMode.Dark)
            awaitFrame(controller, "editable dark preview") { option(NativeThemeMode.DARK).isChecked && applyEnabled() }
            ReflectionHelpers.setField(store, "write", delayed)
            try {
                appearance.apply()
                assertTrue(appearance.saving)
                assertNotNull(receipt)
                assertFalse("Pending Apply must reject even input before the next bind",
                    option(NativeThemeMode.LIGHT).performAccessibilityAction(
                        android.view.accessibility.AccessibilityNodeInfo.ACTION_CLICK, null))
                awaitFrame(controller, "pending Apply disables header actions") { !applyEnabled() }
                for (mode in NativeThemeMode.entries) assertFalse(option(mode).isEnabled)
                assertEquals(ThemeMode.Dark, appearance.mode)
                checkNotNull(receipt).invoke(false)
                receipt = null
                awaitFrame(controller, "failed Apply restores editable theme choices") { option(NativeThemeMode.LIGHT).isEnabled }
                click(option(NativeThemeMode.LIGHT))
                assertEquals(ThemeMode.Light, appearance.mode)
            } finally {
                receipt?.invoke(false)
                ReflectionHelpers.setField(store, "write", writer)
            }
        }
    }

    @Test
    @Config(qualifiers = "w900dp-h640dp-land-notnight-mdpi")
    @android.annotation.SuppressLint("RestrictedApi")
    fun appearancePreviewUndoApplyAndRelaunchThroughLauncherSettings() {
        fun option(controller: ActivityController<MainActivity>, mode: NativeThemeMode): NativeChip? {
            val selector = activityNodes(controller).filterIsInstance<NativeThemeSelector>().singleOrNull() ?: return null
            val label = controller.get().getString(mode.labelRes)
            return nodes(selector).filterIsInstance<NativeChip>().singleOrNull { it.text.toString() == label }
        }

        fun settingsAction(controller: ActivityController<MainActivity>, label: String) =
            activityNodes(controller).filterIsInstance<ReverbSettingsTopBar>().singleOrNull()?.let { bar ->
                nodes(bar).filterIsInstance<ReverbToolbarActionView>()
                    .singleOrNull { it.accessibilityAction.tooltipText == label }?.accessibilityAction
            }

        fun palette(controller: ActivityController<MainActivity>) =
            ReflectionHelpers.getField<CenteralNativeUi>(controller.get(), "ui").environment.palette

        val system = NativeThemeMode.SYSTEM
        val dark = NativeThemeMode.DARK
        val light = NativeThemeMode.LIGHT
        val preference = "appearance_theme"
        var originalPreferences: SharedPreferences? = null
        var originalMode: String? = null
        try {
            withDashboard(snapshot()) { controller, owner ->
                val activity = controller.get()
                val appearance = ReflectionHelpers.getField<MainRootAppearance>(activity, "appearance")
                val preferences = activity.getPreferences(Context.MODE_PRIVATE)
                originalPreferences = preferences
                originalMode = preferences.getString(preference, null)
                openPrimary(controller, "Settings")
                awaitFrame(controller, "system theme is selected in launcher Settings") {
                    option(controller, system)?.isChecked == true
                }
                val originalPalette = palette(controller)
                val settings = activityNodes(controller).filterIsInstance<WorkspaceChrome>().single().page
                val darkOption = checkNotNull(option(controller, dark))
                click(darkOption)
                awaitFrame(controller, "dark preview repaints the same theme choices") {
                    option(controller, dark)?.isChecked == true && palette(controller) != originalPalette
                }
                assertSame(darkOption, option(controller, dark))
                assertEquals(originalMode, preferences.getString(preference, null))

                val search = nodes(settings).filterIsInstance<EditText>().single()
                focus(controller, search)
                val dispatcher = activity.onBackPressedDispatcher
                dispatcher.dispatchOnBackStarted(BackEventCompat(0f, 0f, 0f, BackEventCompat.EDGE_LEFT))
                dispatcher.dispatchOnBackProgressed(BackEventCompat(0f, 0f, 0.65f, BackEventCompat.EDGE_LEFT))
                assertTrue(settings.translationX > 0f)
                dispatcher.dispatchOnBackCancelled()
                awaitFrame(controller, "gesture cancellation restores the dark draft in place") {
                    settings.translationX == 0f && option(controller, dark) === darkOption && darkOption.isChecked
                }
                assertSame(search, settings.findFocus())
                assertFalse(activityNodes(controller).any { hasText(it, "Press Back again to discard appearance changes.") })
                assertEquals(originalMode, preferences.getString(preference, null))

                dispatcher.dispatchOnBackStarted(BackEventCompat(0f, 0f, 0f, BackEventCompat.EDGE_RIGHT))
                dispatcher.dispatchOnBackProgressed(BackEventCompat(0f, 0f, 0.7f, BackEventCompat.EDGE_RIGHT))
                assertTrue(settings.translationX < 0f)
                dispatcher.onBackPressed()
                awaitFrame(controller, "committed dirty Back warns and returns the preview to Settings") {
                    settings.translationX == 0f && option(controller, dark) === darkOption &&
                        activityNodes(controller).any { hasText(it, "Press Back again to discard appearance changes.") }
                }
                assertEquals(originalMode, preferences.getString(preference, null))

                assertTrue(checkNotNull(settingsAction(controller, "Undo")).performClick())
                awaitFrame(controller, "Undo restores System and the original palette without leaving Settings") {
                    option(controller, system)?.isChecked == true && palette(controller) == originalPalette &&
                        settingsAction(controller, "Apply")?.isEnabled == false
                }
                assertEquals(originalMode, preferences.getString(preference, null))
                dispatcher.dispatchOnBackStarted(BackEventCompat(0f, 0f, 0f, BackEventCompat.EDGE_LEFT))
                dispatcher.dispatchOnBackProgressed(BackEventCompat(0f, 0f, 0.4f, BackEventCompat.EDGE_LEFT))
                dispatcher.onBackPressed()
                awaitFrame(controller, "committed clean Back takes the existing route with its original pose") {
                    settings.translationX == 0f && option(controller, system) == null &&
                        activityNodes(controller).any { hasText(it, "Your devices") }
                }
                openPrimary(controller, "Settings")
                awaitFrame(controller, "System choice returns when Settings is reopened") {
                    option(controller, system)?.isChecked == true
                }
                click(checkNotNull(option(controller, light)))
                awaitFrame(controller, "explicit Light is selected even with the same resolved palette") {
                    option(controller, light)?.isChecked == true && settingsAction(controller, "Apply")?.isEnabled == true
                }
                click(checkNotNull(option(controller, dark)))
                awaitFrame(controller, "dark is the final apply draft") { option(controller, dark)?.isChecked == true }
                assertTrue(checkNotNull(settingsAction(controller, "Apply")).performClick())
                awaitFrame(controller, "durable dark apply returns to Devices") {
                    preferences.getString(preference, null) == ThemeMode.Dark.name &&
                        option(controller, dark) == null && activityNodes(controller).any { hasText(it, "Your devices") }
                }
                // Close the activity, then start a new launcher without saved state. The shared
                // process owners stay live until withDashboard retires them after both windows.
                retireLauncher(controller)
                val relaunched = Robolectric.buildActivity(MainActivity::class.java)
                AutoCloseable { retireLauncher(relaunched) }.use {
                    relaunched.create().start().postCreate(null).resume().visible().topActivityResumed(true)
                    val replacement = relaunched.get()
                    assertNotSame(activity, replacement)
                    assertNotSame(appearance, ReflectionHelpers.getField<MainRootAppearance>(replacement, "appearance"))
                    assertSame(owner, processAccountOwner())
                    awaitFrame(relaunched, "fresh launcher opens Devices in the joined fixture") {
                        replacement.window.decorView.isAttachedToWindow &&
                            activityNodes(relaunched).any { hasText(it, "Your devices") }
                    }
                    relaunched.windowFocusChanged(true)
                    assertEquals(ThemeMode.Dark.name,
                        replacement.getPreferences(Context.MODE_PRIVATE).getString(preference, null))
                    val expected = ReverbDesign.appearance.resolveColorScheme(replacement, darkTheme = true)
                    assertEquals(expected.background, palette(relaunched).background)
                    assertEquals(expected.onSurface, palette(relaunched).onSurface)
                    openPrimary(relaunched, "Settings")
                    awaitFrame(relaunched, "relaunched Settings selects the committed theme without a dirty draft") {
                        option(relaunched, dark)?.isChecked == true &&
                            settingsAction(relaunched, "Apply")?.isEnabled == false
                    }
                }
            }
        } finally {
            originalPreferences?.edit()?.let { editor ->
                if (originalMode == null) editor.remove(preference) else editor.putString(preference, originalMode)
                assertTrue(editor.commit())
            }
        }
    }

    @Test
    @Config(qualifiers = "w432dp-h960dp-port-notnight-mdpi")
    fun settingsSearchStaysVisibleWhenTheKeyboardShrinksThePage() {
        withDashboard(snapshot()) { controller, _ ->
            fun search() = activityNodes(controller).filterIsInstance<EditText>().singleOrNull()
            fun settings() = activityNodes(controller).filterIsInstance<ReverbToolbarActionView>()
                .singleOrNull {
                    it.isShown && it.accessibilityAction.createAccessibilityNodeInfo()
                        ?.contentDescription?.toString() == "Settings"
                }
                ?.accessibilityAction
            awaitFrame(controller, "compact Settings header action") { settings() != null }
            click(requireNotNull(settings()))
            awaitFrame(controller, "attached Settings search editor") {
                search()?.let { it.isAttachedToWindow && it.height > 0 } == true
            }
            val activity = controller.get()
            val root = activity.findViewById<ViewGroup>(android.R.id.content).getChildAt(0)
            val editor = requireNotNull(search())
            val viewport = generateSequence(editor.parent) { it.parent }.filterIsInstance<ScrollView>().first()
            // Match the physical 432dp-wide phone's cutout and 322dp IME.
            val navigationBar = 0
            fun dispatchInsets(keyboard: Int) {
                val insets = WindowInsets.Builder()
                    .setInsets(WindowInsets.Type.statusBars(), Insets.of(0, 40, 0, 0))
                    .setVisible(WindowInsets.Type.statusBars(), true)
                    .setInsets(WindowInsets.Type.navigationBars(), Insets.of(0, 0, 0, navigationBar))
                    .setVisible(WindowInsets.Type.navigationBars(), true)
                    .setInsets(WindowInsets.Type.ime(), Insets.of(0, 0, 0, keyboard))
                    .setVisible(WindowInsets.Type.ime(), keyboard > 0)
                    .build()
                assertTrue(root.dispatchApplyWindowInsets(insets).isConsumed)
            }
            dispatchInsets(0)
            awaitFrame(controller, "Settings layout with system bars") { root.paddingBottom == navigationBar }
            assertTrue("The editor must be reachable before the keyboard opens", editor.nativeLocalFullyVisibleIn(viewport))
            InstrumentationRegistry.getInstrumentation().setInTouchMode(true)
            val touchBounds = editor.nativeLocalBounds()
            val down = android.os.SystemClock.uptimeMillis()
            for (action in listOf(MotionEvent.ACTION_DOWN, MotionEvent.ACTION_UP)) {
                val event = MotionEvent.obtain(down, down, action,
                    touchBounds.exactCenterX(), touchBounds.exactCenterY(), 0)
                try {
                    event.source = InputDevice.SOURCE_TOUCHSCREEN
                    assertTrue(activity.dispatchTouchEvent(event))
                } finally {
                    event.recycle()
                }
            }
            assertTrue(editor.isInTouchMode)
            // Let tap-time scrolling settle beyond ScrollView's 250 ms smooth-scroll gap.
            shadowOf(Looper.getMainLooper()).idleFor(256, TimeUnit.MILLISECONDS)
            viewport.computeScroll()
            assertTrue(editor.isFocused)
            assertTrue(editor.hasWindowFocus())
            assertTrue(editor.nativeLocalFullyVisibleIn(viewport))
            val originalHeight = viewport.height
            val editorBefore = editor.nativeLocalBounds()
            val viewportBefore = viewport.nativeLocalBounds()
            val keyboard = 322
            val resizedHeight = originalHeight - (keyboard - navigationBar)
            assertTrue("The keyboard fixture must leave room for the editor", resizedHeight > editor.height)
            assertTrue("The keyboard fixture must obscure the editor before scrolling",
                viewportBefore.bottom - keyboard < editorBefore.top)
            val scrollBefore = viewport.scrollY

            fun assertEditorVisible(phase: String) {
                assertTrue("Search clipped $phase: editor=${editor.nativeLocalBounds()}, " +
                    "viewport=${viewport.nativeLocalBounds()}, scrollY=${viewport.scrollY}",
                    editor.nativeLocalFullyVisibleIn(viewport))
            }
            val decor = activity.window.decorView
            dispatchInsets(keyboard)
            // Lay out synchronously so the first observation precedes any animation frame.
            decor.measure(View.MeasureSpec.makeMeasureSpec(decor.width, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(decor.height, View.MeasureSpec.EXACTLY))
            decor.layout(0, 0, decor.measuredWidth, decor.measuredHeight)
            assertEquals(keyboard, root.paddingBottom)
            assertEquals(resizedHeight, viewport.height)
            assertEditorVisible("immediately after keyboard layout")
            var frame = 0
            awaitFrame(controller, "settled touch-focus scrolling with the keyboard open") {
                viewport.computeScroll()
                frame++
                assertEditorVisible("after keyboard animation frame $frame")
                frame == 32
            }
            assertTrue("Search needs to scroll into the reduced viewport", viewport.scrollY > scrollBefore)
            assertSame(editor, search())
            assertTrue(editor.isFocused)
            assertTrue("The focused editor must be fully visible above the keyboard", editor.nativeLocalFullyVisibleIn(viewport))
            val input = requireNotNull(editor.onCreateInputConnection(EditorInfo()))
            assertTrue(input.commitText("filter draft", 1))
            awaitFrame(controller, "Settings search receives input with the keyboard open") {
                activityNodes(controller).any { hasText(it, "No matching requests") }
            }
            assertEquals("filter draft", editor.text.toString())
            assertTrue(editor.nativeLocalFullyVisibleIn(viewport))

            dispatchInsets(0)
            awaitFrame(controller, "Settings viewport returns after the keyboard closes") {
                root.paddingBottom == navigationBar && viewport.height == originalHeight
            }
            assertSame(editor, search())
            assertTrue(editor.isFocused)
            assertEquals("filter draft", editor.text.toString())
            assertEquals(editor.length(), editor.selectionStart)
            assertEquals(editor.selectionStart, editor.selectionEnd)

            // Measure document edges of the mounted page items, not margins or clipped screen bounds.
            val field = ancestors(editor).filterIsInstance<NativeLabeledTextField>().first()
            val notice = activityNodes(controller).filterIsInstance<ParagraphView>().single { it.getText() == "No matching requests" }
            val export = requireNotNull(button(activityNodes(controller), "Export recovery key"))
            fun top(view: View) = IntArray(2).also(view::getLocationInWindow)[1]
            fun assertItemGap(above: View, below: View) {
                assertTrue(above.isShown && below.isShown && above.height > 0 && below.height > 0)
                assertEquals(Math.round(12f * editor.resources.displayMetrics.density),
                    top(below) - (top(above) + above.height))
            }
            assertItemGap(field, notice)
            assertItemGap(notice, export)

            // Let a real filter edit reveal two fixture-backed requests. Never activate either response.
            NoNativeLibrary.snapshot.set(snapshot(requests = listOf("b", "c")))
            val currentInput = requireNotNull(editor.onCreateInputConnection(EditorInfo()))
            assertTrue(currentInput.deleteSurroundingText(editor.length(), 0))
            awaitRows(controller, "Accept", listOf("Request b", "Request c"))
            fun requestCard(message: String) = ancestors(activityNodes(controller).filterIsInstance<ParagraphView>()
                .single { it.getText() == message }).filterIsInstance<NativeGroupLayout>().first()
            val first = requestCard("Request b")
            val second = requestCard("Request c")
            assertItemGap(first, second)
            assertItemGap(second, export)
            assertTrue(NoNativeLibrary.requests.isEmpty())
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w900dp-h640dp-land-notnight-mdpi")
    fun settingsSearchKeepsItsSelectionAndFocusAcrossASystemThemeChange() {
        withDashboard(snapshot()) { controller, _ ->
            fun search() = activityNodes(controller).filterIsInstance<EditText>().singleOrNull()
            val old = controller.get()
            openPrimary(controller, "Settings")
            awaitFrame(controller, "Settings search is available") { search()?.isShown == true }
            val editor = requireNotNull(search())
            focus(controller, editor)
            editor.setText("filter draft")
            editor.setSelection(8, 2)

            val original = old.resources.configuration
            val dark = Configuration(original).apply {
                uiMode = (uiMode and Configuration.UI_MODE_NIGHT_MASK.inv()) or Configuration.UI_MODE_NIGHT_YES
            }
            assertEquals(ActivityInfo.CONFIG_UI_MODE, original.diff(dark))
            recreateDashboard(controller, configuration = dark)

            awaitFrame(controller, "Settings search is rebound with its draft") {
                search()?.text?.toString() == "filter draft"
            }
            val replacement = requireNotNull(search())
            assertNotSame(editor, replacement)
            val ui = ReflectionHelpers.getField<CenteralNativeUi>(controller.get(), "ui")
            val expected = ReverbDesign.appearance.resolveColorScheme(controller.get(), darkTheme = true)
            assertEquals(expected.background, ui.environment.palette.background)
            // Android may order the endpoints when the new window gains focus.
            // The same characters must remain selected, and editing must stay focused.
            assertEquals(2, minOf(replacement.selectionStart, replacement.selectionEnd))
            assertEquals(8, maxOf(replacement.selectionStart, replacement.selectionEnd))
            assertTrue(replacement.hasFocus())

            replacement.setSelection(5)
            val light = Configuration(controller.get().resources.configuration).apply {
                uiMode = (uiMode and Configuration.UI_MODE_NIGHT_MASK.inv()) or Configuration.UI_MODE_NIGHT_NO
            }
            recreateDashboard(controller, configuration = light)
            awaitFrame(controller, "Settings caret is restored on the return to light") {
                search()?.text?.toString() == "filter draft"
            }
            val returned = requireNotNull(search())
            assertEquals(5, returned.selectionStart)
            assertEquals(5, returned.selectionEnd)
            assertTrue(returned.hasFocus())
        }
    }

    @Test
    @Config(sdk = [28, 35], qualifiers = "w360dp-h640dp-port-notnight-mdpi")
    fun restoredSettingsSearchIsFullyVisibleAfterFontReflow() {
        val priorScale = org.robolectric.RuntimeEnvironment.getApplication().resources.configuration.fontScale
        org.robolectric.RuntimeEnvironment.setFontScale(1f)
        try {
            withDashboard(snapshot()) { controller, _ ->
                fun search() = activityNodes(controller).filterIsInstance<EditText>().singleOrNull()
                fun viewport(editor: EditText) = ancestors(editor).filterIsInstance<ScrollView>().first()
                fun settings() = activityNodes(controller).filterIsInstance<ReverbToolbarActionView>()
                    .singleOrNull {
                        it.isShown && it.accessibilityAction.createAccessibilityNodeInfo()
                            ?.contentDescription?.toString() == "Settings"
                    }?.accessibilityAction
                // Observe the actual paragraph above Search; never insert spacer rows or alter its text.
                fun explanation() = activityNodes(controller).filterIsInstance<ParagraphView>().single {
                    it.getText().startsWith("Manual: Approve incoming requests.")
                }
                fun contentBox(viewport: ScrollView) = viewport.nativeLocalBounds().apply {
                    left += viewport.paddingLeft
                    top += viewport.paddingTop
                    right -= viewport.paddingRight
                    bottom -= viewport.paddingBottom
                }
                fun settle(viewport: ScrollView) {
                    repeat(32) {
                        awaitFrame(controller, "bounded Settings scroll settlement") {
                            viewport.computeScroll()
                            true
                        }
                    }
                }

                awaitFrame(controller, "compact Settings header action before font reflow") { settings() != null }
                click(requireNotNull(settings()))
                awaitFrame(controller, "measured Settings search before font reflow") {
                    search()?.let { it.isAttachedToWindow && it.width > 0 && it.height > 0 } == true
                }
                val previous = controller.get()
                val original = requireNotNull(search())
                val beforeViewport = viewport(original)
                focus(controller, original)
                val draft = "filter draft"
                original.setText(draft)
                original.setSelection(8, 2)
                settle(beforeViewport)
                assertTrue("Fixture: original editor must be fully visible",
                    original.nativeLocalFullyVisibleIn(beforeViewport) &&
                        contentBox(beforeViewport).contains(original.nativeLocalBounds()))
                assertTrue("Fixture: original editor must own keyboard input",
                    original.hasFocus() && original.hasWindowFocus() && !original.isInTouchMode)
                assertEquals(2, minOf(original.selectionStart, original.selectionEnd))
                assertEquals(8, maxOf(original.selectionStart, original.selectionEnd))
                val savedOffset = beforeViewport.scrollY
                assertTrue("Fixture: recreation must carry a nonzero saved Settings offset", savedOffset > 0)
                val beforeText = textGeometry(explanation())
                val beforeLines = beforeText.lineCount
                val beforeEditorSize = original.textSize
                val beforeTop = original.nativeLocalBounds().top - beforeViewport.nativeLocalBounds().top + savedOffset
                assertEquals(1f, beforeText.fontScale, 0.001f)
                assertEquals(360, previous.window.decorView.width)
                assertEquals(640, previous.window.decorView.height)

                val largerText = Configuration(previous.resources.configuration).apply { fontScale = 2f }
                assertEquals(ActivityInfo.CONFIG_FONT_SCALE,
                    Configuration(previous.resources.configuration).diff(largerText))
                val largerMetrics = android.util.DisplayMetrics().apply {
                    setTo(previous.resources.displayMetrics)
                    scaledDensity = density * largerText.fontScale
                }
                // Do not update RuntimeEnvironment first: the old Activity must save its old layout.
                recreateDashboard(controller, configuration = largerText, displayMetrics = largerMetrics)
                awaitFrame(controller, "rebound Settings draft after font reflow") {
                    search()?.let { it.isAttachedToWindow && it.width > 0 && it.height > 0 &&
                        it.text.toString() == draft } == true
                }
                val replacement = requireNotNull(search())
                val afterViewport = viewport(replacement)
                assertNotSame(original, replacement)
                assertNotSame(beforeViewport, afterViewport)
                assertFalse(original.isAttachedToWindow)
                // Let platform focus/scroll work run. Never wait for visibility or help reveal the new editor.
                settle(afterViewport)
                val afterText = textGeometry(explanation())
                val afterTop = replacement.nativeLocalBounds().top - afterViewport.nativeLocalBounds().top + afterViewport.scrollY
                assertEquals(360, controller.get().window.decorView.width)
                assertEquals(640, controller.get().window.decorView.height)
                assertEquals(2f, controller.get().resources.configuration.fontScale, 0.001f)
                assertEquals(2f, afterText.fontScale, 0.001f)
                assertTrue("Fixture: the rendered paragraph must actually wrap onto more lines", afterText.lineCount > beforeLines)
                assertTrue("Fixture: the native editor must use larger text", replacement.textSize > beforeEditorSize)
                assertTrue("Fixture: reflow must move the editor down in content coordinates", afterTop > beforeTop)
                val box = contentBox(afterViewport)
                assertTrue("Fixture: the viewport must have room for the complete editor",
                    box.width() >= replacement.width && box.height() >= replacement.height)
                // Project the old offset without changing the live viewport. A successful platform reveal
                // may choose any new offset; preserving raw pixels alone must be insufficient in this case.
                val staleOffset = savedOffset.coerceAtMost(afterViewport.scrollRange.maximum.toInt())
                val atSavedOffset = replacement.nativeLocalBounds().apply {
                    offset(0, afterViewport.scrollY - staleOffset)
                }
                assertFalse("Fixture: unchanged saved pixels must leave the reflowed editor clipped",
                    box.contains(atSavedOffset))
                assertTrue("Fixture: replacement window must own input", replacement.hasWindowFocus())
                assertFalse("Fixture: remain in keyboard mode without an IME resize", replacement.isInTouchMode)
                assertEquals(draft, replacement.text.toString())
                assertEquals(2, minOf(replacement.selectionStart, replacement.selectionEnd))
                assertEquals(8, maxOf(replacement.selectionStart, replacement.selectionEnd))
                assertTrue("Restored Settings search must retain keyboard focus", replacement.hasFocus())

                fun assertVisible() {
                    assertTrue("Restored Settings search is clipped after font reflow: " +
                        "editor=${replacement.nativeLocalBounds()}, viewport=${contentBox(afterViewport)}, " +
                        "savedOffset=$savedOffset, actualOffset=${afterViewport.scrollY}, " +
                        "lines=$beforeLines->${afterText.lineCount}",
                        contentBox(afterViewport).contains(replacement.nativeLocalBounds()) &&
                            replacement.nativeLocalFullyVisibleIn(afterViewport))
                }
                assertVisible()
                repeat(8) {
                    awaitFrame(controller, "restored Settings visibility remains stable") {
                        afterViewport.computeScroll()
                        assertVisible()
                        true
                    }
                }
                // A focused/selected field must accept replacement input without an extra focus request.
                val input = requireNotNull(replacement.onCreateInputConnection(EditorInfo()))
                assertTrue(input.commitText("X", 1))
                awaitFrame(controller, "replacement input reaches the restored Settings search") {
                    replacement.text.toString() == draft.replaceRange(2, 8, "X")
                }
                assertSame(replacement, search())
                assertTrue(replacement.hasFocus())
                assertVisible()
            }
        } finally {
            org.robolectric.RuntimeEnvironment.setFontScale(priorScale)
        }
    }

    /** The natural large-font fixture waits for each current navigation surface before one click. */
    private fun openMeasuredPrimary(controller: ActivityController<MainActivity>, label: String) {
        check(mainSyncNaturalFrames)
        fun state(target: View): String = (sequenceOf(target) + ancestors(target)).joinToString { view ->
            val bounds = android.graphics.Rect()
            val visible = view.getGlobalVisibleRect(bounds)
            val admitted = (view as? NativeSurfaceInputAdmission)?.admitsSurfaceInput(target)
            "${view.javaClass.simpleName}[enabled=${view.isEnabled},shown=${view.isShown}," +
                "attached=${view.isAttachedToWindow},focus=${view.hasWindowFocus()}," +
                "layout=${view.isLaidOut}/${view.isLayoutRequested},size=${view.width}x${view.height}," +
                "visible=$visible:$bounds,surfaceAccepts=$admitted]"
        }
        fun readyTarget(description: String, resolve: () -> Pair<View, View>?): View {
            var ready: View? = null
            var lastState = "No current target"
            try {
                awaitFrame(controller, description) {
                    val pair = resolve()
                    if (pair == null) false else {
                        val (root, target) = pair
                        val bounds = android.graphics.Rect()
                        lastState = "sameRoot=${target.rootView === root}; " + state(target)
                        val accepts = target.rootView === root && root.isAttachedToWindow && root.windowToken != null &&
                            target.isAttachedToWindow && target.isShown && target.isEnabled && target.isClickable &&
                            (target.hasOnClickListeners() || target is NativeChip) &&
                            target.isLaidOut && !target.isLayoutRequested && target.width > 0 && target.height > 0 &&
                            target.getGlobalVisibleRect(bounds) && bounds.width() == target.width && bounds.height() == target.height &&
                            ancestors(target).filterIsInstance<NativeSurfaceInputAdmission>().all { it.admitsSurfaceInput(target) }
                        if (accepts) ready = target
                        accepts
                    }
                }
            } catch (failure: Throwable) {
                println("navigation-readiness[$description]: $lastState")
                throw failure
            }
            return requireNotNull(ready)
        }
        fun activate(target: View) {
            try { click(target) } catch (failure: Throwable) {
                println("rejected-navigation[labels=${viewLabels(target)}]: ${state(target)}")
                throw failure
            }
        }
        val navigation = readyTarget("measured navigation to $label") {
            val root = controller.get().window.decorView
            val all = nodes(root)
            val target = all.singleOrNull { hasText(it, label) && it.isTab }
                ?: all.filterIsInstance<NativeMaterialButtonView>()
                    .singleOrNull { it.label.getText().endsWith(" · Choose section") }
            target?.let { root to it }
        }
        val isTab = navigation.isTab
        activate(navigation)
        if (!isTab) {
            val choice = readyTarget("current chooser admits $label") {
                removeDialog("Choose section")?.let { (dialog, all) ->
                    if (!dialog.isShowing) null else button(all, label)?.let { requireNotNull(dialog.window).decorView to it }
                }
            }
            activate(choice)
        }
    }

    private fun openPrimary(controller: ActivityController<MainActivity>, label: String) {
        fun primary() = activityNodes(controller).singleOrNull { hasText(it, label) && it.isTab }
        fun chooser() = activityNodes(controller).filterIsInstance<NativeMaterialButtonView>()
            .singleOrNull { it.label.getText().endsWith(" · Choose section") }
        awaitFrame(controller, "available navigation to $label") { primary() != null || chooser() != null }
        val tab = primary()
        if (tab != null) {
            click(tab)
        } else {
            click(requireNotNull(chooser()))
            awaitFrame(controller, "section chooser") { removeDialog("Choose section") != null }
            click(requireNotNull(button(requireNotNull(removeDialog("Choose section")).second, label)))
        }
    }

    private fun openPeople(controller: ActivityController<MainActivity>) {
        openPrimary(controller, "People")
        awaitFrame(controller, "People destination from primary navigation") {
            ShadowDialog.getShownDialogs().none { it.isShowing } &&
                button(activityNodes(controller), "Connect another account") != null
        }
    }

    private fun awaitRows(controller: ActivityController<MainActivity>, action: String, labels: List<String>) {
        // Do not wait for the expected focus: the unkeyed baseline must reach a focus assertion.
        awaitFrame(controller, "delivered snapshot rows " + labels.joinToString()) {
            val all = activityNodes(controller)
            all.filterIsInstance<ParagraphView>().map { it.getText() }.filter { it in labels } == labels &&
                rowButtons(controller, action).size == labels.size
        }
    }

    private fun assertStaysAttached(node: View, block: () -> Unit) {
        assertTrue(node.isAttachedToWindow)
        var detaches = 0
        val listener = object : View.OnAttachStateChangeListener {
            override fun onViewAttachedToWindow(view: View) = Unit
            override fun onViewDetachedFromWindow(view: View) { detaches++ }
        }
        node.addOnAttachStateChangeListener(listener)
        try {
            block()
            assertEquals("Reordering a surviving row must preserve its window attachment", 0, detaches)
            assertTrue(node.isAttachedToWindow)
        } finally {
            node.removeOnAttachStateChangeListener(listener)
        }
    }

    private fun focus(controller: ActivityController<MainActivity>, node: View) {
        assertTrue(node.isEnabled)
        assertTrue("Keyboard target must belong to an attached window", node.isAttachedToWindow)
        assertTrue("Enter keyboard mode on the target", node.requestFocusFromTouch())
        awaitFrame(controller, "keyboard focus on the requested control") {
            node.isAttachedToWindow && !node.isInTouchMode && node.rootView.findFocus() === node
        }
    }

    private fun assertFocusedRow(
        controller: ActivityController<MainActivity>, action: String, index: Int, expected: View,
    ) {
        val rows = rowButtons(controller, action)
        assertEquals("Surviving row must keep its semantic identity", expected, rows[index])
        assertTrue("Focus must follow the surviving entity, not its old position", isFocused(rows[index]))
        assertEquals("Only the same entity's action remains focused",
            listOf(expected), rows.filter(::isFocused))
    }

    private fun isFocused(node: View) = node.isFocused

    private fun dispatchWindowTab(decor: View, shift: Boolean = false) {
        check(decor.isAttachedToWindow)
        val input = BaseInputConnection(decor, false)
        val down = android.os.SystemClock.uptimeMillis()
        val modifiers = if (shift) KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_LEFT_ON else 0
        fun event(action: Int) = KeyEvent(down, android.os.SystemClock.uptimeMillis(), action,
            KeyEvent.KEYCODE_TAB, 0, modifiers, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD)
        try {
            input.sendKeyEvent(event(KeyEvent.ACTION_DOWN))
        } finally {
            input.sendKeyEvent(event(KeyEvent.ACTION_UP))
        }
    }

    private fun click(node: View) {
        assertTrue(node.isEnabled)
        assertTrue(node.performClick())
    }

    private fun rowButtons(controller: ActivityController<MainActivity>, label: String): List<View> =
        activityNodes(controller).filter { it.actionable && hasText(it, label) }

    private fun removeDialog(title: String = "Remove connection?"): Pair<Dialog, List<View>>? = ShadowDialog.getShownDialogs()
        .filter { it.isShowing }.mapNotNull { dialog ->
            val all = dialog.window?.decorView?.let(::nodes).orEmpty()
            if (all.none { hasText(it, title) }) null else dialog to all
        }.singleOrNull()

    private fun activityNodes(controller: ActivityController<MainActivity>) = nodes(controller.get().window.decorView)

    private val View.actionable get() = isClickable && this !is EditText &&
        !(this is TextView && isTextSelectable && !hasOnClickListeners())

    private val View.isTab: Boolean get() {
        if (!actionable) return false
        val info = createAccessibilityNodeInfo() ?: return false
        return info.className == "android.app.ActionBar\$Tab" ||
            AccessibilityNodeInfoCompat.wrap(info).roleDescription?.toString().equals("tab", ignoreCase = true)
    }

    private val View.checkable get() = this is CheckBox || this is NativeToggleRow
    private val View.checked get() = when (this) {
        is CheckBox -> isChecked
        is NativeToggleRow -> requireNotNull(createAccessibilityNodeInfo()).isChecked
        else -> error("Expected a checkable device selection")
    }

    private val View.nativeStateDescription get() = ViewCompat.getStateDescription(this)?.toString()
    private fun ancestors(view: View) = generateSequence(view.parent as? View) { it.parent as? View }
    private fun nodes(root: View): List<View> = buildList {
        fun visit(view: View) {
            if (view.visibility != View.VISIBLE) return
            add(view)
            if (view is ViewGroup && view !is NativeMaterialButtonView && view !is NativeToggleRow) {
                for (index in 0 until view.childCount) visit(view.getChildAt(index))
            }
        }
        visit(root)
    }

    private fun viewLabels(view: View): List<String> = when (view) {
        is NativeMaterialButtonView -> listOf(view.label.getText())
        is ParagraphView -> listOf(view.getText())
        is TextView -> listOf(view.text.toString())
        is NativeLabeledTextField -> listOf(ReflectionHelpers.getField<String>(view, "fieldLabel"))
        is NativeGroupLayout -> if (view.isClickable) nodes(view).filterIsInstance<ParagraphView>()
            .map { it.getText() } else emptyList()
        else -> emptyList()
    }

    private fun hasText(view: View, text: String) = text in viewLabels(view)
    private fun button(nodes: List<View>, text: String) = nodes.singleOrNull { it.actionable && hasText(it, text) }

    /** Hold the callback bound to the accepted snapshot, before the real route binds a newer ticket. */
    private fun capturedClick(controller: ActivityController<MainActivity>, button: View): () -> Unit {
        val ui = ReflectionHelpers.getField<CenteralNativeUi>(controller.get(), "ui")
        val controls = ReflectionHelpers.getField<Map<View, Any>>(ui, "controls")
        return ReflectionHelpers.getField(controls.getValue(button), "onClick")
    }

    private val View.size get() = IntSize(width, height)
    private val View.positionInRoot: Offset get() {
        val origin = IntArray(2)
        getLocationInWindow(origin)
        return Offset(origin[0].toFloat(), origin[1].toFloat())
    }

    private val View.boundsInWindow: Rect get() {
        val origin = positionInRoot
        return Rect(origin.x, origin.y, origin.x + width, origin.y + height)
    }

    private val View.boundsInRoot: Rect get() {
        val visible = android.graphics.Rect()
        if (!getLocalVisibleRect(visible)) return Rect.Zero
        // View reports this rectangle in its own scrolled content coordinates.
        visible.offset(-scrollX, -scrollY)
        val origin = positionInRoot
        return Rect(origin.x + visible.left, origin.y + visible.top, origin.x + visible.right, origin.y + visible.bottom)
    }

    private val View.touchBoundsInRoot get() = boundsInWindow
    private val View.isScroll get() = this is ScrollView || this is NativeVerticalViewport
    private data class ScrollRange(val offset: Float, val maximum: Float)

    private val View.scrollRange: ScrollRange get() = when (this) {
        is NativeVerticalViewport -> ScrollRange(state.value.toFloat(), state.maxValue.toFloat())
        is ScrollView -> ScrollRange(scrollY.toFloat(), ((getChildAt(0)?.height ?: 0) - height + paddingTop + paddingBottom)
            .coerceAtLeast(0).toFloat())
        else -> error("Expected a scrolling viewport")
    }
    private fun View.scrollByPixels(delta: Float): Boolean {
        when (this) {
            is NativeVerticalViewport -> state.scrollBy(delta)
            is ScrollView -> scrollBy(0, Math.round(delta))
            else -> return false
        }
        return true
    }

    // Read the actual Paragraph or TextView Layout used for painting, including wrapped public IDs.
    private class TextGeometry(
        private val view: View,
        val source: String,
        private val paragraph: Paragraph? = null,
        private val layout: android.text.Layout? = null,
        private val contentLeft: Float = view.paddingLeft.toFloat(),
        private val contentTop: Float = view.paddingTop.toFloat(),
    ) {
        val fontScale = if (view is ParagraphView) ReflectionHelpers.getField<smallthingz.ui.unit.Density>(view, "density").fontScale
            else view.resources.configuration.fontScale
        val density = view.resources.displayMetrics.density
        val size get() = IntSize(view.width, view.height)
        val lineCount get() = paragraph?.lineCount ?: requireNotNull(layout).lineCount
        val didExceedMaxLines get() = paragraph?.didExceedMaxLines == true ||
            (0 until lineCount).any(::isLineEllipsized)
        val didOverflowHeight get() = getLineBottom(lineCount - 1) > view.height + 0.5f
        val didOverflowWidth get() = (0 until lineCount).any { getLineLeft(it) < -0.5f || getLineRight(it) > view.width + 0.5f }
        fun isLineEllipsized(line: Int) = paragraph?.isLineEllipsized(line) ?: (requireNotNull(layout).getEllipsisCount(line) > 0)
        fun getLineStart(line: Int) = paragraph?.getLineStart(line) ?: requireNotNull(layout).getLineStart(line)
        fun getLineEnd(line: Int, visibleEnd: Boolean = false) = paragraph?.getLineEnd(line, visibleEnd) ?:
            if (visibleEnd) requireNotNull(layout).getLineVisibleEnd(line) else requireNotNull(layout).getLineEnd(line)
        fun getLineLeft(line: Int) = contentLeft + (paragraph?.getLineLeft(line) ?: requireNotNull(layout).getLineLeft(line))
        fun getLineRight(line: Int) = contentLeft + (paragraph?.getLineRight(line) ?: requireNotNull(layout).getLineRight(line))
        fun getLineTop(line: Int) = contentTop + (paragraph?.getLineTop(line) ?: requireNotNull(layout).getLineTop(line).toFloat())
        fun getLineBottom(line: Int) = contentTop + (paragraph?.getLineBottom(line) ?: requireNotNull(layout).getLineBottom(line).toFloat())
    }

    private fun hasTextLayout(view: View) = view is NativeMaterialButtonView || view is NativeLabeledTextField ||
        view is ParagraphView || view is TextView
    private fun textGeometry(view: View): TextGeometry = when (view) {
        is ParagraphView -> TextGeometry(view, view.getText(), requireNotNull(view.currentParagraph))
        is TextView -> TextGeometry(view, view.text.toString(), layout = requireNotNull(view.layout))
        is NativeMaterialButtonView -> textGeometry(view.label)
        is NativeLabeledTextField -> {
            val label = ReflectionHelpers.getField<String>(view, "fieldLabel")
            val paragraph = ReflectionHelpers.getField<Paragraph>(view, "floatingParagraph")
            val bounds = ReflectionHelpers.getField<android.graphics.Rect>(view, "fieldBounds")
            val start = ReflectionHelpers.callInstanceMethod<Int>(view, "baseStartPadding")
            TextGeometry(view, label, paragraph, contentLeft = (bounds.left + start).toFloat(),
                contentTop = bounds.top - paragraph.height / 2f)
        }
        else -> error("Expected a measured native label, got ${view.javaClass.name}")
    }


    private fun awaitFrame(controller: ActivityController<MainActivity>, description: String, ready: () -> Boolean) {
        if (mainSyncNaturalFrames) {
            awaitMainSyncNaturalFrame(controller, description, ready)
            return
        }
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
        val clockStartMs = android.os.SystemClock.uptimeMillis()
        var iterations = 0
        var idleNanos = 0L
        var longestIdleNanos = 0L
        var layoutNanos = 0L
        var longestLayoutNanos = 0L
        do {
            iterations++
            val idleStart = System.nanoTime()
            shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            val idleDuration = System.nanoTime() - idleStart
            idleNanos += idleDuration
            longestIdleNanos = maxOf(longestIdleNanos, idleDuration)
            val layoutStart = System.nanoTime()
            val metrics = controller.get().resources.displayMetrics
            val width = metrics.widthPixels
            val height = metrics.heightPixels
            check(width > 0 && height > 0) { "Fixture display dimensions must be available" }
            val views = listOf(controller.get().window.decorView) +
                ShadowDialog.getShownDialogs().filter { it.isShowing }.mapNotNull { it.window?.decorView }
            views.forEach { view ->
                view.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
                view.layout(0, 0, width, height)
                view.viewTreeObserver.dispatchOnPreDraw()
            }
            val layoutDuration = System.nanoTime() - layoutStart
            layoutNanos += layoutDuration
            longestLayoutNanos = maxOf(longestLayoutNanos, layoutDuration)
            if (ready()) return
            Thread.sleep(2)
        } while (System.nanoTime() < deadline)
        val pump = "iterations=$iterations,clockAdvanceMs=${android.os.SystemClock.uptimeMillis() - clockStartMs}," +
            "idleNs=$idleNanos,longestIdleNs=$longestIdleNanos,layoutNs=$layoutNanos," +
            "longestLayoutNs=$longestLayoutNanos,deadlineOverrunNs=${System.nanoTime() - deadline}"
        fail("Timed out waiting for $description; no focus result established; pump[$pump]; " +
            "scheduler[${schedulerDiagnostics()}]; " + failureDiagnostics(controller))
    }

    /** The geometry regression must observe WindowManager traversals, never manufacture a viewport. */
    private fun awaitMainSyncNaturalFrame(
        controller: ActivityController<MainActivity>, description: String, ready: () -> Boolean,
    ) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
        val looper = Looper.getMainLooper()
        val queue = shadowOf(looper)
        val handler = android.os.Handler.createAsync(looper)
        do {
            org.robolectric.shadows.ShadowSystemClock.advanceBy(Duration.ofMillis(16))
            var reached = false
            val marker = Runnable { reached = true }
            check(handler.post(marker))
            try {
                for (turn in 0 until 1024) {
                    if (reached) break
                    queue.runOneTask()
                }
                check(reached) { "Main queue did not reach the frame marker while waiting: $description" }
            } finally { handler.removeCallbacks(marker) }
            if (ready()) return
            Thread.sleep(2)
        } while (System.nanoTime() < deadline)
        val decor = controller.get().window.decorView
        val metrics = decor.resources.displayMetrics
        val dialogs = ShadowDialog.getShownDialogs().filter { it.isShowing }.map { dialog ->
            dialog.window?.decorView?.let { "${it.width}x${it.height}, attached=${it.isAttachedToWindow}" }
        }
        fail("Timed out waiting for $description; natural window traversal only; " +
            "metrics=${metrics.widthPixels}x${metrics.heightPixels}, Main=${decor.width}x${decor.height}, dialogs=$dialogs; " +
            "scheduler[${schedulerDiagnostics()}]; " + failureDiagnostics(controller))
    }

    /** Read existing fixture schedulers only; never creates a Choreographer or dispatches a frame. */
    private fun schedulerDiagnostics(): String {
        val clocks = "uptimeMs=${android.os.SystemClock.uptimeMillis()}," +
            "choreographerPaused=${ShadowChoreographer.isPaused()}," +
            "frameDelayNs=${ShadowChoreographer.getFrameDelay().toNanos()}," +
            "nextVsyncNs=${ShadowChoreographer.getNextVsyncTimeNanos()}"
        val existing = runCatching {
            val type = Class.forName("org.robolectric.shadows.ShadowPausedChoreographer")
            val active = ReflectionHelpers.getStaticField<Set<Any>>(type, "activeChoreographers")
            val states = active.take(4).map { choreographer ->
                runCatching {
                    val looper = ReflectionHelpers.getField<Looper>(choreographer, "mLooper")
                    val queues = ReflectionHelpers.getField<Array<Any>>(choreographer, "mCallbackQueues")
                    val heads = queues.take(5).mapIndexed { index, queue ->
                        val head = ReflectionHelpers.getField<Any?>(queue, "mHead")
                        val due = head?.let { ReflectionHelpers.getField<Long>(it, "dueTime") }
                        "queue$index:headPresent=${head != null},dueMs=$due"
                    }
                    "mainLooper=${looper === Looper.getMainLooper()},threadAlive=${looper.thread.isAlive}," +
                        "frameScheduled=${ReflectionHelpers.getField<Boolean>(choreographer, "mFrameScheduled")}," +
                        "callbacksRunning=${ReflectionHelpers.getField<Boolean>(choreographer, "mCallbacksRunning")}," +
                        "lastFrameNs=${ReflectionHelpers.getField<Long>(choreographer, "mLastFrameTimeNanos")}," +
                        "queueHeads=$heads"
                }.getOrElse { "existingSchedulerUnavailable:${it.javaClass.simpleName}" }
            }
            "activeCount=${active.size},sample=$states"
        }.getOrElse { "existingSchedulersUnavailable:${it.javaClass.simpleName}" }
        return "$clocks;$existing"
    }

    private fun failureDiagnostics(controller: ActivityController<MainActivity>): String {
        val decor = controller.get().window.decorView
        val owner = processAccountOwner().snapshot()
        return "windowFocus=${decor.hasWindowFocus()}, focus=${decor.findFocus()}, " +
            "ownerRevision=${owner.revision}, actions=${nodes(decor).filter { it.actionable }.map(::viewLabels)}"
    }

    private fun installFixtureRustBridge(): AutoCloseable {
        val previous = ReflectionHelpers.getStaticField<Any?>(RustBridge::class.java, "INSTANCE")
        val replacement = Shadow.newInstanceOf(RustBridge::class.java)
        val installedShadow = Shadow.extract<Any?>(replacement)
        check(installedShadow?.javaClass == NoNativeLibrary::class.java) {
            "Expected fixture RustBridge shadow ${NoNativeLibrary::class.java.name}, " +
                "found ${installedShadow?.javaClass?.name ?: "none"}"
        }
        ReflectionHelpers.setStaticField(RustBridge::class.java, "INSTANCE", replacement)
        return AutoCloseable {
            check(ReflectionHelpers.getStaticField<Any?>(RustBridge::class.java, "INSTANCE") === replacement) {
                "Fixture RustBridge ownership changed before restoration"
            }
            ReflectionHelpers.setStaticField(RustBridge::class.java, "INSTANCE", previous)
            check(ReflectionHelpers.getStaticField<Any?>(RustBridge::class.java, "INSTANCE") === previous) {
                "Fixture RustBridge instance was not restored"
            }
        }
    }

    private fun retireLauncher(controller: ActivityController<MainActivity>) {
        val activity = controller.get()
        val decor = activity.window.peekDecorView()
        val host = ReflectionHelpers.getField<MainRootHost?>(activity, "host")
        val ui = ReflectionHelpers.getField<CenteralNativeUi?>(activity, "ui")
        // As in withDashboard, remove owned content before pending Robolectric traversals.
        if (host != null && host.view.parent != null) {
            val content = checkNotNull(decor?.findViewById<ViewGroup>(android.R.id.content))
            check(host.view.parent === content)
            content.removeView(host.view)
        }
        activity.finish()
        controller.close()
        if (decor?.isAttachedToWindow == true) {
            check(activity.window.peekDecorView() === decor)
            activity.windowManager.removeViewImmediate(decor)
        }
        check(activity.lifecycle.currentState == androidx.lifecycle.Lifecycle.State.DESTROYED)
        check(decor?.isAttachedToWindow != true)
        ui?.let { window ->
            val job = window.scope.coroutineContext.job
            check(job.isCancelled)
            check(ReflectionHelpers.getField<Collection<*>>(window, "dialogs").isEmpty())
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
            while (!job.isCompleted && System.nanoTime() < deadline) {
                drainMainRootFixtureCallbacks()
                if (!job.isCompleted) Thread.sleep(2)
            }
            check(job.isCompleted) { "Relaunch window scope still has live children" }
        }
    }

    /** Deliver focus only after the replacement window has had a traversal on the paused clock. */
    private fun recreateDashboard(
        controller: ActivityController<MainActivity>,
        expectedSheet: String? = null,
        configuration: Configuration? = null,
        displayMetrics: android.util.DisplayMetrics? = null,
        beforeFirstFocusedSheetFrame: ((Dialog, () -> Unit) -> Unit)? = null,
    ) {
        val previous = controller.get()
        val previousDecor = previous.window.decorView
        val previousJob = ReflectionHelpers.getField<CenteralNativeUi>(previous, "ui").scope.coroutineContext.job
        val original = Configuration(previous.resources.configuration)
        val next = configuration ?: Configuration(original).apply {
            hardKeyboardHidden = if (original.hardKeyboardHidden == Configuration.HARDKEYBOARDHIDDEN_YES)
                Configuration.HARDKEYBOARDHIDDEN_NO else Configuration.HARDKEYBOARDHIDDEN_YES
        }
        val changes = original.diff(next)
        if (configuration == null) check(changes == ActivityInfo.CONFIG_KEYBOARD_HIDDEN)
        // MainActivity does not handle this change. Robolectric saves the Bundle and retained
        // instances, destroys the old Activity and creates/restores/resumes a new one.
        try {
            controller.configurationChange(next, displayMetrics ?: previous.resources.displayMetrics, changes)
        } finally {
            if (previous.lifecycle.currentState == androidx.lifecycle.Lifecycle.State.DESTROYED &&
                previousDecor.isAttachedToWindow) {
                check(previous.window.peekDecorView() === previousDecor)
                previous.windowManager.removeViewImmediate(previousDecor)
            }
        }
        val replacement = controller.get()
        assertNotSame(previous, replacement)
        assertEquals(androidx.lifecycle.Lifecycle.State.DESTROYED, previous.lifecycle.currentState)
        assertFalse(previousDecor.isAttachedToWindow)
        controller.visible()
        val decor = replacement.window.decorView
        awaitFrame(controller, "retired Activity and attached replacement dashboard") {
            previousJob.isCancelled && previousJob.isCompleted && replacement === controller.get() &&
                decor.isAttachedToWindow && decor.parent != null && decor.windowToken != null
        }
        focusRestoredDashboardWindow(controller, expectedSheet, beforeFirstFocusedSheetFrame)
    }

    private fun focusRestoredDashboardWindow(
        controller: ActivityController<MainActivity>, expectedSheet: String?,
        beforeFirstFocusedSheetFrame: ((Dialog, () -> Unit) -> Unit)? = null,
    ) {
        val decor = controller.get().window.decorView
        // If the restored sheet already covers the Activity, its window owns keyboard input.
        val showing = ShadowDialog.getShownDialogs().filter { it.isShowing }.singleOrNull()
        if (showing == null) controller.windowFocusChanged(true)
        val sheet = if (expectedSheet != null) {
            // Dashboard dialogs post their initial render. WindowManager focus follows the new dialog
            // even if its Activity finished its first traversal before the dialog was attached.
            awaitFrame(controller, "restored $expectedSheet dialog attaches to its own window") {
                removeDialog(expectedSheet)?.first?.window?.decorView?.isAttachedToWindow == true
            }
            requireNotNull(removeDialog(expectedSheet)).first
        } else showing
        if (sheet != null) {
            val sheetDecor = requireNotNull(sheet.window).decorView
            awaitFrame(controller, "attached replacement dialog") {
                sheet.isShowing && sheetDecor.isAttachedToWindow && sheetDecor.windowToken != null
            }
            if (decor.hasWindowFocus()) controller.windowFocusChanged(false)
            fun focusSheetWindow() {
                if (!sheetDecor.hasWindowFocus()) {
                    val root = requireNotNull(sheetDecor.parent)
                    check(root.javaClass.name == "android.view.ViewRootImpl")
                    Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(root).callWindowFocusChanged(true)
                }
            }
            if (beforeFirstFocusedSheetFrame == null) focusSheetWindow()
            else beforeFirstFocusedSheetFrame(sheet, ::focusSheetWindow)
            awaitFrame(controller, "replacement dialog owns input") { sheetDecor.hasWindowFocus() }
        }
    }

    private fun withEmptyRecipientsDashboard(block: (ActivityController<MainActivity>, AccountOperationOwner<Identity>) -> Unit) {
        withDashboard(snapshot(), initializeSyncScheduler = true) { controller, owner ->
            val state = owner.snapshot()
            val accountId = requireNotNull(state.identity).publicId
            val runtime = com.smallthingz.centeral.transfer.FileTransferRuntime.get(controller.get())
            Shadow.extract<MainRootEmptyRecipientsFixture>(runtime).withEmptyRecipients(accountId, state.accountGeneration) {
                block(controller, owner)
            }
        }
    }

    private fun withDashboard(
        initial: String,
        initializeSyncScheduler: Boolean = false,
        recoveryScanFailure: String? = null,
        block: (ActivityController<MainActivity>, AccountOperationOwner<Identity>) -> Unit,
    ) {
        val fixtureApplication = org.robolectric.RuntimeEnvironment.getApplication() as CenteralApplication
        val fixtureOwners = MainRootFixtureOwners(fixtureApplication)
        val controller = Robolectric.buildActivity(MainActivity::class.java)
        val choreographerWasPaused = ShadowChoreographer.isPaused()
        val choreographerFrameDelay = ShadowChoreographer.getFrameDelay()
        val pendingReady = ReflectionHelpers.getStaticField<AtomicReference<String?>>(
            CenteralBackgroundService::class.java, "pendingProviderReady")
        check(pendingReady.get() == null) { "Previous fixture still owns a provider-ready notification" }
        check(NoNativeLibrary.requests.isEmpty() && NoNativeLibrary.snapshot.compareAndSet(null, initial)) {
            "Previous dashboard fixture still owns the JNI response"
        }
        NoNativeLibrary.bootstrapCalls.set(0)
        var originalTouchMode: Boolean? = null
        var nativeBridgeFixture: AutoCloseable? = null
        var fixtureAccount: AccountOperationOwner<Identity>? = null
        var recoveryModel: ManagedRemovalRecoveryModel? = null
        var acquiringOwners = false
        var startingActivity = false
        var created = false
        var syncWorkManager: androidx.work.WorkManager? = null
        var primaryFailure: Throwable? = null
        try {
            // Advance native window animations one fixture frame at a time.
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            nativeBridgeFixture = installFixtureRustBridge()
            if (initializeSyncScheduler) {
                // Files mounts the real SyncRoot, including its ordinary scheduling effect.
                syncWorkManager = androidx.startup.AppInitializer.getInstance(fixtureApplication)
                    .initializeComponent(androidx.work.WorkManagerInitializer::class.java)
            }
            fixtureAccount = synchronized(ProcessAccountOperations) {
                val singleton = ProcessAccountOperations::class.java
                check(ReflectionHelpers.getStaticField<Any?>(singleton, "owner") == null &&
                    ReflectionHelpers.getStaticField<String?>(singleton, "filesPath") == null) {
                    "Previous dashboard account fixture has not retired"
                }
                ProcessAccountOperations.get(fixtureApplication)
            }
            acquiringOwners = true
            fixtureOwners.acquire()
            recoveryModel = synchronized(ManagedRemovalRecoveryModel.Companion) {
                val singleton = ManagedRemovalRecoveryModel::class.java
                check(ReflectionHelpers.getStaticField<Any?>(singleton, "instance") == null &&
                    ReflectionHelpers.getStaticField<Any?>(singleton, "application") == null) {
                    "Previous removal recovery fixture has not retired"
                }
                if (recoveryScanFailure != null) {
                    val model = ManagedRemovalRecoveryModel(object : ManagedRemovalRecoveryGateway {
                        override suspend fun discover(owner: ManagedRemovalRecoveryOwner): List<ManagedRemovalRecoveryRow> {
                            val current = processAccountOwner().snapshot()
                            check(current.identity?.publicId == owner.accountId &&
                                current.accountGeneration == owner.accountGeneration) { "Recovery fixture owner changed" }
                            throw IllegalStateException(recoveryScanFailure)
                        }
                        override fun recover(owner: ManagedRemovalRecoveryOwner, uiToken: Any,
                            row: ManagedRemovalRecoveryRow): ManagedRemovalRecoverySubmission? =
                            error("Recovery fixture must not submit a removal")
                    })
                    ReflectionHelpers.setStaticField(singleton, "application", fixtureApplication)
                    ReflectionHelpers.setStaticField(singleton, "instance", model)
                    model
                } else ManagedRemovalRecoveryModel.get(fixtureApplication)
            }
            startingActivity = true
            controller.create()
            created = true
            controller.start().postCreate(null).resume().visible().topActivityResumed(true)
            val owner = processAccountOwner()
            check(owner === fixtureAccount) { "Bootstrap must belong to this fixture account" }
            awaitFrame(controller, "authenticated Bootstrap completion") {
                val decor = controller.get().window.decorView
                decor.isAttachedToWindow && decor.parent != null && decor.windowToken != null &&
                    owner.snapshot().let { it.operation == null && it.identity?.authenticated == true } &&
                    activityNodes(controller).any { hasText(it, "Your devices") }
            }
            controller.windowFocusChanged(true)
            originalTouchMode = controller.get().window.decorView.isInTouchMode
            InstrumentationRegistry.getInstrumentation().setInTouchMode(false)
            block(controller, owner)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            fun attempt(label: String, action: () -> Unit): Boolean {
                return try {
                    action()
                    true
                } catch (failure: Throwable) {
                    val detail = AssertionError(label, failure)
                    val previous = cleanupFailure
                    if (previous == null) cleanupFailure = detail else previous.addSuppressed(detail)
                    false
                }
            }

            var activityRetired = !startingActivity
            if (startingActivity) {
                val activity = controller.get()
                var decor: View? = null
                var windowUi: CenteralNativeUi? = null
                val captured = attempt("Capture the fixture window owner") {
                    decor = activity.window?.peekDecorView()
                    windowUi = ReflectionHelpers.getField<CenteralNativeUi?>(activity, "ui")
                }
                attempt("Detach the fixture content before pending traversal callbacks run") {
                    val host = ReflectionHelpers.getField<MainRootHost?>(activity, "host")
                    if (host != null && host.view.parent != null) {
                        val content = decor?.findViewById<ViewGroup>(android.R.id.content)
                        check(content != null && host.view.parent === content)
                        content.removeView(host.view)
                    }
                }
                attempt("Finish the dashboard activity") { activity.finish() }
                attempt("Destroy the dashboard activity") { controller.close() }
                // A failed create() has no Robolectric lifecycle transition to onDestroy.
                val partialSetupKnown = created || attempt("Identify an interrupted dashboard creation") {
                    check(ReflectionHelpers.getField<Any?>(activity, "host") == null &&
                        ReflectionHelpers.getField<Any?>(activity, "folders") == null)
                }
                val partialShareClosed = created || (partialSetupKnown && attempt("Retire an interrupted shared-file attachment") {
                    ReflectionHelpers.getField<SharedFileActivity?>(activity, "shared")?.let { share ->
                        try {
                            share.finish()
                        } finally {
                            share.destroy()
                        }
                    }
                })
                if (!created && partialSetupKnown && captured) {
                    attempt("Close the interrupted fixture window scope") { windowUi?.close() }
                }
                attempt("Detach any remaining fixture window") {
                    decor?.takeIf { it.isAttachedToWindow }?.let { attached ->
                        check(activity.window.peekDecorView() === attached)
                        activity.windowManager.removeViewImmediate(attached)
                    }
                }
                activityRetired = attempt("Verify the dashboard lifecycle and window have stopped") {
                    check(captured && partialShareClosed)
                    if (created) check(activity.lifecycle.currentState == androidx.lifecycle.Lifecycle.State.DESTROYED)
                    check(decor?.isAttachedToWindow != true)
                    check(ReflectionHelpers.getField<CenteralNativeUi?>(activity, "ui") === windowUi)
                    windowUi?.let { ui ->
                        val job = ui.scope.coroutineContext.job
                        check(job.isCancelled) { "Dashboard activity did not cancel its window scope" }
                        check(ReflectionHelpers.getField<Collection<*>>(ui, "dialogs").isEmpty())
                        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
                        while (!job.isCompleted && System.nanoTime() < deadline) {
                            drainMainRootFixtureCallbacks()
                            if (!job.isCompleted) Thread.sleep(2)
                        }
                        check(job.isCompleted) { "Dashboard window scope still has live children" }
                    }
                }
            }
            attempt("Restore keyboard input mode") {
                originalTouchMode?.let { InstrumentationRegistry.getInstrumentation().setInTouchMode(it) }
            }
            val syncStopped = attempt("Finish cancellation of the fixture's Sync schedule") {
                syncWorkManager?.let { manager ->
                    manager.cancelUniqueWork("centeralsync").result.get(5, TimeUnit.SECONDS)
                    assertTrue("Fixture sync scheduling must be terminal",
                        manager.getWorkInfosForUniqueWork("centeralsync").get(5, TimeUnit.SECONDS).all { it.state.isFinished })
                }
            }
            val ownersRetired = !acquiringOwners || (activityRetired && attempt("Retire the fixture's file owners") {
                fixtureOwners.close()
            })
            val recoveryRetired = recoveryModel == null || (activityRetired && attempt("Join the fixture's removal recovery") {
                closeFixtureRemovalRecovery(fixtureApplication, checkNotNull(recoveryModel))
            })
            val producersStopped = activityRetired && syncStopped && ownersRetired && recoveryRetired
            val accountRetired = fixtureAccount == null || (producersStopped && attempt("Join the fixture's account workers") {
                closeFixtureAccount(fixtureApplication, checkNotNull(fixtureAccount))
            })
            if (producersStopped && accountRetired) {
                attempt("Release the joined account's provider-ready notification") {
                    val request = pendingReady.get()
                    check(pendingReady.compareAndSet(request, null)) { "Provider-ready ownership changed during teardown" }
                }
                attempt("Restore the fixture JNI bridge") {
                    nativeBridgeFixture?.close()
                    NoNativeLibrary.snapshot.set(null)
                    NoNativeLibrary.requests.clear()
                }
            }
            attempt("Restore frame delay") { ShadowChoreographer.setFrameDelay(choreographerFrameDelay) }
            attempt("Restore frame scheduling") { ShadowChoreographer.setPaused(choreographerWasPaused) }
            cleanupFailure?.let { failure ->
                val primary = primaryFailure
                if (primary == null) throw failure else primary.addSuppressed(failure)
            }
        }
    }

    private fun processAccountOwner(): AccountOperationOwner<Identity> = requireNotNull(
        ReflectionHelpers.getStaticField<AccountOperationOwner<Identity>?>(ProcessAccountOperations::class.java, "owner"))

    private fun closeFixtureAccount(application: CenteralApplication, account: AccountOperationOwner<Identity>) {
        val singleton = ProcessAccountOperations::class.java
        fun verifyOwner() {
            check(ReflectionHelpers.getStaticField<Any?>(singleton, "owner") === account &&
                ReflectionHelpers.getStaticField<String?>(singleton, "filesPath") == application.filesDir.absolutePath) {
                "Dashboard fixture account ownership changed"
            }
        }
        synchronized(ProcessAccountOperations) { verifyOwner() }
        account.close()
        val worker = ReflectionHelpers.getField<ExecutorService>(account, "worker")
        val preparation = ReflectionHelpers.getField<ExecutorService>(account, "preparationWorker")
        val workerClosed = worker.awaitTermination(3, TimeUnit.SECONDS)
        val preparationClosed = preparation.awaitTermination(3, TimeUnit.SECONDS)
        check(workerClosed && preparationClosed) { "Dashboard account workers have not both terminated" }
        synchronized(ProcessAccountOperations) {
            verifyOwner()
            ReflectionHelpers.setStaticField(singleton, "owner", null)
            ReflectionHelpers.setStaticField(singleton, "filesPath", null)
        }
    }

    private fun closeFixtureRemovalRecovery(application: CenteralApplication, model: ManagedRemovalRecoveryModel) {
        val singleton = ManagedRemovalRecoveryModel::class.java
        fun verifyOwner() {
            check(ReflectionHelpers.getStaticField<Any?>(singleton, "instance") === model &&
                ReflectionHelpers.getStaticField<Any?>(singleton, "application") === application) {
                "Removal recovery fixture ownership changed"
            }
            check(model.state.value.active == null) { "Accepted removal recovery must finish before fixture cleanup" }
        }
        synchronized(ManagedRemovalRecoveryModel.Companion) { verifyOwner() }
        val scope = ReflectionHelpers.getField<CoroutineScope>(model, "scope")
        runBlocking { withTimeout(3_000) { scope.coroutineContext.job.cancelAndJoin() } }
        synchronized(ManagedRemovalRecoveryModel.Companion) {
            verifyOwner()
            ReflectionHelpers.setStaticField(singleton, "instance", null)
            ReflectionHelpers.setStaticField(singleton, "application", null)
        }
    }

    private fun publicId(letter: String): String = letter.repeat(64)

    private fun snapshot(
        people: List<String> = emptyList(), requests: List<String> = emptyList(),
        outgoing: List<Pair<String, String>> = emptyList(),
        peopleStatuses: Map<String, String> = emptyMap(),
    ): String =
        JSONObject().apply {
            listOf("apps", "resources", "tunnels", "groups", "devices", "device_pairing_requests")
                .forEach { put(it, JSONArray()) }
            put("local_public_key", "f".repeat(64))
            put("connection_policy", "mutual")
            put("people", JSONArray().apply {
                people.forEach { letter -> put(JSONObject()
                    .put("public_key", publicId(letter)).put("display_name", "Connection $letter").put("status", peopleStatuses[letter] ?: "offline")) }
            })
            put("connection_requests", JSONArray().apply {
                requests.forEach { letter -> put(JSONObject()
                    .put("id", "request-$letter").put("public_key", publicId(letter))
                    .put("incoming", true).put("message", "Request $letter")) }
                outgoing.forEach { (id, letter) -> put(JSONObject()
                    .put("id", id).put("public_key", publicId(letter)).put("incoming", false)) }
            })
        }.toString()


    /** Supply the OS-owned stable/root bar state that API28's inset redispatch reads. */
    @Implements(className = "android.view.ViewRootImpl", isInAndroidSdk = false)
    class AppearanceSystemBarsRootInsetsShadow : org.robolectric.shadows.ShadowViewRootImpl() {
        @org.robolectric.annotation.RealObject
        private lateinit var ownedRoot: Any

        companion object {
            private val modeled = java.util.IdentityHashMap<Any, WindowInsets>()

            fun install(decor: View): Any {
                check(android.os.Build.VERSION.SDK_INT == 28 && decor.isAttachedToWindow)
                val root = requireNotNull(decor.parent)
                check(root.javaClass.name == "android.view.ViewRootImpl")
                // API28's framework constructor accepts system, decor and stable inset rectangles.
                // No application View size, padding, focus or scroll state is assigned here.
                val insets = ReflectionHelpers.callConstructor(WindowInsets::class.java,
                    ReflectionHelpers.ClassParameter.from(android.graphics.Rect::class.java,
                        android.graphics.Rect(0, 24, 0, 48)),
                    ReflectionHelpers.ClassParameter.from(android.graphics.Rect::class.java, android.graphics.Rect()),
                    ReflectionHelpers.ClassParameter.from(android.graphics.Rect::class.java,
                        android.graphics.Rect(0, 24, 0, 48)),
                    ReflectionHelpers.ClassParameter.from(java.lang.Boolean.TYPE, false),
                    ReflectionHelpers.ClassParameter.from(java.lang.Boolean.TYPE, false),
                    ReflectionHelpers.ClassParameter.from(android.view.DisplayCutout::class.java, null))
                check(insets.systemWindowInsetTop == 24 && insets.systemWindowInsetBottom == 48)
                check(insets.stableInsetTop == 24 && insets.stableInsetBottom == 48)
                synchronized(modeled) {
                    check(!modeled.containsKey(root))
                    modeled[root] = insets
                }
                return root
            }

            fun remove(root: Any) = synchronized(modeled) { checkNotNull(modeled.remove(root)); Unit }
        }

        @Implementation(minSdk = 28, maxSdk = 28)
        protected fun getWindowInsets(forceConstruct: Boolean): WindowInsets? =
            synchronized(modeled) { modeled[ownedRoot] }
                ?: Shadow.directlyOn<WindowInsets?>(ownedRoot, "android.view.ViewRootImpl", "getWindowInsets",
                    ReflectionHelpers.ClassParameter.from(java.lang.Boolean.TYPE, forceConstruct))
    }

    /** Model only the original dialog's root IME state; replacement focus is production-owned. */
    @Implements(className = "android.view.ViewRootImpl", isInAndroidSdk = false)
    class MainSyncDraftRootInsetsShadow : org.robolectric.shadows.ShadowViewRootImpl() {
        @org.robolectric.annotation.RealObject
        private lateinit var ownedRoot: Any

        companion object {
            private val modeled = java.util.IdentityHashMap<Any, WindowInsets>()

            @Suppress("DEPRECATION")
            fun showIme(decor: View): Any {
                check(decor.isAttachedToWindow)
                val root = requireNotNull(decor.parent)
                check(root.javaClass.name == "android.view.ViewRootImpl")
                val original = requireNotNull(decor.rootWindowInsets)
                val bottom = maxOf(original.systemWindowInsetBottom, original.stableInsetBottom) + 160
                val insets = if (android.os.Build.VERSION.SDK_INT >= 30) {
                    WindowInsets.Builder(original)
                        .setInsets(WindowInsets.Type.ime(), Insets.of(0, 0, 0, bottom))
                        .setVisible(WindowInsets.Type.ime(), true).build()
                } else {
                    // API28 compat derives IME visibility from a system bottom inset larger
                    // than the unchanged stable bottom; no API29 Builder is called here.
                    original.replaceSystemWindowInsets(original.systemWindowInsetLeft,
                        original.systemWindowInsetTop, original.systemWindowInsetRight, bottom)
                }
                synchronized(modeled) {
                    check(!modeled.containsKey(root)) { "Original dialog IME fixture is already installed" }
                    modeled[root] = insets
                }
                return root
            }

            fun remove(root: Any) = synchronized(modeled) { checkNotNull(modeled.remove(root)); Unit }
        }

        @Implementation(minSdk = 28)
        protected fun getWindowInsets(forceConstruct: Boolean): WindowInsets? =
            synchronized(modeled) { modeled[ownedRoot] }
                ?: Shadow.directlyOn<WindowInsets?>(ownedRoot, "android.view.ViewRootImpl", "getWindowInsets",
                    ReflectionHelpers.ClassParameter.from(java.lang.Boolean.TYPE, forceConstruct))
    }

    @Implements(value = RustBridge::class, isInAndroidSdk = false)
    class NoNativeLibrary {
        @Implementation
        fun nativeBootstrap(filesDir: String): String {
            bootstrapCalls.incrementAndGet()
            return """{"authenticated":true,"public_id":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"}"""
        }

        @Implementation
        fun nativeSnapshot(): String = checkNotNull(snapshot.get()) { "Snapshot fixture is not installed" }

        @Implementation
        fun nativeRequestForAccount(appId: String, requestJson: String, expectedAccount: String): String? {
            syncUiCatalogResponse(appId, requestJson)?.let {
                check(expectedAccount == "f".repeat(64)) { "UI fixture account changed" }
                return it
            }
            renameRejection.get()?.takeIf { JSONObject(requestJson).optString("operation") == "rename_device" }?.let {
                check(appId == "com.smallthingz.centeral.android" && expectedAccount == "f".repeat(64))
                requests.add(requestJson)
                return JSONObject().put("result", "error").put("data", JSONObject()
                    .put("code", "storage").put("message", it)).toString()
            }
            if (appId == "com.smallthingz.centeral.android" && renderConnectionMetrics.get() != null) {
                check(JSONObject(requestJson).getString("operation") == "get_identity")
                check(expectedAccount == "f".repeat(64))
                return JSONObject().put("result", "identity").put("provider_generation", renderProviderGeneration)
                    .put("data", JSONObject().put("public_key", expectedAccount)).toString()
            }
            // Opt-in only: other fixture methods retain the original unimplemented native null response.
            val failure = syncIdentityFailure.get() ?: return null
            check(appId == BuildConfig.BUILTIN_SYNC_APP_ID)
            check(JSONObject(requestJson).getString("operation") == "get_identity")
            check(expectedAccount == "f".repeat(64))
            syncIdentityCalls.incrementAndGet()
            throw failure
        }

        @Implementation
        fun nativeSyncRequestForOwner(requestJson: String, expectedAccount: String,
            expectedProviderGeneration: String): String? {
            val response = syncUiCatalogResponse(BuildConfig.BUILTIN_SYNC_APP_ID, requestJson) ?: return null
            check(expectedAccount == "f".repeat(64) && expectedProviderGeneration == renderProviderGeneration) {
                "UI fixture catalog owner changed"
            }
            return response
        }

        @Implementation
        fun nativeRequestForOwner(appId: String, requestJson: String, expectedAccount: String,
            expectedProviderGeneration: String): String? {
            syncUiCatalogResponse(appId, requestJson)?.let {
                check(expectedAccount == "f".repeat(64) && expectedProviderGeneration == renderProviderGeneration) {
                    "UI fixture catalog owner changed"
                }
                return it
            }
            val response = renderConnectionMetrics.get() ?: return null
            check(appId == "com.smallthingz.centeral.android")
            check(JSONObject(requestJson).getString("operation") == "get_connection_metrics")
            check(expectedAccount == "f".repeat(64) && expectedProviderGeneration == renderProviderGeneration)
            return response
        }

        @Implementation
        fun nativeRequest(appId: String, requestJson: String): String {
            syncUiCatalogResponse(appId, requestJson)?.let { return it }
            val request = JSONObject(requestJson)
            when (request.getString("operation")) {
                "respond_to_connection" -> Unit
                "disconnect" -> check(request.getString("public_key") == "b".repeat(64)) {
                    "Unexpected outgoing cancellation target"
                }
                else -> error("Unexpected fixture mutation")
            }
            requests.add(requestJson)
            return """{"result":"applied"}"""
        }

        companion object {
            const val renderProviderGeneration = "layout-fixture-provider"
            // Opt-in catalog for the real Main-hosted Sync draft test; all existing
            // dashboard fixtures retain their previous synthetic responses when disabled.
            val syncUiCatalogEnabled = java.util.concurrent.atomic.AtomicBoolean()
            val syncUiCatalogCalls = ConcurrentLinkedQueue<String>()
            private fun syncUiCatalogResponse(appId: String, requestJson: String): String? {
                if (!syncUiCatalogEnabled.get() || appId != BuildConfig.BUILTIN_SYNC_APP_ID) return null
                val operation = JSONObject(requestJson).getString("operation")
                syncUiCatalogCalls.add(operation)
                val data: Any = when (operation) {
                    "get_identity" -> JSONObject().put("public_key", "f".repeat(64))
                    "register_app" -> JSONObject.NULL
                    "list_groups", "list_resources", "log_read" -> JSONArray()
                    else -> error("Unexpected request in UI-only Sync catalog fixture: $operation")
                }
                return JSONObject().put("result", if (operation == "get_identity") "identity" else "ok")
                    .put("data", data).put("provider_generation", renderProviderGeneration).toString()
            }
            val renderConnectionMetrics = AtomicReference<String?>()
            val renameRejection = AtomicReference<String?>()
            val syncIdentityFailure = AtomicReference<RuntimeException?>()
            val syncIdentityCalls = AtomicInteger()
            val bootstrapCalls = AtomicInteger()
            val snapshot = AtomicReference<String?>()
            val requests = ConcurrentLinkedQueue<String>()
            @JvmStatic @Implementation fun __staticInitializer__() {
                ReflectionHelpers.setStaticField(RustBridge::class.java, "INSTANCE",
                    Shadow.newInstanceOf(RustBridge::class.java))
            }
        }
    }
}
