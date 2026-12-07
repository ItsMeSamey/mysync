package com.smallthingz.centeral

import android.app.Activity
import android.app.Dialog
import android.content.ComponentName
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Rect
import android.os.Bundle
import android.os.Looper
import android.os.SystemClock
import android.view.InputDevice
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.view.accessibility.AccessibilityNodeInfo
import android.view.inputmethod.BaseInputConnection
import android.widget.ScrollView
import android.widget.EditText
import android.widget.TextView
import androidx.activity.OnBackPressedDispatcherOwner
import androidx.lifecycle.Lifecycle
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryModel
import com.smallthingz.centeral.transfer.SharedFileActivity
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.text.view.ParagraphView
import java.time.Duration
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutorService
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.job
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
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
import org.robolectric.shadows.ShadowViewRootImpl
import org.robolectric.shadows.ShadowWindowManagerGlobal
import org.robolectric.util.ReflectionHelpers

/** Exercises the native activity and sheet windows, with JNI shadowed and fixture-only input. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w320dp-h480dp-mdpi", shadows = [RecoveryDialogBootstrapTest.NoNativeLibrary::class])
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class RecoveryDialogBootstrapTest {
    // JUnit creates a new instance per method. Existing cases keep their original frame and bridge.
    private var compactStartupError: String? = null

    @Test
    @Config(qualifiers = "w320dp-h240dp-land-mdpi")
    fun compactWelcomeRevealDoesNotBootstrapUntilRetainedRetryIsActivated() {
        val message = "Fixture could not open the account"
        compactStartupError = message
        withActivity { controller, owner ->
            val decor = controller.get().window.decorView
            val name = "Retry opening account"
            awaitFrame(controller, "settled signed-out startup failure visible on Welcome") {
                val state = owner.snapshot()
                state.operation == null && state.identity?.authenticated == false &&
                    state.bootstrapError == message && hasLabel(decor, message) && button(decor, name)?.isEnabled == true
            }
            val retry = requireNotNull(button(decor, name))
            val page = retry.parent as ViewGroup
            val viewport = page.parent as ScrollView
            assertSame(page, viewport.getChildAt(0))
            val startup = requireNotNull(NoNativeLibrary.gate.get())
            assertEquals(message, startup.failure)
            assertTrue(startup.calls.get() > 0)
            val measurement = BootstrapGate()
            assertTrue(NoNativeLibrary.gate.compareAndSet(startup, measurement))
            try {
                // Clear only the owner's error. The page, not the test, owns the latched Retry.
                owner.clearError()
                awaitFrame(controller, "same enabled Retry retained after error and Dismiss leave") {
                    owner.snapshot().error == null && !hasLabel(decor, message) && button(decor, "Dismiss") == null &&
                        button(decor, name) === retry && retry.isEnabled && retry.isLaidOut
                }
                val idle = owner.snapshot()
                assertNull(idle.operation)
                assertEquals(false, idle.identity?.authenticated)
                assertTrue(retry.isAttachedToWindow && retry.isShown && retry.width > 0 && retry.height > 0)
                assertEquals(320, decor.width)
                assertEquals(240, decor.height)
                val clip = Rect()
                assertTrue(viewport.getGlobalVisibleRect(clip))
                assertEquals(viewport.height, clip.height())
                assertTrue(viewport.clipToPadding && viewport.height > retry.height && viewport.height < decor.height)
                val vp = IntArray(2)
                val peer = IntArray(2)
                viewport.getLocationOnScreen(vp)
                retry.getLocationOnScreen(peer)
                assertEquals(0, viewport.scrollY)
                assertTrue("Retry starts wholly below the real clipped viewport",
                    peer[1] >= vp[1] + viewport.height - viewport.paddingBottom)
                val visible = Rect()
                assertFalse(retry.getGlobalVisibleRect(visible) && !visible.isEmpty)
                assertEquals(0, measurement.calls.get())

                // Exactly one reveal. No activation, scrolling or focus requests in the polling predicate.
                assertTrue(retry.requestRectangleOnScreen(Rect(0, 0, retry.width, retry.height), true))
                awaitFrame(controller, "whole original Retry revealed with its native click action") {
                    button(decor, name) === retry && viewport.scrollY > 0 &&
                        retry.getLocalVisibleRect(visible) && visible == Rect(0, 0, retry.width, retry.height) &&
                        retry.createAccessibilityNodeInfo()?.let { it.isEnabled && it.isClickable &&
                            it.actionList.any { action -> action.id == AccessibilityNodeInfo.ACTION_CLICK } } == true
                }
                assertEquals(idle, owner.snapshot())
                assertEquals(0, measurement.calls.get())
                assertTrue(retry.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
                awaitFrame(controller, "one held native Bootstrap from the fresh Retry click") {
                    measurement.entered.count == 0L && owner.snapshot().operation == AccountOperation.Bootstrap &&
                        button(decor, name) === retry && !retry.isEnabled && hasLabel(decor, "Checking account…")
                }
                assertEquals(1, measurement.calls.get())
                measurement.release.countDown()
                awaitFrame(controller, "Bootstrap returned, same signed-out owner and Retry re-enabled") {
                    val state = owner.snapshot()
                    state.operation == null && state.identity == idle.identity && state.error == null &&
                        button(decor, name) === retry && retry.isEnabled && !hasLabel(decor, "Checking account…")
                }
                val settled = owner.snapshot()
                assertEquals(idle.accountGeneration, settled.accountGeneration)
                assertEquals(idle.revision + 2, settled.revision)
                assertEquals(1, measurement.calls.get())
                assertEquals(0, NoNativeLibrary.restoreCalls.get())
                assertEquals(0, NoNativeLibrary.joinCalls.get())
            } finally {
                measurement.release.countDown()
                // runFixture also removes the gate and joins the original account executors.
            }
        }
    }

    @Test
    @Config(sdk = [28])
    fun api28LauncherDrawsOnboardingAndDismissesRestoreSheet() = withActivity { controller, owner ->
        val activity = controller.get()
        val decor = activity.window.decorView
        val initialSecure = secureFlag(activity.window.attributes.flags)
        val opener = "Restore with recovery key"

        fun assertWindowDraws(window: View) {
            val bitmap = Bitmap.createBitmap(window.width, window.height, Bitmap.Config.ARGB_8888)
            try {
                window.draw(Canvas(bitmap))
                val pixels = IntArray(bitmap.width * bitmap.height)
                bitmap.getPixels(pixels, 0, bitmap.width, 0, 0, bitmap.width, bitmap.height)
                assertTrue("Expected visible content in the window", pixels.any { it != pixels[0] })
            } finally {
                bitmap.recycle()
            }
        }

        awaitFrame(controller, "ordinary launcher showing signed-out onboarding") {
            decor.isAttachedToWindow && decor.isLaidOut && button(decor, opener)?.isEnabled == true
        }
        assertWindowDraws(decor)
        val shown = openSheet(controller, owner, opener, "Restore account")
        awaitFrame(controller, "Restore editor visible in its own window") {
            shown.decor.isAttachedToWindow && shown.decor.isLaidOut &&
                shown.field().getGlobalVisibleRect(Rect())
        }
        assertMaskedAndSecure(activity, shown)
        assertWindowDraws(shown.decor)

        dismiss(shown, useBack = false)
        awaitFrame(controller, "Cancel returns to onboarding and releases the secure window") {
            !shown.dialog.isShowing && !shown.decor.isAttachedToWindow && !onboardingDrafts(activity).restoreOpen &&
                button(decor, opener)?.isEnabled == true && secureFlag(activity.window.attributes.flags) == initialSecure
        }
        assertEquals(0, NoNativeLibrary.restoreCalls.get())
    }

    @Test
    fun unsentRestoreDraftKeepsDraftControlsDuringBootstrap() = withActivity { controller, owner ->
        val activity = controller.get()
        val initialSecure = secureFlag(activity.window.attributes.flags)
        val drafts = onboardingDrafts(activity)
        for (useBack in listOf(false, true)) {
            val shown = openSheet(controller, owner, "Restore with recovery key", "Restore account")
            val initial = if (useBack) "3".repeat(64) else "1".repeat(64)
            val edited = if (useBack) "4".repeat(64) else "2".repeat(64)
            edit(shown.field(), initial)
            awaitFrame(controller, "unsent restore draft") { drafts.recoveryKey == initial }

            duringBootstrap(controller, owner, shown, "Restore") {
                assertEquals(initial, drafts.recoveryKey)
                assertFalse(shown.hasLabel("Restoring…"))
                assertFalse("Bootstrap must block Restore", shown.button("Restore").isEnabled)
                assertTrue("Bootstrap does not own the draft", shown.field().isEnabled)
                assertTrue("Cancel and Back must admit the same draft", shown.button("Cancel").isEnabled)
                assertMaskedAndSecure(activity, shown)
                edit(shown.field(), edited)
                awaitFrame(controller, "edited draft during Bootstrap") { drafts.recoveryKey == edited }
                dismiss(shown, useBack)
                awaitFrame(controller, "dismissed restore draft while Bootstrap continues") {
                    !shown.dialog.isShowing && sheet("Restore account") == null && !drafts.restoreOpen &&
                        secureFlag(activity.window.attributes.flags) == initialSecure
                }
                assertEquals("", drafts.recoveryKey)
                assertEquals(AccountOperation.Bootstrap, owner.snapshot().operation)
                assertEquals(0, NoNativeLibrary.restoreCalls.get())
                assertEquals(initialSecure, secureFlag(activity.window.attributes.flags))
            }
        }
    }

    @Test
    fun restoreDraftTabAndShiftTabMoveFocusWithoutEditing() = withActivity(keyboard = true) { controller, owner ->
        val activity = controller.get()
        val initialSecure = secureFlag(activity.window.attributes.flags)
        val shown = openSheet(controller, owner, "Restore with recovery key", "Restore account")
        val drafts = onboardingDrafts(activity)
        val synthetic = "1".repeat(64)
        val identity = owner.snapshot().identity
        val generation = owner.snapshot().accountGeneration
        val field = shown.field()
        edit(field, synthetic)
        awaitFrame(controller, "restore draft and keyboard-mode activity and dialog windows") {
            drafts.recoveryKey == synthetic && !activity.window.decorView.isInTouchMode &&
                !shown.decor.isInTouchMode && !field.isInTouchMode &&
                shown.actions().all { !it.isInTouchMode }
        }

        fun assertOwnership() {
            assertTrue(shown.dialog.isShowing)
            assertEquals(synthetic, field.text.toString())
            assertEquals(synthetic, drafts.recoveryKey)
            assertEquals(identity, owner.snapshot().identity)
            assertEquals(generation, owner.snapshot().accountGeneration)
            assertNull(owner.snapshot().operation)
            assertEquals(0, NoNativeLibrary.restoreCalls.get())
            assertEquals(0, NoNativeLibrary.joinCalls.get())
            assertMaskedAndSecure(activity, shown)
        }

        val decor = shown.decor
        awaitFrame(controller, "attached Restore dialog input window") {
            shown.dialog.isShowing && decor.isAttachedToWindow && decor.isLaidOut && decor.windowToken != null
        }
        // Robolectric's Dialog.show() attaches the window without granting WindowManager focus.
        if (!decor.hasWindowFocus()) {
            val root = requireNotNull(decor.parent)
            check(root.javaClass.name == "android.view.ViewRootImpl")
            Shadow.extract<ShadowViewRootImpl>(root).callWindowFocusChanged(true)
        }
        awaitFrame(controller, "Restore dialog owns keyboard input") {
            decor.hasWindowFocus() && field.hasWindowFocus() && !field.isInTouchMode
        }
        assertTrue(field.requestFocus())
        awaitFrame(controller, "focused Restore editor") { field.isFocused }
        assertOwnership()
        dispatchTab(shown, shift = false)
        assertOwnership()
        awaitFrame(controller, "Tab moves to a recovery-sheet action") {
            !field.isFocused && shown.actions().count { it.isFocused } == 1
        }
        assertTrue(shown.actions().single { it.isFocused }.isEnabled)
        assertOwnership()
        dispatchTab(shown, shift = true)
        assertOwnership()
        awaitFrame(controller, "Shift+Tab returns from the action to the editor") {
            field.isFocused && shown.actions().none { it.isFocused }
        }
        assertOwnership()
        dismiss(shown, useBack = false)
        awaitFrame(controller, "key-navigation draft cancelled normally") {
            !shown.dialog.isShowing && sheet("Restore account") == null && !drafts.restoreOpen &&
                drafts.recoveryKey.isEmpty() && secureFlag(activity.window.attributes.flags) == initialSecure
        }
        assertEquals(0, NoNativeLibrary.restoreCalls.get())
        assertEquals(0, NoNativeLibrary.joinCalls.get())
    }

    @Test
    fun unsentJoinDraftKeepsDraftControlsDuringBootstrap() = withActivity { controller, owner ->
        val activity = controller.get()
        val drafts = onboardingDrafts(activity)
        for ((scanned, useBack) in listOf(false to false, false to true, true to false)) {
            val shown = openSheet(controller, owner, "Connect to a device", "Connect device")
            val initial = "fixture unsent pairing draft"
            if (scanned) {
                // Robolectric records the intent. Deliver its result to the real activity registration.
                click(shown.button("Scan QR code"))
                val request = requireNotNull(shadowOf(activity).nextStartedActivityForResult)
                assertEquals(QrScannerActivity::class.java.name, request.intent.component?.className)
                assertTrue(activity.activityResultRegistry.dispatchResult(request.requestCode, Activity.RESULT_OK,
                    Intent().putExtra(QrScannerActivity.EXTRA_RESULT, initial)))
                awaitFrame(controller, "retained scanned details") {
                    drafts.scanned && drafts.invite == initial && shown.hasLabel("Pairing details ready")
                }
            } else {
                edit(shown.field(), initial)
                awaitFrame(controller, "unsent pairing draft") { drafts.invite == initial }
            }

            duringBootstrap(controller, owner, shown, "Checking…") {
                assertEquals(initial, drafts.invite)
                assertFalse(shown.hasLabel("Waiting for approval on an existing device"))
                assertFalse("Bootstrap must block Join", shown.button("Checking…").isEnabled)
                val scan = shown.button(if (scanned) "Scan another QR code" else "Scan QR code")
                assertFalse("Bootstrap must block scanner launch", scan.isEnabled)
                assertTrue("Visible Cancel must agree with Back", shown.button("Cancel").isEnabled)
                if (scanned) {
                    val manual = shown.button("Enter a code instead")
                    assertTrue("Bootstrap does not own draft mode", manual.isEnabled)
                    click(manual)
                    awaitFrame(controller, "focused manual pairing editor") {
                        shown.field().isFocused && drafts.invite.isEmpty() && !drafts.scanned
                    }
                }
                assertTrue("Bootstrap does not own the pairing draft", shown.field().isEnabled)
                val edited = "fixture edited pairing draft"
                edit(shown.field(), edited)
                awaitFrame(controller, "edited pairing draft during Bootstrap") { drafts.invite == edited }
                dismiss(shown, useBack)
                awaitFrame(controller, "dismissed Join draft while Bootstrap continues") {
                    !shown.dialog.isShowing && sheet("Connect device") == null && drafts.invite.isEmpty()
                }
                assertEquals(AccountOperation.Bootstrap, owner.snapshot().operation)
                assertEquals(0, NoNativeLibrary.joinCalls.get())
                assertEquals(0, NoNativeLibrary.restoreCalls.get())
            }
        }
    }

    private fun secureFlag(flags: Int) = flags and WindowManager.LayoutParams.FLAG_SECURE

    private fun assertMaskedAndSecure(activity: MainActivity, shown: Sheet) {
        assertTrue(shown.field().createAccessibilityNodeInfo()?.isPassword == true)
        assertTrue(secureFlag(activity.window.attributes.flags) != 0)
        assertTrue(secureFlag(requireNotNull(shown.dialog.window).attributes.flags) != 0)
    }

    private fun duringBootstrap(
        controller: ActivityController<MainActivity>,
        owner: AccountOperationOwner<Identity>,
        shown: Sheet,
        submitLabel: String,
        assertions: () -> Unit,
    ) {
        val identity = owner.snapshot().identity
        val generation = owner.snapshot().accountGeneration
        val gate = BootstrapGate()
        NoNativeLibrary.gate.set(gate)
        try {
            assertTrue(owner.reconcile())
            awaitFrame(controller, "delivered Bootstrap with retained ${shown.title} sheet") {
                gate.entered.count == 0L && owner.snapshot().operation == AccountOperation.Bootstrap &&
                    hasLabel(controller.get().window.decorView, "Checking account…") &&
                    sheet(shown.title)?.dialog === shown.dialog &&
                    button(shown.decor, submitLabel)?.isEnabled == false
            }
            assertEquals(identity, owner.snapshot().identity)
            assertEquals(generation, owner.snapshot().accountGeneration)
            assertions()
        } finally {
            gate.release.countDown()
            NoNativeLibrary.gate.compareAndSet(gate, null)
        }
        awaitFrame(controller, "Bootstrap completion before normal reopening") {
            owner.snapshot().operation == null && sheet(shown.title) == null
        }
    }

    private inner class Sheet(val title: String, val dialog: Dialog) {
        val decor get() = requireNotNull(dialog.window).decorView
        fun hasLabel(label: String) = this@RecoveryDialogBootstrapTest.hasLabel(decor, label)
        fun button(label: String) = requireNotNull(this@RecoveryDialogBootstrapTest.button(decor, label)) { "Missing $label on $title" }
        fun field() = views(decor).filterIsInstance<EditText>().single()
        fun actions() = listOf(button("Restore"), button("Cancel"))
    }

    private fun openSheet(
        controller: ActivityController<MainActivity>,
        owner: AccountOperationOwner<Identity>,
        opener: String,
        title: String,
    ): Sheet {
        val decor = controller.get().window.decorView
        awaitFrame(controller, "enabled $opener") {
            owner.snapshot().operation == null && button(decor, opener)?.isEnabled == true
        }
        val action = requireNotNull(button(decor, opener))
        assertTrue(action.isEnabled)
        click(action)
        awaitFrame(controller, "$title sheet") { sheet(title) != null }
        return requireNotNull(sheet(title))
    }

    private fun sheet(title: String) = ShadowDialog.getShownDialogs()
        .filter { it.isShowing && it.window?.decorView?.let { root -> hasLabel(root, title) } == true }
        .singleOrNull()?.let { Sheet(title, it) }

    private fun views(root: View): List<View> = buildList {
        fun visit(view: View) {
            if (view.visibility != View.VISIBLE) return
            add(view)
            if (view is ViewGroup) repeat(view.childCount) { visit(view.getChildAt(it)) }
        }
        visit(root)
    }

    private fun hasLabel(root: View, label: String) = views(root).any {
        when (it) {
            is ParagraphView -> it.getText() == label
            is TextView -> it.text.toString() == label
            else -> false
        }
    }

    // Find disabled controls too. Their admission is an assertion, not a lookup filter.
    private fun button(root: View, label: String) = views(root).filterIsInstance<NativeMaterialButtonView>()
        .singleOrNull { hasLabel(it, label) }

    private fun click(button: NativeMaterialButtonView) {
        button.requestRectangleOnScreen(Rect(0, 0, button.width, button.height), true)
        awaitFrame(button.rootView, "enabled accessible button") {
            button.createAccessibilityNodeInfo()?.let { node ->
                node.isEnabled && node.isClickable && node.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK }
            } == true
        }
        assertTrue(button.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
    }

    private fun edit(field: EditText, value: String) {
        val args = Bundle().apply {
            putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, value)
        }
        assertTrue(field.performAccessibilityAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args))
    }

    private fun dismiss(shown: Sheet, useBack: Boolean) {
        if (useBack) (shown.dialog as OnBackPressedDispatcherOwner).onBackPressedDispatcher.onBackPressed()
        else click(shown.button("Cancel"))
    }

    private fun dispatchTab(shown: Sheet, shift: Boolean) {
        // The window input path includes Android's default focus traversal after child dispatch.
        val input = BaseInputConnection(shown.decor, false)
        val down = SystemClock.uptimeMillis()
        val modifiers = if (shift) KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_LEFT_ON else 0
        fun event(action: Int) = KeyEvent(down, SystemClock.uptimeMillis(), action, KeyEvent.KEYCODE_TAB,
            0, modifiers, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD)
        try {
            input.sendKeyEvent(event(KeyEvent.ACTION_DOWN))
        } finally {
            input.sendKeyEvent(event(KeyEvent.ACTION_UP))
        }
    }

    private fun awaitFrame(
        controller: ActivityController<MainActivity>,
        description: String,
        ready: () -> Boolean,
    ) = awaitFrame(controller.get().window.decorView, description, ready = ready)

    private fun awaitFrame(root: View, description: String, timeoutSeconds: Long = 10, ready: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(timeoutSeconds)
        do {
            shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            val windows = listOf(root) +
                ShadowDialog.getShownDialogs().filter { it.isShowing }.mapNotNull { it.window?.decorView }
            for (view in windows.distinct().filter { it.isAttachedToWindow }) {
                val configured = compactStartupError != null // this case explicitly pins mdpi
                val width = if (configured) view.resources.configuration.screenWidthDp else 320
                val height = if (configured) view.resources.configuration.screenHeightDp else 480
                view.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
                view.layout(0, 0, width, height)
                view.viewTreeObserver.dispatchOnPreDraw()
            }
            if (ready()) return
            Thread.sleep(2)
        } while (System.nanoTime() < deadline)
        val dialogs = ShadowDialog.getShownDialogs().filter { it.isShowing }
        val focus = dialogs.map { dialog ->
            val decor = dialog.window?.decorView
            val current = decor?.findFocus()
            val next = current?.focusSearch(View.FOCUS_FORWARD)
            "windowFocus=${decor?.hasWindowFocus()}, current=${current?.javaClass?.simpleName}, " +
                "next=${next?.javaClass?.simpleName}, nextEnabled=${next?.isEnabled}, nextFocusable=${next?.isFocusable}"
        }
        fail("Timed out waiting for $description (showing dialogs=${dialogs.size}, dialog focus=$focus)")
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

    private fun withActivity(
        keyboard: Boolean = false,
        block: (ActivityController<MainActivity>, AccountOperationOwner<Identity>) -> Unit,
    ) {
        val previousPause = ShadowChoreographer.isPaused()
        val previousDelay = ShadowChoreographer.getFrameDelay()
        val touchMode = if (keyboard) false else if (compactStartupError != null) true else null
        val previousTouchMode = touchMode?.let { ShadowWindowManagerGlobal.getInTouchMode() }
        var primary: Throwable? = null
        try {
            // In auto-vsync mode a reposted color frame can keep a single idleFor call dispatching.
            // Schedule the next frame in virtual time so awaitFrame regains control on every tick.
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            if (touchMode != null) {
                androidx.test.platform.app.InstrumentationRegistry.getInstrumentation().setInTouchMode(touchMode)
                check(ShadowWindowManagerGlobal.getInTouchMode() == touchMode) { "Fixture touch-mode admission failed" }
            }
            runFixture(block)
        } catch (failure: Throwable) {
            primary = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            fun restore(action: () -> Unit) {
                try {
                    action()
                } catch (failure: Throwable) {
                    val first = cleanupFailure
                    if (first == null) cleanupFailure = failure else first.addSuppressed(failure)
                }
            }
            if (previousTouchMode != null) restore {
                androidx.test.platform.app.InstrumentationRegistry.getInstrumentation().setInTouchMode(previousTouchMode)
                check(ShadowWindowManagerGlobal.getInTouchMode() == previousTouchMode) {
                    "Keyboard fixture touch-mode restoration failed"
                }
            }
            // runFixture has dismantled the windows and stopped their producers. Consume ready
            // callbacks while the next vsync is still gated, even when a test assertion failed.
            restore { drainMainRootFixtureCallbacks() }
            restore { ShadowChoreographer.setFrameDelay(previousDelay) }
            restore { ShadowChoreographer.setPaused(previousPause) }
            cleanupFailure?.let { failure ->
                val original = primary
                if (original == null) throw failure else original.addSuppressed(failure)
            }
        }
    }

    private fun runFixture(block: (ActivityController<MainActivity>, AccountOperationOwner<Identity>) -> Unit) {
        val application = org.robolectric.RuntimeEnvironment.getApplication() as CenteralApplication
        val owners = MainRootFixtureOwners(application)
        var account: AccountOperationOwner<Identity>? = null
        var recovery: ManagedRemovalRecoveryModel? = null
        var controller: ActivityController<MainActivity>? = null
        var created = false
        var bridge: AutoCloseable? = null
        var primary: Throwable? = null
        try {
            account = synchronized(ProcessAccountOperations) {
                check(ReflectionHelpers.getStaticField<Any?>(ProcessAccountOperations::class.java, "owner") == null &&
                    ReflectionHelpers.getStaticField<String?>(ProcessAccountOperations::class.java, "filesPath") == null) {
                    "A previous fixture still owns the process account"
                }
                ProcessAccountOperations.get(application)
            }
            recovery = synchronized(ManagedRemovalRecoveryModel.Companion) {
                check(ReflectionHelpers.getStaticField<Any?>(ManagedRemovalRecoveryModel::class.java, "instance") == null &&
                    ReflectionHelpers.getStaticField<Any?>(ManagedRemovalRecoveryModel::class.java, "application") == null)
                application.managedRemovalRecovery
            }
            bridge = installFixtureRustBridge()
            clearPendingProviderReady()
            NoNativeLibrary.gate.set(compactStartupError?.let { message ->
                BootstrapGate(message).apply { release.countDown() }
            })
            NoNativeLibrary.restoreCalls.set(0)
            NoNativeLibrary.joinCalls.set(0)
            owners.acquire()
            val launcherIntent = Intent.makeMainActivity(ComponentName(application, MainActivity::class.java))
            val fixture = Robolectric.buildActivity(MainActivity::class.java, launcherIntent)
            controller = fixture
            fixture.create()
            created = true
            fixture.start().postCreate(null).resume().visible().topActivityResumed(true)
            val owner = checkNotNull(account)
            awaitFrame(fixture, "initial signed-out Bootstrap completion") {
                val state = owner.snapshot()
                state.operation == null && state.identity?.authenticated == false
            }
            block(fixture, owner)
        } catch (failure: Throwable) {
            primary = failure
            throw failure
        } finally {
            if (bridge != null) NoNativeLibrary.gate.getAndSet(null)?.release?.countDown()
            var cleanupFailure: Throwable? = null
            fun cleanup(action: () -> Unit): Boolean = try {
                action()
                true
            } catch (failure: Throwable) {
                val first = cleanupFailure
                if (first == null) cleanupFailure = failure else first.addSuppressed(failure)
                false
            }

            val windowClosed = cleanup { controller?.let { closeFixtureActivity(it, created) } }
            if (windowClosed) {
                val ownersClosed = cleanup { owners.close() }
                val recoveryClosed = cleanup { recovery?.let { closeFixtureRecovery(application, it) } }
                if (ownersClosed && recoveryClosed) {
                    val accountClosed = cleanup { account?.let { closeFixtureAccount(application, it) } }
                    if (accountClosed) bridge?.let { installed ->
                        cleanup { clearPendingProviderReady() }
                        cleanup { installed.close() }
                    }
                }
            }
            cleanupFailure?.let { failure ->
                val original = primary
                if (original == null) throw failure else original.addSuppressed(failure)
            }
        }
    }

    private fun closeFixtureActivity(controller: ActivityController<MainActivity>, created: Boolean) {
        val activity = controller.get()
        val decor = activity.window.peekDecorView()
        val ui = ReflectionHelpers.getField<CenteralNativeUi?>(activity, "ui")
        val host = ReflectionHelpers.getField<MainRootHost?>(activity, "host")
        val content = decor?.findViewById<ViewGroup>(android.R.id.content)
        if (host != null && host.view.parent != null) {
            check(content != null && host.view.parent === content)
            content.removeView(host.view)
        }
        activity.finish()
        controller.close()
        if (created) {
            check(activity.lifecycle.currentState == Lifecycle.State.DESTROYED) { "Fixture activity still active" }
        } else {
            // Robolectric cannot dispatch onDestroy when the first create() never returned.
            // The two observed failures occurred while attaching the shared-file and folder owners.
            check(host == null && ReflectionHelpers.getField<Any?>(activity, "folders") == null) {
                "Unexpected partial activity setup still owns features"
            }
            ReflectionHelpers.getField<SharedFileActivity?>(activity, "shared")?.let {
                it.finish()
                it.destroy()
            }
            ui?.close()
        }
        if (decor?.isAttachedToWindow == true) {
            check(activity.window.peekDecorView() === decor)
            activity.windowManager.removeViewImmediate(decor)
        }
        check(decor?.isAttachedToWindow != true)
        ui?.let {
            val job = it.scope.coroutineContext.job
            check(job.isCancelled && ReflectionHelpers.getField<Collection<*>>(it, "dialogs").isEmpty()) {
                "Fixture window still owns UI work or sheets"
            }
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
            while (!job.isCompleted && System.nanoTime() < deadline) {
                drainMainRootFixtureCallbacks()
                if (!job.isCompleted) Thread.sleep(2)
            }
            check(job.isCompleted) { "Fixture UI jobs must complete before process owners retire" }
        }
    }

    private fun closeFixtureAccount(application: CenteralApplication, owner: AccountOperationOwner<Identity>) {
        val type = ProcessAccountOperations::class.java
        fun checkOwner() {
            check(ReflectionHelpers.getStaticField<Any?>(type, "owner") === owner &&
                ReflectionHelpers.getStaticField<String?>(type, "filesPath") == application.filesDir.absolutePath)
        }
        synchronized(ProcessAccountOperations) {
            checkOwner()
            owner.close()
        }
        for (name in listOf("worker", "preparationWorker")) {
            val executor = ReflectionHelpers.getField<ExecutorService>(owner, name)
            check(executor.awaitTermination(3, TimeUnit.SECONDS)) { "Fixture account $name must join" }
        }
        synchronized(ProcessAccountOperations) {
            checkOwner()
            ReflectionHelpers.setStaticField(type, "owner", null)
            ReflectionHelpers.setStaticField(type, "filesPath", null)
        }
    }

    private fun closeFixtureRecovery(application: CenteralApplication, model: ManagedRemovalRecoveryModel) {
        val type = ManagedRemovalRecoveryModel::class.java
        fun checkOwner() {
            check(ReflectionHelpers.getStaticField<Any?>(type, "instance") === model &&
                ReflectionHelpers.getStaticField<Any?>(type, "application") === application)
            check(model.state.value.active == null) { "Accepted recovery must finish before fixture cleanup" }
        }
        synchronized(ManagedRemovalRecoveryModel.Companion) { checkOwner() }
        val scope = ReflectionHelpers.getField<CoroutineScope>(model, "scope")
        runBlocking { withTimeout(3_000) { scope.coroutineContext.job.cancelAndJoin() } }
        synchronized(ManagedRemovalRecoveryModel.Companion) {
            checkOwner()
            ReflectionHelpers.setStaticField(type, "instance", null)
            ReflectionHelpers.setStaticField(type, "application", null)
        }
    }

    private fun clearPendingProviderReady() {
        ReflectionHelpers.getStaticField<AtomicReference<String?>>(
            CenteralBackgroundService::class.java, "pendingProviderReady").set(null)
    }

    class BootstrapGate(val failure: String? = null) {
        val calls = AtomicInteger()
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
    }

    @Implements(value = RustBridge::class, isInAndroidSdk = false)
    class NoNativeLibrary {
        @Implementation
        fun nativeBootstrap(filesDir: String): String {
            gate.get()?.let {
                it.calls.incrementAndGet()
                it.entered.countDown()
                check(it.release.await(60, TimeUnit.SECONDS)) { "Fixture Bootstrap was not released" }
                it.failure?.let { message -> error(message) }
            }
            return """{"authenticated":false,"public_id":""}"""
        }

        @Implementation
        fun nativeRestoreAccount(seedHex: String): String {
            restoreCalls.incrementAndGet()
            error("An unsent fixture draft must not reach native Restore")
        }

        @Implementation
        fun nativeJoinDeviceInvite(payload: String, deviceName: String, platform: String): String {
            joinCalls.incrementAndGet()
            error("An unsent fixture draft must not reach native Join")
        }

        companion object {
            val gate = AtomicReference<BootstrapGate?>()
            val restoreCalls = AtomicInteger()
            val joinCalls = AtomicInteger()
            @JvmStatic @Implementation fun __staticInitializer__() {
                ReflectionHelpers.setStaticField(RustBridge::class.java, "INSTANCE",
                    Shadow.newInstanceOf(RustBridge::class.java))
            }
        }
    }
}
