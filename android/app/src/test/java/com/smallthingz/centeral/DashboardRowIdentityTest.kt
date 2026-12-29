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
import android.view.WindowInsets
import android.view.accessibility.AccessibilityNodeInfo
import android.view.inputmethod.BaseInputConnection
import android.widget.CheckBox
import android.widget.EditText
import android.widget.ScrollView
import android.widget.TextView
import androidx.test.platform.app.InstrumentationRegistry
import androidx.core.view.ViewCompat
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat
import com.smallthingz.centeral.nativeui.CenteralNativeUi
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
    private var mainSyncNaturalFrames = false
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
                    check(ReflectionHelpers.getField<Any?>(activity, "host") == null)
                }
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
                    check(captured && partialSetupKnown)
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
