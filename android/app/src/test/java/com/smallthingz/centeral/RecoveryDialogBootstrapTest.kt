package com.smallthingz.centeral

import android.app.Dialog
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import androidx.activity.OnBackPressedDispatcherOwner
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.text.AnnotatedString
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
import org.robolectric.shadows.ShadowDialog
import org.robolectric.util.ReflectionHelpers

/** Actual host Compose semantics; JNI is shadowed and no device input is sent. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w320dp-h480dp-mdpi", shadows = [RecoveryDialogBootstrapTest.NoNativeLibrary::class])
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class RecoveryDialogBootstrapTest {
    @Test
    fun unsentRestoreDraftKeepsDraftControlsDuringBootstrap() = withActivity { controller, owner ->
        val initialSecure = controller.get().window.attributes.flags and WindowManager.LayoutParams.FLAG_SECURE
        // Settle and reopen normally before checking the other dismissal path.
        for (useBack in listOf(false, true)) {
            awaitFrame(controller, "idle signed-out Restore opener") {
                owner.snapshot().operation == null &&
                    button(activityNodes(controller), "Restore with recovery key")?.let {
                        !it.config.contains(SemanticsProperties.Disabled)
                    } == true
            }
            val opener = requireNotNull(button(activityNodes(controller), "Restore with recovery key"))
            assertFalse(opener.config.contains(SemanticsProperties.Disabled))
            assertTrue(requireNotNull(opener.config[SemanticsActions.OnClick].action).invoke())
            awaitFrame(controller, "actual Restore dialog") { recoveryDialog() != null }
            val draft = onboardingDrafts(controller.get())
            val initialDraft = if (useBack) "3".repeat(64) else "1".repeat(64)
            val editedDraft = if (useBack) "4".repeat(64) else "2".repeat(64)
            val initialField = requireNotNull(recoveryDialog()).field
            assertTrue(requireNotNull(initialField.config[SemanticsActions.SetText].action)
                .invoke(AnnotatedString(initialDraft)))
            awaitFrame(controller, "synthetic unsent draft") { draft.recoveryKey == initialDraft }
            val identity = owner.snapshot().identity
            val generation = owner.snapshot().accountGeneration
            val gate = BootstrapGate()
            NoNativeLibrary.gate.set(gate)
            try {
                assertTrue(owner.reconcile())
                // Bind assertions to delivered Bootstrap composition, not stale idle controls.
                awaitFrame(controller, "delivered Bootstrap with retained Restore dialog") {
                    gate.entered.count == 0L && owner.snapshot().operation == AccountOperation.Bootstrap &&
                        activityNodes(controller).any { hasText(it, "Checking account…") } &&
                        recoveryDialog()?.nodes?.any {
                            (hasText(it, "Restore") || hasText(it, "Restoring…")) &&
                                it.config.contains(SemanticsActions.OnClick) &&
                                it.config.contains(SemanticsProperties.Disabled)
                        } == true
                }
                assertEquals(identity, owner.snapshot().identity)
                assertEquals(generation, owner.snapshot().accountGeneration)
                assertEquals(initialDraft, draft.recoveryKey)
                val shown = requireNotNull(recoveryDialog())
                assertFalse("An unsent draft must not report an actual Restore",
                    shown.nodes.any { hasText(it, "Restoring…") })
                val submit = requireNotNull(button(shown.nodes, "Restore"))
                val cancel = requireNotNull(button(shown.nodes, "Cancel"))
                assertTrue("Bootstrap must still block Restore submission",
                    submit.config.contains(SemanticsProperties.Disabled))
                assertFalse("Bootstrap does not own the draft",
                    shown.field.config.contains(SemanticsProperties.Disabled))
                assertFalse("Cancel must agree with the existing Back admission",
                    cancel.config.contains(SemanticsProperties.Disabled))
                assertTrue(shown.field.config.contains(SemanticsProperties.Password))
                assertTrue(controller.get().window.attributes.flags and WindowManager.LayoutParams.FLAG_SECURE != 0)
                assertTrue(requireNotNull(shown.field.config[SemanticsActions.SetText].action)
                    .invoke(AnnotatedString(editedDraft)))
                awaitFrame(controller, "edited draft during Bootstrap") { draft.recoveryKey == editedDraft }
                if (useBack) {
                    (shown.dialog as OnBackPressedDispatcherOwner).onBackPressedDispatcher.onBackPressed()
                } else {
                    assertTrue(requireNotNull(cancel.config[SemanticsActions.OnClick].action).invoke())
                }
                awaitFrame(controller, "dismissed draft while Bootstrap continues") {
                    !shown.dialog.isShowing && !draft.restoreOpen &&
                        controller.get().window.attributes.flags and WindowManager.LayoutParams.FLAG_SECURE == initialSecure
                }
                assertEquals("", draft.recoveryKey)
                assertEquals(AccountOperation.Bootstrap, owner.snapshot().operation)
                assertEquals(0, NoNativeLibrary.restoreCalls.get())
                assertEquals(initialSecure,
                    controller.get().window.attributes.flags and WindowManager.LayoutParams.FLAG_SECURE)
            } finally {
                gate.release.countDown()
                NoNativeLibrary.gate.compareAndSet(gate, null)
            }
            awaitFrame(controller, "Bootstrap completion before normal dialog reopening") {
                owner.snapshot().operation == null && recoveryDialog() == null
            }
        }
    }

    @Test
    fun restoreDraftTabAndShiftTabMoveFocusWithoutEditing() = withKeyboardActivity { controller, owner ->
        val initialSecure = controller.get().window.attributes.flags and WindowManager.LayoutParams.FLAG_SECURE
        awaitFrame(controller, "idle signed-out Restore opener for key navigation") {
            owner.snapshot().operation == null &&
                button(activityNodes(controller), "Restore with recovery key")?.let {
                    !it.config.contains(SemanticsProperties.Disabled)
                } == true
        }
        assertTrue(requireNotNull(requireNotNull(button(activityNodes(controller), "Restore with recovery key"))
            .config[SemanticsActions.OnClick].action).invoke())
        awaitFrame(controller, "actual Restore dialog for key navigation") { recoveryDialog() != null }
        val drafts = onboardingDrafts(controller.get())
        val syntheticDraft = "1".repeat(64)
        val identity = owner.snapshot().identity
        val generation = owner.snapshot().accountGeneration
        val initialField = requireNotNull(recoveryDialog()).field
        assertTrue(requireNotNull(initialField.config[SemanticsActions.SetText].action)
            .invoke(AnnotatedString(syntheticDraft)))
        awaitFrame(controller, "synthetic Restore draft and keyboard-mode windows before key navigation") {
            val activityDecor = controller.get().window.decorView
            val dialogDecor = recoveryDialog()?.dialog?.window?.decorView ?: return@awaitFrame false
            val activityRoots = roots(activityDecor)
            val dialogRoots = roots(dialogDecor)
            drafts.recoveryKey == syntheticDraft &&
                !activityDecor.isInTouchMode && !dialogDecor.isInTouchMode &&
                activityRoots.isNotEmpty() && dialogRoots.isNotEmpty() &&
                (activityRoots + dialogRoots).all { (it as? View)?.isInTouchMode == false }
        }
        fun focused(node: SemanticsNode): Boolean =
            node.config.contains(SemanticsProperties.Focused) && node.config[SemanticsProperties.Focused]
        fun focusedActions(shown: RecoveryDialogView) = listOfNotNull(
            button(shown.nodes, "Cancel"), button(shown.nodes, "Restore"),
        ).filter(::focused)
        fun assertDraftOwnership() {
            assertEquals(syntheticDraft, drafts.recoveryKey)
            assertEquals(identity, owner.snapshot().identity)
            assertEquals(generation, owner.snapshot().accountGeneration)
            assertNull(owner.snapshot().operation)
            assertEquals(0, NoNativeLibrary.restoreCalls.get())
            assertEquals(0, NoNativeLibrary.joinCalls.get())
            assertTrue(requireNotNull(recoveryDialog()).field.config.contains(SemanticsProperties.Password))
            assertTrue(controller.get().window.attributes.flags and WindowManager.LayoutParams.FLAG_SECURE != 0)
        }
        val dispatchReturns = mutableListOf<String>()
        fun navigationDiagnostic(): String {
            val shown = ShadowDialog.getShownDialogs().asSequence().filter { it.isShowing }.take(4)
                .mapNotNull { dialog ->
                    val decor = dialog.window?.decorView ?: return@mapNotNull null
                    val all = nodes(decor)
                    if (all.none { hasText(it, "Restore account") }) null else Triple(dialog, decor, all)
                }.firstOrNull()
                ?: return "dispatchReturns=$dispatchReturns; matchingRestoreDialog=absent"
            val (_, decor, all) = shown
            fun viewState(view: View) = "focused=${view.isFocused},hasFocus=${view.hasFocus()}," +
                "windowFocus=${view.hasWindowFocus()},touch=${view.isInTouchMode},attached=${view.isAttachedToWindow}"
            val rootStates = roots(decor).take(4).map { root ->
                (root as? View)?.let { "${it.javaClass.simpleName}:${viewState(it)}" } ?: "nonViewRoot"
            }
            val semanticStates = all.take(32).map { node ->
                val config = node.config
                "id=${node.id},children=${node.children.take(8).map { it.id }}," +
                    "cancel=${hasText(node, "Cancel")},restore=${hasText(node, "Restore")}," +
                    "editable=${config.contains(SemanticsProperties.EditableText)}," +
                    "click=${config.contains(SemanticsActions.OnClick)}," +
                    "hasFocused=${config.contains(SemanticsProperties.Focused)},focused=${focused(node)}," +
                    "disabled=${config.contains(SemanticsProperties.Disabled)}," +
                    "merge=${config.isMergingSemanticsOfDescendants}"
            }
            return "dispatchReturns=$dispatchReturns; decor=${viewState(decor)}; " +
                "androidFocusClass=${decor.findFocus()?.javaClass?.simpleName ?: "none"}; " +
                "roots=$rootStates; nodeCount=${all.size}; nodes=$semanticStates"
        }
        fun dispatchTab(shift: Boolean) {
            val dialog = requireNotNull(recoveryDialog()).dialog
            val downTime = android.os.SystemClock.uptimeMillis()
            val modifiers = if (shift) android.view.KeyEvent.META_SHIFT_ON or
                android.view.KeyEvent.META_SHIFT_LEFT_ON else 0
            fun event(action: Int) = android.view.KeyEvent(
                downTime, android.os.SystemClock.uptimeMillis(), action, android.view.KeyEvent.KEYCODE_TAB,
                0, modifiers, android.view.KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0,
                android.view.InputDevice.SOURCE_KEYBOARD,
            )
            try {
                val handled = dialog.dispatchKeyEvent(event(android.view.KeyEvent.ACTION_DOWN))
                dispatchReturns += "down:shift=$shift,handled=$handled"
            } finally {
                val handled = dialog.dispatchKeyEvent(event(android.view.KeyEvent.ACTION_UP))
                dispatchReturns += "up:shift=$shift,handled=$handled"
            }
        }
        val field = requireNotNull(recoveryDialog()).field
        assertTrue(requireNotNull(field.config[SemanticsActions.RequestFocus].action).invoke())
        awaitFrame(controller, "actual Restore field focus before Tab") {
            recoveryDialog()?.field?.let(::focused) == true
        }
        assertDraftOwnership()

        dispatchTab(shift = false)
        assertDraftOwnership()
        awaitFrame(controller, "Tab moves from Restore field to an own-dialog action", diagnostics = ::navigationDiagnostic) {
            recoveryDialog()?.let { shown ->
                !focused(shown.field) && focusedActions(shown).size == 1
            } == true
        }
        val action = focusedActions(requireNotNull(recoveryDialog())).single()
        assertFalse(action.config.contains(SemanticsProperties.Disabled))
        assertDraftOwnership()

        dispatchTab(shift = true)
        assertDraftOwnership()
        awaitFrame(controller, "Shift+Tab returns from the action to the Restore field", diagnostics = ::navigationDiagnostic) {
            recoveryDialog()?.let { shown ->
                focused(shown.field) && focusedActions(shown).isEmpty()
            } == true
        }
        assertDraftOwnership()
        val shown = requireNotNull(recoveryDialog())
        assertTrue(requireNotNull(requireNotNull(button(shown.nodes, "Cancel"))
            .config[SemanticsActions.OnClick].action).invoke())
        awaitFrame(controller, "Restore key-navigation draft cancelled normally") {
            !shown.dialog.isShowing && recoveryDialog() == null && !drafts.restoreOpen &&
                drafts.recoveryKey.isEmpty() &&
                controller.get().window.attributes.flags and WindowManager.LayoutParams.FLAG_SECURE == initialSecure
        }
        assertEquals(0, NoNativeLibrary.restoreCalls.get())
        assertEquals(0, NoNativeLibrary.joinCalls.get())
    }

    @Test
    fun unsentJoinDraftKeepsDraftControlsDuringBootstrap() = withActivity { controller, owner ->
        // The scanner itself is not launched: the third case starts from a retained scanned draft.
        for ((scanned, useBack) in listOf(false to false, false to true, true to false)) {
            awaitFrame(controller, "idle signed-out Join opener", diagnostics = {
                val state = owner.snapshot()
                val activity = controller.get()
                val decor = activity.window.decorView
                val all = activityNodes(controller)
                val labelled = all.filter { hasText(it, "Connect to a device") }
                val clickable = labelled.filter { it.config.contains(SemanticsActions.OnClick) }
                val authenticated = state.identity?.let {
                    ReflectionHelpers.getField<Boolean>(it, "authenticated")
                }
                "Join opener fixture (scanned=$scanned, useBack=$useBack): operation=${state.operation}, authenticated=$authenticated, " +
                    "generation=${state.accountGeneration}, lifecycle=${activity.lifecycle.currentState}, " +
                    "windowFocus=${decor.hasWindowFocus()}, attached=${decor.isAttachedToWindow}, " +
                    "roots=${roots(decor).size}, nodes=${all.size}, labelled=${labelled.size}, " +
                    "clickable=${clickable.size}, enabled=${clickable.count { !it.config.contains(SemanticsProperties.Disabled) }}, " +
                    "checkingLabels=${all.count { hasText(it, "Checking account…") }}, " +
                    "createLabels=${all.count { hasText(it, "Create account") }}, " +
                    "restoreLabels=${all.count { hasText(it, "Restore with recovery key") }}; " +
                    runCatching { renderDiagnostic(decor, all) }.getOrElse {
                        "renderDiagnosticError=${it.javaClass.simpleName}"
                    }
            }) {
                owner.snapshot().operation == null &&
                    button(activityNodes(controller), "Connect to a device")?.let {
                        !it.config.contains(SemanticsProperties.Disabled)
                    } == true
            }
            val opener = requireNotNull(button(activityNodes(controller), "Connect to a device"))
            assertTrue(requireNotNull(opener.config[SemanticsActions.OnClick].action).invoke())
            awaitFrame(controller, "actual Connect device dialog") { joinDialog() != null }
            val drafts = onboardingDrafts(controller.get())
            val initialDraft = "fixture unsent pairing draft"
            if (scanned) {
                drafts.editInvite(initialDraft, fromScanner = true)
                awaitFrame(controller, "retained scanned draft") {
                    joinDialog()?.nodes?.any { hasText(it, "Pairing details ready") } == true
                }
            } else {
                val field = requireNotNull(joinDialog()).field()
                assertTrue(requireNotNull(field.config[SemanticsActions.SetText].action)
                    .invoke(AnnotatedString(initialDraft)))
                awaitFrame(controller, "unsent pairing draft") { drafts.invite == initialDraft }
            }
            val identity = owner.snapshot().identity
            val generation = owner.snapshot().accountGeneration
            val gate = BootstrapGate()
            NoNativeLibrary.gate.set(gate)
            try {
                assertTrue(owner.reconcile())
                awaitFrame(controller, "delivered Bootstrap with retained Join dialog", diagnostics = {
                    val state = owner.snapshot()
                    val activityDecor = controller.get().window.decorView
                    val activityAll = activityNodes(controller)
                    val joinWindows = ShadowDialog.getShownDialogs().filter { it.isShowing }.mapNotNull { dialog ->
                        val decor = dialog.window?.decorView ?: return@mapNotNull null
                        val all = nodes(decor)
                        if (all.none { hasText(it, "Connect device") }) null else decor to all
                    }
                    val dialogStates = joinWindows.take(4).mapIndexed { index, (decor, all) ->
                        val labelled = all.filter { hasText(it, "Checking…") }
                        val clickable = labelled.filter { it.config.contains(SemanticsActions.OnClick) }
                        val render = runCatching { renderDiagnostic(decor, all) }.getOrElse {
                            "renderDiagnosticError=${it.javaClass.simpleName}"
                        }
                        "dialog$index[checkingLabels=${labelled.size}, checkingClickables=${clickable.size}, " +
                            "disabledCheckingClickables=${clickable.count { it.config.contains(SemanticsProperties.Disabled) }}; $render]"
                    }
                    val activityRender = runCatching { renderDiagnostic(activityDecor, activityAll) }.getOrElse {
                        "renderDiagnosticError=${it.javaClass.simpleName}"
                    }
                    "Join Bootstrap fixture (scanned=$scanned, useBack=$useBack): " +
                        "gateEntered=${gate.entered.count}, gateRelease=${gate.release.count}, " +
                        "operation=${state.operation}, generation=${state.accountGeneration}, " +
                        "activityCheckingLabels=${activityAll.count { hasText(it, "Checking account…") }}, " +
                        "liveJoinDialogs=${joinWindows.size}; activityRender[$activityRender]; dialogs=$dialogStates"
                }) {
                    gate.entered.count == 0L && owner.snapshot().operation == AccountOperation.Bootstrap &&
                        activityNodes(controller).any { hasText(it, "Checking account…") } &&
                        joinDialog()?.nodes?.let { button(it, "Checking…") }?.let {
                            it.config.contains(SemanticsProperties.Disabled)
                        } == true
                }
                assertEquals(identity, owner.snapshot().identity)
                assertEquals(generation, owner.snapshot().accountGeneration)
                assertEquals(initialDraft, drafts.invite)
                var shown = requireNotNull(joinDialog())
                assertFalse("An unsent draft must not report a submitted Join",
                    shown.nodes.any { hasText(it, "Waiting for approval on an existing device") })
                assertTrue("Bootstrap must still block Join submission",
                    requireNotNull(button(shown.nodes, "Checking…")).config.contains(SemanticsProperties.Disabled))
                assertTrue("Scanner launch must remain disabled during Bootstrap",
                    requireNotNull(button(shown.nodes, if (scanned) "Scan another QR code" else "Scan QR code"))
                        .config.contains(SemanticsProperties.Disabled))
                assertFalse("Visible Cancel must agree with the existing Back admission",
                    requireNotNull(button(shown.nodes, "Cancel")).config.contains(SemanticsProperties.Disabled))
                if (scanned) {
                    val manual = requireNotNull(button(shown.nodes, "Enter a code instead"))
                    assertFalse("Bootstrap does not own the draft mode",
                        manual.config.contains(SemanticsProperties.Disabled))
                    assertTrue(requireNotNull(manual.config[SemanticsActions.OnClick].action).invoke())
                    awaitFrame(controller, "focused manual pairing entry during Bootstrap") {
                        joinDialog()?.nodes?.any {
                            it.config.contains(SemanticsProperties.EditableText) &&
                                it.config.contains(SemanticsProperties.Focused) &&
                                it.config[SemanticsProperties.Focused]
                        } == true && drafts.invite.isEmpty() && !drafts.scanned
                    }
                    shown = requireNotNull(joinDialog())
                }
                val field = shown.field()
                assertFalse("Bootstrap does not own the pairing draft",
                    field.config.contains(SemanticsProperties.Disabled))
                val editedDraft = "fixture edited pairing draft"
                assertTrue(requireNotNull(field.config[SemanticsActions.SetText].action)
                    .invoke(AnnotatedString(editedDraft)))
                awaitFrame(controller, "edited pairing draft during Bootstrap") { drafts.invite == editedDraft }
                shown = requireNotNull(joinDialog())
                if (useBack) {
                    (shown.dialog as OnBackPressedDispatcherOwner).onBackPressedDispatcher.onBackPressed()
                } else {
                    val cancel = requireNotNull(button(shown.nodes, "Cancel"))
                    assertTrue(requireNotNull(cancel.config[SemanticsActions.OnClick].action).invoke())
                }
                awaitFrame(controller, "dismissed Join draft while Bootstrap continues") {
                    !shown.dialog.isShowing && joinDialog() == null && drafts.invite.isEmpty()
                }
                assertEquals(AccountOperation.Bootstrap, owner.snapshot().operation)
                assertEquals(0, NoNativeLibrary.joinCalls.get())
                assertEquals(0, NoNativeLibrary.restoreCalls.get())
            } finally {
                gate.release.countDown()
                NoNativeLibrary.gate.compareAndSet(gate, null)
            }
            awaitFrame(controller, "Bootstrap completion before normal Join reopening") {
                owner.snapshot().operation == null && joinDialog() == null
            }
        }
    }

    private data class JoinDialogView(val dialog: Dialog, val nodes: List<SemanticsNode>) {
        fun field(): SemanticsNode = nodes.single { it.config.contains(SemanticsProperties.EditableText) }
    }

    private fun joinDialog(): JoinDialogView? = ShadowDialog.getShownDialogs()
        .filter { it.isShowing }.mapNotNull { dialog ->
            val nodes = dialog.window?.decorView?.let(::nodes).orEmpty()
            if (nodes.none { hasText(it, "Connect device") }) null else JoinDialogView(dialog, nodes)
        }.singleOrNull()

    private data class RecoveryDialogView(val dialog: Dialog, val nodes: List<SemanticsNode>, val field: SemanticsNode)

    private fun recoveryDialog(): RecoveryDialogView? = ShadowDialog.getShownDialogs()
        .filter { it.isShowing }.mapNotNull { dialog ->
            val nodes = dialog.window?.decorView?.let(::nodes).orEmpty()
            if (nodes.none { hasText(it, "Restore account") }) return@mapNotNull null
            val field = nodes.singleOrNull {
                it.config.contains(SemanticsProperties.EditableText) &&
                    it.config.contains(SemanticsProperties.Password)
            } ?: return@mapNotNull null
            RecoveryDialogView(dialog, nodes, field)
        }.singleOrNull()

    private fun activityNodes(controller: ActivityController<MainActivity>) = nodes(controller.get().window.decorView)

    private fun hasText(node: SemanticsNode, text: String): Boolean =
        node.config.contains(SemanticsProperties.Text) && node.config[SemanticsProperties.Text].any { it.text == text }

    // Keep disabled nodes: a failing baseline must reach assertions, not a lookup timeout.
    private fun button(nodes: List<SemanticsNode>, text: String): SemanticsNode? =
        nodes.singleOrNull { hasText(it, text) && it.config.contains(SemanticsActions.OnClick) }

    private fun roots(view: View): List<ViewRootForTest> = buildList {
        fun visit(current: View) {
            if (current is ViewRootForTest) add(current)
            if (current is ViewGroup) repeat(current.childCount) { visit(current.getChildAt(it)) }
        }
        visit(view)
    }

    private fun nodes(view: View): List<SemanticsNode> = buildList {
        fun visit(node: SemanticsNode) {
            add(node)
            node.children.forEach(::visit)
        }
        roots(view).forEach { visit(it.semanticsOwner.rootSemanticsNode) }
    }

    private fun renderDiagnostic(decor: View, all: List<SemanticsNode>): String {
        val contexts = roots(decor).take(4).map { root ->
            var current = root as? View
            var context: Any? = null
            var hops = 0
            while (current != null && hops < 16) {
                context = current.getTag(androidx.compose.ui.R.id.androidx_compose_ui_view_composition_context)
                if (context != null || current === decor) break
                current = current.parent as? View
                hops++
            }
            when (val existing = context) {
                null -> "tag=absent,hops=$hops"
                is androidx.compose.runtime.Recomposer ->
                    "state=${existing.currentState.value},changes=${existing.changeCount},pending=${existing.hasPendingWork}"
                else -> "tagType=${existing.javaClass.simpleName}"
            }
        }
        val semantics = all.take(8).map { node ->
            val config = node.config
            val role = if (config.contains(SemanticsProperties.Role)) config[SemanticsProperties.Role].toString() else "none"
            "id=${node.id},role=$role,text=${config.contains(SemanticsProperties.Text)}," +
                "progress=${config.contains(SemanticsProperties.ProgressBarRangeInfo)}," +
                "click=${config.contains(SemanticsActions.OnClick)},disabled=${config.contains(SemanticsProperties.Disabled)}," +
                "focused=${config.contains(SemanticsProperties.Focused) && config[SemanticsProperties.Focused]}"
        }
        return "rootContexts=$contexts; semanticsSample=$semantics"
    }

    private fun awaitFrame(
        controller: ActivityController<MainActivity>,
        description: String,
        diagnostics: () -> String = { "" },
        ready: () -> Boolean,
    ) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
        do {
            shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            val views = listOf(controller.get().window.decorView) +
                ShadowDialog.getShownDialogs().filter { it.isShowing }.mapNotNull { it.window?.decorView }
            views.forEach { view ->
                view.measure(View.MeasureSpec.makeMeasureSpec(320, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(480, View.MeasureSpec.EXACTLY))
                view.layout(0, 0, 320, 480)
                roots(view).forEach { it.measureAndLayoutForTest() }
            }
            if (ready()) return
            Thread.sleep(2)
        } while (System.nanoTime() < deadline)
        val detail = runCatching(diagnostics).getOrElse { "Fixture diagnostic failed: ${it.javaClass.simpleName}" }
        fail("Timed out waiting for $description; no dialog semantics result established" +
            if (detail.isEmpty()) "" else "; $detail")
    }

    private fun captureFixtureRecomposers(decor: View): List<androidx.compose.runtime.Recomposer> {
        val composeRoots = roots(decor)
        check(composeRoots.isNotEmpty()) { "Fixture Compose roots unavailable before Activity close" }
        return composeRoots.map { root ->
            var current = root as? View
            var context: Any? = null
            var hops = 0
            while (current != null && hops < 16) {
                context = current.getTag(androidx.compose.ui.R.id.androidx_compose_ui_view_composition_context)
                if (context != null || current === decor) break
                current = current.parent as? View
                hops++
            }
            check(context is androidx.compose.runtime.Recomposer) {
                "Fixture-owned recomposer unavailable before Activity close (hops=$hops)"
            }
            context
        }.distinct()
    }

    private fun awaitFixtureCompositionShutdown(
        recomposers: List<androidx.compose.runtime.Recomposer>,
        deadline: Long,
    ) {
        if (recomposers.isEmpty()) return // Capture failure is retained by the cleanup aggregator.
        check(System.nanoTime() < deadline) { "Cleanup deadline elapsed before Compose shutdown" }
        do {
            // Run normal queued cancellation/frame callbacks even if shutdown was synchronous.
            shadowOf(Looper.getMainLooper()).idleFor(java.time.Duration.ofMillis(16))
            if (recomposers.all {
                    it.currentState.value == androidx.compose.runtime.Recomposer.State.ShutDown
                }) return
            Thread.sleep(2)
        } while (System.nanoTime() < deadline)
        fail("Fixture-owned recomposers did not shut down: ${recomposers.map { it.currentState.value }}")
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

    private fun withKeyboardActivity(block: (ActivityController<MainActivity>, AccountOperationOwner<Any>) -> Unit) {
        val instrumentation = androidx.test.platform.app.InstrumentationRegistry.getInstrumentation()
        val previousTouchMode = org.robolectric.shadows.ShadowWindowManagerGlobal.getInTouchMode()
        var primaryFailure: Throwable? = null
        try {
            // Direct Dialog key dispatch bypasses Android's upstream input-mode transition.
            // Establish keyboard mode before the fixture creates any window or Compose root.
            instrumentation.setInTouchMode(false)
            check(!org.robolectric.shadows.ShadowWindowManagerGlobal.getInTouchMode()) {
                "Keyboard fixture touch-mode admission failed"
            }
            withActivity(block)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            try {
                instrumentation.setInTouchMode(previousTouchMode)
                check(org.robolectric.shadows.ShadowWindowManagerGlobal.getInTouchMode() == previousTouchMode) {
                    "Keyboard fixture touch-mode restoration failed"
                }
            } catch (cleanupFailure: Throwable) {
                val primary = primaryFailure
                if (primary == null) throw cleanupFailure else primary.addSuppressed(cleanupFailure)
            }
        }
    }

    private fun withActivity(block: (ActivityController<MainActivity>, AccountOperationOwner<Any>) -> Unit) {
        resetProcessAccountOwner()
        clearPendingProviderReady()
        NoNativeLibrary.gate.set(null)
        NoNativeLibrary.restoreCalls.set(0)
        NoNativeLibrary.joinCalls.set(0)
        val fixtureApplication = org.robolectric.RuntimeEnvironment.getApplication()
        val controller = Robolectric.buildActivity(MainActivity::class.java)
        var nativeBridgeFixture: AutoCloseable? = null
        var primaryFailure: Throwable? = null
        try {
            nativeBridgeFixture = installFixtureRustBridge()
            controller.setup().visible()
            val owner = processAccountOwner()
            awaitFrame(controller, "initial signed-out Bootstrap completion") {
                owner.snapshot().operation == null && owner.snapshot().identity?.let {
                    !ReflectionHelpers.getField<Boolean>(it, "authenticated")
                } == true
            }
            block(controller, owner)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            NoNativeLibrary.gate.getAndSet(null)?.release?.countDown()
            val compositionCleanupDeadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
            var fixtureRecomposers = emptyList<androidx.compose.runtime.Recomposer>()
            var cleanupFailure: Throwable? = null
            var recoveryOwnerJoined = false
            for (cleanup in listOf<() -> Unit>(
                { fixtureRecomposers = captureFixtureRecomposers(controller.get().window.decorView) },
                { controller.close() },
                { awaitFixtureCompositionShutdown(fixtureRecomposers, compositionCleanupDeadline) },
                {
                    check(cleanupFailure == null) { "Activity and Compose must close before recovery fixture cleanup" }
                    resetFixtureRemovalRecovery(fixtureApplication)
                    recoveryOwnerJoined = true
                },
                {
                    check(recoveryOwnerJoined) { "Recovery worker must join before account owner reset" }
                    resetProcessAccountOwner()
                },
                { clearPendingProviderReady() },
                {
                    nativeBridgeFixture?.let {
                        check(cleanupFailure == null) { "Fixture RustBridge restoration owed: earlier cleanup failed" }
                        it.close()
                    }
                },
            )) {
                try { cleanup() } catch (failure: Throwable) {
                    val previous = cleanupFailure
                    if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
                }
            }
            cleanupFailure?.let { failure ->
                val primary = primaryFailure
                if (primary == null) throw failure else primary.addSuppressed(failure)
            }
        }
    }

    @Suppress("UNCHECKED_CAST")
    private fun processAccountOwner(): AccountOperationOwner<Any> = requireNotNull(
        ReflectionHelpers.getStaticField<AccountOperationOwner<*>?>(
            Class.forName("com.smallthingz.centeral.ProcessAccountOperations"), "owner")) as AccountOperationOwner<Any>

    private fun resetProcessAccountOwner() {
        val singleton = Class.forName("com.smallthingz.centeral.ProcessAccountOperations")
        ReflectionHelpers.getStaticField<AccountOperationOwner<*>?>(singleton, "owner")?.let {
            it.close()
            val worker = ReflectionHelpers.getField<ExecutorService>(it, "worker")
            assertTrue("Account worker must be joined", worker.awaitTermination(3, TimeUnit.SECONDS))
        }
        ReflectionHelpers.setStaticField(singleton, "owner", null)
        ReflectionHelpers.setStaticField(singleton, "filesPath", null)
    }

    private fun resetFixtureRemovalRecovery(fixtureApplication: android.app.Application) {
        val singleton = com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryModel::class.java
        val model = ReflectionHelpers.getStaticField<com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryModel?>(
            singleton, "instance")
        val application = ReflectionHelpers.getStaticField<CenteralApplication?>(singleton, "application")
        if (model == null) {
            check(application == null) { "Recovery Application exists without its owner" }
            return
        }
        check(application === fixtureApplication) { "Recovery fixture Application ownership changed" }
        check(model.state.value.active == null) { "Accepted removal recovery must finish before fixture cleanup" }
        val scope = ReflectionHelpers.getField<CoroutineScope>(model, "scope")
        runBlocking { withTimeout(3_000) { scope.coroutineContext.job.cancelAndJoin() } }
        check(ReflectionHelpers.getStaticField<Any?>(singleton, "instance") === model &&
            ReflectionHelpers.getStaticField<Any?>(singleton, "application") === application) {
            "Recovery singleton ownership changed before fixture reset"
        }
        ReflectionHelpers.setStaticField(singleton, "instance", null)
        ReflectionHelpers.setStaticField(singleton, "application", null)
    }

    private fun clearPendingProviderReady() {
        ReflectionHelpers.getStaticField<AtomicReference<String?>>(
            CenteralBackgroundService::class.java, "pendingProviderReady").set(null)
    }

    class BootstrapGate {
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
    }

    @Implements(value = RustBridge::class, isInAndroidSdk = false)
    class NoNativeLibrary {
        @Implementation
        fun nativeBootstrap(filesDir: String): String {
            gate.get()?.let {
                it.entered.countDown()
                check(it.release.await(60, TimeUnit.SECONDS)) { "Fixture Bootstrap was not released" }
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
