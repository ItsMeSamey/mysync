package com.smallthingz.centeral.transfer

import android.app.Application
import android.os.Handler
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import android.graphics.Rect
import android.view.KeyEvent
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.FrameLayout
import android.widget.RadioButton
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.graphics.toArgb
import smallthingz.ui.reverb.ReverbEnvironment
import smallthingz.ui.scroll.NativeVerticalViewport
import smallthingz.ui.text.view.ParagraphView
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
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowChoreographer
import org.robolectric.shadows.ShadowDialog

/** Retained native share review window. No provider, transfer, grant, native account or phone action. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w360dp-h640dp-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class SharedFileReviewLayoutTest {
    @Test fun explicitSelectionAndReadableRecoveryRemainReachableAcrossThemesAndLargeText() = reviewDialog(false)

    @Test fun pickedFilesReviewKeepsTheOriginalRecipientAtLargeText() = reviewDialog(true)

    @Test @Config(qualifiers = "w412dp-h732dp-mdpi")
    fun widerReviewRetainsSelectionRecoveryAndPinnedActions() = reviewDialog(false, 412, 732)

    private fun reviewDialog(pickerScenesOnly: Boolean, width: Int = 360, height: Int = 640) {
        val initialFontScale = if (pickerScenesOnly) 2f else 1f
        val controller by lazy { Robolectric.buildActivity(ComponentActivity::class.java) }
        val paused = ShadowChoreographer.isPaused()
        val delay = ShadowChoreographer.getFrameDelay()
        val instrumentation = androidx.test.platform.app.InstrumentationRegistry.getInstrumentation()
        val previousTouchMode = org.robolectric.shadows.ShadowWindowManagerGlobal.getInTouchMode()
        val previousFontScale = RuntimeEnvironment.getFontScale()
        var theme = ThemeMode.Light
        var font = initialFontScale
        var selected: TransferRecipient? = null
        var error: String? = null
        var loading = false
        var lookupScene = false
        val feedback = SharedFileReviewFeedback()
        val reads = mutableListOf<CompletableFuture<List<TransferRecipient>>>()
        val main = Handler(Looper.getMainLooper())
        var manualRefreshes = 0
        var open = false
        var sending = false
        var cleanupState: SharedFileSnapshot? = null
        var cleanupRetries = 0
        val recipient = TransferRecipient("a".repeat(64), "b".repeat(64))
        var choices = listOf(TransferRecipientLabel(recipient, "Your account", "Personal laptop"))
        val filename = if (pickerScenesOnly) "Trip notes.txt" else "Quarterly planning notes — final reviewed copy for the shared project.txt"
        var details: SharedFileDetails? = SharedFileDetails(filename, 4096)
        var detailsLoading = false
        var detailsError: String? = null
        var fileProgress: String? = null
        var previewingLaterFile = false
        var canKeepDraft = false
        var keptDrafts = 0
        val previewFilename = "Second photo from the selected album.jpg"
        var detailRequests = 0
        var sends = 0
        var cancellations = 0
        var closes = 0
        val frames = NativeUiTestFrames()
        lateinit var host: FrameLayout
        var initializedUi: CenteralNativeUi? = null
        lateinit var nativeUi: CenteralNativeUi
        lateinit var cleanupNotice: NativeSharedFileCleanupNotice
        var expectedInk = 0
        var window: NativeSharedFileReviewDialog? = null
        var startedLookup = false
        var binding: List<Any?>? = null
        var primary: Throwable? = null
        val recipientRefresh = TransferRecipientRefresh(
            isCurrent = { open && lookupScene },
            fetch = { CompletableFuture<List<TransferRecipient>>().also { reads += it } },
            post = { callback -> main.post { callback() } },
            loading = { loading = it },
            result = feedback::recordRecipientResult,
        )
        val activatedDialogRoots = java.util.Collections.newSetFromMap(java.util.IdentityHashMap<Any, Boolean>())
        fun render() {
            if (open && lookupScene && !startedLookup) {
                startedLookup = true
                recipientRefresh.refresh()
            }
            if (!open || !lookupScene) startedLookup = false
            val next = listOf(open, selected, choices, details, detailsLoading, detailsError, fileProgress,
                previewingLaterFile, canKeepDraft, lookupScene, feedback.recipients, feedback.recipientsResolved,
                feedback.error, loading, error, sending, cleanupState)
            if (next == binding) return
            binding = next
            cleanupState?.let { state ->
                cleanupNotice.bind(state) {
                    cleanupRetries++
                    cleanupState = state.copy(cleanupRunning = true, canRetryCleanup = false)
                    true
                }
            }
            if (!open) {
                window?.close()
                window = null
                return
            }
            val dialog = window ?: NativeSharedFileReviewDialog(nativeUi, host) { binding = null }.also { window = it }
            val keepDraftAvailable = canKeepDraft && (!lookupScene ||
                (feedback.recipientsResolved && feedback.recipients.isEmpty() && feedback.error == null && !loading && !sending))
            dialog.bind(
                fixedRecipient = pickerScenesOnly && !canKeepDraft,
                recipients = if (lookupScene) feedback.recipients.map {
                    TransferRecipientLabel(it, "Your account", "Personal laptop")
                } else choices,
                selected = selected,
                details = details, detailsLoading = detailsLoading, detailsError = detailsError,
                loading = loading, recipientsResolved = !lookupScene || feedback.recipientsResolved,
                error = if (lookupScene) feedback.error else error,
                sending = sending,
                onRefresh = { manualRefreshes++ }, onRefreshDetails = { detailRequests++ },
                onSelect = { selected = it }, onSend = { sends++ },
                onCancel = { cancellations++; open = false },
                onCloseReview = { closes++; open = false },
                onKeepDraft = if (keepDraftAvailable) ({ keptDrafts++; open = false }) else null,
                fileProgress = fileProgress,
                previewingLaterFile = previewingLaterFile,
                onPreviewPrevious = if (previewingLaterFile) ({
                    previewingLaterFile = false
                    fileProgress = "File 1 of 2"
                    details = SharedFileDetails(filename, 4096)
                }) else null,
                onPreviewNext = if (fileProgress != null && !previewingLaterFile) ({
                    previewingLaterFile = true
                    fileProgress = "File 2 of 2"
                    details = SharedFileDetails(previewFilename, 8192)
                }) else null,
            )
        }
        fun decor() = ShadowDialog.getShownDialogs().singleOrNull { it.isShowing }?.window?.decorView
            ?: controller.get().window.decorView
        fun nodes(): List<View> = buildList {
            fun visit(view: View) {
                add(view)
                if (view is ViewGroup) repeat(view.childCount) { visit(view.getChildAt(it)) }
            }
            visit(decor())
        }
        fun has(view: View, value: String) = when (view) {
            is ParagraphView -> view.getText() == value
            is RadioButton -> value in view.text.lines()
            else -> false
        }
        fun text(value: String) = nodes().first { has(it, value) }
        fun action(value: String) = nodes().single {
            it is NativeMaterialButtonView && it.label.getText() == value || it is RadioButton && has(it, value)
        }
        fun bounds(view: View): Rect {
            val xy = IntArray(2)
            view.getLocationOnScreen(xy)
            return Rect(xy[0], xy[1], xy[0] + view.width, xy[1] + view.height)
        }
        fun viewport() = nodes().filterIsInstance<NativeVerticalViewport>().single()
        fun frame(label: String, diagnostic: () -> String = { "" }, ready: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            var failure: Throwable? = null
            do {
                render()
                frames.advance()
                val windows = listOf(controller.get().window.decorView) + ShadowDialog.getShownDialogs()
                    .filter { it.isShowing }.mapNotNull { it.window?.decorView }
                windows.forEach { view ->
                    view.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                        View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
                    view.layout(0, 0, width, height)
                }
                val observation = runCatching(ready)
                if (observation.getOrDefault(false)) return
                observation.exceptionOrNull()?.let { failure = it }
            } while (System.nanoTime() < deadline)
            throw AssertionError("Share review did not reach $label at ${width}x$height, theme=$theme, " +
                "scale=$font, focus=${decor().findFocus()}, windowFocus=${decor().hasWindowFocus()} " + diagnostic(), failure)
        }
        fun nextRecipientRevision(): CompletableFuture<List<TransferRecipient>> {
            val nextRead = reads.size + 1
            recipientRefresh.refresh()
            frame("recipient revision starts a lookup") { reads.size == nextRead }
            return reads.last()
        }
        fun paragraph(value: String) = requireNotNull((text(value) as ParagraphView).createOriginalSemanticsParagraph())
        fun fullText(value: String) {
            val label = text(value)
            if (label is RadioButton) {
                val layout = requireNotNull(label.layout)
                assertTrue(value in label.text.lines())
                assertEquals(label.text.length, layout.getLineEnd(layout.lineCount - 1))
                for (line in 0 until layout.lineCount) {
                    assertEquals(0, layout.getEllipsisCount(line))
                    assertTrue(layout.getLineLeft(line) >= -.5f)
                    assertTrue(layout.getLineRight(line) <= label.width - label.compoundPaddingLeft - label.compoundPaddingRight + .5f)
                }
            } else {
                val result = requireNotNull((label as ParagraphView).currentParagraph)
                assertEquals(value, label.getText())
                assertEquals(value.length, result.getLineEnd(result.lineCount - 1))
                assertTrue(result.height <= label.height - label.paddingTop - label.paddingBottom + 1f)
                repeat(result.lineCount) { line ->
                    assertFalse(result.isLineEllipsized(line))
                    assertTrue(result.getLineLeft(line) >= -.5f)
                    assertTrue(result.getLineRight(line) <= label.width - label.paddingLeft - label.paddingRight + .5f)
                }
            }
        }
        fun visibleAction(value: String) {
            var observed: View? = null
            val visible = Rect()
            val hit = Rect()
            var visibleOnScreen = false
            frame("full $value action and hit bounds", diagnostic = {
                val chain = generateSequence(observed) { it.parent as? View }.joinToString(" <- ") {
                    "${it.javaClass.simpleName}=${bounds(it)} scroll=${it.scrollX},${it.scrollY} scale=${it.scaleX},${it.scaleY}"
                }
                "$value screenHit=$hit rootVisible=$visible returned=$visibleOnScreen; $chain"
            }) {
                val control = action(value)
                observed = control
                control.getHitRect(hit)
                val parent = control.parent as View
                val parentBounds = bounds(parent)
                hit.offset(parentBounds.left - parent.scrollX, parentBounds.top - parent.scrollY)
                visibleOnScreen = control.getGlobalVisibleRect(visible)
                val minimum = 48f * control.resources.displayMetrics.density
                control.width >= minimum && control.height >= minimum && visibleOnScreen &&
                    visible.width() == control.width && visible.height() == control.height &&
                    bounds(decor()).contains(bounds(control)) && bounds(decor()).contains(hit)
            }
            fullText(value)
        }
        fun reveal(value: String) {
            val scroll = viewport()
            val target = text(value)
            val area = bounds(scroll)
            if (!area.contains(bounds(target))) {
                val delta = bounds(target).centerY() - area.centerY()
                val expected = (scroll.state.value + delta).coerceIn(0, scroll.state.maxValue)
                scroll.state.scrollBy(delta.toFloat())
                frame("scroll to $value") { scroll.state.value == expected && bounds(scroll).contains(bounds(target)) }
            }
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
            check(view.width == width && view.height == height)
            if (!requireDialog) {
                var previousPixels: IntArray? = null
                var matchingDraws = 0
                frame("stable drawn $state/$mode/font$scale selection and focus") {
                    val choiceReady = if (state == "empty-keep") {
                        val recipientsEmpty = if (lookupScene) feedback.recipients.isEmpty() else choices.isEmpty()
                        recipientsEmpty && action("Keep draft").isFocused
                    } else if (pickerScenesOnly) {
                        selected == recipient && nodes().any { has(it, expectedFixedDevice) } &&
                            action("Cancel").isFocused
                    } else {
                        val row = action("Personal laptop")
                        selected == recipient && row is RadioButton && row.isChecked && action("Cancel").isFocused
                    }
                    val ready = decor() === view && choiceReady &&
                        paragraph(expectedFilename).intrinsics.density.fontScale == scale && theme == mode &&
                        paragraph(expectedFilename).intrinsics.style.color.toArgb() == expectedInk &&
                        action("Send").isEnabled == !expectedSendDisabled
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
                val output = java.io.File(path).toPath().resolve("share-review-$state-${mode.name.lowercase()}-${width}x${height}-font${scale.toInt()}.png")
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
            frames.verifyDispatcher()
            host = FrameLayout(controller.get())
            controller.get().setContentView(host)
            var lastScale: Float? = null
            for (mode in listOf(ThemeMode.Light, ThemeMode.Dark)) for (scale in listOf(1f, 2f)) {
                if (pickerScenesOnly && (mode != ThemeMode.Light || scale != 2f)) continue
                check(ShadowDialog.getShownDialogs().none { it.isShowing })
                if (RuntimeEnvironment.getFontScale() != scale) RuntimeEnvironment.setFontScale(scale)
                check(controller.get().resources.configuration.fontScale == scale)
                if (lastScale != scale) {
                    if (lastScale != null) { nativeUi.close(); host.removeAllViews() }
                    nativeUi = CenteralNativeUi(controller.get(), mode == ThemeMode.Dark)
                    initializedUi = nativeUi
                    nativeUi.bindWindow(host)
                    cleanupNotice = NativeSharedFileCleanupNotice(nativeUi)
                    host.addView(cleanupNotice.view)
                    lastScale = scale
                    binding = null
                }
                nativeUi.setDark(mode == ThemeMode.Dark)
                expectedInk = ReverbEnvironment(controller.get(), mode == ThemeMode.Dark).palette.ink
                theme = mode; font = scale; selected = if (pickerScenesOnly) recipient else null
                if (pickerScenesOnly) fileProgress = "File 1 of 2"
                frame("attached $mode/font$scale review host") {
                    controller.get().window.decorView.isAttachedToWindow && host.isAttachedToWindow &&
                        nativeUi.environment.textDensity.fontScale == scale &&
                        controller.get().resources.configuration.fontScale == scale
                }
                error = null; open = true
                frame("actual $mode/font$scale dialog") {
                    val actual = paragraph(filename).intrinsics
                    actual.density.fontScale == scale && actual.style.color.toArgb() == expectedInk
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
                frame("owned dialog observes actual keyboard window focus") {
                    dialogDecor.hasWindowFocus() && action("Cancel").hasWindowFocus() && !dialogDecor.isInTouchMode
                }
                try {
                    frame("predictable initial Cancel focus") { action("Cancel").isFocused }
                } catch (failure: AssertionError) {
                    try { capture("initial-focus-failure", mode, scale, requireDialog = true) }
                    catch (captureFailure: Throwable) { failure.addSuppressed(captureFailure) }
                    throw failure
                }
                if (pickerScenesOnly) {
                    assertEquals("File 1 of 2", paragraph("File 1 of 2").intrinsics.text)
                    assertEquals(filename, paragraph(filename).intrinsics.text)
                    assertTrue(nodes().none { it is RadioButton || it.isSelected ||
                        it.createAccessibilityNodeInfo()?.className == RadioButton::class.java.name })
                    val namedDevice = "Personal laptop · Device ${recipient.deviceId.take(12)}"
                    for (label in listOf("To", namedDevice, "Your account")) {
                        val view = text(label)
                        val info = view.createAccessibilityNodeInfo() ?: AccessibilityNodeInfo.obtain().also {
                            view.onInitializeAccessibilityNodeInfo(it)
                        }
                        assertFalse(text(label).isClickable)
                        assertFalse(info.actionList.contains(AccessibilityNodeInfo.AccessibilityAction.ACTION_CLICK))
                        fullText(label)
                    }
                    assertFalse(!action("Send").isEnabled)
                    visibleAction("Cancel"); visibleAction("Send")
                    reveal("File 1 of 2"); fullText(filename); capture("picked-file", mode, scale)
                    val other = recipient.copy(deviceId = "c".repeat(64))
                    val firstDevice = "Device ${recipient.deviceId.take(12)}"
                    val otherDevice = "Device ${other.deviceId.take(12)}"
                    val account = "Account · ${recipient.accountId.take(12)}"
                    val firstIdentity = "Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}"
                    val otherIdentity = "Account\n${other.accountId}\nDevice\n${other.deviceId}"
                    choices = listOf(recipient, other).map {
                        TransferRecipientLabel(it, it.accountId, "Connected device")
                    }
                    frame("only the original same-account device is identified") {
                        nodes().any { has(it, firstDevice) } && nodes().none { has(it, otherDevice) || has(it, "Connected device") }
                    }
                    reveal(firstDevice); fullText(firstDevice); fullText(account)
                    capture("picked-recipient", mode, scale, expectedFixedDevice = firstDevice)
                    reveal("Identity details")
                    assertTrue(action("Identity details").performClick())
                    frame("full identity belongs to the fixed original device") {
                        nodes().any { has(it, firstIdentity) } && nodes().none { has(it, otherIdentity) }
                    }
                    fullText(firstIdentity)
                    assertEquals(recipient, selected)
                    reveal("Next file")
                    assertTrue(action("Next file").performClick())
                    frame("later preview keeps recipient and cannot send") {
                        nodes().any { has(it, firstDevice) } && !action("Send").isEnabled
                    }
                    assertEquals(recipient, selected)
                    reveal("Previous file")
                    assertTrue(action("Previous file").performClick())
                    frame("first file again precedes an independently selected device projection") {
                        action("Send").isEnabled && nodes().any { has(it, filename) }
                    }
                    selected = other
                    frame("another ordinary review on the same account has its own device label") {
                        nodes().any { has(it, otherDevice) } && nodes().none { has(it, firstDevice) || has(it, firstIdentity) }
                    }
                    reveal(otherDevice); fullText(otherDevice); fullText(account)
                    reveal("Identity details")
                    assertTrue(action("Identity details").performClick())
                    frame("the second device reveals only its full identity") { nodes().any { has(it, otherIdentity) } }
                    fullText(otherIdentity)
                    visibleAction("Cancel"); visibleAction("Send")
                    assertEquals(other, selected)
                    assertEquals(0, sends)

                    // A separate external-share projection, with no recipient selected or available.
                    val safeFooter = action("Cancel")
                    choices = emptyList(); selected = null; fileProgress = null; canKeepDraft = true
                    frame("empty external-share footer keeps safe focus") {
                        action("Keep draft") === safeFooter && action("Keep draft").isFocused
                    }
                    visibleAction("Keep draft"); visibleAction("Discard"); visibleAction("Send")
                    assertFalse(action("Discard").isFocused)
                    val emptyGuidance = "No recipients yet. Connect a device or person."
                    val chooseGuidance = "Choose a recipient, then press Send."
                    reveal(filename)
                    reveal(emptyGuidance)
                    assertEquals(1, nodes().count { has(it, emptyGuidance) })
                    assertTrue(nodes().none { has(it, chooseGuidance) })
                    fullText(filename)
                    val viewport = bounds(viewport())
                    val filenameNode = text(filename)
                    assertTrue("The filename and actionable empty guidance fit in the same view",
                        bounds(filenameNode).top >= viewport.top &&
                            bounds(filenameNode).top + filenameNode.height <= viewport.bottom)
                    capture("empty-keep", mode, scale, expectedSendDisabled = true)
                    assertEquals(0, sends); assertEquals(0, cancellations)
                    return
                }
                if (mode == ThemeMode.Light && scale == 1f) {
                    assertTrue(action("Refresh recipients").requestFocus())
                    frame("user changes focus after the initial dialog request") {
                        action("Refresh recipients").isFocused
                    }
                    val window = org.robolectric.shadow.api.Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(nativeRoot)
                    window.callWindowFocusChanged(false)
                    frame("owned dialog loses window focus") {
                        !dialogDecor.hasWindowFocus() && !action("Cancel").hasWindowFocus()
                    }
                    window.callWindowFocusChanged(true)
                    frame("ordinary window return preserves the user's chosen action") {
                        dialogDecor.hasWindowFocus() && action("Cancel").hasWindowFocus() &&
                            action("Refresh recipients").isFocused &&
                            !action("Cancel").isFocused
                    }
                }
                assertEquals(cancellations, sends)
                assertFalse(action("Send").isEnabled)
                reveal(filename); fullText(filename)
                reveal("Personal laptop")
                assertTrue(action("Personal laptop").performClick())
                frame("explicit selected recipient") { selected == recipient && action("Send").isEnabled }
                visibleAction("Send"); visibleAction("Cancel")
                if (mode == ThemeMode.Light && scale == 2f) {
                    fileProgress = "File 1 of 2"
                    frame("next file preview is available") { nodes().any { has(it, "Next file") } }
                    reveal("Next file"); visibleAction("Next file")
                    assertTrue(action("Next file").performClick())
                    frame("next filename is visible without Send admission") {
                        nodes().any { has(it, previewFilename) } && !action("Send").isEnabled
                    }
                    reveal(previewFilename); fullText(previewFilename)
                    visibleAction("Send"); visibleAction("Cancel")
                    assertTrue(action("Cancel").requestFocus())
                    frame("Cancel focus during the later-file preview") { action("Cancel").isFocused }
                    capture("multiple-preview", mode, scale, expectedFilename = previewFilename, expectedSendDisabled = true)
                    reveal("Previous file"); visibleAction("Previous file")
                    assertTrue(action("Previous file").performClick())
                    frame("return preserves selected recipient and enables explicit Send") {
                        nodes().any { has(it, filename) } && selected == recipient && action("Send").isEnabled
                    }
                    fileProgress = null
                    frame("single-file fixture has no preview controls") { nodes().none { has(it, "Next file") } }
                    assertEquals(cancellations, sends)
                }
                assertFalse(decor().isInTouchMode)
                assertTrue(action("Cancel").requestFocus())
                frame("Cancel focus") { action("Cancel").isFocused }
                capture("recipient", mode, scale)
                reveal(filename); fullText(filename)
                capture("file", mode, scale)
                assertTrue(action("Send").performClick())
                assertEquals(cancellations + 1, sends)
                error = "Access to this file expired. Dismiss this draft and share it again."
                frame("expired access") { nodes().any { has(it, error!!) } && !action("Send").isEnabled }
                reveal(error!!); fullText(error!!); visibleAction("Cancel"); visibleAction("Send")
                capture("expired", mode, scale)
                if (mode == ThemeMode.Dark && scale == 2f) {
                    val cancel = action("Cancel")
                    assertTrue(cancel.isFocused)
                    assertTrue(dialogDecor.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER)))
                    assertTrue(dialogDecor.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER)))
                } else assertTrue(action("Cancel").performClick())
                frame("actual cancel closes dialog") { ShadowDialog.getShownDialogs().none { it.isShowing } }
            }
            assertEquals(4, sends); assertEquals(4, cancellations)
            lookupScene = true; selected = null; canKeepDraft = true; open = true
            frame("loading without admission") { reads.size == 1 && nodes().any { has(it, "Loading recipients…") } }
            assertFalse(action("Send").isEnabled)
            val reviewDecor = decor()
            val reviewWindow = checkNotNull(reviewDecor.parent)
            check(activatedDialogRoots.add(reviewWindow))
            assertFalse(decor().isInTouchMode)
            org.robolectric.shadow.api.Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(reviewWindow)
                .callWindowFocusChanged(true)
            reads.single().complete(listOf(recipient))
            frame("pending review has ordinary close focus") { action("Cancel").isFocused }
            val closeId = action("Cancel")
            frame("initial recipient is selectable") { action("Personal laptop").isEnabled }
            reveal("Personal laptop")
            assertTrue(action("Personal laptop").performClick())
            frame("explicit selection is ready") {
                selected == recipient && action("Send").isEnabled
            }

            val lookupFailure = "Couldn't load recipients."
            val chooseGuidance = "Choose a recipient, then press Send."
            val refreshId = action("Refresh recipients")
            fun isFocused(view: View) = view.isFocused
            nextRecipientRevision().completeExceptionally(IllegalStateException("lookup failed"))
            frame("lookup failure shows the full error and Refresh in the same viewport") {
                val viewport = bounds(viewport())
                val refresh = action("Refresh recipients")
                val errorAndRefreshVisible = listOf(text(lookupFailure), refresh).all { node ->
                    val top = bounds(node).top
                    node.height > 0 && top >= viewport.top && top + node.height <= viewport.bottom
                }
                errorAndRefreshVisible && refresh === refreshId &&
                    !action("Personal laptop").isEnabled &&
                    !action("Send").isEnabled &&
                    refresh.isEnabled &&
                    nodes().none { has(it, "Keep draft") || has(it, chooseGuidance) }
            }
            fullText(lookupFailure); visibleAction("Refresh recipients"); visibleAction("Send")
            capture("lookup-failure", theme, font, expectedSendDisabled = true)

            assertTrue(action("Refresh recipients").requestFocus())
            frame("failed lookup Refresh accepts keyboard focus") { isFocused(action("Refresh recipients")) }
            val recovery = nextRecipientRevision()
            frame("the same Refresh temporarily disables while lookup is pending") {
                val refresh = action("Refresh recipients")
                refresh === refreshId && !refresh.isEnabled &&
                    nodes().any { has(it, "Loading recipients…") }
            }
            val focusedWhileLoading = isFocused(action("Refresh recipients"))
            recovery.complete(listOf(recipient))
            frame("revision lookup restores the selected recipient") {
                nodes().none { has(it, lookupFailure) } &&
                    nodes().any { has(it, chooseGuidance) } &&
                    action("Refresh recipients") === refreshId &&
                    action("Refresh recipients").isEnabled &&
                    action("Personal laptop").isEnabled &&
                    action("Send").isEnabled
            }
            val focusAfterLoading = when {
                isFocused(action("Refresh recipients")) -> "Refresh recipients"
                isFocused(action("Cancel")) -> "Cancel"
                nodes().any(::isFocused) -> "other"
                else -> "none"
            }
            println("Share Refresh keyboard focus failure=true loading=$focusedWhileLoading recovery=$focusAfterLoading")
            assertTrue(action("Refresh recipients").requestFocus())
            frame("recovered Refresh accepts keyboard focus") { isFocused(action("Refresh recipients")) }
            assertTrue(action("Cancel").requestFocus())
            reveal("Personal laptop"); fullText("Personal laptop"); visibleAction("Send")
            capture("lookup-recovered", theme, font)
            assertEquals(recipient, selected)
            assertEquals(4, sends); assertEquals(0, manualRefreshes)

            nextRecipientRevision().completeExceptionally(IllegalStateException("lookup failed again"))
            frame("the next failed lookup still needs recovery") { nodes().any { has(it, lookupFailure) } }
            selected = null
            nextRecipientRevision().complete(emptyList())
            frame("the safe close action keeps focus when no recipients are available") {
                action("Keep draft") === closeId && action("Keep draft").isFocused &&
                    action("Keep draft").isEnabled &&
                    nodes().none { has(it, lookupFailure) || has(it, "Personal laptop") } &&
                    nodes().any { has(it, "No recipients yet. Connect a device or person.") }
            }
            visibleAction("Keep draft"); visibleAction("Discard"); visibleAction("Send")
            assertFalse(action("Discard").isFocused)
            assertTrue(action("Keep draft").performClick())
            frame("keeping the draft closes only the review") { ShadowDialog.getShownDialogs().none { it.isShowing } }
            assertEquals(1, keptDrafts); assertEquals(4, cancellations); assertEquals(4, sends)
            val reopenedRead = reads.size + 1
            val emptyFilename = "Centeral-QA-Send-01.bin"
            val emptyByteCount = 2_097_409L
            val emptySize = formatTransferBytes(emptyByteCount)
            val emptyGuidance = "No recipients yet. Connect a device or person."
            check(theme == ThemeMode.Dark && font == 2f)
            details = SharedFileDetails(emptyFilename, emptyByteCount)
            open = true
            frame("reopened draft attaches and starts its own lookup") {
                reads.size == reopenedRead && decor().isAttachedToWindow &&
                    nodes().any { has(it, "Loading recipients…") }
            }
            val emptyWindow = checkNotNull(decor().parent)
            check(activatedDialogRoots.add(emptyWindow))
            assertFalse(decor().isInTouchMode)
            org.robolectric.shadow.api.Shadow.extract<org.robolectric.shadows.ShadowViewRootImpl>(emptyWindow)
                .callWindowFocusChanged(true)
            reads.last().complete(emptyList())
            frame("fresh empty draft shows its message and Refresh before any scroll") {
                val scroll = viewport()
                val viewport = bounds(scroll)
                val refresh = action("Refresh recipients")
                val keep = action("Keep draft")
                val discard = action("Discard")
                val send = action("Send")
                val footerTop = minOf(bounds(keep).top, bounds(discard).top, bounds(send).top)
                scroll.state.value == 0 &&
                    listOf(text(emptyFilename), text(emptySize), text(emptyGuidance), refresh).all { node ->
                        val top = bounds(node).top
                        node.height > 0 && top >= viewport.top &&
                            top + node.height <= minOf(viewport.bottom, footerTop)
                    } &&
                    refresh.isEnabled &&
                    keep.isEnabled &&
                    keep.isFocused &&
                    discard.isEnabled &&
                    !send.isEnabled
            }
            fullText(emptyFilename); fullText(emptySize); fullText(emptyGuidance)
            visibleAction("Refresh recipients"); visibleAction("Keep draft"); visibleAction("Discard"); visibleAction("Send")
            capture("empty-keep", theme, font, expectedFilename = emptyFilename, expectedSendDisabled = true)
            canKeepDraft = false; details = SharedFileDetails(filename, 4096)
            frame("kept review can be opened again") { nodes().any { has(it, "No recipients are available. Connect a device or person, then refresh.") } }
            val sendFailure = "Send did not complete. Check the existing transfer before trying again."
            feedback.actionError = sendFailure
            selected = recipient
            nextRecipientRevision().complete(listOf(recipient))
            frame("revision lookup preserves unconfirmed Send feedback") {
                nodes().any { has(it, sendFailure) } &&
                    !action("Personal laptop").isEnabled &&
                    !action("Send").isEnabled
            }
            assertEquals(4, sends); assertEquals(0, manualRefreshes)
            lookupScene = false; choices = emptyList(); selected = null; error = null
            details = null; detailsError = "File details are unavailable. You can share the file again."
            frame("unavailable metadata") { nodes().any { has(it, "Read file details") } }
            reveal("Read file details")
            assertTrue(action("Read file details").performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
            assertEquals(1, detailRequests); assertEquals(4, sends)
            detailsLoading = true
            frame("metadata loading") { nodes().any { has(it, "Reading file details…") } }
            assertFalse(action("Send").isEnabled)
            detailsLoading = false
            sending = true
            loading = true
            frame("sending review may close without cancelling transfer") {
                nodes().any { has(it, "Close review") } && nodes().any { has(it, "Starting file transfer…") } &&
                    nodes().none { has(it, "Loading recipients…") }
            }
            visibleAction("Close review")
            assertTrue(action("Close review").performClick())
            frame("review closed") { ShadowDialog.getShownDialogs().none { it.isShowing } }
            assertEquals(1, closes); assertEquals(4, sends)
            cleanupState = SharedFileSnapshot(1, true, true, false, null,
                cleanupPending = true, cleanupRunning = false, canRetryCleanup = true)
            frame("confirmed failed cleanup is explicit") { nodes().any { has(it, "Retry file selection cleanup") } }
            visibleAction("Retry file selection cleanup")
            assertTrue(action("Retry file selection cleanup").performClick())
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
            attempt { window?.close() }
            attempt { initializedUi?.close() }
            attempt { controller.pause().stop().destroy() }
            attempt { repeat(3) { frames.advance() } }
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
