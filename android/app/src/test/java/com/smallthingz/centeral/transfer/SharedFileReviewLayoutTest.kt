package com.smallthingz.centeral.transfer

import android.app.Application
import android.os.Handler
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.compose.runtime.*
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.input.InputModeManager
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.text.TextLayoutResult
import androidx.compose.ui.unit.Density
import com.smallthingz.centeral.CenteralTheme
import com.smallthingz.centeral.OwnedComposeFixture
import com.smallthingz.centeral.ThemeMode
import java.time.Duration
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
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
import org.robolectric.shadows.ShadowDialog
import org.robolectric.util.ReflectionHelpers

/** Owned real Compose dialog only. No provider, transfer, grant, native account or phone action. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE, qualifiers = "w360dp-h640dp-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class SharedFileReviewLayoutTest {
    @Test fun explicitSelectionAndReadableRecoveryRemainReachableAcrossThemesAndLargeText() = reviewDialog(false)

    @Test fun pickedFilesReviewKeepsTheOriginalRecipientAtLargeText() = reviewDialog(true)

    private fun reviewDialog(pickerScenesOnly: Boolean) {
        val initialFontScale = if (pickerScenesOnly) 2f else 1f
        val controller by lazy { Robolectric.buildActivity(ComponentActivity::class.java) }
        val paused = ShadowChoreographer.isPaused()
        val delay = ShadowChoreographer.getFrameDelay()
        val instrumentation = androidx.test.platform.app.InstrumentationRegistry.getInstrumentation()
        val previousTouchMode = org.robolectric.shadows.ShadowWindowManagerGlobal.getInTouchMode()
        val previousFontScale = RuntimeEnvironment.getFontScale()
        val theme = mutableStateOf(ThemeMode.Light)
        val font = mutableStateOf(initialFontScale)
        val selected = mutableStateOf<TransferRecipient?>(null)
        val error = mutableStateOf<String?>(null)
        val loading = mutableStateOf(false)
        val lookupScene = mutableStateOf(false)
        val feedback = SharedFileReviewFeedback()
        val recipientRevision = mutableLongStateOf(0L)
        val reads = mutableListOf<CompletableFuture<List<TransferRecipient>>>()
        val main = Handler(Looper.getMainLooper())
        var manualRefreshes = 0
        val open = mutableStateOf(false)
        val sending = mutableStateOf(false)
        val cleanupState = mutableStateOf<SharedFileSnapshot?>(null)
        var cleanupRetries = 0
        val recipient = TransferRecipient("a".repeat(64), "b".repeat(64))
        val choices = mutableStateOf(listOf(TransferRecipientLabel(recipient, "Your account", "Personal laptop")))
        val filename = if (pickerScenesOnly) "Trip notes.txt" else "Quarterly planning notes — final reviewed copy for the shared project.txt"
        val details = mutableStateOf<SharedFileDetails?>(SharedFileDetails(filename, 4096))
        val detailsLoading = mutableStateOf(false)
        val detailsError = mutableStateOf<String?>(null)
        val fileProgress = mutableStateOf<String?>(null)
        val previewingLaterFile = mutableStateOf(false)
        val canKeepDraft = mutableStateOf(false)
        var keptDrafts = 0
        val previewFilename = "Second photo from the selected album.jpg"
        var detailRequests = 0
        var observedTheme: ThemeMode? = null
        var observedFontScale: Float? = null
        var observedColor = Color.Unspecified
        var presentationDiagnostic = "Dialog presentation has not been observed"
        var sends = 0
        var cancellations = 0
        var closes = 0
        var host: ComposeView? = null
        var compose: OwnedComposeFixture? = null
        var primary: Throwable? = null
        val recipientRefresh = TransferRecipientRefresh(
            isCurrent = { open.value && lookupScene.value },
            fetch = { CompletableFuture<List<TransferRecipient>>().also { reads += it } },
            post = { callback -> main.post { callback() } },
            loading = { loading.value = it },
            result = feedback::recordRecipientResult,
        )
        val activatedDialogRoots = java.util.Collections.newSetFromMap(java.util.IdentityHashMap<Any, Boolean>())
        fun roots(view: View): List<ViewRootForTest> = buildList {
            fun visit(current: View) {
                if (current is ViewRootForTest) add(current)
                if (current is ViewGroup) repeat(current.childCount) { visit(current.getChildAt(it)) }
            }
            visit(view)
        }
        fun decor() = ShadowDialog.getShownDialogs().singleOrNull { it.isShowing }?.window?.decorView
            ?: controller.get().window.decorView
        fun nodes(): List<SemanticsNode> = buildList {
            fun visit(node: SemanticsNode) { add(node); node.children.forEach(::visit) }
            roots(decor()).forEach { visit(it.semanticsOwner.rootSemanticsNode) }
        }
        fun has(node: SemanticsNode, value: String) = node.config.contains(SemanticsProperties.Text) &&
            node.config[SemanticsProperties.Text].any { it.text == value }
        fun text(value: String) = nodes().first { has(it, value) }
        fun action(value: String) = nodes().single { has(it, value) && it.config.contains(SemanticsActions.OnClick) }
        fun focusDiagnostic(): String {
            fun state(view: View) = "attached=${view.isAttachedToWindow},windowFocus=${view.hasWindowFocus()}," +
                "touch=${view.isInTouchMode},hasFocus=${view.hasFocus()},focused=${view.isFocused}"
            val view = decor()
            val rootStates = roots(view).take(4).map { root ->
                val input = runCatching { ReflectionHelpers.callInstanceMethod<InputModeManager>(root, "getInputModeManager").inputMode }
                "${state(root.view)},input=${input.getOrNull()},inputFailure=${input.exceptionOrNull()?.javaClass?.simpleName}"
            }
            val focusStates = nodes().filter { has(it, "Cancel") || it.config.contains(SemanticsProperties.Focused) }.take(24).map { node ->
                val present = node.config.contains(SemanticsProperties.Focused)
                "id=${node.id},cancel=${has(node, "Cancel")},hasFocused=$present," +
                    "focused=${if (present) node.config[SemanticsProperties.Focused] else null}," +
                    "click=${node.config.contains(SemanticsActions.OnClick)}"
            }
            return "decor=${state(view)},androidFocusClass=${view.findFocus()?.javaClass?.simpleName}," +
                "activityDecor=${state(controller.get().window.decorView)},composeHost=${host?.let(::state)}," +
                "dialogCount=${ShadowDialog.getShownDialogs().count { it.isShowing }},roots=$rootStates,semantics=$focusStates; " +
                "$presentationDiagnostic; ${compose?.diagnostics()}"
        }
        fun frame(label: String, ready: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            var frames = 0
            var predicateFailure: Throwable? = null
            do {
                androidx.compose.runtime.snapshots.Snapshot.sendApplyNotifications()
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                val views = listOf(controller.get().window.decorView) + ShadowDialog.getShownDialogs().filter { it.isShowing }
                    .mapNotNull { it.window?.decorView }
                views.forEach { view ->
                    view.measure(View.MeasureSpec.makeMeasureSpec(360, View.MeasureSpec.EXACTLY),
                        View.MeasureSpec.makeMeasureSpec(640, View.MeasureSpec.EXACTLY))
                    view.layout(0, 0, 360, 640)
                    roots(view).forEach { it.measureAndLayoutForTest() }
                }
                frames++
                val observation = runCatching(ready)
                observation.exceptionOrNull()?.let { predicateFailure = it }
                if (observation.getOrDefault(false)) return
                Thread.sleep(2)
            } while ((pickerScenesOnly && frames < 8) || System.nanoTime() < deadline)
            val diagnostic = runCatching(::focusDiagnostic).getOrElse { "diagnosticFailure=${it.javaClass.simpleName}" }
            fail("Owned share review did not reach $label; $diagnostic; " +
                "lastPredicateFailure=${predicateFailure?.javaClass?.simpleName}:${predicateFailure?.message?.take(240)}")
        }
        fun nextRecipientRevision(): CompletableFuture<List<TransferRecipient>> {
            val nextRead = reads.size + 1
            recipientRevision.longValue++
            frame("recipient revision starts a lookup") { reads.size == nextRead }
            return reads.last()
        }
        fun layout(value: String): TextLayoutResult {
            val output = mutableListOf<TextLayoutResult>()
            assertTrue(checkNotNull(text(value).config[SemanticsActions.GetTextLayoutResult].action).invoke(output))
            return output.single()
        }
        fun fullText(value: String) {
            val result = layout(value)
            assertEquals(value, result.layoutInput.text.text)
            assertEquals(value.length, result.getLineEnd(result.lineCount - 1))
            repeat(result.lineCount) { line ->
                assertFalse(result.isLineEllipsized(line))
                assertTrue(result.getLineLeft(line) >= -.5f)
                assertTrue(result.getLineRight(line) <= text(value).size.width + .5f)
            }
        }
        fun visibleAction(value: String) {
            val node = action(value)
            val position = node.positionInRoot
            val root = roots(decor()).single().semanticsOwner.rootSemanticsNode.boundsInRoot
            val touch = node.touchBoundsInRoot
            assertTrue("Full $value action", node.size.width > 0 && node.size.height > 0 &&
                position.x >= root.left && position.y >= root.top && position.x + node.size.width <= root.right &&
                position.y + node.size.height <= root.bottom && touch.left >= root.left && touch.top >= root.top &&
                touch.right <= root.right && touch.bottom <= root.bottom)
            fullText(value)
        }
        fun reveal(value: String) {
            val scroll = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }
            repeat(5) {
                val target = text(value)
                val viewport = scroll.boundsInRoot
                if (target.positionInRoot.y >= viewport.top && target.positionInRoot.y + target.size.height <= viewport.bottom) return
                val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
                val delta = target.positionInRoot.y - viewport.center.y
                val expected = java.lang.Math.round((range.value() + delta).coerceIn(0f, range.maxValue())).toFloat()
                assertTrue(checkNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                frame("scroll to $value") {
                    kotlin.math.abs(scroll.config[SemanticsProperties.VerticalScrollAxisRange].value() - expected) <= .5f
                }
            }
            val target = text(value); val viewport = scroll.boundsInRoot
            assertTrue(target.positionInRoot.y >= viewport.top && target.positionInRoot.y + target.size.height <= viewport.bottom)
        }
        fun capture(
            state: String,
            mode: ThemeMode,
            scale: Float,
            requireDialog: Boolean = false,
            expectedFilename: String = filename,
            expectedSendDisabled: Boolean = state == "expired",
            expectedFixedDevice: String = "Personal laptop · Device ${recipient.deviceId.take(12)}",
        ) {
            val view = if (requireDialog) checkNotNull(ShadowDialog.getShownDialogs().singleOrNull { it.isShowing }?.window?.decorView) {
                "The owned share dialog is unavailable for its failure capture"
            } else decor()
            check(view.width == 360 && view.height == 640)
            if (!requireDialog) {
                var previousPixels: IntArray? = null
                var matchingDraws = 0
                frame("stable drawn $state/$mode/font$scale selection and focus") {
                    val choiceReady = if (state == "empty-keep") {
                        val recipientsEmpty = if (lookupScene.value) feedback.recipients.isEmpty() else choices.value.isEmpty()
                        recipientsEmpty && action("Keep draft").config[SemanticsProperties.Focused]
                    } else if (pickerScenesOnly) {
                        selected.value == recipient && nodes().any { has(it, expectedFixedDevice) } &&
                            action("Cancel").config[SemanticsProperties.Focused]
                    } else {
                        val row = action("Personal laptop")
                        selected.value == recipient && row.config.contains(SemanticsProperties.Selected) &&
                            row.config[SemanticsProperties.Selected] && action("Cancel").config[SemanticsProperties.Focused]
                    }
                    val ready = decor() === view && choiceReady &&
                        layout(expectedFilename).layoutInput.density.fontScale == scale && observedTheme == mode &&
                        layout(expectedFilename).layoutInput.style.color == observedColor &&
                        action("Send").config.contains(SemanticsProperties.Disabled) == expectedSendDisabled
                    if (!ready) {
                        previousPixels = null; matchingDraws = 0
                        false
                    } else {
                        val drawn = android.graphics.Bitmap.createBitmap(view.width, view.height, android.graphics.Bitmap.Config.ARGB_8888)
                        val pixels = IntArray(view.width * view.height)
                        try {
                            view.draw(android.graphics.Canvas(drawn))
                            drawn.getPixels(pixels, 0, view.width, 0, 0, view.width, view.height)
                        } finally { drawn.recycle() }
                        matchingDraws = if (previousPixels?.contentEquals(pixels) == true) matchingDraws + 1 else 1
                        previousPixels = pixels
                        // Draw stability complements, rather than replaces, actual selected/focus semantics.
                        matchingDraws >= 3
                    }
                }
            }
            val path = System.getenv("CENTERAL_WORKSPACE_CAPTURE_DIR")?.takeIf { it.isNotBlank() } ?: return
            val image = android.graphics.Bitmap.createBitmap(view.width, view.height, android.graphics.Bitmap.Config.ARGB_8888)
            try {
                view.draw(android.graphics.Canvas(image))
                val output = java.io.File(path).toPath().resolve("share-review-$state-${mode.name.lowercase()}-360x640-font${scale.toInt()}.png")
                java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                    java.nio.file.StandardOpenOption.WRITE).use { check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
            } finally { image.recycle() }
        }
        try {
            instrumentation.setInTouchMode(false)
            check(!org.robolectric.shadows.ShadowWindowManagerGlobal.getInTouchMode())
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            if (RuntimeEnvironment.getFontScale() != initialFontScale) RuntimeEnvironment.setFontScale(initialFontScale)
            controller.setup()
            val ownedCompose = OwnedComposeFixture(controller.get(), "Shared file review")
                .also { compose = it }
            host = ComposeView(controller.get()).apply {
                ownedCompose.install(this)
                setContent {
                    CompositionLocalProvider(LocalDensity provides Density(1f, font.value)) {
                        CenteralTheme(theme.value) {
                            val color = androidx.compose.material3.MaterialTheme.colorScheme.onSurface
                            val scale = LocalDensity.current.fontScale
                            SideEffect { observedTheme = theme.value; observedFontScale = scale; observedColor = color }
                            cleanupState.value?.let { state -> androidx.compose.foundation.layout.Column {
                                SharedFileCleanupNotice(state) {
                                    cleanupRetries++
                                    cleanupState.value = state.copy(cleanupRunning = true, canRetryCleanup = false)
                                    true
                                }
                            } }
                            if (open.value && lookupScene.value) {
                                LaunchedEffect(recipientRefresh, recipientRevision.longValue) { recipientRefresh.refresh() }
                            }
                            val keepDraftAvailable = canKeepDraft.value && (!lookupScene.value ||
                                (feedback.recipientsResolved && feedback.recipients.isEmpty() && feedback.error == null &&
                                    !loading.value && !sending.value))
                            if (open.value) SharedFileReviewDialog(
                                fixedRecipient = pickerScenesOnly && !canKeepDraft.value,
                                recipients = if (lookupScene.value) feedback.recipients.map {
                                    TransferRecipientLabel(it, "Your account", "Personal laptop")
                                } else choices.value,
                                selected = selected.value,
                                details = details.value, detailsLoading = detailsLoading.value, detailsError = detailsError.value,
                                loading = loading.value, recipientsResolved = !lookupScene.value || feedback.recipientsResolved,
                                error = if (lookupScene.value) feedback.error else error.value,
                                sending = sending.value,
                                onRefresh = { manualRefreshes++ }, onRefreshDetails = { detailRequests++ },
                                onSelect = { selected.value = it }, onSend = { sends++ },
                                onCancel = { cancellations++; open.value = false },
                                onCloseReview = { closes++; open.value = false },
                                onKeepDraft = if (keepDraftAvailable) ({ keptDrafts++; open.value = false }) else null,
                                fileProgress = fileProgress.value,
                                previewingLaterFile = previewingLaterFile.value,
                                onPreviewPrevious = if (previewingLaterFile.value) ({
                                    previewingLaterFile.value = false
                                    fileProgress.value = "File 1 of 2"
                                    details.value = SharedFileDetails(filename, 4096)
                                }) else null,
                                onPreviewNext = if (fileProgress.value != null && !previewingLaterFile.value) ({
                                    previewingLaterFile.value = true
                                    fileProgress.value = "File 2 of 2"
                                    details.value = SharedFileDetails(previewFilename, 8192)
                                }) else null,
                            )
                        }
                    }
                }
            }
            controller.get().setContentView(host)
            for (mode in listOf(ThemeMode.Light, ThemeMode.Dark)) for (scale in listOf(1f, 2f)) {
                if (pickerScenesOnly && (mode != ThemeMode.Light || scale != 2f)) continue
                check(ShadowDialog.getShownDialogs().none { it.isShowing })
                // Dialog creates its own Compose root and reads density from this Android context.
                if (RuntimeEnvironment.getFontScale() != scale) RuntimeEnvironment.setFontScale(scale)
                check(controller.get().resources.configuration.fontScale == scale)
                theme.value = mode; font.value = scale; selected.value = if (pickerScenesOnly) recipient else null
                if (pickerScenesOnly) fileProgress.value = "File 1 of 2"
                frame("attached $mode/font$scale review host") {
                    val activityDecor = controller.get().window.decorView
                    activityDecor.isAttachedToWindow && host?.isAttachedToWindow == true &&
                        roots(activityDecor).singleOrNull()?.view?.isAttachedToWindow == true &&
                        observedTheme == mode && observedFontScale == scale &&
                        controller.get().resources.configuration.fontScale == scale
                }
                error.value = null; open.value = true
                frame("actual $mode/font$scale dialog") {
                    val actual = layout(filename).layoutInput
                    presentationDiagnostic = "requestedTheme=$mode,observedTheme=$observedTheme,requestedFont=$scale," +
                        "resourceFont=${controller.get().resources.configuration.fontScale},actualFont=${actual.density.fontScale}," +
                        "actualColor=${actual.style.color},expectedColor=$observedColor"
                    observedTheme == mode && actual.density.fontScale == scale && actual.style.color == observedColor
                }
                val shownDialog = checkNotNull(ShadowDialog.getShownDialogs().singleOrNull { it.isShowing })
                val dialogDecor = checkNotNull(shownDialog.window).decorView
                check(dialogDecor.isAttachedToWindow)
                val nativeRoot = checkNotNull(dialogDecor.parent)
                check(nativeRoot.javaClass.name == "android.view.ViewRootImpl")
                check(activatedDialogRoots.add(nativeRoot)) { "A created dialog receives its window-focus event only once" }
                // Robolectric does not grant window focus when Dialog.show attaches this owned window.
                org.robolectric.shadow.api.Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(nativeRoot)
                    .callWindowFocusChanged(true)
                val dialogRoot = roots(dialogDecor).single()
                val windowInfo = ReflectionHelpers.callInstanceMethod<androidx.compose.ui.platform.WindowInfo>(dialogRoot, "getWindowInfo")
                frame("owned dialog observes actual window focus") {
                    dialogDecor.hasWindowFocus() && dialogRoot.view.hasWindowFocus() && windowInfo.isWindowFocused
                }
                val dialogInput = ReflectionHelpers.callInstanceMethod<InputModeManager>(dialogRoot, "getInputModeManager")
                assertTrue("Owned dialog must accept keyboard mode: ${focusDiagnostic()}", dialogInput.requestInputMode(InputMode.Keyboard))
                frame("owned dialog observes keyboard input mode") { dialogInput.inputMode == InputMode.Keyboard && !dialogRoot.view.isInTouchMode }
                try {
                    frame("predictable initial Cancel focus") { action("Cancel").config[SemanticsProperties.Focused] }
                } catch (failure: AssertionError) {
                    try { capture("initial-focus-failure", mode, scale, requireDialog = true) }
                    catch (captureFailure: Throwable) { failure.addSuppressed(captureFailure) }
                    throw failure
                }
                if (pickerScenesOnly) {
                    assertEquals("File 1 of 2", layout("File 1 of 2").layoutInput.text.text)
                    assertEquals(filename, layout(filename).layoutInput.text.text)
                    assertTrue(nodes().none { it.config.contains(SemanticsProperties.Selected) ||
                        (it.config.contains(SemanticsProperties.Role) && it.config[SemanticsProperties.Role] == androidx.compose.ui.semantics.Role.RadioButton) })
                    val namedDevice = "Personal laptop · Device ${recipient.deviceId.take(12)}"
                    for (label in listOf("To", namedDevice, "Your account")) {
                        assertFalse(text(label).config.contains(SemanticsActions.OnClick))
                        fullText(label)
                    }
                    assertFalse(action("Send").config.contains(SemanticsProperties.Disabled))
                    visibleAction("Cancel"); visibleAction("Send")
                    reveal("File 1 of 2"); fullText(filename); capture("picked-file", mode, scale)
                    val other = recipient.copy(deviceId = "c".repeat(64))
                    val firstDevice = "Device ${recipient.deviceId.take(12)}"
                    val otherDevice = "Device ${other.deviceId.take(12)}"
                    val account = "Account · ${recipient.accountId.take(12)}"
                    val firstIdentity = "Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}"
                    val otherIdentity = "Account\n${other.accountId}\nDevice\n${other.deviceId}"
                    choices.value = listOf(recipient, other).map {
                        TransferRecipientLabel(it, it.accountId, "Connected device")
                    }
                    frame("only the original same-account device is identified") {
                        nodes().any { has(it, firstDevice) } && nodes().none { has(it, otherDevice) || has(it, "Connected device") }
                    }
                    reveal(firstDevice); fullText(firstDevice); fullText(account)
                    capture("picked-recipient", mode, scale, expectedFixedDevice = firstDevice)
                    reveal("Identity details")
                    assertTrue(checkNotNull(action("Identity details").config[SemanticsActions.OnClick].action).invoke())
                    frame("full identity belongs to the fixed original device") {
                        nodes().any { has(it, firstIdentity) } && nodes().none { has(it, otherIdentity) }
                    }
                    fullText(firstIdentity)
                    assertEquals(recipient, selected.value)
                    reveal("Next file")
                    assertTrue(checkNotNull(action("Next file").config[SemanticsActions.OnClick].action).invoke())
                    frame("later preview keeps recipient and cannot send") {
                        nodes().any { has(it, firstDevice) } && action("Send").config.contains(SemanticsProperties.Disabled)
                    }
                    assertEquals(recipient, selected.value)
                    reveal("Previous file")
                    assertTrue(checkNotNull(action("Previous file").config[SemanticsActions.OnClick].action).invoke())
                    frame("first file again precedes an independently selected device projection") {
                        !action("Send").config.contains(SemanticsProperties.Disabled) && nodes().any { has(it, filename) }
                    }
                    selected.value = other
                    frame("another ordinary review on the same account has its own device label") {
                        nodes().any { has(it, otherDevice) } && nodes().none { has(it, firstDevice) || has(it, firstIdentity) }
                    }
                    reveal(otherDevice); fullText(otherDevice); fullText(account)
                    reveal("Identity details")
                    assertTrue(checkNotNull(action("Identity details").config[SemanticsActions.OnClick].action).invoke())
                    frame("the second device reveals only its full identity") { nodes().any { has(it, otherIdentity) } }
                    fullText(otherIdentity)
                    visibleAction("Cancel"); visibleAction("Send")
                    assertEquals(other, selected.value)
                    assertEquals(0, sends)

                    // A separate external-share projection, with no recipient selected or available.
                    val safeFooter = action("Cancel").id
                    choices.value = emptyList(); selected.value = null; fileProgress.value = null; canKeepDraft.value = true
                    frame("empty external-share footer keeps safe focus") {
                        action("Keep draft").id == safeFooter && action("Keep draft").config[SemanticsProperties.Focused]
                    }
                    visibleAction("Keep draft"); visibleAction("Discard"); visibleAction("Send")
                    assertFalse(action("Discard").config[SemanticsProperties.Focused])
                    val emptyGuidance = "No recipients yet. Connect a device or person."
                    val chooseGuidance = "Choose a recipient, then press Send."
                    reveal(filename)
                    reveal(emptyGuidance)
                    assertEquals(1, nodes().count { has(it, emptyGuidance) })
                    assertTrue(nodes().none { has(it, chooseGuidance) })
                    fullText(filename)
                    val viewport = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }.boundsInRoot
                    val filenameNode = text(filename)
                    assertTrue("The filename and actionable empty guidance fit in the same view",
                        filenameNode.positionInRoot.y >= viewport.top &&
                            filenameNode.positionInRoot.y + filenameNode.size.height <= viewport.bottom)
                    capture("empty-keep", mode, scale, expectedSendDisabled = true)
                    assertEquals(0, sends); assertEquals(0, cancellations)
                    return
                }
                if (mode == ThemeMode.Light && scale == 1f) {
                    assertTrue(checkNotNull(action("Refresh recipients").config[SemanticsActions.RequestFocus].action).invoke())
                    frame("user changes focus after the initial dialog request") {
                        action("Refresh recipients").config[SemanticsProperties.Focused]
                    }
                    val window = org.robolectric.shadow.api.Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(nativeRoot)
                    window.callWindowFocusChanged(false)
                    frame("owned dialog loses window focus") {
                        !dialogDecor.hasWindowFocus() && !dialogRoot.view.hasWindowFocus() && !windowInfo.isWindowFocused
                    }
                    window.callWindowFocusChanged(true)
                    frame("ordinary window return preserves the user's chosen action") {
                        dialogDecor.hasWindowFocus() && dialogRoot.view.hasWindowFocus() && windowInfo.isWindowFocused &&
                            action("Refresh recipients").config[SemanticsProperties.Focused] &&
                            !action("Cancel").config[SemanticsProperties.Focused]
                    }
                }
                assertEquals(cancellations, sends)
                assertTrue(action("Send").config.contains(SemanticsProperties.Disabled))
                reveal(filename); fullText(filename)
                reveal("Personal laptop")
                assertTrue(checkNotNull(action("Personal laptop").config[SemanticsActions.OnClick].action).invoke())
                frame("explicit selected recipient") { selected.value == recipient && !action("Send").config.contains(SemanticsProperties.Disabled) }
                visibleAction("Send"); visibleAction("Cancel")
                if (mode == ThemeMode.Light && scale == 2f) {
                    fileProgress.value = "File 1 of 2"
                    frame("next file preview is available") { nodes().any { has(it, "Next file") } }
                    reveal("Next file"); visibleAction("Next file")
                    assertTrue(checkNotNull(action("Next file").config[SemanticsActions.OnClick].action).invoke())
                    frame("next filename is visible without Send admission") {
                        nodes().any { has(it, previewFilename) } && action("Send").config.contains(SemanticsProperties.Disabled)
                    }
                    reveal(previewFilename); fullText(previewFilename)
                    visibleAction("Send"); visibleAction("Cancel")
                    assertTrue(checkNotNull(action("Cancel").config[SemanticsActions.RequestFocus].action).invoke())
                    frame("Cancel focus during the later-file preview") { action("Cancel").config[SemanticsProperties.Focused] }
                    capture("multiple-preview", mode, scale, expectedFilename = previewFilename, expectedSendDisabled = true)
                    reveal("Previous file"); visibleAction("Previous file")
                    assertTrue(checkNotNull(action("Previous file").config[SemanticsActions.OnClick].action).invoke())
                    frame("return preserves selected recipient and enables explicit Send") {
                        nodes().any { has(it, filename) } && selected.value == recipient && !action("Send").config.contains(SemanticsProperties.Disabled)
                    }
                    fileProgress.value = null
                    frame("single-file fixture has no preview controls") { nodes().none { has(it, "Next file") } }
                    assertEquals(cancellations, sends)
                }
                val root = roots(decor()).single()
                val input = ReflectionHelpers.callInstanceMethod<InputModeManager>(root, "getInputModeManager")
                assertTrue(input.requestInputMode(InputMode.Keyboard))
                assertTrue(checkNotNull(action("Cancel").config[SemanticsActions.RequestFocus].action).invoke())
                frame("Cancel focus") { action("Cancel").config[SemanticsProperties.Focused] }
                capture("recipient", mode, scale)
                reveal(filename); fullText(filename)
                capture("file", mode, scale)
                assertTrue(checkNotNull(action("Send").config[SemanticsActions.OnClick].action).invoke())
                assertEquals(cancellations + 1, sends)
                error.value = "Access to this file expired. Dismiss this draft and share it again."
                frame("expired access") { nodes().any { has(it, error.value!!) } && action("Send").config.contains(SemanticsProperties.Disabled) }
                reveal(error.value!!); fullText(error.value!!); visibleAction("Cancel"); visibleAction("Send")
                capture("expired", mode, scale)
                assertTrue(checkNotNull(action("Cancel").config[SemanticsActions.OnClick].action).invoke())
                frame("actual cancel closes dialog") { ShadowDialog.getShownDialogs().none { it.isShowing } }
            }
            assertEquals(4, sends); assertEquals(4, cancellations)
            lookupScene.value = true; selected.value = null; canKeepDraft.value = true; open.value = true
            frame("loading without admission") { reads.size == 1 && nodes().any { has(it, "Loading recipients…") } }
            assertTrue(action("Send").config.contains(SemanticsProperties.Disabled))
            val reviewDecor = decor()
            val reviewWindow = checkNotNull(reviewDecor.parent)
            check(activatedDialogRoots.add(reviewWindow))
            val reviewRoot = roots(reviewDecor).single()
            val reviewInput = ReflectionHelpers.callInstanceMethod<InputModeManager>(reviewRoot, "getInputModeManager")
            assertTrue(reviewInput.requestInputMode(InputMode.Keyboard))
            org.robolectric.shadow.api.Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(reviewWindow)
                .callWindowFocusChanged(true)
            reads.single().complete(listOf(recipient))
            frame("pending review has ordinary close focus") { action("Cancel").config[SemanticsProperties.Focused] }
            val closeId = action("Cancel").id
            frame("initial recipient is selectable") { !action("Personal laptop").config.contains(SemanticsProperties.Disabled) }
            reveal("Personal laptop")
            assertTrue(checkNotNull(action("Personal laptop").config[SemanticsActions.OnClick].action).invoke())
            frame("explicit selection is ready") {
                selected.value == recipient && !action("Send").config.contains(SemanticsProperties.Disabled)
            }

            val lookupFailure = "Couldn't load recipients."
            val chooseGuidance = "Choose a recipient, then press Send."
            val refreshId = action("Refresh recipients").id
            fun isFocused(node: SemanticsNode) = node.config.let {
                it.contains(SemanticsProperties.Focused) && it[SemanticsProperties.Focused]
            }
            nextRecipientRevision().completeExceptionally(IllegalStateException("lookup failed"))
            frame("lookup failure shows the full error and Refresh in the same viewport") {
                val viewport = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }.boundsInRoot
                val refresh = action("Refresh recipients")
                val errorAndRefreshVisible = listOf(text(lookupFailure), refresh).all { node ->
                    val top = node.positionInRoot.y
                    node.size.height > 0 && top >= viewport.top && top + node.size.height <= viewport.bottom
                }
                errorAndRefreshVisible && refresh.id == refreshId &&
                    action("Personal laptop").config.contains(SemanticsProperties.Disabled) &&
                    action("Send").config.contains(SemanticsProperties.Disabled) &&
                    !refresh.config.contains(SemanticsProperties.Disabled) &&
                    nodes().none { has(it, "Keep draft") || has(it, chooseGuidance) }
            }
            fullText(lookupFailure); visibleAction("Refresh recipients"); visibleAction("Send")
            capture("lookup-failure", theme.value, font.value, expectedSendDisabled = true)

            assertTrue(checkNotNull(action("Refresh recipients").config[SemanticsActions.RequestFocus].action).invoke())
            frame("failed lookup Refresh accepts keyboard focus") { isFocused(action("Refresh recipients")) }
            val recovery = nextRecipientRevision()
            frame("the same Refresh temporarily disables while lookup is pending") {
                val refresh = action("Refresh recipients")
                refresh.id == refreshId && refresh.config.contains(SemanticsProperties.Disabled) &&
                    nodes().any { has(it, "Loading recipients…") }
            }
            val focusedWhileLoading = isFocused(action("Refresh recipients"))
            recovery.complete(listOf(recipient))
            frame("revision lookup restores the selected recipient") {
                nodes().none { has(it, lookupFailure) } &&
                    nodes().any { has(it, chooseGuidance) } &&
                    action("Refresh recipients").id == refreshId &&
                    !action("Refresh recipients").config.contains(SemanticsProperties.Disabled) &&
                    !action("Personal laptop").config.contains(SemanticsProperties.Disabled) &&
                    !action("Send").config.contains(SemanticsProperties.Disabled)
            }
            val focusAfterLoading = when {
                isFocused(action("Refresh recipients")) -> "Refresh recipients"
                isFocused(action("Cancel")) -> "Cancel"
                nodes().any(::isFocused) -> "other"
                else -> "none"
            }
            println("Share Refresh keyboard focus failure=true loading=$focusedWhileLoading recovery=$focusAfterLoading")
            assertTrue(checkNotNull(action("Refresh recipients").config[SemanticsActions.RequestFocus].action).invoke())
            frame("recovered Refresh accepts keyboard focus") { isFocused(action("Refresh recipients")) }
            assertTrue(checkNotNull(action("Cancel").config[SemanticsActions.RequestFocus].action).invoke())
            reveal("Personal laptop"); fullText("Personal laptop"); visibleAction("Send")
            capture("lookup-recovered", theme.value, font.value)
            assertEquals(recipient, selected.value)
            assertEquals(4, sends); assertEquals(0, manualRefreshes)

            nextRecipientRevision().completeExceptionally(IllegalStateException("lookup failed again"))
            frame("the next failed lookup still needs recovery") { nodes().any { has(it, lookupFailure) } }
            selected.value = null
            nextRecipientRevision().complete(emptyList())
            frame("the safe close action keeps focus when no recipients are available") {
                action("Keep draft").id == closeId && action("Keep draft").config[SemanticsProperties.Focused] &&
                    !action("Keep draft").config.contains(SemanticsProperties.Disabled) &&
                    nodes().none { has(it, lookupFailure) || has(it, "Personal laptop") } &&
                    nodes().any { has(it, "No recipients yet. Connect a device or person.") }
            }
            visibleAction("Keep draft"); visibleAction("Discard"); visibleAction("Send")
            assertFalse(action("Discard").config[SemanticsProperties.Focused])
            assertTrue(checkNotNull(action("Keep draft").config[SemanticsActions.OnClick].action).invoke())
            frame("keeping the draft closes only the review") { ShadowDialog.getShownDialogs().none { it.isShowing } }
            assertEquals(1, keptDrafts); assertEquals(4, cancellations); assertEquals(4, sends)
            val reopenedRead = reads.size + 1
            val emptyFilename = "Centeral-QA-Send-01.bin"
            val emptyByteCount = 2_097_409L
            val emptySize = formatTransferBytes(emptyByteCount)
            val emptyGuidance = "No recipients yet. Connect a device or person."
            check(theme.value == ThemeMode.Dark && font.value == 2f)
            details.value = SharedFileDetails(emptyFilename, emptyByteCount)
            open.value = true
            frame("reopened draft attaches and starts its own lookup") {
                reads.size == reopenedRead && decor().isAttachedToWindow &&
                    nodes().any { has(it, "Loading recipients…") }
            }
            val emptyWindow = checkNotNull(decor().parent)
            check(activatedDialogRoots.add(emptyWindow))
            val emptyRoot = roots(decor()).single()
            val emptyInput = ReflectionHelpers.callInstanceMethod<InputModeManager>(emptyRoot, "getInputModeManager")
            assertTrue(emptyInput.requestInputMode(InputMode.Keyboard))
            org.robolectric.shadow.api.Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(emptyWindow)
                .callWindowFocusChanged(true)
            reads.last().complete(emptyList())
            frame("fresh empty draft shows its message and Refresh before any scroll") {
                val scroll = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }
                val viewport = scroll.boundsInRoot
                val refresh = action("Refresh recipients")
                val keep = action("Keep draft")
                val discard = action("Discard")
                val send = action("Send")
                val footerTop = minOf(keep.positionInRoot.y, discard.positionInRoot.y, send.positionInRoot.y)
                scroll.config[SemanticsProperties.VerticalScrollAxisRange].value() == 0f &&
                    listOf(text(emptyFilename), text(emptySize), text(emptyGuidance), refresh).all { node ->
                        val top = node.positionInRoot.y
                        node.size.height > 0 && top >= viewport.top &&
                            top + node.size.height <= minOf(viewport.bottom, footerTop)
                    } &&
                    !refresh.config.contains(SemanticsProperties.Disabled) &&
                    !keep.config.contains(SemanticsProperties.Disabled) &&
                    keep.config[SemanticsProperties.Focused] &&
                    !discard.config.contains(SemanticsProperties.Disabled) &&
                    send.config.contains(SemanticsProperties.Disabled)
            }
            fullText(emptyFilename); fullText(emptySize); fullText(emptyGuidance)
            visibleAction("Refresh recipients"); visibleAction("Keep draft"); visibleAction("Discard"); visibleAction("Send")
            capture("empty-keep", theme.value, font.value, expectedFilename = emptyFilename, expectedSendDisabled = true)
            canKeepDraft.value = false; details.value = SharedFileDetails(filename, 4096)
            frame("kept review can be opened again") { nodes().any { has(it, "No recipients are available. Connect a device or person, then refresh.") } }
            val sendFailure = "Send did not complete. Check the existing transfer before trying again."
            feedback.actionError = sendFailure
            selected.value = recipient
            nextRecipientRevision().complete(listOf(recipient))
            frame("revision lookup preserves unconfirmed Send feedback") {
                nodes().any { has(it, sendFailure) } &&
                    action("Personal laptop").config.contains(SemanticsProperties.Disabled) &&
                    action("Send").config.contains(SemanticsProperties.Disabled)
            }
            assertEquals(4, sends); assertEquals(0, manualRefreshes)
            lookupScene.value = false; choices.value = emptyList(); selected.value = null; error.value = null
            details.value = null; detailsError.value = "File details are unavailable. You can share the file again."
            frame("unavailable metadata") { nodes().any { has(it, "Read file details") } }
            reveal("Read file details")
            assertTrue(checkNotNull(action("Read file details").config[SemanticsActions.OnClick].action).invoke())
            assertEquals(1, detailRequests); assertEquals(4, sends)
            detailsLoading.value = true
            frame("metadata loading") { nodes().any { has(it, "Reading file details…") } }
            assertTrue(action("Send").config.contains(SemanticsProperties.Disabled))
            detailsLoading.value = false
            sending.value = true
            loading.value = true
            frame("sending review may close without cancelling transfer") {
                nodes().any { has(it, "Close review") } && nodes().any { has(it, "Starting file transfer…") } &&
                    nodes().none { has(it, "Loading recipients…") }
            }
            visibleAction("Close review")
            assertTrue(checkNotNull(action("Close review").config[SemanticsActions.OnClick].action).invoke())
            frame("review closed") { ShadowDialog.getShownDialogs().none { it.isShowing } }
            assertEquals(1, closes); assertEquals(4, sends)
            cleanupState.value = SharedFileSnapshot(1, true, true, false, null,
                cleanupPending = true, cleanupRunning = false, canRetryCleanup = true)
            frame("confirmed failed cleanup is explicit") { nodes().any { has(it, "Retry file selection cleanup") } }
            visibleAction("Retry file selection cleanup")
            assertTrue(checkNotNull(action("Retry file selection cleanup").config[SemanticsActions.OnClick].action).invoke())
            frame("one cleanup attempt") { nodes().none { has(it, "Retry file selection cleanup") } &&
                nodes().any { has(it, "Finishing file selection cleanup…") } }
            assertEquals(1, cleanupRetries); assertEquals(4, sends)
        } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            var cleanup: Throwable? = null
            fun attempt(block: () -> Unit) { try { block() } catch (failure: Throwable) {
                if (cleanup == null) cleanup = failure else cleanup!!.addSuppressed(failure)
            } }
            attempt { recipientRefresh.close() }
            attempt { host?.disposeComposition() }
            attempt { controller.pause().stop().destroy() }
            attempt { compose?.close() }
            attempt {
                if (RuntimeEnvironment.getFontScale() != previousFontScale) RuntimeEnvironment.setFontScale(previousFontScale)
                check(RuntimeEnvironment.getFontScale() == previousFontScale)
            }
            attempt { ShadowChoreographer.setFrameDelay(delay); ShadowChoreographer.setPaused(paused) }
            attempt {
                instrumentation.setInTouchMode(previousTouchMode)
                check(org.robolectric.shadows.ShadowWindowManagerGlobal.getInTouchMode() == previousTouchMode)
            }
            cleanup?.let { if (primary != null) primary!!.addSuppressed(it) else throw it }
        }
    }
}
