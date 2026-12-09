package com.smallthingz.centeral

import android.app.Application
import android.app.Dialog
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Outline
import android.graphics.Paint
import android.graphics.Rect
import android.graphics.Typeface
import android.graphics.text.LineBreakConfig
import android.os.Looper
import android.os.SystemClock
import android.text.Layout
import android.text.StaticLayout
import android.text.TextPaint
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo.AccessibilityAction
import android.widget.FrameLayout
import android.widget.ScrollView
import android.widget.Space
import androidx.core.graphics.ColorUtils
import androidx.core.view.ViewCompat
import androidx.test.platform.app.InstrumentationRegistry
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.job
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowDialog
import org.robolectric.shadows.ShadowView
import org.robolectric.shadows.ShadowWindowManagerGlobal
import smallthingz.ui.components.NativeActionSheet
import smallthingz.ui.components.NativeBoundedDialogContentLayout
import smallthingz.ui.components.NativeButtonTouchTarget
import smallthingz.ui.components.NativeCircularProgress
import smallthingz.ui.components.NativeHorizontalSeparator
import smallthingz.ui.text.NativeTypographyRole
import smallthingz.ui.text.font.FontFamily
import smallthingz.ui.text.style.LineHeightStyle
import smallthingz.ui.text.Paragraph
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.unit.TextUnit
import smallthingz.ui.unit.sp
import java.nio.file.Files
import java.nio.file.Paths
import java.nio.file.StandardOpenOption.CREATE_NEW
import java.util.Locale
import kotlin.math.roundToInt

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w320dp-h640dp-port-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class LocalSharingDialogLayoutTest {
    // ViewRootImpl may try a preferred width before offering a WRAP_CONTENT window its
    // full width. These are measurement inputs, not the resulting window or title bounds.
    private fun dialogWidthContext(window: android.view.Window): JSONObject {
        val res = window.decorView.resources
        val config = res.configuration
        val id = res.getIdentifier("config_prefDialogWidth", "dimen", "android")
        val preferred = if (id == 0) null else try {
            val value = android.util.TypedValue()
            res.getValue(id, value, true)
            if (value.type == android.util.TypedValue.TYPE_DIMENSION) value.getDimension(res.displayMetrics).toInt() else 0
        } catch (_: android.content.res.Resources.NotFoundException) {
            null
        }
        return JSONObject().put("requestedWidth", window.attributes.width)
            .put("orientation", config.orientation).put("smallestScreenWidthDp", config.smallestScreenWidthDp)
            .put("screenSizeClass", config.screenLayout and android.content.res.Configuration.SCREENLAYOUT_SIZE_MASK)
            .put("preferredWidthPx", preferred ?: JSONObject.NULL)
    }

    @Test fun sharingHeadingsAndFooterAtDefaultScale() = checkReview(1f)

    @Test fun sharingHeadingsAndFooterAtDoubleScale() = checkReview(2f)

    @Test fun tapCancelOnFirstConfirmationAtDefaultScale() = checkReview(1f, Finish.FirstConfirmedTap)

    @Test fun tapCancelOnFirstConfirmationAtDoubleScale() = checkReview(2f, Finish.FirstConfirmedTap)

    @Test fun firstConfirmationIdentifiesGroupRenamedToAnotherChoice() =
        checkReview(2f, Finish.FirstConfirmedTap, renamedGroup = true)

    @Test
    @Config(qualifiers = "ar-rEG-ldrtl-w320dp-h640dp-port-mdpi")
    fun sharingReviewInRtlAtDoubleScale() = checkReview(2f, rtl = true)

    @Test
    @Config(qualifiers = "w720dp-h640dp-land-mdpi")
    fun wideSharingReviewCapsThePanelWithoutLosingItsFooter() = checkReview(2f, Finish.Wide)

    @Test fun canceledDetailsReadAtDoubleScaleRestoresReviewWithoutRetrying() = checkReview(2f, Finish.CanceledRead)

    @Test fun collapsedSharingBodyRevealsTheFailedReadWhenReopened() =
        checkReview(2f, Finish.ReadFailureOnResize)

    @Test fun resizedBodyRevealsFirstNonblankProviderLine() =
        checkReview(2f, Finish.ReadFailure, providerDetail = "\n \nChanged.\nTry again.\nMore detail.")

    @Test fun busyReadFailureIsRevealedWhenTheSharingReviewBecomesIdle() =
        checkReview(2f, Finish.ReadFailureWhileBusy)

    @Test fun failedReadAtDoubleScaleKeepsSelectionAndAllowsExplicitReview() = checkReview(2f, Finish.ReadFailure)

    @Test fun declinedSaveKeepsReviewRecoverableAtDefaultScale() = checkReview(1f, Finish.Save)

    @Test fun declinedSaveKeepsReviewRecoverableAtDoubleScale() = checkReview(2f, Finish.Save)

    @Test fun switchingBetweenSameNameResourcesRetainsBothChoiceButtons() = checkReview(2f, Finish.DuplicateSwitch)

    @Test fun acceptedCancelDiscardsDetailsBeforeSheetCloses() = checkReview(1f, Finish.CancelDuringRead)

    @Test fun interruptedCancelRestoresChoicesWithoutReusingDiscardedDetails() =
        checkReview(2f, Finish.InterruptedCancel)

    @Test fun acceptedCancelStillDiscardsDetailsReturnedAfterSheetReopens() =
        checkReview(2f, Finish.ReadAfterReopen)

    @Test fun interruptedBackDiscardsDetailsReturnedAfterSheetReopens() =
        checkReview(2f, Finish.BackBeforeReadReturns)

    @Test fun mouseCanCancelFromTheEdgeOfTheScrolledSharingFooter() = checkReview(2f, Finish.MouseCancel)

    @Test fun tightSharingViewportReclaimsOnlyTheSpaceNeededByItsHeadings() = checkReview(2f, Finish.TightViewport)

    private fun assertFailureNode(view: ParagraphView, message: String) {
        val node = checkNotNull(view.createAccessibilityNodeInfo()) {
            "Missing accessibility node for sharing failure: $message"
        }
        assertEquals(message, node.text?.toString())
        assertEquals(message, View.ACCESSIBILITY_LIVE_REGION_POLITE, node.liveRegion)
    }

    private fun checkProviderLineOnResize(
        diagnostic: String, decor: View, viewport: ScrollView, cancel: View, controlsHeight: Int,
        releaseRead: CompletableDeferred<Unit>, settle: (String, () -> Boolean) -> Unit,
    ) {
        val bounded = viewport.parent as NativeBoundedDialogContentLayout
        val originalParam = bounded.layoutParams.height
        val originalHeight = bounded.height
        fun resize(budget: Int) {
            bounded.layoutParams = bounded.layoutParams.apply { height = budget }
            settle("Bounded content at $budget px") { bounded.height == budget }
        }
        try {
            // Keep the real footer, but leave the body less than one line before the reply.
            resize(controlsHeight + 2 * viewport.top)
            assertTrue(cancel.nativeLocalFullyVisibleIn(decor))
            assertSame(cancel, decor.findFocus())
            assertTrue(releaseRead.complete(Unit))
            settle("Provider message laid out in the constrained chooser") {
                decor.nativeLocalParagraphs().any { it.getText() == diagnostic && it.currentParagraph != null }
            }
            val notice = decor.nativeLocalParagraphs().single { it.getText() == diagnostic }
            val p = requireNotNull(notice.currentParagraph)
            // Find the expected text in the draw layout, independently of the reveal's offset lookup.
            val line = (0 until p.lineCount).single {
                diagnostic.substring(p.getLineStart(it), p.getLineEnd(it)).trimEnd() == "Changed."
            }
            val top = notice.paddingTop + p.getLineTop(line).toInt()
            val bottom = notice.paddingTop + p.getLineBottom(line).toInt()
            val lineHeight = bottom - top
            assertTrue(viewport.height in 1 until lineHeight)
            assertTrue(notice.nativeLocalBounds().bottom <= viewport.nativeLocalBounds().top)

            resize(controlsHeight + lineHeight + 2)
            // Neither the row's first nor its last viewport-sized slice contains the expected line.
            assertTrue("One line must fit without its blank prefix", viewport.height in lineHeight..top)
            assertTrue(notice.height - viewport.height >= bottom)
            val visible = Rect()
            settle("Resize reveals the status without a fixture scroll") { notice.getLocalVisibleRect(visible) }
            assertTrue("Expected diagnostic line [$top,$bottom) inside visible $visible",
                visible.contains(0, top, notice.width, bottom))
            assertSame(cancel, decor.findFocus())
        } finally {
            bounded.layoutParams = bounded.layoutParams.apply { height = originalParam }
        }
        settle("Restore chooser height") { bounded.height == originalHeight }
    }

    private data class HeadingLine(val end: Int, val left: Float, val right: Float, val baseline: Float)

    private fun ParagraphView.headingLayout(): Pair<Int, List<HeadingLine>> {
        val layout = requireNotNull(currentParagraph)
        return width to List(layout.lineCount) { line ->
            HeadingLine(layout.getLineEnd(line), layout.getLineLeft(line), layout.getLineRight(line),
                layout.getLineBaseline(line))
        }
    }

    private fun assertConfirmedTitleAdvance(
        paragraph: Paragraph, fontScale: Float, hostDensity: Float, checkFirstLines: Boolean = false,
    ) {
        val title = "Remove this group's access"
        val input = paragraph.paragraphIntrinsics
        assertEquals(title, input.text)
        assertEquals("Expected mdpi hosting view", 1f, hostDensity, 0f)
        assertEquals(1f, input.density.density, 0f)
        assertEquals(fontScale, input.density.fontScale, 0f)
        // Both carets are inside "Remove": no line-edge, bidi or trailing-space ambiguity.
        val start = 1
        val end = 5
        assertTrue(paragraph.getLineEnd(0, visibleEnd = true) > end)
        val actual = paragraph.getBoundingBox(end).left - paragraph.getBoundingBox(start).left
        fun reference(sizePx: Float): StaticLayout {
            val paint = TextPaint(Paint.ANTI_ALIAS_FLAG).apply {
                density = 1f
                hinting = Paint.HINTING_ON
                isSubpixelText = false
                isLinearText = false
                typeface = Typeface.create(Typeface.SANS_SERIF, 500, false)
                textLocale = Locale.US
                textSize = sizePx
                letterSpacing = 0.2f * fontScale / sizePx // At mdpi: 0.2px or 0.4px, expressed in em.
            }
            // Stock Compose LineBreak.Simple uses Normal strictness and default (not phrase) word breaks.
            return StaticLayout.Builder.obtain(title, 0, title.length, paint, paragraph.constraints.maxWidth)
                .setBreakStrategy(Layout.BREAK_STRATEGY_SIMPLE).setHyphenationFrequency(Layout.HYPHENATION_FREQUENCY_NONE)
                .setLineBreakConfig(LineBreakConfig.Builder()
                    .setLineBreakStyle(LineBreakConfig.LINE_BREAK_STYLE_NORMAL)
                    .setLineBreakWordStyle(LineBreakConfig.LINE_BREAK_WORD_STYLE_NONE).build())
                .setUseBoundsForWidth(false).setIncludePad(false).build()
        }
        fun advance(layout: StaticLayout): Float {
            assertTrue(layout.getLineVisibleEnd(0) > end)
            return layout.getPrimaryHorizontal(end) - layout.getPrimaryHorizontal(start)
        }
        val stock = reference(when (fontScale) {
            1f -> 16f
            2f -> 28f
            else -> error("Unknown sharing fixture font scale: $fontScale")
        })
        if (checkFirstLines) {
            assertEquals("$title: UTF-16 line ends at ${stock.width}px (${fontScale}x)",
                List(stock.lineCount) { stock.getLineEnd(it) }, List(paragraph.lineCount) { paragraph.getLineEnd(it) })
            assertEquals("$title: visible UTF-16 line ends at ${stock.width}px (${fontScale}x)",
                List(stock.lineCount) { stock.getLineVisibleEnd(it) },
                List(paragraph.lineCount) { paragraph.getLineEnd(it, visibleEnd = true) })
            // Different roles can break on the same words at this width.
            assertEquals(title, 16.sp, input.style.fontSize)
            assertEquals(title, 24.sp, input.style.lineHeight)
            assertEquals(title, FontFamily.SansSerif, input.style.fontFamily)
            assertEquals(title, 500, input.style.fontWeight?.weight)
            assertEquals(title, 0.2.sp, input.style.letterSpacing)
        }
        val expected = advance(stock)
        val tolerance = 1f // pixels; the two acceptance intervals must not overlap.
        if (fontScale == 2f) assertTrue("Linear 32px must be distinguishable", advance(reference(32f)) - expected > 2 * tolerance)
        assertEquals("$title: interior advance at ${fontScale}x (px)", expected, actual, tolerance)
    }

    // Inspect the current draw layout without scrolling or advancing a frame.
    private fun assertDrawnText(text: String, paragraph: Paragraph, width: Int, height: Int, mustWrap: Boolean) {
        assertEquals(text, paragraph.paragraphIntrinsics.text)
        assertFalse(text, paragraph.didExceedMaxLines)
        assertTrue("$text: expected measured text (mustWrap=$mustWrap)", paragraph.lineCount >= (if (mustWrap) 2 else 1))
        var covered = 0
        var lastBaseline = Float.NEGATIVE_INFINITY
        repeat(paragraph.lineCount) { line ->
            val start = paragraph.getLineStart(line)
            val end = paragraph.getLineEnd(line)
            val visible = paragraph.getLineEnd(line, visibleEnd = true)
            assertEquals(text, covered, start)
            assertTrue(text, start < visible && visible <= end && end <= text.length)
            assertTrue(text, (start until visible).any { !text[it].isWhitespace() })
            assertTrue(text, (visible until end).all { text[it].isWhitespace() })
            assertFalse(text, paragraph.isLineEllipsized(line))
            val left = paragraph.getLineLeft(line)
            val right = paragraph.getLineRight(line)
            val top = paragraph.getLineTop(line)
            val bottom = paragraph.getLineBottom(line)
            assertTrue(text, left >= -0.5f && left < right && right <= width + 0.5f)
            assertTrue(text, top >= -0.5f && top < bottom && bottom <= height + 0.5f)
            val baseline = paragraph.getLineBaseline(line)
            assertTrue("$text: line $line must advance vertically", baseline.isFinite() && baseline > lastBaseline)
            lastBaseline = baseline
            covered = end
        }
        assertEquals(text.length, covered)
    }

    private fun paragraphGeometry(paragraph: Paragraph): JSONObject {
        val lines = JSONArray()
        repeat(paragraph.lineCount) { line ->
            lines.put(JSONObject()
                .put("start", paragraph.getLineStart(line))
                .put("end", paragraph.getLineEnd(line))
                .put("visibleEnd", paragraph.getLineEnd(line, visibleEnd = true))
                .put("ellipsized", paragraph.isLineEllipsized(line))
                .put("topPx", paragraph.getLineTop(line).toDouble())
                .put("baselinePx", paragraph.getLineBaseline(line).toDouble())
                .put("bottomPx", paragraph.getLineBottom(line).toDouble())
                .put("leftPx", paragraph.getLineLeft(line).toDouble())
                .put("rightPx", paragraph.getLineRight(line).toDouble()))
        }
        return JSONObject().put("widthPx", paragraph.width.toDouble())
            .put("maxWidthPx", paragraph.constraints.maxWidth).put("lines", lines)
    }

    private enum class Finish { KeyboardCancel, FirstConfirmedTap, CancelDuringRead, InterruptedCancel, ReadAfterReopen, BackBeforeReadReturns, Save, DuplicateSwitch, TightViewport, Wide, MouseCancel, ReadFailure, ReadFailureWhileBusy, ReadFailureOnResize, CanceledRead }

    private fun checkReview(fontScale: Float, finish: Finish = Finish.KeyboardCancel, rtl: Boolean = false,
        renamedGroup: Boolean = false, providerDetail: String? = null) {
        val failFirstRead = finish in setOf(Finish.ReadFailure, Finish.ReadFailureWhileBusy, Finish.ReadFailureOnResize)
        val backDuringRead = finish == Finish.BackBeforeReadReturns
        val readAfterReopen = finish == Finish.ReadAfterReopen || backDuringRead
        val interruptedCancel = finish == Finish.InterruptedCancel || readAfterReopen
        val cancelWhileReading = finish == Finish.CancelDuringRead || interruptedCancel
        val packageName = if (finish == Finish.TightViewport) "org.app" else "org.example.collaboration.documents.integration"
        val owner = LocalProviderOwner("b".repeat(64), "c".repeat(64))
        val permission = LocalPermissionReview(owner, LocalPackagePrincipal(packageName, 20001, setOf("a".repeat(64))), 0)
        fun resource(id: String, label: String, publicKey: String) = JSONObject()
            .put("key", JSONObject().put("app_id", packageName).put("resource_id", id))
            .put("display_name", label).put("kind", "key_value").put("public_key", publicKey)
        val duplicateResources = finish == Finish.Save || finish == Finish.DuplicateSwitch
        val settingsId = if (duplicateResources) "123456789🍎-primary-abcdefghij" else "settings"
        val otherId = if (duplicateResources) "123456789🍎-backup-abcdefghij" else "reading-list"
        val settings = resource(settingsId, "Browser settings", "d".repeat(64))
        val readingList = resource(otherId, if (duplicateResources) "Browser settings" else "Reading list", "e".repeat(64))
        // In the ambiguous case only the second resource belongs to the group.
        val resources = if (duplicateResources) JSONArray().put(readingList).put(settings) else JSONArray().put(settings).put(readingList)
        // A valid opaque group ID can match a fixed button label on the next screen.
        val groupId = when {
            failFirstRead -> "Change selection"
            // This group differs from the other Collaborators row by a Unicode tag letter.
            renamedGroup -> "group-1\uDB40\uDC61"
            else -> "group-1"
        }
        val group = JSONObject().put("id", groupId).put("name", "Collaborators")
            .put("members", JSONArray().put(JSONObject().put("public_key", owner.accountId).put("role", "admin")))
            .put("resources", JSONArray().put(settings.getJSONObject("key")))
        val snapshot = JSONObject().put("local_public_key", owner.accountId)
            .put("resources", resources).put("groups", JSONArray().put(group))
        val reviewedGroup = if (renamedGroup) {
            // A different selectable group already has the name returned by the fresh review.
            snapshot.getJSONArray("groups").put(JSONObject(group.toString()).put("id", "group-2").put("name", "Readers"))
            // These peers look identical at the line edge, before the user has made a choice.
            snapshot.getJSONArray("groups").put(JSONObject(group.toString()).put("id", "group-1").put("name", "Collaborators "))
            resources.put(resource("spare", "Browser settings ", "f".repeat(64)))
            JSONObject(group.toString()).put("name", "Readers")
        } else group
        val response = JSONObject().put("result", "group_access_snapshot")
            .put("provider_generation", owner.providerGeneration)
            .put("data", JSONObject().put("revision", "reviewed").put("group", reviewedGroup))
        val action = LocalSharingAction.Unshare
        var releaseRead = CompletableDeferred<Unit>()
        lateinit var readJob: Job
        var reads = 0
        var preparedReview: LocalSharingReview? = null
        var preparedChoice: LocalResourceChoice? = null
        var saves = 0
        var dismissals = 0

        val footerPlacementChecks = mutableListOf<() -> Unit>()
        val wide = finish == Finish.Wide
        val viewportWidth = if (wide) 720 else 320
        NativeLocalUiFixture(viewportWidth, 640, fontScale, useWindowLayout = true).use { fixture ->
            fixture.mount(FrameLayout(fixture.activity))
            NativeLocalSharingDialog(fixture.ui, permission, snapshot, existing = null,
                loadReview = { choice, id, selected ->
                    readJob = currentCoroutineContext().job
                    reads++
                    releaseRead.await()
                    val result = if (failFirstRead) {
                        val reader = LocalSharingReader({ owner }, { permission.principal }, { snapshot }, { _, _ ->
                            if (reads == 1) JSONObject().put("result", "error")
                                .put("data", JSONObject().put("message", providerDetail)) else response
                        })
                        reader.readOwned(permission, choice, id, selected)
                    } else localPrepareSharingReview(permission, snapshot, choice, id, response, selected)
                    result.also {
                        preparedReview = it
                        preparedChoice = choice
                    }
                }, onConfirm = { submitted, choice ->
                    assertEquals(Finish.Save, finish)
                    assertSame(preparedReview, submitted)
                    assertSame(preparedChoice, choice)
                    assertEquals(settingsId, submitted.approval.resources.single().resourceId)
                    assertEquals(settingsId, choice.resources.single().resourceId)
                    saves++
                }, onDismiss = { dismissals++ }).use review@{ dialog ->
                dialog.bind(enabled = true, busy = false, error = null)
                val sheet = ShadowDialog.getShownDialogs().filterIsInstance<NativeActionSheet>().single { it.isShowing }
                val decor = requireNotNull(sheet.window).decorView
                fun settle(description: String, until: () -> Boolean) {
                    repeat(90) {
                        fixture.advanceFrame()
                        if ((!sheet.isShowing || (decor.isLaidOut && !decor.isLayoutRequested)) && until()) return
                    }
                    fail("$description did not settle at font scale $fontScale")
                }
                settle("Open sheet") { sheet.acceptsContentActions && sheet.contentView.nativeLocalFullyVisibleIn(decor) }

                fun bodyViewport(view: View) = generateSequence(view.parent as? View) { it.parent as? View }
                    .filterIsInstance<ScrollView>().first()

                fun reveal(view: View) {
                    settle("Layout of ${view.nativeLocalLabel()}") { view.isAttachedToWindow && view.width > 0 && view.height > 0 }
                    val viewport = bodyViewport(view)
                    if (!view.nativeLocalFullyVisibleIn(viewport)) {
                        view.requestRectangleOnScreen(Rect(0, 0, view.width, view.height), true)
                        settle("Reveal ${view.nativeLocalLabel()}") { view.nativeLocalFullyVisibleIn(viewport) }
                    }
                    assertTrue(view.nativeLocalLabel(), view.nativeLocalFullyVisibleIn(decor))
                }
                fun dialogTitleView() = sheet.contentView.nativeLocalParagraphs().single { it.getText() == "Allow a sharing change" }
                fun checkDialogTitle(dark: Boolean) {
                    val label = dialogTitleView()
                    val text = label.getText()
                    assertNativeLocalCompleteText(label, text)
                    val intrinsics = requireNotNull(label.currentParagraph).paragraphIntrinsics
                    assertEquals(text, fontScale, intrinsics.density.fontScale, 0f)
                    assertEquals(text, 24.sp, intrinsics.style.fontSize)
                    assertEquals(text, 32.sp, intrinsics.style.lineHeight)
                    assertEquals(text, 400, requireNotNull(intrinsics.style.fontWeight).weight)
                    assertEquals(text, FontFamily.SansSerif, intrinsics.style.fontFamily)
                    assertEquals(text, LineHeightStyle.Alignment.Center, intrinsics.style.lineHeightStyle?.alignment)
                    assertEquals(text, LineHeightStyle.Trim.None, intrinsics.style.lineHeightStyle?.trim)
                    val ink = if (dark) 0xffe7f0ef.toInt() else 0xff172d30.toInt()
                    val paper = if (dark) 0xff1d3036.toInt() else Color.WHITE
                    val w = label.width
                    val h = label.height
                    val bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
                    val glyphs = IntArray(w * h)
                    val pixels = IntArray(glyphs.size)
                    try {
                        settle("Visible headline and untextured background, dark=$dark") {
                            bitmap.eraseColor(Color.TRANSPARENT)
                            label.draw(Canvas(bitmap))
                            bitmap.getPixels(glyphs, 0, w, 0, 0, w, h)
                            bitmap.eraseColor(Color.TRANSPARENT)
                            val bounds = label.nativeLocalBounds()
                            val root = sheet.contentView.nativeLocalBounds()
                            sheet.contentView.draw(Canvas(bitmap).apply {
                                translate((root.left - bounds.left).toFloat(), (root.top - bounds.top).toFloat())
                            })
                            bitmap.getPixels(pixels, 0, w, 0, 0, w, h)
                            ink in glyphs && Color.TRANSPARENT in glyphs && glyphs.indices.all { i ->
                                when (glyphs[i]) {
                                    ink -> pixels[i] == ink
                                    Color.TRANSPARENT -> pixels[i] == paper
                                    else -> true // Antialiased glyph edges are neither solid ink nor bare panel.
                                }
                            }
                        }
                        // Stock has no painted border. Sample the exposed top edge after the
                        // title settles, including the first inside pixel to rule out an empty draw.
                        val panel = sheet.contentView
                        bitmap.eraseColor(Color.TRANSPARENT)
                        panel.draw(Canvas(bitmap).apply { translate(-(panel.width / 2).toFloat(), 1f) })
                        assertEquals("Outside sharing panel", Color.TRANSPARENT, bitmap.getPixel(0, 0))
                        assertEquals("Inside sharing panel", paper, bitmap.getPixel(0, 1))
                    } finally {
                        bitmap.recycle()
                    }
                }
                fun headings(text: String) = sheet.contentView.nativeLocalParagraphs().filter {
                    it.getText() == text && ViewCompat.isAccessibilityHeading(it)
                }
                fun sectionDivider(nextTitle: String): NativeHorizontalSeparator {
                    val title = headings(nextTitle).single()
                    val column = title.parent as ViewGroup
                    return column.getChildAt(column.indexOfChild(title) - 1) as NativeHorizontalSeparator
                }
                fun checkSectionDivider(nextTitle: String, dark: Boolean): NativeHorizontalSeparator {
                    val line = sectionDivider(nextTitle)
                    reveal(line)
                    val column = line.parent as ViewGroup
                    assertEquals(column.paddingLeft, line.left)
                    assertEquals(column.width - column.paddingRight, line.right)
                    val density = line.resources.displayMetrics.density
                    assertEquals(density.roundToInt(), line.height)
                    assertEquals((10 * density).roundToInt(), headings(nextTitle).single().top - line.bottom)
                    // At mdpi both ends and the center of the actual visible rule must carry stock ink.
                    val panel = sheet.contentView
                    val panelRect = panel.nativeLocalBounds()
                    val ruleRect = line.nativeLocalBounds()
                    val bit = Bitmap.createBitmap(line.width, line.height, Bitmap.Config.ARGB_8888)
                    val ink = if (dark) Color.rgb(0x30, 0x46, 0x4b) else Color.rgb(0xd6, 0xe0, 0xdd)
                    try {
                        settle("Painted divider before $nextTitle") {
                            bit.eraseColor(Color.TRANSPARENT)
                            panel.draw(Canvas(bit).apply {
                                translate((panelRect.left - ruleRect.left).toFloat(), (panelRect.top - ruleRect.top).toFloat())
                            })
                            bit.getPixel(0, 0) == ink && bit.getPixel(bit.width / 2, 0) == ink &&
                                bit.getPixel(bit.width - 1, 0) == ink
                        }
                    } finally {
                        bit.recycle()
                    }
                    return line
                }
                fun checkBodyText(text: String, size: TextUnit, leading: TextUnit, tracking: TextUnit) {
                    val label = sheet.contentView.nativeLocalParagraphs().single { it.getText() == text }
                    assertFalse(text, ViewCompat.isAccessibilityHeading(label))
                    assertNativeLocalCompleteText(label, text)
                    val layout = requireNotNull(label.currentParagraph).paragraphIntrinsics
                    val style = layout.style
                    assertEquals(text, fontScale, layout.density.fontScale, 0f)
                    assertEquals(text, size, style.fontSize)
                    assertEquals(text, leading, style.lineHeight)
                    assertEquals(text, tracking, style.letterSpacing)
                    assertEquals(text, 400, requireNotNull(style.fontWeight).weight)
                    assertEquals(text, FontFamily.SansSerif, style.fontFamily)
                    assertEquals(text, LineHeightStyle.Alignment.Center, style.lineHeightStyle?.alignment)
                    assertEquals(text, LineHeightStyle.Trim.None, style.lineHeightStyle?.trim)
                    assertEquals(text, false, style.platformStyle?.includeFontPadding)
                }
                // Independent expected colors from stock CenteralTheme, not the candidate platform palette.
                val lightSupportingInk = Color.rgb(0x52, 0x65, 0x67)
                val darkSupportingInk = Color.rgb(0xa3, 0xb9, 0xb7)
                fun heading(text: String, role: NativeTypographyRole, mustWrap: Boolean = false): ParagraphView {
                    val view = headings(text).single()
                    reveal(view)
                    assertNativeLocalCompleteText(view, text)
                    val paragraph = requireNotNull(view.currentParagraph)
                    val style = paragraph.paragraphIntrinsics.style
                    assertEquals(role.style.fontSizeSp, style.fontSize.value, 0f)
                    assertEquals(role.style.lineHeightSp, style.lineHeight.value, 0f)
                    assertEquals(role.style.fontWeight, requireNotNull(style.fontWeight).weight)
                    assertEquals(fontScale, paragraph.paragraphIntrinsics.density.fontScale, 0f)
                    assertDrawnText(text, paragraph, view.width, view.height, mustWrap)
                    if (role == NativeTypographyRole.TITLE_MEDIUM && !cancelWhileReading) {
                        assertEquals(text, FontFamily.SansSerif, style.fontFamily)
                        assertTrue(text, style.letterSpacing.isSp)
                        assertEquals(text, 0.2f, style.letterSpacing.value, 0f)
                        assertEquals(text, LineHeightStyle.Alignment.Center, style.lineHeightStyle?.alignment)
                        assertEquals(text, LineHeightStyle.Trim.None, style.lineHeightStyle?.trim)
                        assertEquals(text, false, style.platformStyle?.includeFontPadding)
                        val body = view.parent as View
                        if (rtl) {
                            val config = view.resources.configuration
                            assertEquals("ar", config.locales[0].language)
                            assertEquals("EG", config.locales[0].country)
                            for (mounted in listOf(bodyViewport(view), body, view)) {
                                assertEquals(text, View.LAYOUT_DIRECTION_RTL, mounted.layoutDirection)
                            }
                        }
                        val availableWidth = body.width - body.paddingLeft - body.paddingRight
                        val intrinsicWidth = view.maxIntrinsicTextWidth() + view.paddingLeft + view.paddingRight
                        assertEquals(text, minOf(intrinsicWidth, availableWidth), view.width)
                        if (body.layoutDirection == View.LAYOUT_DIRECTION_RTL) {
                            assertEquals(text, body.width - body.paddingRight, view.right)
                        } else {
                            assertEquals(text, body.paddingLeft, view.left)
                        }
                    }
                    if (!cancelWhileReading) {
                        assertParagraphPainted(view, sheet.contentView, lightSupportingInk)
                    }
                    return view
                }
                fun actionView(text: String) = sheet.contentView.nativeLocalActions().single { it.nativeLocalLabel() == text }
                fun touchTarget(view: View) = (view.parent as NativeButtonTouchTarget).also { assertSame(view, it.button) }
                fun checkChoiceOutline(view: View, hasId: Boolean) {
                    val outline = Outline().also { requireNotNull(view.outlineProvider).getOutline(view, it) }
                    val bounds = Rect()
                    assertTrue("Expected a rounded rectangle", outline.getRect(bounds))
                    assertEquals(Rect(0, 0, view.width, view.height), bounds)
                    val small = 8f * view.resources.displayMetrics.density
                    val pill = minOf(view.width, view.height) / 2f
                    assertTrue("Choice is too small to distinguish the two shapes", pill > small)
                    assertEquals(view.nativeLocalLabel(), if (hasId) small else pill, outline.radius, 0.01f)
                }
                fun checkOrRecord(onFailure: ((AssertionError) -> Unit)?, check: () -> Unit) {
                    if (onFailure == null) return check()
                    try {
                        check()
                    } catch (failure: AssertionError) {
                        onFailure(failure)
                    }
                }
                fun checkButtonLabel(view: View, text: String,
                    onCaptionFailure: ((AssertionError) -> Unit)? = null,
                ): ParagraphView {
                    val label = view.nativeLocalParagraphs().single { it.getText() == text }
                    assertEquals(text, label.getText())
                    checkOrRecord(onCaptionFailure) {
                        assertNativeLocalCompleteTextLayout(label, text)
                        val paragraph = label.currentParagraph
                            ?: throw AssertionError("No drawn caption layout for $text")
                        val layout = paragraph.paragraphIntrinsics
                        val style = layout.style
                        assertEquals(text, fontScale, layout.density.fontScale, 0f)
                        assertEquals(text, 14.sp, style.fontSize)
                        assertEquals(text, 20.sp, style.lineHeight)
                        assertEquals(text, 0.1.sp, style.letterSpacing)
                        val weight = style.fontWeight
                            ?: throw AssertionError("No caption font weight for $text")
                        assertEquals(text, 500, weight.weight)
                        assertEquals(text, FontFamily.SansSerif, style.fontFamily)
                    }
                    return label
                }
                fun footerButton(text: String,
                    onCaptionFailure: ((AssertionError) -> Unit)? = null,
                    onLayoutFailure: ((AssertionError) -> Unit)? = null,
                ): View {
                    val view = actionView(text)
                    val target = touchTarget(view)
                    assertTrue("$text must already be fully visible", target.nativeLocalFullyVisibleIn(sheet.contentView))
                    val footer = target.parent as View
                    val peer = touchTarget(footer.nativeLocalActions().single { it !== view })
                    assertSame(footer, peer.parent)
                    val cancel = if (text == "Cancel") target else peer
                    val primary = if (text == "Cancel") peer else target
                    assertEquals("Cancel", cancel.button.nativeLocalLabel())
                    if (onLayoutFailure != null) {
                        // A parity failure may be recorded, but do not tap ambiguous targets.
                        assertFalse("Footer controls overlap",
                            Rect.intersects(primary.nativeLocalBounds(), cancel.nativeLocalBounds()))
                    }
                    checkOrRecord(onLayoutFailure) {
                        val footerRtl = footer.layoutDirection == View.LAYOUT_DIRECTION_RTL
                        if (rtl) assertTrue("Mounted footer must use RTL", footerRtl)
                        fun assertAtEnd(button: View) {
                            if (footerRtl) assertEquals(text, footer.paddingLeft, button.left)
                            else assertEquals(text, footer.width - footer.paddingRight, button.right)
                        }
                        assertAtEnd(primary)
                        // Material aligns each line, not each button. Cancel leads in a row but follows in a stack.
                        if (primary.top < cancel.bottom && cancel.top < primary.bottom) {
                            assertEquals("Controls on the same line must share a top edge", primary.top, cancel.top)
                            assertTrue("Cancel must precede the primary action without overlap",
                                if (footerRtl) primary.right <= cancel.left else cancel.right <= primary.left)
                        } else {
                            assertTrue("The primary action must be above Cancel", primary.bottom <= cancel.top)
                            assertAtEnd(cancel)
                        }
                    }
                    val minimumTouchPx = (48f * view.resources.displayMetrics.density).roundToInt()
                    checkOrRecord(onLayoutFailure) {
                        assertTrue("$text touch target is ${target.width}×${target.height}, expected at least ${minimumTouchPx}px per side",
                            target.width >= minimumTouchPx && target.height >= minimumTouchPx)
                        if (text == "Cancel" && fontScale == 1f) {
                            assertTrue("Cancel should use its content width", target.width < footer.width - footer.paddingLeft - footer.paddingRight)
                        }
                    }
                    val label = checkButtonLabel(view, text, onCaptionFailure)
                    checkOrRecord(onCaptionFailure) {
                        // Stock uses the baseline Button (24dp per side), not the expressive small button.
                        val density = view.resources.displayMetrics.density
                        val inset = ((if (text == "Cancel") 12f else 24f) * density).roundToInt()
                        val minimumWidth = (58f * density).roundToInt()
                        assertEquals("$text natural width", maxOf(minimumWidth, label.maxIntrinsicTextWidth() + 2 * inset),
                            target.button.preferredWidth(false))
                        assertEquals("$text measured surface width", maxOf(minimumWidth, label.width + 2 * inset), view.width)
                        // A tall but reachable footer can still take space from the heading. Stock
                        // pads the laid-out caption, then centers the surface in the independent target.
                        val verticalInset = (8f * density).roundToInt()
                        val surfaceHeight = maxOf((40f * density).roundToInt(), label.height + 2 * verticalInset)
                        assertEquals("$text measured surface height", surfaceHeight, view.height)
                        assertEquals("$text touch target height", maxOf(minimumTouchPx, surfaceHeight), target.height)
                        assertEquals("$text surface in touch target", ((target.height - surfaceHeight) / 2f).roundToInt(), view.top)
                        val captionBounds = Rect(0, 0, label.width, label.height)
                        target.button.offsetDescendantRectToMyCoords(label, captionBounds)
                        assertEquals("$text caption in surface", ((surfaceHeight - label.height) / 2f).roundToInt(), captionBounds.top)
                    }
                    return view
                }
                fun checkFooterEnd(primary: String) {
                    val footer = bodyViewport(actionView(primary))
                    val bounded = footer.parent as NativeBoundedDialogContentLayout
                    val host = bounded.parent as View
                    val content = host.parent as ViewGroup
                    val slot = content.nativeLocalDescendants().filterIsInstance<Space>().single()
                    val contentBounds = content.nativeLocalBounds()
                    val padding = (24f * footer.resources.displayMetrics.density).roundToInt()
                    val body = bodyViewport(headings(packageName).single())
                    for (area in listOf(dialogTitleView(), body, footer)) {
                        assertTrue("$primary: clipped title or scrollport", area.nativeLocalFullyVisibleIn(content))
                        val bounds = area.nativeLocalBounds()
                        assertEquals("$primary left content inset", padding, bounds.left - contentBounds.left)
                        assertEquals("$primary right content inset", padding, contentBounds.right - bounds.right)
                    }
                    val end = footer.nativeLocalBounds().bottom
                    assertEquals("Real actions must reach the bottom of the bounded body", host.nativeLocalBounds().bottom, end)
                    // Exclude system/window insets. Only the sheet's bottom padding belongs below
                    // the real footer, even when both actions fit and the outer slot has spare room.
                    assertEquals("Empty outer action has no height", 0, slot.height)
                    if (slot.isLaidOut) assertEquals("Empty outer action adds no gap", end, slot.nativeLocalBounds().top)
                    val trailing = contentBounds.bottom - end
                    assertTrue("$primary: found ${trailing}px below the footer, expected at most ${padding}px", trailing in 0..padding)
                    assertEquals("Empty outer action slot", 0f, sheet.style.recipe.actionsGapDp, 0f)
                }
                fun checkActionPaint(text: String, ink: Int, fill: Int? = null, button: View = footerButton(text)) {
                    val label = button.nativeLocalParagraphs().single { it.getText() == text }
                    val bitmap = Bitmap.createBitmap(button.width, button.height, Bitmap.Config.ARGB_8888)
                    try {
                        val canvas = Canvas(bitmap)
                        val pixels = IntArray(label.width * label.height)
                        // Compare in this bitmap's premultiplied format, including translucent disabled ink.
                        fun stored(argb: Int): Int {
                            bitmap.eraseColor(argb)
                            return bitmap.getPixel(0, 0)
                        }
                        val expectedInk = stored(ink)
                        val expectedFill = fill?.let(::stored)
                        val pad = label.nativeLocalBounds().left - button.nativeLocalBounds().left
                        if (expectedFill != null) assertTrue("Need a sample outside the label", pad >= 2)
                        settle("Settled $text paint") {
                            bitmap.eraseColor(Color.TRANSPARENT)
                            label.draw(canvas)
                            bitmap.getPixels(pixels, 0, label.width, 0, 0, label.width, label.height)
                            if (expectedInk !in pixels) false else if (expectedFill == null) true else {
                                bitmap.eraseColor(Color.TRANSPARENT)
                                button.draw(canvas)
                                bitmap.getPixel(pad / 2, button.height / 2) == expectedFill
                            }
                        }
                    } finally {
                        bitmap.recycle()
                    }
                }
                fun checkEnabledFooterPaint(text: String, ink: Int) {
                    val button = footerButton(text)
                    assertTrue(text, button.isEnabled)
                    checkActionPaint(text, ink, button = button)
                    val label = button.nativeLocalParagraphs().single { it.getText() == text }
                    assertParagraphPainted(label, decor, ink, checkFooterBackdrop = true)
                }
                fun pressButton(button: View, terminalAction: Int, insideTarget: Boolean = true,
                    whileDown: () -> Unit = {}, screenX: Float? = null,
                    onDownAt: ((Float, Float) -> Unit)? = null, screenY: (Rect) -> Float = { it.exactCenterY() },
                ) {
                    val label = button.nativeLocalLabel()
                    assertTrue(label, button.isEnabled)
                    val bounds = touchTarget(button).nativeLocalBounds()
                    val x = screenX ?: bounds.exactCenterX()
                    val finger = SharingTestPointer(sheet, x)
                    val y = screenY(bounds)
                    fun dispatch(action: Int) {
                        val handled = finger.send(action, y)
                        if (insideTarget) assertTrue("$label touch ${MotionEvent.actionToString(action)}", handled)
                    }
                    val readsBeforePress = reads
                    val savesBeforePress = saves
                    onDownAt?.invoke(x, y)
                    dispatch(MotionEvent.ACTION_DOWN)
                    fixture.advanceFrame()
                    assertEquals("$label started a read before release", readsBeforePress, reads)
                    assertEquals("$label submitted before release", savesBeforePress, saves)
                    whileDown()
                    dispatch(terminalAction)
                }
                fun pressFooter(label: String, terminalAction: Int, insideTarget: Boolean = true,
                    screenY: (Rect) -> Float = { it.exactCenterY() },
                ) = pressButton(footerButton(label), terminalAction, insideTarget, screenY = screenY)

                fun click(view: View) {
                    assertTrue(view.nativeLocalLabel(), view.isEnabled)
                    assertTrue(view.nativeLocalLabel(), view.performClick())
                    fixture.advanceFrame()
                }
                fun revealedBodyAction(text: String, hasId: Boolean = false): View {
                    val view = actionView(text)
                    reveal(view)
                    checkChoiceOutline(view, hasId)
                    checkButtonLabel(view, text)
                    checkActionPaint(text, ink = 0xff087e82.toInt(), button = view)
                    return view
                }
                fun clickBodyAction(text: String) = click(revealedBodyAction(text))
                fun changeSelectionAfterBodyScroll() {
                    val mode = ShadowWindowManagerGlobal.getInTouchMode()
                    val instrumentation = InstrumentationRegistry.getInstrumentation()
                    try {
                        instrumentation.setInTouchMode(false)
                        val change = revealedBodyAction("Change selection")
                        val viewport = bodyViewport(change)
                        val save = footerButton("Save approval")
                        val cancel = footerButton("Cancel")
                        fun footerBounds() = listOf(save, cancel).map { touchTarget(it).nativeLocalBounds() }
                        val pinned = footerBounds()
                        val counts = Triple(reads, saves, dismissals)
                        fun enter(action: Int, down: Long) = sheet.dispatchKeyEvent(
                            KeyEvent(down, SystemClock.uptimeMillis(), action, KeyEvent.KEYCODE_ENTER, 0)
                                .apply { source = InputDevice.SOURCE_KEYBOARD })

                        assertTrue(change.requestFocus())
                        assertSame(change, decor.findFocus())
                        val down = SystemClock.uptimeMillis()
                        assertTrue(enter(KeyEvent.ACTION_DOWN, down))
                        val page = viewport.height - viewport.paddingTop - viewport.paddingBottom
                        val previousPage = (viewport.scrollY - page).coerceAtLeast(0)
                        assertTrue(viewport.performAccessibilityAction(
                            AccessibilityAction.ACTION_SCROLL_BACKWARD.id, null))
                        settle("Page the focused Change selection out of the review") {
                            viewport.scrollY <= previousPage &&
                                change.nativeLocalBounds().top >= viewport.nativeLocalBounds().bottom
                        }
                        assertSame("An offscreen action must release keyboard focus", viewport, decor.findFocus())
                        enter(KeyEvent.ACTION_UP, down)
                        fixture.advanceFrame()
                        assertEquals(counts, Triple(reads, saves, dismissals))
                        assertSame(change, actionView("Change selection"))
                        assertSame(save, footerButton("Save approval"))
                        assertSame(cancel, footerButton("Cancel"))
                        assertEquals(pinned, footerBounds())

                        reveal(change)
                        assertTrue(change.requestFocus())
                        val fresh = SystemClock.uptimeMillis()
                        assertTrue(enter(KeyEvent.ACTION_DOWN, fresh))
                        assertTrue(enter(KeyEvent.ACTION_UP, fresh))
                    } finally {
                        instrumentation.setInTouchMode(mode)
                    }
                }
                val rtlChoicePresses = if (rtl) JSONArray() else null
                val firstCancelChoiceTaps = if (finish == Finish.FirstConfirmedTap) JSONArray() else null
                fun choose(label: String, readyAfterRelease: Boolean, id: String? = null): Long? {
                    val caption = if (id == null) label else "$label\n${localPermissionDisplayId(id)}"
                    val choice = revealedBodyAction("Choose: $caption", hasId = id != null)
                    if (finish != Finish.KeyboardCancel && finish != Finish.FirstConfirmedTap) {
                        click(choice)
                        return null
                    }
                    val review = footerButton("Review sharing")
                    val readyBefore = review.isEnabled
                    val counts = Triple(reads, saves, dismissals)
                    // Probe logical start in RTL rather than a center point invariant under mirroring.
                    val box = if (rtl) choice.nativeLocalBounds() else null
                    pressButton(choice, MotionEvent.ACTION_UP,
                        screenX = box?.let { it.left + .75f * it.width() },
                        screenY = { box?.exactCenterY() ?: it.exactCenterY() },
                        onDownAt = { x, y ->
                            if (box != null) {
                                assertEquals(View.LAYOUT_DIRECTION_RTL, choice.layoutDirection)
                                assertTrue(x > box.exactCenterX() && x < box.right && y >= box.top && y < box.bottom)
                                rtlChoicePresses?.put(JSONArray(listOf(label, box.left, box.top, box.right, box.bottom, x, y)))
                            }
                            firstCancelChoiceTaps?.put(JSONArray(listOf(label, x.toDouble(), y.toDouble())))
                        },
                        whileDown = {
                            assertSame(choice, actionView("Choose: $caption"))
                            assertEquals(readyBefore, review.isEnabled)
                        },
                    )
                    // Time the existing observation from the end of UP dispatch, not from DOWN.
                    val upMs = SystemClock.uptimeMillis()
                    settle("Selection released: $label") {
                        choice.nativeLocalLabel() == "Selected: $caption" && review.isEnabled == readyAfterRelease
                    }
                    assertSame(choice, actionView("Selected: $caption"))
                    assertSame(review, footerButton("Review sharing"))
                    assertEquals(counts, Triple(reads, saves, dismissals))
                    return if (!rtl && !readyBefore && readyAfterRelease) upMs else null
                }
                fun snapshotFooterPlacement(primary: String, primaryButton: View, bounds: List<Rect>): () -> Unit {
                    val (primaryBounds, cancelBounds) = bounds
                    val footer = bodyViewport(primaryButton)
                    val footerArea = footer.nativeLocalBounds().apply {
                        left += footer.paddingLeft
                        right -= footer.paddingRight
                    }
                    val footerRtl = footer.layoutDirection == View.LAYOUT_DIRECTION_RTL
                    val density = footer.resources.displayMetrics.density
                    return {
                        assertMeasuredFooterPlacement(primary, primaryBounds, cancelBounds, footerArea, footerRtl, density)
                    }
                }
                fun checkFooterAcrossBodyScroll(title: ParagraphView, lastAction: String, primary: String) {
                    checkFooterEnd(primary)
                    val viewport = bodyViewport(title)
                    val dialogTitle = dialogTitleView()
                    fun dialogTitleBounds(): Rect {
                        assertTrue("Dialog title is clipped", dialogTitle.nativeLocalFullyVisibleIn(decor))
                        return dialogTitle.nativeLocalBounds().also {
                            val expected = (16 * viewport.resources.displayMetrics.density).roundToInt()
                            assertEquals("Dialog title to scrolling body", expected, viewport.nativeLocalBounds().top - it.bottom)
                        }
                    }
                    fun footerBounds(): List<Rect> {
                        val bodyBounds = viewport.nativeLocalBounds()
                        return listOf(primary, "Cancel").map { text ->
                            val bounds = touchTarget(footerButton(text)).nativeLocalBounds()
                            assertFalse("$text overlaps the scrolling body", Rect.intersects(bodyBounds, bounds))
                            bounds
                        }.also { (primaryBounds, cancelBounds) ->
                            val density = viewport.resources.displayMetrics.density
                            assertEquals("Body to first action target", (24 * density).roundToInt(),
                                minOf(primaryBounds.top, cancelBounds.top) - bodyBounds.bottom)
                            assertFalse("Footer controls overlap", Rect.intersects(primaryBounds, cancelBounds))
                        }
                    }
                    val target = actionView(lastAction)
                    assertSame(viewport, bodyViewport(target))
                    val initialScroll = viewport.scrollY
                    val initialTitleTop = title.nativeLocalBounds().top - viewport.nativeLocalBounds().top
                    val initialDialogTitle = dialogTitleBounds()
                    val initialFooter = footerBounds()
                    footerPlacementChecks += snapshotFooterPlacement(primary, actionView(primary), initialFooter)
                    val initialLayout = title.headingLayout()
                    // For these mdpi Latin titleMedium samples, 2x maps 16sp to 28px.
                    // The 24sp line height keeps the 24:16 ratio (42px), not 24sp scaled independently.
                    val baselineStep = when (fontScale) {
                        1f -> 24f
                        2f -> 42f
                        else -> error("Unknown sharing fixture font scale: $fontScale")
                    }
                    val lines = initialLayout.second
                    for (line in 1 until lines.size) {
                        assertEquals("${title.getText()} line $line baseline advance at ${fontScale}x", baselineStep,
                            lines[line].baseline - lines[line - 1].baseline, 0f)
                    }
                    val before = Triple(reads, saves, dismissals)
                    fun controls() = sheet.contentView.nativeLocalActions().map { it.nativeLocalLabel() to it.isEnabled }.toList()
                    val initialControls = controls()
                    val box = viewport.nativeLocalBounds()
                    val window = decor.nativeLocalBounds()
                    val viewportInWindow = Rect(box).apply { offset(-window.left, -window.top) }
                    assertTrue(viewport.nativeLocalFullyVisibleIn(decor))
                    fun checkDrag() {
                        val moved = viewport.scrollY - initialScroll
                        assertTrue("The body did not scroll under the finger", moved > 0)
                        assertEquals("Scrolling content must not move the captured viewport", viewportInWindow,
                            viewport.sharingWindowBounds(window, clipped = true))
                        assertFalse("Sharing text must scroll without a platform scrollbar", viewport.isVerticalScrollBarEnabled)
                        assertEquals(initialTitleTop - moved, title.nativeLocalBounds().top - viewport.nativeLocalBounds().top)
                        assertEquals("Scrolling reflowed the heading: ${title.getText()}", initialLayout, title.headingLayout())
                        assertEquals(initialDialogTitle, dialogTitleBounds())
                        assertEquals(initialFooter, footerBounds())
                        assertEquals(before, Triple(reads, saves, dismissals))
                        assertEquals(initialControls, controls())
                        assertTrue(sheet.isShowing && sheet.acceptsContentActions)
                    }
                    dragSharingWindow(sheet, box.exactCenterX(), box.top + .8f * box.height(),
                        box.top + .2f * box.height(), { fixture.advanceFrame() }, ::checkDrag)
                    checkDrag()
                    reveal(target)
                    val body = title.parent as View
                    val available = body.nativeLocalBounds().apply {
                        left += body.paddingLeft
                        right -= body.paddingRight
                    }
                    val buttonBounds = touchTarget(target).nativeLocalBounds()
                    if (body.layoutDirection == View.LAYOUT_DIRECTION_RTL) {
                        assertEquals(lastAction, available.right, buttonBounds.right)
                    } else {
                        assertEquals(lastAction, available.left, buttonBounds.left)
                    }
                    assertTrue(lastAction, buttonBounds.width() <= available.width())
                    if (lastAction == "Change selection" && fontScale == 1f) {
                        assertTrue("Short body action should wrap its label", buttonBounds.width() < available.width())
                    }
                    assertTrue("Revealing $lastAction must scroll the body", viewport.scrollY > initialScroll)
                    assertTrue("Title must move with the body", title.nativeLocalBounds().top - viewport.nativeLocalBounds().top < initialTitleTop)
                    assertEquals(initialDialogTitle, dialogTitleBounds())
                    assertEquals(initialFooter, footerBounds())
                    reveal(title)
                    assertEquals(initialLayout, title.headingLayout())
                    assertEquals(initialDialogTitle, dialogTitleBounds())
                    assertEquals(initialFooter, footerBounds())
                }

                fun checkConfirmedWidthChange(title: ParagraphView) {
                    val panel = sheet.contentView
                    val style = sheet.style
                    val width = panel.width
                    val viewport = bodyViewport(title)
                    val original = title.headingLayout()
                    val originalHeight = title.height
                    val save = footerButton("Save approval")
                    val cancel = footerButton("Cancel")
                    fun footerBounds() = listOf(save, cancel).map { touchTarget(it).nativeLocalBounds() }
                    val before = footerBounds()
                    // Cross a real measured line break, not one guessed from sp or a font file.
                    // Change only the panel cap: let the mounted host and both scrollports lay out.
                    val density = style.textDensity.density
                    val gutter = width - viewport.width
                    val meanLineWidth = original.second.sumOf { (it.right - it.left).toDouble() } / original.second.size
                    val cap = gutter + meanLineWidth.toInt() - (8f * density).roundToInt()
                    assertTrue("Expected a narrower panel with room for both controls", cap in (gutter + 1) until width)
                    fun checkConfirmation() {
                        assertTrue(sheet.acceptsContentActions)
                        // Inspect the footer before revealing the title; scrolling to read it must not
                        // be needed to recover Save or Cancel after remeasure.
                        assertSame(save, footerButton("Save approval"))
                        assertSame(cancel, footerButton("Cancel"))
                        assertTrue(save.isEnabled && cancel.isEnabled)
                        for (button in listOf(save, cancel)) {
                            assertTrue(button.nativeLocalLabel(), touchTarget(button).nativeLocalFullyVisibleIn(decor))
                        }
                        checkFooterEnd("Save approval")
                        assertSame(title, heading(action.title, NativeTypographyRole.TITLE_MEDIUM, mustWrap = true))
                        assertSame(viewport, bodyViewport(title))
                        assertEquals(1, reads)
                        assertEquals(0, saves)
                        assertEquals(0, dismissals)
                    }
                    val bounded = viewport.parent as NativeBoundedDialogContentLayout
                    val originalParam = bounded.layoutParams.height
                    val narrowStyle = style.copy(recipe = style.recipe.copy(maxWidthDp = cap / density))
                    val preferredGap = (24f * density).roundToInt()
                    val partialGap = preferredGap / 2
                    fun checkGap(expected: Int) {
                        assertEquals("Body to first footer target at panel width " + panel.width,
                            expected, footerBounds().minOf { it.top } - viewport.nativeLocalBounds().bottom)
                        assertTrue("The complete action heading must fit", title.height <= viewport.height)
                    }
                    try {
                        sheet.updateStyle(narrowStyle)
                        settle("Narrow confirmed panel") { panel.width == cap }
                        checkConfirmation()
                        assertEquals(cap - gutter, viewport.width)
                        val narrow = title.headingLayout()
                        assertTrue("Action title did not get a narrower measure", narrow.first < original.first)
                        assertNotEquals("Action title kept its old line breaks at the narrower width",
                            original.second.map { it.end }, narrow.second.map { it.end })

                        // First measure the narrow layout, then return to that same width AND
                        // height after laying out the wide one. Cached scrollport dimensions
                        // alone cannot tell the host how tall the heading and controls are now.
                        val targets = footerBounds()
                        val narrowNeed = title.height + targets.maxOf { it.bottom } - targets.minOf { it.top }
                        val wideNeed = originalHeight + before.maxOf { it.bottom } - before.minOf { it.top }
                        assertTrue("The narrow review must need more height", narrowNeed - wideNeed >= preferredGap - partialGap)
                        val budget = viewport.top + narrowNeed + partialGap
                        bounded.layoutParams = bounded.layoutParams.apply { height = budget }
                        settle("Narrow review with partial footer clearance") { bounded.height == budget }
                        checkGap(partialGap)
                        sheet.updateStyle(style)
                        settle("Wide review at the same height") { panel.width == width && bounded.height == budget }
                        checkGap(preferredGap)
                        sheet.updateStyle(narrowStyle)
                        settle("Previously measured narrow review") { panel.width == cap && bounded.height == budget }
                        checkGap(partialGap)
                        checkConfirmation()
                    } finally {
                        bounded.layoutParams = bounded.layoutParams.apply { height = originalParam }
                        sheet.updateStyle(style)
                    }
                    settle("Restore confirmed panel") { panel.width == width }
                    checkConfirmation()
                    assertEquals(original, title.headingLayout())
                    assertEquals(originalHeight, title.height)
                    assertEquals(before, footerBounds())
                }

                fun checkTightViewport(title: ParagraphView, primary: String) {
                    val viewport = bodyViewport(title)
                    val bounded = viewport.parent as NativeBoundedDialogContentLayout
                    val footer = bodyViewport(footerButton(primary))
                    assertSame(bounded, footer.parent)
                    val originalHeight = bounded.height
                    val originalParam = bounded.layoutParams.height
                    val originalWidth = title.width
                    val originalFooterScroll = footer.scrollY
                    val originalGap = viewport.top // This route has no content in the optional fixed header.
                    val titleHeight = title.measuredHeight
                    val first = touchTarget(footerButton(primary))
                    val cancel = touchTarget(footerButton("Cancel"))
                    fun clearance() = minOf(first.nativeLocalBounds().top, cancel.nativeLocalBounds().top) - viewport.nativeLocalBounds().bottom
                    val preferred = (24 * viewport.resources.displayMetrics.density).roundToInt()
                    assertEquals(preferred, clearance())
                    val footerHeight = footer.height - preferred
                    assertTrue(originalGap >= 2)
                    assertTrue(originalHeight > titleHeight + footerHeight + originalGap / 2)
                    fun setHeight(requestedHeight: Int) {
                        bounded.layoutParams = bounded.layoutParams.apply { height = requestedHeight }
                    }
                    try {
                        // Constrain only the mounted content. The dialog window keeps framework sizing.
                        for (spare in listOf(originalGap + preferred, originalGap + preferred / 2, originalGap / 2, 0, -1)) {
                            val budget = titleHeight + footerHeight + spare
                            setHeight(budget)
                            settle("Bounded content at $budget px") { bounded.height == budget }
                            assertEquals(originalWidth, title.width)
                            assertEquals(titleHeight, title.measuredHeight)
                            val expectedClearance = (spare - originalGap).coerceIn(0, preferred)
                            assertEquals(expectedClearance, clearance())
                            assertEquals(spare.coerceIn(0, originalGap), viewport.top)
                            assertEquals(titleHeight + minOf(0, spare), viewport.height)
                            assertEquals(viewport.bottom, footer.top)
                            assertEquals(footerHeight + expectedClearance, footer.height)
                            assertSame(first, touchTarget(footerButton(primary)))
                            assertSame(cancel, touchTarget(footerButton("Cancel")))
                            assertTrue(first.nativeLocalFullyVisibleIn(footer))
                            assertTrue(cancel.nativeLocalFullyVisibleIn(footer))
                            footerButton(primary)
                            footerButton("Cancel")
                        }
                    } finally {
                        footer.scrollTo(0, originalFooterScroll)
                        setHeight(originalParam)
                    }
                    settle("Restore content height") { bounded.height == originalHeight }
                    assertEquals(originalGap, viewport.top)
                    assertEquals(preferred, clearance())
                }

                fun checkOversizedFooter(title: ParagraphView, primary: String, onReachedCancel: () -> Unit = {}) {
                    val viewport = bodyViewport(title)
                    val bounded = viewport.parent as NativeBoundedDialogContentLayout
                    val first = touchTarget(footerButton(primary))
                    val cancel = touchTarget(footerButton("Cancel"))
                    val footer = bodyViewport(first)
                    assertSame(bounded, footer.parent)
                    // A one-line footer needs no vertical scroll. Do not manufacture one just to tap Cancel.
                    if (first.bottom > cancel.top) {
                        onReachedCancel()
                        return
                    }
                    val originalParam = bounded.layoutParams.height
                    val originalHeight = bounded.height
                    val originalFooterScroll = footer.scrollY
                    val originalGap = viewport.top
                    val stack = first.parent as View
                    val footerHeight = stack.height - stack.paddingTop
                    try {
                        // Less than the intrinsic stack: scroll the real footer, not the body.
                        val budget = maxOf(first.height, cancel.height) + 2 * originalGap + 2
                        val before = Triple(reads, saves, dismissals)
                        bounded.layoutParams = bounded.layoutParams.apply { height = budget }
                        settle("Oversized sharing footer") { bounded.height == budget && footer.height < footerHeight }
                        assertEquals(0, (first.parent as View).paddingTop)
                        assertTrue(footer.height >= maxOf(first.height, cancel.height))
                        val initialBody = viewport.scrollY
                        val panel = sheet.contentView.nativeLocalBounds()
                        val box = footer.nativeLocalBounds()
                        assertTrue(footer.nativeLocalFullyVisibleIn(decor))
                        fun checkReviewUnchanged() {
                            assertEquals(initialBody, viewport.scrollY)
                            assertEquals(panel, sheet.contentView.nativeLocalBounds())
                            assertEquals(before, Triple(reads, saves, dismissals))
                            assertTrue(sheet.isShowing && sheet.acceptsContentActions)
                        }
                        fun dragTo(target: View, towardEnd: Boolean) {
                            val low = box.top + .8f * box.height()
                            val high = box.top + .2f * box.height()
                            val range = stack.height - footer.height
                            // Each gesture must make retained progress inside a finite scroll range.
                            while (!target.nativeLocalFullyVisibleIn(footer)) {
                                val previous = footer.scrollY
                                fun checkProgress() {
                                    val now = footer.scrollY
                                    assertTrue("Footer drag did not advance toward its target",
                                        if (towardEnd) now > previous else now < previous)
                                    checkReviewUnchanged()
                                }
                                dragSharingWindow(sheet, box.exactCenterX(), if (towardEnd) low else high,
                                    if (towardEnd) high else low, { fixture.advanceFrame() }, ::checkProgress)
                                checkProgress()
                                assertTrue("Footer offset outside its layout", footer.scrollY in 0..range)
                            }
                        }
                        dragTo(first, towardEnd = false)
                        assertFalse(cancel.nativeLocalFullyVisibleIn(footer))
                        if (primary == "Save approval") {
                            // Exercise the scrollport's own handler, independently of window focus routing.
                            fun rotate(steps: Float): Boolean {
                                val now = SystemClock.uptimeMillis()
                                val coords = MotionEvent.PointerCoords().apply { setAxisValue(MotionEvent.AXIS_SCROLL, steps) }
                                val event = MotionEvent.obtain(now, now, MotionEvent.ACTION_SCROLL, 1,
                                    arrayOf(MotionEvent.PointerProperties().apply { id = 0 }), arrayOf(coords),
                                    0, 0, 1f, 1f, 0, 0, InputDevice.SOURCE_ROTARY_ENCODER, 0)
                                return try { footer.onGenericMotionEvent(event) } finally { event.recycle() }
                            }
                            fun checkRotaryBoundary(steps: Float) {
                                val from = footer.scrollY
                                assertFalse("Rotary tick past the footer edge was consumed", rotate(steps))
                                assertEquals(from, footer.scrollY)
                                checkReviewUnchanged()
                            }
                            // Paging the confirmed footer must not scroll the review or activate either button.
                            fun pageTo(target: View, forward: Boolean) {
                                val action = if (forward) AccessibilityAction.ACTION_SCROLL_FORWARD
                                    else AccessibilityAction.ACTION_SCROLL_BACKWARD
                                val page = footer.height - footer.paddingTop - footer.paddingBottom
                                val end = if (forward) stack.height - page else 0
                                assertTrue(page > 0)
                                assertFalse(target.nativeLocalFullyVisibleIn(footer))
                                while (footer.scrollY != end) {
                                    val node = footer.createAccessibilityNodeInfo()
                                    assertTrue(node.isScrollable && action in node.actionList)
                                    val from = footer.scrollY
                                    val next = if (forward) minOf(end, from + page) else maxOf(end, from - page)
                                    assertTrue(footer.performAccessibilityAction(action.id, null))
                                    settle("Footer accessibility page from $from toward $end") {
                                        if (forward) footer.scrollY >= next else footer.scrollY <= next
                                    }
                                    assertTrue(if (forward) footer.scrollY in (from + 1)..end
                                        else footer.scrollY in end until from)
                                    checkReviewUnchanged()
                                }
                                assertFalse(action in footer.createAccessibilityNodeInfo().actionList)
                                assertTrue(target.nativeLocalFullyVisibleIn(footer))
                            }
                            pageTo(cancel, forward = true)
                            checkRotaryBoundary(-1f)
                            val instrumentation = InstrumentationRegistry.getInstrumentation()
                            val previousMode = ShadowWindowManagerGlobal.getInTouchMode()
                            try {
                                instrumentation.setInTouchMode(false)
                                assertTrue(cancel.button.requestFocus())
                                assertSame(cancel.button, decor.findFocus())
                                val down = SystemClock.uptimeMillis()
                                fun enter(action: Int) = KeyEvent(down, SystemClock.uptimeMillis(), action, KeyEvent.KEYCODE_ENTER, 0)
                                    .apply { source = InputDevice.SOURCE_KEYBOARD }
                                assertTrue(sheet.dispatchKeyEvent(enter(KeyEvent.ACTION_DOWN)))
                                pageTo(first, forward = false)
                                assertTrue("Cancel must have left the footer viewport",
                                    cancel.button.nativeLocalBounds().top >= footer.nativeLocalBounds().bottom)
                                assertSame("Do not redirect focus to Save", footer, decor.findFocus())
                                sheet.dispatchKeyEvent(enter(KeyEvent.ACTION_UP))
                                fixture.advanceFrame()
                                checkReviewUnchanged()
                            } finally {
                                instrumentation.setInTouchMode(previousMode)
                            }
                            checkRotaryBoundary(1f)
                            val from = footer.scrollY
                            assertTrue(rotate(-1f))
                            assertTrue(footer.scrollY > from)
                            checkReviewUnchanged()
                            dragTo(first, towardEnd = false)
                        }
                        if (finish == Finish.MouseCancel) {
                            // Expose the last action without leaving a touch fling to intercept the mouse.
                            footer.scrollTo(0, stack.height)
                        } else dragTo(cancel, towardEnd = true)
                        assertTrue("Cancel at the end of the stack must scroll the footer", footer.scrollY > 0)
                        assertFalse(first.nativeLocalFullyVisibleIn(footer))
                        assertEquals(before, Triple(reads, saves, dismissals))
                        onReachedCancel()
                    } finally {
                        if (bounded.isAttachedToWindow) {
                            footer.scrollTo(0, originalFooterScroll)
                            bounded.layoutParams = bounded.layoutParams.apply { height = originalParam }
                        }
                    }
                    if (bounded.isAttachedToWindow) settle("Restore footer host") { bounded.height == originalHeight }
                }
                fun captureHeading(title: ParagraphView, state: String, primary: String, selectionUpMs: Long? = null,
                    afterCapture: ((JSONObject) -> Unit)? = null,
                ) {
                    val directory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() } ?: return
                    val name = "sharing-$state-heading-${viewportWidth}x640-${fontScale.toInt()}x" + if (rtl) "-rtl" else ""
                    val sidecar = Paths.get(directory, "$name.json")
                    check(!Files.exists(sidecar)) { "Sharing geometry already exists at $sidecar" }
                    val window = decor.nativeLocalBounds()
                    fun bounds(view: View, clipped: Boolean = false): JSONArray {
                        val box = view.sharingWindowBounds(window, clipped)
                        return JSONArray(listOf(box.left, box.top, box.right, box.bottom))
                    }
                    val footer = JSONObject()
                    for (label in listOf(primary, "Cancel")) {
                        val button = actionView(label)
                        val caption = button.nativeLocalParagraphs().single { it.getText() == label }
                        val drawn = caption.currentParagraph
                        val semantics = caption.createOriginalSemanticsParagraph()
                        // Don't advance the first confirmation frame to obtain a missing paragraph.
                        if (state != "action-on-confirmation" && state != "first-cancel") {
                            requireNotNull(drawn) { "Missing drawn footer label: $label" }
                            requireNotNull(semantics) { "Missing semantics footer label: $label" }
                        }
                        footer.put(label, JSONObject().put("layout", bounds(button)).put("clipped", bounds(button, clipped = true))
                            .put("touchTarget", bounds(touchTarget(button)))
                            .put("labelLayout", bounds(caption)).put("labelClip", bounds(caption, clipped = true))
                            .put("drawParagraph", drawn?.let(::paragraphGeometry) ?: JSONObject.NULL)
                            .put("semanticsParagraph", semantics?.let(::paragraphGeometry) ?: JSONObject.NULL)
                            .put("enabled", button.isEnabled).put("inputFocused", button.isFocused))
                    }
                    fun unitValue(value: TextUnit): Any = when {
                        value.isSp -> JSONObject().put("sp", value.value.toDouble())
                        value.isEm -> JSONObject().put("em", value.value.toDouble())
                        else -> JSONObject.NULL
                    }
                    val paragraph = requireNotNull(title.currentParagraph)
                    val style = paragraph.paragraphIntrinsics.style
                    val inputStyle = JSONObject()
                        .put("source", "nativeResolvedDrawParagraph")
                        .put("fontSize", unitValue(style.fontSize))
                        .put("lineHeight", unitValue(style.lineHeight))
                        .put("letterSpacing", unitValue(style.letterSpacing))
                        .put("fontWeight", style.fontWeight?.weight ?: JSONObject.NULL)
                    // The draw paragraph may shrink to its intrinsic width. The original layout retains the offered width.
                    val semanticsParagraph = requireNotNull(title.createOriginalSemanticsParagraph())
                    val config = fixture.activity.resources.configuration
                    val hostBounds = fixture.activity.windowManager.currentWindowMetrics.bounds
                    val qualifiers = JSONObject().put("nightMode", config.uiMode and android.content.res.Configuration.UI_MODE_NIGHT_MASK)
                        .put("locales", config.locales.toLanguageTags())
                        .put("screenWidthDp", config.screenWidthDp).put("screenHeightDp", config.screenHeightDp)
                    val host = JSONObject().put("sdk", android.os.Build.VERSION.SDK_INT)
                        .put("densityDpi", config.densityDpi).put("layoutDirection", config.layoutDirection)
                        .put("fontScale", config.fontScale.toDouble())
                        .put("boundsOnScreenPx", JSONArray(listOf(hostBounds.left, hostBounds.top, hostBounds.right, hostBounds.bottom)))
                    val viewport = bodyViewport(title)
                    val geometry = JSONObject().put("host", host).put("configuration", qualifiers).put("sample", state).put("label", title.getText())
                        .put("fontScale", paragraph.paragraphIntrinsics.density.fontScale.toDouble())
                        .put("dialogWidthContext", dialogWidthContext(requireNotNull(sheet.window)))
                        .put("windowPx", JSONArray(listOf(decor.width, decor.height)))
                        .put("windowOriginOnScreenPx", JSONArray(listOf(window.left, window.top)))
                        .put("rootOffsetInWindowPx", JSONArray(listOf(0, 0)))
                        .put("dialogTitle", bounds(dialogTitleView()))
                        .put("panel", bounds(sheet.contentView)).put("viewportLayout", bounds(viewport))
                        .apply {
                            if (rtl) put("mountedRtl", title.layoutDirection == View.LAYOUT_DIRECTION_RTL &&
                                viewport.layoutDirection == View.LAYOUT_DIRECTION_RTL)
                        }
                        .put("bodyScrollYPx", viewport.scrollY).put("viewportClipCoordinates", "windowPx")
                        .put("viewport", bounds(viewport, clipped = true)).put("title", bounds(title))
                        .put("titleClip", bounds(title, clipped = true)).put("inTouchMode", decor.isInTouchMode)
                        .put("layoutInputStyle", inputStyle)
                        .put("textWidthPx", title.width - title.paddingLeft - title.paddingRight)
                        .put("paragraphWidthPx", paragraph.width.toDouble()).put("maxWidthPx", semanticsParagraph.constraints.maxWidth)
                        .put("drawOriginInTitlePx", JSONArray(listOf(title.paddingLeft, title.paddingTop)))
                        .put("drawParagraph", paragraphGeometry(paragraph))
                        .put("semanticsParagraph", paragraphGeometry(semanticsParagraph))
                        .put("lineEnds", JSONArray(List(paragraph.lineCount) { paragraph.getLineEnd(it) }))
                        .put("ellipsized", JSONArray(List(paragraph.lineCount) { paragraph.isLineEllipsized(it) }))
                        .put("footer", footer)
                    if (state == "package") geometry.put("packageObservation", "beforeFixtureScroll")
                    if (rtl && state == "action") geometry.put("rtlChoicePresses", requireNotNull(rtlChoicePresses))
                    if (selectionUpMs != null) geometry.put("msSinceSelectionUp", SystemClock.uptimeMillis() - selectionUpMs)
                    fixture.capture(decor, name)
                    afterCapture?.invoke(geometry)
                    Files.newBufferedWriter(sidecar, Charsets.UTF_8, CREATE_NEW).use { it.write(geometry.toString(2)) }
                }

                fun retryRestoredSelection(onPending: () -> Unit = {}) {
                    val previousJob = readJob
                    assertTrue(previousJob.isCompleted)
                    assertEquals(1, reads)
                    releaseRead = CompletableDeferred()
                    pressFooter("Review sharing", MotionEvent.ACTION_UP)
                    settle("Pending explicit retry") { reads == 2 && !actionView("Review sharing").isEnabled }
                    assertNotSame(previousJob, readJob)
                    assertFalse(readJob.isCompleted)
                    assertFalse(decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" })
                    onPending()
                    assertTrue(releaseRead.complete(Unit))
                    settle("Confirmed retry") {
                        decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" && it.isEnabled && it.width > 0 }
                    }
                    heading(action.title, NativeTypographyRole.TITLE_MEDIUM, mustWrap = true)
                    assertEquals(settingsId, preparedReview?.approval?.resources?.single()?.resourceId)
                }

                fun resourceButton(label: String, id: String) = decor.nativeLocalActions().single { button ->
                    button.nativeLocalParagraphs().flatMap { it.getText().lines() } == listOf(label, "\"$id\"")
                }

                if (finish == Finish.DuplicateSwitch) {
                    fun choice(prefix: String, id: String) =
                        resourceButton("$prefix: Browser settings", id).also { button ->
                            assertTrue("$id must be actionable", button.isEnabled && button.isClickable && button.isFocusable)
                            // touchTarget checks its button by identity. Neither wrapper nor role child
                            // should add a second keyboard stop; the accessibility tree is separate.
                            val stops = touchTarget(button).getFocusables(View.FOCUS_FORWARD)
                            assertSame("$id must have just the button as a keyboard stop", button, stops.singleOrNull())
                        }

                    val instrumentation = InstrumentationRegistry.getInstrumentation()
                    val previousMode = ShadowWindowManagerGlobal.getInTouchMode()
                    try {
                        instrumentation.setInTouchMode(false)
                        val ids = listOf(settingsId, otherId)
                        val original = ids.associateWith { choice("Choose", it) }
                        assertNotSame(original.getValue(settingsId), original.getValue(otherId))
                        for (selectedId in ids) {
                            val target = original.getValue(selectedId)
                            reveal(target)
                            assertTrue(target.requestFocus())
                            assertSame(target, decor.findFocus())
                            click(target)

                            for ((id, before) in original) {
                                val prefix = if (id == selectedId) "Selected" else "Choose"
                                assertSame(id, before, choice(prefix, id))
                            }
                            assertSame("Selection must retain focus on $selectedId", target, decor.findFocus())
                            assertEquals(Triple(0, 0, 0), Triple(reads, saves, dismissals))
                        }
                    } finally {
                        instrumentation.setInTouchMode(previousMode)
                    }
                    return@review
                }

                if (finish == Finish.KeyboardCancel || wide) {
                    val opening = headings(packageName).single()
                    val viewport = bodyViewport(opening)
                    settle("Measure the opening package without scrolling") {
                        opening.currentParagraph != null && opening.width > 0 && opening.height > 0 &&
                            viewport.width > 0 && viewport.height > 0
                    }
                    // Record the user's initial reading position even if the placement assertion fails.
                    captureHeading(opening, "package", "Review sharing")
                    assertTrue("Opening package clipped before any fixture scroll",
                        opening.nativeLocalFullyVisibleIn(viewport) && opening.nativeLocalFullyVisibleIn(decor))
                }
                // FirstConfirmedTap skips the mode-specific reads below and returns before the later checks.
                lateinit var packageHeading: ParagraphView
                if (finish != Finish.FirstConfirmedTap) {
                    packageHeading = heading(packageName, NativeTypographyRole.TITLE_MEDIUM,
                        mustWrap = fontScale == 2f && finish != Finish.TightViewport && !wide)
                }
                if (rtl) {
                    // A full-width package name alone cannot distinguish START from LEFT.
                    val group = headings("Group").single()
                    val column = group.parent as View
                    assertTrue(group.width in 1 until (column.width - column.paddingLeft - column.paddingRight))
                    assertEquals(column.width - column.paddingRight, group.right)
                }
                if (finish == Finish.MouseCancel) {
                    val cancel = footerButton("Cancel")
                    val footer = bodyViewport(cancel)
                    checkOversizedFooter(packageHeading, "Review sharing") {
                        assertTrue("Exercise an overflowing, scrolled footer", footer.canScrollVertically(-1))
                        val bounds = cancel.nativeLocalBounds()
                        assertTrue(cancel.nativeLocalFullyVisibleIn(footer))
                        assertEquals("This compact LTR action meets the scrollbar edge",
                            footer.nativeLocalBounds().right, bounds.right)
                        // Mouse input hits the painted pill, not the larger finger-only target.
                        val mouse = SharingTestPointer(sheet, bounds.right - 1f, mouse = true)
                        val y = bounds.exactCenterY()
                        assertTrue(mouse.send(MotionEvent.ACTION_DOWN, y))
                        fixture.advanceFrame()
                        assertTrue(sheet.acceptsContentActions && cancel.isEnabled)
                        assertEquals(Triple(0, 0, 0), Triple(reads, saves, dismissals))
                        assertTrue(mouse.send(MotionEvent.ACTION_UP, y))
                        settle("Scrolled Cancel dismissed by primary mouse release") { !sheet.isShowing && dismissals == 1 }
                        assertFalse("No scrollbar over the action surface", footer.isVerticalScrollBarEnabled)
                        assertEquals(0, reads)
                        assertEquals(0, saves)
                    }
                    return@review
                }
                if (wide) {
                    checkFooterEnd("Review sharing")
                    val panel = sheet.contentView
                    val density = panel.resources.displayMetrics.density
                    val host = fixture.activity.windowManager.currentWindowMetrics.bounds
                    val genericCap = (640f * density).roundToInt()
                    assertTrue("Wide fixture must distinguish 560dp from the generic cap",
                        host.width() > genericCap && decor.width > genericCap)
                    assertEquals((560f * density).roundToInt(), panel.width)
                    assertTrue(panel.nativeLocalFullyVisibleIn(decor))
                    checkDialogTitle(dark = false)
                    val review = footerButton("Review sharing")
                    val cancel = footerButton("Cancel")
                    val reviewBounds = touchTarget(review).nativeLocalBounds()
                    val cancelBounds = touchTarget(cancel).nativeLocalBounds()
                    val footer = bodyViewport(review)
                    val direction = footer.layoutDirection
                    val available = footer.nativeLocalBounds().apply {
                        left += footer.paddingLeft
                        right -= footer.paddingRight
                    }
                    assertEquals((24 * density).roundToInt(),
                        minOf(reviewBounds.top, cancelBounds.top) - bodyViewport(packageHeading).nativeLocalBounds().bottom)
                    assertFalse(review.isEnabled)
                    assertTrue(cancel.isEnabled)
                    // This API 35 window has room to sample outside the panel and its shadow.
                    // Draw to transparent, so an opaque gray substitute cannot pass for a dim.
                    val sampleX = (panel.nativeLocalBounds().left - decor.nativeLocalBounds().left) / 2
                    assertTrue("Need a clear backdrop sample", sampleX > 16f * density)
                    val window = requireNotNull(sheet.window).attributes
                    assertFalse("The sharing backdrop must not dim the activity twice",
                        window.flags and android.view.WindowManager.LayoutParams.FLAG_DIM_BEHIND != 0 && window.dimAmount > 0f)
                    assertEquals("API 35 Material dialog dim", 0.6f, sheet.style.recipe.scrimAlpha, 0.0001f)
                    val pixel = Bitmap.createBitmap(1, 1, Bitmap.Config.ARGB_8888)
                    try {
                        val canvas = Canvas(pixel).apply { translate(-sampleX.toFloat(), -(decor.height / 2).toFloat()) }
                        settle("Settled sharing backdrop") {
                            pixel.eraseColor(Color.TRANSPARENT)
                            decor.draw(canvas)
                            pixel.getPixel(0, 0) == Color.argb(153, 0, 0, 0)
                        }
                    } finally {
                        pixel.recycle()
                    }
                    pressFooter("Cancel", MotionEvent.ACTION_UP)
                    settle("Wide review dismissed") { !sheet.isShowing && dismissals == 1 }
                    assertEquals(0, reads)
                    assertEquals(0, saves)
                    // Keep capture and dismissal evidence even when the port chose the wrong layout.
                    // Stock measures Cancel, then Review, and keeps the row at an exact fit, too.
                    assertEquals("Wide fixture is LTR", View.LAYOUT_DIRECTION_LTR, direction)
                    val gap = (8 * density).roundToInt()
                    assertTrue("Wide fixture needs two targets that fit on one line: $cancelBounds, $reviewBounds in $available",
                        cancelBounds.width() + gap + reviewBounds.width() <= available.width())
                    assertEquals("Wide actions must share one line", reviewBounds.top, cancelBounds.top)
                    assertEquals("Wide LTR row must end at the content edge", available.right, reviewBounds.right)
                    assertEquals("Cancel must precede Review by 8dp", gap, reviewBounds.left - cancelBounds.right)
                    return@review
                }
                if (finish == Finish.TightViewport) {
                    checkTightViewport(packageHeading, "Review sharing")
                    checkOversizedFooter(packageHeading, "Review sharing")
                }
                if (finish == Finish.KeyboardCancel) {
                    checkDialogTitle(dark = false)
                    checkActionPaint("Review sharing", ink = 0x61526567, fill = 0x1a172d30)
                    checkEnabledFooterPaint("Cancel", ink = 0xff087e82.toInt())
                    checkFooterAcrossBodyScroll(packageHeading, "Choose: ${action.title}", "Review sharing")
                    checkBodyText("Choose what this app may share and with whom. This does not give it access to the contents or permission to manage group members.",
                        14.sp, 20.sp, 0.2.sp)
                    checkBodyText("Saving updates this app's permissions and may close its active connections or published services.",
                        12.sp, 16.sp, 0.4.sp)
                }
                if (finish == Finish.KeyboardCancel) checkSectionDivider("Group", dark = false)
                if (finish != Finish.FirstConfirmedTap) {
                    heading("Folder or app data", NativeTypographyRole.TITLE_SMALL)
                }
                assertFalse(footerButton("Review sharing").isEnabled)
                assertTrue(footerButton("Cancel").isEnabled)
                if (finish == Finish.Save) {
                    fun checkResourceCaption(button: View, title: String) {
                        val labels = button.nativeLocalParagraphs()
                        val titleText = labels.single { it.getText().substringBefore('\n') == title }.getText()
                        val titleLabel = checkButtonLabel(button, titleText)
                        val surface = button.nativeLocalBounds()
                        // A tappable distinguishing glyph does not prove that the rest of the ID is drawn.
                        // Check both the joined caption and a separate ID paragraph if the button supplies one.
                        for (label in labels) {
                            val text = label.getText()
                            if (label !== titleLabel) assertNativeLocalCompleteText(label, text)
                            assertTrue("Caption outside its button: $text", surface.contains(label.nativeLocalBounds()))
                            assertDrawnText(text, requireNotNull(label.currentParagraph),
                                label.width - label.paddingLeft - label.paddingRight,
                                label.height - label.paddingTop - label.paddingBottom, mustWrap = '\n' in text)
                        }
                    }
                    val second = resourceButton("Choose: Browser settings", settingsId)
                    reveal(second)
                    checkChoiceOutline(second, hasId = true)
                    checkResourceCaption(second, "Choose: Browser settings")
                    // Both choices have the same title. Hit the differing part of the ID, not the row center.
                    val caption = second.nativeLocalParagraphs().single { settingsId in it.getText() }
                    val discriminator = caption.getText().indexOf("-primary-")
                    assertTrue(discriminator >= 0)
                    val glyph = requireNotNull(caption.currentParagraph).getBoundingBox(discriminator + 1)
                    assertTrue(glyph.right > glyph.left && glyph.bottom > glyph.top)
                    val localX = caption.paddingLeft + (glyph.left + glyph.right) / 2f
                    val localY = caption.paddingTop + (glyph.top + glyph.bottom) / 2f
                    val clip = Rect()
                    assertTrue(caption.getLocalVisibleRect(clip))
                    assertTrue("ID character outside the visible caption",
                        localX >= clip.left && localX < clip.right && localY >= clip.top && localY < clip.bottom)
                    val origin = caption.nativeLocalBounds()
                    if (System.getenv("CENTERAL_TEST_CAPTURE_CHOICE_ID") == "1" &&
                        !System.getenv("CENTERAL_TEST_CAPTURE_DIR").isNullOrBlank()) {
                        // Observe the already-revealed ID before DOWN, without scrolling or a frame advance.
                        val window = decor.nativeLocalBounds()
                        val x = origin.left - window.left + caption.paddingLeft - caption.scrollX
                        val y = origin.top - window.top + caption.paddingTop - caption.scrollY
                        val visible = caption.sharingWindowBounds(window, clipped = true)
                        val probe = JSONObject().put("character", caption.getText().substring(discriminator + 1, discriminator + 2))
                            .put("id", settingsId).put("phase", "beforeDown")
                            .put("glyph", JSONArray(listOf(x + glyph.left, y + glyph.top, x + glyph.right, y + glyph.bottom)))
                            .put("clip", JSONArray(listOf(visible.left, visible.top, visible.right, visible.bottom)))
                        captureHeading(packageHeading, "choice-id", "Review sharing") { it.put("choiceId", probe) }
                    }
                    pressButton(second, MotionEvent.ACTION_UP, whileDown = {
                        assertSame(second, resourceButton("Choose: Browser settings", settingsId))
                        assertTrue(resourceButton("Choose: Browser settings", otherId).isEnabled)
                    }, screenX = origin.left + localX, screenY = { origin.top + localY })
                    settle("Resource selected by its ID caption") {
                        second.nativeLocalParagraphs().any { it.getText().lineSequence().first() == "Selected: Browser settings" }
                    }
                    val selected = resourceButton("Selected: Browser settings", settingsId)
                    assertSame(second, selected)
                    assertTrue(selected.isEnabled)
                    checkChoiceOutline(selected, hasId = true)
                    checkResourceCaption(selected, "Selected: Browser settings")
                    assertTrue(resourceButton("Choose: Browser settings", otherId).isEnabled)
                } else {
                    if (renamedGroup) {
                        for ((label, id) in listOf("Browser settings " to "spare", "Collaborators " to "group-1")) {
                            assertTrue(actionView("Choose: $label\n${localPermissionDisplayId(id)}").isEnabled)
                        }
                    }
                    choose("Browser settings", readyAfterRelease = false, id = settingsId.takeIf { renamedGroup })
                }
                choose("Collaborators", readyAfterRelease = false, id = groupId.takeIf { renamedGroup })
                val selectionUpMs = choose(action.title, readyAfterRelease = true)
                if (finish == Finish.KeyboardCancel && selectionUpMs != null && System.getenv("CENTERAL_TEST_CAPTURE_REVIEW_READY") == "1" &&
                    !System.getenv("CENTERAL_TEST_CAPTURE_DIR").isNullOrBlank()) {
                    captureHeading(packageHeading, "review-ready", "Review sharing", selectionUpMs = selectionUpMs)
                }
                if (finish == Finish.Save) {
                    fun focusState(): JSONObject {
                        val view = decor.findFocus()
                        val labels = JSONArray()
                        view?.nativeLocalLabel()?.let { labels.put(it) }
                        return JSONObject().put("viewClass", view?.javaClass?.name ?: JSONObject.NULL).put("inTouchMode", decor.isInTouchMode)
                            .put("labels", labels)
                    }
                    val instrumentation = InstrumentationRegistry.getInstrumentation()
                    val previousMode = ShadowWindowManagerGlobal.getInTouchMode()
                    try {
                        instrumentation.setInTouchMode(false)
                        val review = footerButton("Review sharing")
                        assertTrue(review.requestFocus())
                        settle("Review keyboard focus") { decor.findFocus() === review }
                        val downTime = SystemClock.uptimeMillis()
                        fun enter(action: Int) = KeyEvent(downTime, SystemClock.uptimeMillis(), action, KeyEvent.KEYCODE_ENTER, 0)
                            .apply { source = InputDevice.SOURCE_KEYBOARD }
                        assertTrue(sheet.dispatchKeyEvent(enter(KeyEvent.ACTION_DOWN)))
                        fixture.advanceFrame()
                        assertEquals(0, reads)
                        assertEquals(0, saves)
                        assertEquals(0, dismissals)
                        assertTrue(sheet.dispatchKeyEvent(enter(KeyEvent.ACTION_UP)))
                        settle("disabled Review after Enter") { reads == 1 && !review.isEnabled }
                        assertTrue(sheet.acceptsContentActions)
                        assertFalse(decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" })
                        assertTrue(footerButton("Cancel").isEnabled)
                        val pendingFocus = focusState()
                        val verification = "Show verification details"
                        val blockedVerification = actionView(verification)
                        assertFalse(blockedVerification.isEnabled)
                        checkActionPaint(verification, ink = 0x61526567, button = blockedVerification)
                        assertEquals(0, saves)
                        assertEquals(0, dismissals)
                        assertTrue(releaseRead.complete(Unit))
                        settle("enabled Save after keyboard review") {
                            decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" && it.isEnabled && it.width > 0 }
                        }
                        assertFalse(review.isAttachedToWindow)
                        val confirmedFocus = focusState()
                        assertEquals(1, reads)
                        assertEquals(0, saves)
                        assertEquals(0, dismissals)
                        System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                            val path = Files.createDirectories(Paths.get(directory))
                                .resolve("sharing-review-key-focus-320x640-${fontScale.toInt()}x.json")
                            val states = JSONObject().put("fontScale", fontScale.toDouble())
                                .put("pending", pendingFocus).put("confirmed", confirmedFocus)
                            Files.write(path, states.toString().toByteArray(Charsets.UTF_8), CREATE_NEW)
                        }
                    } finally {
                        instrumentation.setInTouchMode(previousMode)
                    }
                } else {
                    if (finish != Finish.KeyboardCancel && finish != Finish.FirstConfirmedTap) {
                        click(footerButton("Review sharing"))
                    } else {
                        pressFooter("Review sharing", MotionEvent.ACTION_CANCEL)
                        fixture.advanceFrame()
                        assertEquals("A cancelled press cannot start a review", 0, reads)
                        assertTrue(sheet.acceptsContentActions)
                        pressFooter("Review sharing", MotionEvent.ACTION_UP) { it.top + 1f }
                    }
                    settle("Pending review") { reads == 1 }
                    assertFalse(footerButton("Review sharing").isEnabled)
                    assertFalse(decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" })
                    val cancel = footerButton("Cancel")
                    assertTrue(cancel.isEnabled)
                    if (finish == Finish.CanceledRead) {
                        val review = footerButton("Review sharing")
                        val selected = listOf("Browser settings", "Collaborators", action.title).associateWith {
                            actionView("Selected: $it")
                        }
                        // Cancel only the pending response, not the sheet, its scope, or the user's draft.
                        releaseRead.cancel()
                        settle("Canceled response releases the chooser") { readJob.isCancelled && review.isEnabled }
                        assertSame(review, footerButton("Review sharing"))
                        assertSame(cancel, footerButton("Cancel"))
                        assertTrue(cancel.isEnabled)
                        for ((label, button) in selected) {
                            assertSame(button, actionView("Selected: $label"))
                            assertTrue(button.isEnabled)
                        }
                        assertFalse(decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" })
                        assertFalse(sheet.contentView.nativeLocalDescendants().any { it is NativeCircularProgress })
                        assertFalse(sheet.contentView.nativeLocalParagraphs().any {
                            it.getText() == "Loading sharing details..." || it.accessibilityLiveRegion == View.ACCESSIBILITY_LIVE_REGION_POLITE
                        })
                        assertEquals(0, dismissals)
                        assertEquals(0, saves)
                        retryRestoredSelection()
                        pressFooter("Cancel", MotionEvent.ACTION_UP)
                        settle("Explicitly retried review dismissed") { !sheet.isShowing && dismissals == 1 }
                        assertEquals(2, reads)
                        assertEquals(0, saves)
                        return@review
                    }
                    if (cancelWhileReading) {
                        val waiting = sheet.contentView.nativeLocalDescendants().filterIsInstance<NativeCircularProgress>().single()
                        val status = sheet.contentView.nativeLocalParagraphs().single { it.getText() == "Loading sharing details..." }
                        val review = footerButton("Review sharing")
                        if (backDuringRead) {
                            sheet.onBackPressedDispatcher.onBackPressed()
                        } else if (readAfterReopen) {
                            assertTrue(cancel.performClick())
                        } else {
                            // An aborted press at the lower edge of Cancel must leave the read
                            // pending. Only a fresh tap there should start the exit.
                            fun pressCancel(terminalAction: Int) =
                                pressFooter("Cancel", terminalAction) { it.bottom - 1f }
                            pressCancel(MotionEvent.ACTION_CANCEL)
                            fixture.advanceFrame()
                            assertTrue(sheet.isShowing && sheet.acceptsContentActions)
                            assertSame(cancel, footerButton("Cancel"))
                            assertFalse(review.isEnabled)
                            assertFalse(readJob.isCompleted)
                            assertEquals(1, reads)
                            assertEquals(0, saves)
                            assertEquals(0, dismissals)
                            pressCancel(MotionEvent.ACTION_UP)
                            // Dispatch any posted click without stepping the animated exit.
                            shadowOf(Looper.getMainLooper()).idle()
                        }
                        assertFalse(sheet.acceptsContentActions)
                        fun interruptExit() {
                            dialog.bind(enabled = true, busy = true, error = null)
                            settle("Busy owner interrupts dismissal") { sheet.isShowing && sheet.acceptsContentActions }
                            dialog.bind(enabled = true, busy = false, error = null)
                        }
                        if (readAfterReopen) {
                            interruptExit()
                            assertFalse(readJob.isCompleted)
                            assertFalse(review.isEnabled)
                        }
                        assertTrue(releaseRead.complete(Unit))
                        // Drain the real read without advancing any pending exit animation.
                        shadowOf(Looper.getMainLooper()).idle()
                        assertTrue(readJob.isCompleted)
                        assertFalse(readJob.isCancelled)
                        assertEquals("The dismissed read must return a valid review", action, preparedReview?.approval?.action)
                        assertTrue(sheet.isShowing)
                        if (!readAfterReopen) {
                            assertFalse(sheet.acceptsContentActions)
                            assertSame(waiting, sheet.contentView.nativeLocalDescendants().filterIsInstance<NativeCircularProgress>().single())
                            assertSame(status, sheet.contentView.nativeLocalParagraphs().single { it.getText() == "Loading sharing details..." })
                            assertSame(review, actionView("Review sharing"))
                            assertFalse(review.isEnabled)
                        }
                        assertFalse(decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" })
                        if (interruptedCancel) {
                            if (!readAfterReopen) interruptExit()
                            settle("Original choices restored after interrupted exit") {
                                review.isEnabled && !waiting.isAttachedToWindow && !status.isAttachedToWindow
                            }
                            assertSame(review, footerButton("Review sharing"))
                            assertSame(cancel, footerButton("Cancel"))
                            assertFalse(decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" })
                            for (label in listOf("Browser settings", "Collaborators", action.title)) {
                                assertTrue(actionView("Selected: $label").isEnabled)
                            }
                            assertEquals(1, reads)
                            assertEquals(0, saves)
                            assertEquals(0, dismissals)
                            if (backDuringRead) {
                                val discarded = requireNotNull(preparedReview)
                                assertEquals("reviewed", discarded.approval.expectedGroupRevision)
                                // Same choices, different reply. Enabling Save alone can't distinguish stale details.
                                response.getJSONObject("data").put("revision", "after-back")
                                retryRestoredSelection()
                                assertNotSame(discarded, preparedReview)
                                assertEquals("after-back", preparedReview?.approval?.expectedGroupRevision)
                                fun revisions() = sheet.contentView.nativeLocalParagraphs().filter {
                                    it.getText().startsWith("Reviewed revision: ")
                                }
                                assertTrue(revisions().isEmpty())
                                val disclosure = actionView("Show verification details")
                                reveal(disclosure)
                                pressButton(disclosure, MotionEvent.ACTION_UP)
                                settle("Review revision disclosed") { revisions().size == 1 }
                                val revision = revisions().single()
                                reveal(revision)
                                assertNativeLocalCompleteText(revision, "Reviewed revision: \"after-back\"")
                                assertTrue(footerButton("Save approval").isEnabled)
                                assertSame(cancel, footerButton("Cancel"))
                            }
                            pressFooter("Cancel", MotionEvent.ACTION_UP)
                        }
                        settle("Accepted cancel") { !sheet.isShowing && dismissals == 1 }
                        assertEquals(if (backDuringRead) 2 else 1, reads)
                        assertEquals(0, saves)
                        return@review
                    }
                    if (!failFirstRead) assertTrue(releaseRead.complete(Unit))
                }
                if (failFirstRead) {
                    val diagnostic = providerDetail ?: "The group review failed."
                    val lastChoice = actionView("Selected: ${action.title}")
                    val viewport = bodyViewport(lastChoice)
                    fun footerTargets() = listOf("Review sharing", "Cancel").map { touchTarget(footerButton(it)).nativeLocalBounds() }
                    val pendingFooter = footerTargets()
                    fun waitForFailureInView() {
                        settle("Failure revealed without a fixture scroll") {
                            decor.nativeLocalParagraphs().any {
                                it.getText() == diagnostic && it.nativeLocalFullyVisibleIn(viewport) && it.nativeLocalFullyVisibleIn(decor)
                            } && actionView("Review sharing").isEnabled
                        }
                    }
                    if (finish == Finish.ReadFailureOnResize) {
                        reveal(lastChoice)
                        val loading = decor.nativeLocalParagraphs().single { it.getText() == "Loading sharing details..." }
                        assertTrue(loading.nativeLocalBounds().bottom <= viewport.nativeLocalBounds().top)
                        val bounded = viewport.parent as NativeBoundedDialogContentLayout
                        val originalHeight = bounded.layoutParams.height
                        try {
                            bounded.layoutParams = bounded.layoutParams.apply { height = 0 }
                            settle("Collapse the body before the result arrives") { viewport.height == 0 }
                            assertTrue(releaseRead.complete(Unit))
                            settle("Read failed while the body has no height") {
                                viewport.height == 0 && decor.nativeLocalParagraphs().any {
                                    it.getText() == diagnostic && it.isLaidOut
                                }
                            }
                            val notice = decor.nativeLocalParagraphs().single { it.getText() == diagnostic }
                            val firstLineBottom = notice.paddingTop + requireNotNull(notice.currentParagraph).getLineBottom(0)
                            bounded.layoutParams = bounded.layoutParams.apply { height = firstLineBottom.toInt() - 1 }
                            settle("Partly reopen the body without room for the first error line") {
                                val available = viewport.height - viewport.paddingTop - viewport.paddingBottom
                                available > 0 && available < firstLineBottom
                            }
                            fixture.advanceFrame()
                            assertTrue("A sliver must not scroll to the error and consume its pending reveal",
                                notice.nativeLocalBounds().bottom <= viewport.nativeLocalBounds().top)
                        } finally {
                            bounded.layoutParams = bounded.layoutParams.apply { height = originalHeight }
                        }
                        waitForFailureInView()
                    } else if (finish == Finish.ReadFailureWhileBusy) {
                        dialog.bind(enabled = true, busy = true, error = null)
                        settle("Busy during the pending read") { !actionView("Cancel").isEnabled }
                        reveal(lastChoice)
                        assertTrue(releaseRead.complete(Unit))
                        settle("Read failed while the dialog is busy") {
                            decor.nativeLocalParagraphs().any { it.getText() == diagnostic && it.isLaidOut } &&
                                !actionView("Review sharing").isEnabled
                        }
                        val parked = decor.nativeLocalParagraphs().single { it.getText() == diagnostic }
                        assertTrue("Busy must not scroll the failure into view",
                            parked.nativeLocalBounds().bottom <= viewport.nativeLocalBounds().top)
                        dialog.bind(enabled = true, busy = false, error = null)
                        waitForFailureInView()
                    } else {
                        val instrumentation = InstrumentationRegistry.getInstrumentation()
                        val previousMode = ShadowWindowManagerGlobal.getInTouchMode()
                        try {
                            instrumentation.setInTouchMode(false)
                            val cancel = footerButton("Cancel")
                            assertTrue(cancel.requestFocus())
                            settle("Pinned Cancel focused") { decor.findFocus() === cancel }
                            reveal(lastChoice)
                            val loading = decor.nativeLocalParagraphs().single { it.getText() == "Loading sharing details..." }
                            assertTrue("Failure must start outside the current reading position",
                                loading.nativeLocalBounds().bottom <= viewport.nativeLocalBounds().top)
                            assertSame(cancel, decor.findFocus())
                            if (providerDetail != null) {
                                val controlsHeight = pendingFooter.maxOf { it.bottom } - pendingFooter.minOf { it.top }
                                checkProviderLineOnResize(diagnostic, decor, viewport, cancel, controlsHeight, releaseRead, ::settle)
                            } else {
                                // The failure row is created with dark error ink while the retained
                                // panel may still be light. Observe it as soon as the reveal lays it out.
                                fixture.ui.setDark(true)
                                assertTrue(releaseRead.complete(Unit))
                                waitForFailureInView()
                                val failure = decor.nativeLocalParagraphs().single { it.getText() == diagnostic }
                                checkFailurePaintFromDark(failure, sheet.contentView, fixture)
                            }
                            assertSame(cancel, decor.findFocus())
                        } finally {
                            instrumentation.setInTouchMode(previousMode)
                        }
                    }
                    val status = decor.nativeLocalParagraphs().single { it.getText() == diagnostic }
                    assertFailureNode(status, diagnostic)
                    assertFalse(status.hasFocus())
                    assertEquals(pendingFooter, footerTargets())
                    assertNativeLocalCompleteText(status, diagnostic)
                    assertFalse(ViewCompat.isAccessibilityHeading(status))
                    assertSame(packageHeading, headings(packageName).single())
                    for (selected in listOf("Browser settings", "Collaborators", action.title)) {
                        assertTrue(actionView("Selected: $selected").isEnabled)
                    }
                    assertTrue(footerButton("Cancel").isEnabled)
                    assertFalse(decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" })
                    assertEquals(1, reads)
                    assertEquals(0, saves)
                    assertEquals(0, dismissals)
                    // Returning to the choices is the user's scroll. An ordinary bind must not undo it.
                    reveal(lastChoice)
                    assertTrue(status.nativeLocalBounds().bottom <= viewport.nativeLocalBounds().top)
                    val readingPosition = viewport.scrollY
                    dialog.bind(enabled = true, busy = false, error = null)
                    settle("Selection retained on rebind") { lastChoice.isLaidOut && !viewport.isLayoutRequested }
                    assertEquals(readingPosition, viewport.scrollY)
                    assertSame(status, decor.nativeLocalParagraphs().single { it.getText() == diagnostic })
                    assertEquals(pendingFooter, footerTargets())
                    if (providerDetail != null) {
                        assertEquals(Triple(1, 0, 0), Triple(reads, saves, dismissals))
                        return@review
                    }
                    if (finish == Finish.ReadFailureWhileBusy) {
                        dialog.bind(enabled = true, busy = true, error = null)
                        settle("Busy after the failure was already shown") { !actionView("Cancel").isEnabled }
                        reveal(lastChoice)
                        dialog.bind(enabled = true, busy = false, error = null)
                        settle("Return to the same chooser") { actionView("Review sharing").isEnabled }
                        assertTrue("A later idle transition must not reveal the same failure twice",
                            status.nativeLocalBounds().bottom <= viewport.nativeLocalBounds().top)
                        assertEquals(pendingFooter, footerTargets())
                        pressFooter("Cancel", MotionEvent.ACTION_UP)
                        settle("Dismiss without retrying the failed read") { !sheet.isShowing && dismissals == 1 }
                        assertEquals(1, reads)
                        assertEquals(0, saves)
                        return@review
                    }
                    val groupButton = actionView("Selected: Collaborators")
                    retryRestoredSelection {
                        assertFalse(status.isAttachedToWindow)
                        assertSame(groupButton, actionView("Selected: Collaborators"))
                    }
                    assertEquals(groupId, preparedReview?.group?.id)
                    assertNotSame(groupButton, actionView("Change selection"))
                    assertFalse(groupButton.isAttachedToWindow)
                    pressFooter("Cancel", MotionEvent.ACTION_UP)
                    settle("Retried review dismissed") { !sheet.isShowing && dismissals == 1 }
                    assertEquals(2, reads)
                    assertEquals(0, saves)
                    return@review
                }
                if (finish == Finish.FirstConfirmedTap) {
                    // Do not reveal the heading or scroll to the footer before this tap.
                    settle("First confirmation laid out") {
                        val buttons = decor.nativeLocalActions()
                        headings(action.title).singleOrNull()?.currentParagraph != null &&
                            listOf("Save approval", "Cancel").all { label ->
                                buttons.any { it.nativeLocalLabel() == label && it.isEnabled && it.width > 0 && it.height > 0 }
                            }
                    }
                    var firstCaptionFailure: AssertionError? = null
                    val rememberCaptionFailure: (AssertionError) -> Unit = { failure ->
                        if (firstCaptionFailure == null) firstCaptionFailure = failure
                    }
                    var firstFooterLayoutFailure: AssertionError? = null
                    fun firstTapFooterButton(text: String) = footerButton(text, rememberCaptionFailure) { failure ->
                        if (firstFooterLayoutFailure == null) firstFooterLayoutFailure = failure
                    }
                    val cancel = firstTapFooterButton("Cancel")
                    val save = firstTapFooterButton("Save approval")
                    val firstFooterPlacement = snapshotFooterPlacement("Save approval", save,
                        listOf(save, cancel).map { touchTarget(it).nativeLocalBounds() })
                    val firstTitle = headings(action.title).single()
                    val firstParagraph = requireNotNull(firstTitle.currentParagraph)
                    val firstHostDensity = firstTitle.resources.displayMetrics.density
                    val firstHostLocale = firstTitle.resources.configuration.locales[0]
                    val firstWidth = firstTitle.width
                    val firstHeight = firstTitle.height
                    val confirmedName = if (renamedGroup) "Readers" else "Collaborators"
                    assertEquals(groupId, preparedReview?.group?.id)
                    assertEquals(confirmedName, preparedReview?.group?.name)
                    val groupLine = decor.nativeLocalParagraphs().single { it.getText() == "Group: $confirmedName" }
                    val rows = groupLine.parent as ViewGroup
                    val index = rows.indexOfChild(groupLine)
                    val idText = if (renamedGroup) "\"group-1\\udb40\\udc61\"" else localPermissionDisplayId(groupId)
                    if (renamedGroup) {
                        assertEquals(settingsId, preparedReview?.approval?.resources?.single()?.resourceId)
                        val bundle = headings("Browser settings").single()
                        val idLine = rows.getChildAt(rows.indexOfChild(bundle) + 1) as ParagraphView
                        assertNativeLocalCompleteText(idLine, localPermissionDisplayId(settingsId))
                        for ((offset, expected) in listOf("Selected as: Collaborators", idText).withIndex()) {
                            val line = rows.getChildAt(index + offset + 1) as ParagraphView
                            assertNativeLocalCompleteText(line, expected)
                            val node = checkNotNull(line.createAccessibilityNodeInfo()) {
                                "Missing accessibility node for confirmed group detail: $expected"
                            }
                            assertEquals(expected, node.text?.toString())
                        }
                    } else {
                        assertFalse(decor.nativeLocalParagraphs().any { it.getText() == idText || it.getText().startsWith("Selected as:") })
                    }
                    fun dispatchCancelTap(frame: JSONObject?, clicks: List<View>) {
                        var clicksWhileDown = -1
                        pressButton(cancel, MotionEvent.ACTION_UP, onDownAt = { x, y ->
                            frame?.put("tapScreenPx", JSONArray(listOf(x.toDouble(), y.toDouble())))
                        }, whileDown = {
                            assertTrue(sheet.isShowing && sheet.acceptsContentActions)
                            assertSame(cancel, firstTapFooterButton("Cancel"))
                            assertSame(save, firstTapFooterButton("Save approval"))
                            assertTrue(cancel.isEnabled && save.isEnabled)
                            assertEquals(Triple(1, 0, 0), Triple(reads, saves, dismissals))
                            clicksWhileDown = clicks.size
                        })
                        settle("Tap dismissed first confirmation") { !sheet.isShowing && dismissals == 1 }
                        assertEquals("No sheet control may activate before UP", 0, clicksWhileDown)
                    }
                    fun tapCancel(frame: JSONObject?) {
                        // Keep original sheet identities even if dismissal detaches a clicked view.
                        val beforeTap = decor.nativeLocalDescendants().toList()
                        val clicks = mutableListOf<View>()
                        val observer = View.OnClickListener { clicked ->
                            if (clicked.rootView === decor || beforeTap.any { it === clicked }) clicks.add(clicked)
                        }
                        ShadowView.addGlobalPerformClickListener(observer)
                        try {
                            dispatchCancelTap(frame, clicks)
                        } finally {
                            ShadowView.removeGlobalPerformClickListener(observer)
                        }
                        assertEquals("The tap must activate exactly one sheet control", 1, clicks.size)
                        assertSame("Only the captured Cancel may activate", cancel, clicks.single())
                        assertEquals(1, reads)
                        assertEquals(0, saves)
                        assertEquals("Reached this confirmation through three window taps", 3, requireNotNull(firstCancelChoiceTaps).length())
                        frame?.put("choiceTapsOnScreen", firstCancelChoiceTaps)
                        frame?.put("afterCancel", JSONObject().put("reads", reads).put("saves", saves)
                            .put("dismissals", dismissals).put("showing", sheet.isShowing)
                            .put("cancelClicks", clicks.size))
                    }
                    // Commit the pre-tap frame metadata only after this same gesture dismisses.
                    if (!renamedGroup && !System.getenv("CENTERAL_TEST_CAPTURE_DIR").isNullOrBlank()) {
                        captureHeading(firstTitle, "first-cancel", "Save approval", afterCapture = ::tapCancel)
                    } else {
                        tapCancel(null)
                    }
                    // A bad wrap must fail, but must not discard the pre-tap frame or skip Cancel.
                    // Inspect the retained first layout, not a view that dismissal has detached.
                    val titleFailure = try {
                        assertDrawnText(action.title, firstParagraph, firstWidth, firstHeight, mustWrap = fontScale == 2f)
                        if (!rtl) {
                            assertEquals("First confirmation host locale", Locale.US, firstHostLocale)
                            assertConfirmedTitleAdvance(firstParagraph, fontScale, firstHostDensity, checkFirstLines = true)
                        }
                        null
                    } catch (failure: AssertionError) {
                        failure
                    }
                    val placementFailure = try {
                        firstFooterPlacement()
                        null
                    } catch (failure: AssertionError) {
                        failure
                    }
                    val failures = listOfNotNull(titleFailure, firstCaptionFailure, firstFooterLayoutFailure, placementFailure)
                    failures.firstOrNull()?.let { first ->
                        failures.drop(1).filter { it !== first }.forEach { first.addSuppressed(it) }
                        throw first
                    }
                    return@review
                }
                val captureInitialConfirmation =
                    !rtl && finish == Finish.KeyboardCancel && System.getenv("CENTERAL_TEST_CAPTURE_INITIAL_REVIEW") == "1" &&
                        !System.getenv("CENTERAL_TEST_CAPTURE_DIR").isNullOrBlank()
                fun saveEnabled() = decor.nativeLocalActions().any {
                    it.nativeLocalLabel() == "Save approval" && it.isEnabled
                }
                if (captureInitialConfirmation) {
                    fun measuredAction(label: String) = decor.nativeLocalActions().any {
                        it.nativeLocalLabel() == label && it.width > 0 && it.height > 0
                    }
                    settle("Measured confirmed review") {
                        measuredAction("Save approval") && measuredAction("Cancel") &&
                            sheet.contentView.nativeLocalParagraphs().any {
                                it.getText() == action.title && it.width > 0 && it.height > 0 && it.currentParagraph != null
                            }
                    }
                    val initialTitle = sheet.contentView.nativeLocalParagraphs().single { it.getText() == action.title }
                    captureHeading(initialTitle, "action-on-confirmation", "Save approval")
                }
                if (!captureInitialConfirmation || !saveEnabled()) {
                    settle("Enabled Save approval", ::saveEnabled)
                }
                assertEquals(1, reads)
                val actionHeading = heading(action.title, NativeTypographyRole.TITLE_MEDIUM, mustWrap = fontScale == 2f)
                if (finish == Finish.KeyboardCancel && !rtl) {
                    assertConfirmedTitleAdvance(requireNotNull(actionHeading.currentParagraph), fontScale,
                        actionHeading.resources.displayMetrics.density)
                }
                if (finish == Finish.Save) checkSectionDivider("Who has access in this group", dark = false)
                if (finish == Finish.TightViewport) {
                    assertTrue("Confirmed action must be taller than the short package name", actionHeading.height > packageHeading.height)
                    checkConfirmedWidthChange(actionHeading)
                    checkTightViewport(actionHeading, "Save approval")
                    checkOversizedFooter(actionHeading, "Save approval")
                    fun changeHeadingTheme(label: ParagraphView, dark: Boolean, ink: Int) {
                        reveal(label)
                        fixture.ui.setDark(dark)
                        checkPanelTextTransition(label, sheet.contentView, ink,
                            if (dark) Color.rgb(0x1d, 0x30, 0x36) else Color.WHITE) { fixture.advanceFrame() }
                    }
                    changeHeadingTheme(actionHeading, true, darkSupportingInk)
                    changeHeadingTheme(actionHeading, false, lightSupportingInk)
                    changeSelectionAfterBodyScroll()
                    settle("Return to choices") { !actionHeading.isAttachedToWindow }
                    for (selection in listOf("Browser settings", "Collaborators", action.title)) {
                        assertTrue(actionView("Selected: $selection").isEnabled)
                    }
                    checkTightViewport(packageHeading, "Review sharing")
                    reveal(packageHeading)
                    val originalReview = footerButton("Review sharing")
                    val originalCancel = footerButton("Cancel")
                    val verification = "Show verification details"
                    val originalVerification = actionView(verification)
                    val originalTitle = dialogTitleView()
                    val originalDivider = sectionDivider("Group")
                    val size = packageHeading.width to packageHeading.height
                    for ((dark, ink) in listOf(true to darkSupportingInk, false to lightSupportingInk)) {
                        changeHeadingTheme(packageHeading, dark, ink)
                        assertSame(originalTitle, dialogTitleView())
                        checkDialogTitle(dark)
                        assertSame(packageHeading, headings(packageName).single())
                        assertEquals(size, packageHeading.width to packageHeading.height)
                        assertParagraphPainted(packageHeading, sheet.contentView, ink)
                        assertSame(originalReview, footerButton("Review sharing"))
                        assertSame(originalCancel, footerButton("Cancel"))
                        assertSame(originalVerification, actionView(verification))
                        val primaryInk = if (dark) 0xff76d3cc.toInt() else 0xff087e82.toInt()
                        checkActionPaint(verification, ink = primaryInk, button = originalVerification)
                        checkEnabledFooterPaint("Cancel", ink = primaryInk)
                        checkEnabledFooterPaint("Review sharing", ink = if (dark) 0xff172d30.toInt() else Color.WHITE)
                        assertSame(originalDivider, checkSectionDivider("Group", dark))
                        reveal(packageHeading)
                    }
                    assertEquals(1, reads)
                    assertEquals(0, saves)
                    assertEquals(0, dismissals)
                    checkOversizedFooter(packageHeading, "Review sharing") {
                        pressFooter("Cancel", MotionEvent.ACTION_UP) { it.bottom - 1f }
                        settle("Cancel from the last reachable footer target") { !sheet.isShowing && dismissals == 1 }
                    }
                    assertEquals(1, reads)
                    assertEquals(0, saves)
                    assertEquals(1, dismissals)
                    return@review
                }
                if (finish == Finish.Save) {
                    val bodyBottom = bodyViewport(actionHeading).nativeLocalBounds().bottom
                    val firstTop = listOf("Save approval", "Cancel").minOf { touchTarget(footerButton(it)).nativeLocalBounds().top }
                    assertEquals((24 * decor.resources.displayMetrics.density).roundToInt(), firstTop - bodyBottom)
                    // The new clearance is inside the sheet but outside both live action targets.
                    pressFooter("Save approval", MotionEvent.ACTION_UP, insideTarget = false) { (firstTop + bodyBottom) * .5f }
                    fixture.advanceFrame()
                    assertEquals(1, reads)
                    assertEquals(0, saves)
                    assertEquals(0, dismissals)
                    assertTrue(sheet.isShowing && sheet.acceptsContentActions && footerButton("Save approval").isEnabled)
                    val cancel = footerButton("Cancel")
                    val save = footerButton("Save approval")
                    val from = touchTarget(cancel).nativeLocalBounds()
                    val to = touchTarget(save).nativeLocalBounds()
                    assertFalse(Rect.intersects(from, to))
                    fun stillReviewing() {
                        assertTrue(sheet.isShowing && sheet.acceptsContentActions)
                        assertSame(cancel, footerButton("Cancel"))
                        assertSame(save, footerButton("Save approval"))
                        assertTrue(cancel.isEnabled && save.isEnabled)
                        assertEquals(from, touchTarget(cancel).nativeLocalBounds())
                        assertEquals(to, touchTarget(save).nativeLocalBounds())
                        assertEquals(1, reads)
                        assertEquals(0, saves)
                        assertEquals(0, dismissals)
                    }
                    stillReviewing()
                    // A size change, unlike a scroll, need not send the focused button a focus loss.
                    val bounded = bodyViewport(save).parent as NativeBoundedDialogContentLayout
                    val originalParam = bounded.layoutParams.height
                    val originalHeight = bounded.height
                    val instrumentation = InstrumentationRegistry.getInstrumentation()
                    val previousMode = ShadowWindowManagerGlobal.getInTouchMode()
                    fun restoreFooter() {
                        bounded.layoutParams = bounded.layoutParams.apply { height = originalParam }
                        settle("Restore the confirmed review") {
                            bounded.height == originalHeight && save.nativeLocalFullyVisibleIn(decor)
                        }
                    }
                    try {
                        instrumentation.setInTouchMode(false)
                        fun checkClippedPress(restoreBeforeRelease: Boolean) {
                            assertTrue(save.requestFocus())
                            assertSame(save, decor.findFocus())
                            val down = SystemClock.uptimeMillis()
                            fun enter(action: Int) = KeyEvent(down, SystemClock.uptimeMillis(), action, KeyEvent.KEYCODE_ENTER, 0)
                                .apply { source = InputDevice.SOURCE_KEYBOARD }
                            assertTrue(sheet.dispatchKeyEvent(enter(KeyEvent.ACTION_DOWN)))
                            bounded.layoutParams = bounded.layoutParams.apply { height = 0 }
                            val visible = Rect()
                            settle("Collapse the footer while Enter is held on Save") {
                                bounded.height == 0 && (!save.getLocalVisibleRect(visible) || visible.isEmpty)
                            }
                            assertTrue(save.isEnabled && save.isAttachedToWindow)
                            if (restoreBeforeRelease) restoreFooter()
                            sheet.dispatchKeyEvent(enter(KeyEvent.ACTION_UP))
                            fixture.advanceFrame()
                            assertEquals(Triple(1, 0, 0), Triple(reads, saves, dismissals))
                            if (!restoreBeforeRelease) restoreFooter()
                            stillReviewing()
                        }
                        checkClippedPress(restoreBeforeRelease = false)
                        if (fontScale == 2f) checkClippedPress(restoreBeforeRelease = true)
                    } finally {
                        if (bounded.layoutParams.height != originalParam) {
                            bounded.layoutParams = bounded.layoutParams.apply { height = originalParam }
                        }
                        instrumentation.setInTouchMode(previousMode)
                    }
                    stillReviewing()
                    // One DOWN on Cancel, then release over Save. Only a fresh Save tap may submit.
                    dragSharingWindow(sheet, from.exactCenterX(), from.exactCenterY(), to.exactCenterY(),
                        { fixture.advanceFrame() }, ::stillReviewing, endX = to.exactCenterX(), beforeCrossTargetRelease = ::stillReviewing)
                    stillReviewing()
                    pressFooter("Save approval", MotionEvent.ACTION_UP)
                    settle("Consumed Save approval") { !saveEnabled() }
                    assertEquals(1, saves)
                    assertTrue(footerButton("Cancel").isEnabled)
                    assertFalse(footerButton("Save approval").isEnabled)
                    assertFalse(footerButton("Save approval").performClick())

                    dialog.bind(enabled = true, busy = true, error = null)
                    val status = sheet.contentView.nativeLocalParagraphs().single { it.getText() == "Saving permission..." }
                    reveal(status)
                    assertNativeLocalCompleteText(status, "Saving permission...")
                    assertParagraphPainted(status, sheet.contentView, lightSupportingInk)
                    for (label in listOf("Save approval", "Cancel")) {
                        val button = footerButton(label)
                        assertFalse(label, button.isEnabled)
                        assertFalse(label, button.performClick())
                    }
                    assertFalse(actionView("Change selection").isEnabled)
                    sheet.onBackPressedDispatcher.onBackPressed()
                    fixture.advanceFrame()
                    assertTrue(sheet.isShowing && sheet.acceptsContentActions)
                    assertEquals(0, dismissals)

                    // An explicit refusal keeps the review open. An uncertain submission retires it in the owner.
                    val refusal = "Another account operation is finishing. Try again when it completes."
                    val viewport = bodyViewport(status)
                    val lastChoice = actionView("Change selection")
                    reveal(lastChoice)
                    assertTrue("The operation status should be above this reading position",
                        status.nativeLocalBounds().bottom <= viewport.nativeLocalBounds().top)
                    fun footerBounds() = listOf("Save approval", "Cancel").map { touchTarget(footerButton(it)).nativeLocalBounds() }
                    val beforeRefusal = footerBounds()
                    dialog.bind(enabled = true, busy = false, error = refusal)
                    val message = sheet.contentView.nativeLocalParagraphs().single { it.getText() == refusal }
                    settle("Save refusal revealed without a fixture scroll") {
                        val visible = Rect()
                        val visibleHeight = minOf(message.height, viewport.height - viewport.paddingTop - viewport.paddingBottom)
                        visibleHeight > 0 && message.width > 0 && message.getLocalVisibleRect(visible) &&
                            visible.contains(0, 0, message.width, visibleHeight)
                    }
                    if (fontScale == 1f) {
                        // A declined save remains a live status on the same confirmation, not a
                        // new submission. Changing palette must not replace it or re-enable Save.
                        assertTrue(message.nativeLocalFullyVisibleIn(viewport))
                        fixture.ui.setDark(true)
                        checkFailurePaintFromDark(message, sheet.contentView, fixture)
                        assertSame(message, decor.nativeLocalParagraphs().single { it.getText() == refusal })
                        assertFalse(footerButton("Save approval").isEnabled)
                        assertEquals(1, saves)
                    }
                    assertNativeLocalCompleteText(message, refusal)
                    assertFailureNode(message, refusal)
                    assertFalse(message.hasFocus())
                    assertEquals(beforeRefusal, footerBounds())
                    val hint = "To review again, choose Change selection."
                    val guidance = sheet.contentView.nativeLocalParagraphs().single { it.getText() == hint }
                    reveal(guidance)
                    assertNativeLocalCompleteText(guidance, hint)
                    assertFalse(footerButton("Save approval").isEnabled)
                    assertTrue(footerButton("Cancel").isEnabled)
                    reveal(lastChoice)
                    val userScroll = viewport.scrollY
                    assertTrue(message.nativeLocalBounds().bottom <= viewport.nativeLocalBounds().top)
                    dialog.bind(enabled = true, busy = false, error = refusal)
                    fixture.advanceFrame()
                    assertEquals("An unchanged refusal must not steal the reading position", userScroll, viewport.scrollY)
                    assertSame(message, decor.nativeLocalParagraphs().single { it.getText() == refusal })
                    clickBodyAction("Change selection")
                    assertFalse(message.isAttachedToWindow)
                    val ordinaryWarning = decor.nativeLocalParagraphs().single { it.getText() == refusal }
                    val warningNode = checkNotNull(ordinaryWarning.createAccessibilityNodeInfo()) {
                        "Missing accessibility node for the ordinary warning after Change selection"
                    }
                    assertEquals(View.ACCESSIBILITY_LIVE_REGION_NONE, warningNode.liveRegion)
                    assertFalse(guidance.isAttachedToWindow)
                    assertTrue(footerButton("Review sharing").isEnabled)
                    assertEquals(1, reads)
                    assertEquals(1, saves)
                    sheet.onBackPressedDispatcher.onBackPressed()
                    settle("Dismiss after declined Save") { !sheet.isShowing && dismissals == 1 }
                    assertEquals(1, reads)
                    assertEquals(1, saves)
                    return@review
                }
                captureHeading(actionHeading, "action", "Save approval")
                checkEnabledFooterPaint("Save approval", ink = Color.WHITE)
                checkFooterAcrossBodyScroll(actionHeading, "Change selection", "Save approval")
                if (rtl) {
                    assertTrue(footerButton("Save approval").isEnabled)
                    pressFooter("Cancel", MotionEvent.ACTION_UP)
                    settle("RTL confirmed review dismissed") { !sheet.isShowing && dismissals == 1 }
                    assertEquals(1, reads)
                    assertEquals(0, saves)
                    return@review
                }
                heading("Browser settings", NativeTypographyRole.TITLE_SMALL)
                val saveBeforeChange = footerButton("Save approval")
                assertTrue(saveBeforeChange.isEnabled)
                val change = revealedBodyAction("Change selection")
                pressButton(change, MotionEvent.ACTION_UP, whileDown = {
                    assertSame(change, actionView("Change selection"))
                    assertSame(saveBeforeChange, footerButton("Save approval"))
                    assertTrue(saveBeforeChange.isEnabled)
                    assertEquals(Triple(1, 0, 0), Triple(reads, saves, dismissals))
                })
                settle("Change selection released in the review body") {
                    !actionHeading.isAttachedToWindow &&
                        decor.nativeLocalActions().any { it.nativeLocalLabel() == "Review sharing" && it.isEnabled }
                }
                assertEquals(Triple(1, 0, 0), Triple(reads, saves, dismissals))
                assertTrue(headings(action.title).isEmpty())
                assertFalse(decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" })
                for (label in listOf("Browser settings", "Collaborators", action.title)) {
                    assertTrue(actionView("Selected: $label").isEnabled)
                }
                assertTrue(footerButton("Review sharing").isEnabled)

                releaseRead = CompletableDeferred()
                val share = LocalSharingAction.Share
                choose("Reading list", readyAfterRelease = true)
                choose(share.title, readyAfterRelease = true)
                assertTrue(actionView("Choose: Browser settings").isEnabled)
                assertTrue(actionView("Choose: ${action.title}").isEnabled)
                assertTrue(actionView("Selected: Collaborators").isEnabled)
                assertEquals(1, reads)
                pressFooter("Review sharing", MotionEvent.ACTION_UP) { it.bottom - 1f }
                settle("Pending second review") { reads == 2 }
                val loading = sheet.contentView.nativeLocalDescendants().filterIsInstance<NativeCircularProgress>().single()
                val status = sheet.contentView.nativeLocalParagraphs().single { it.getText() == "Loading sharing details..." }
                val pendingCancelBounds = touchTarget(footerButton("Cancel")).nativeLocalBounds()
                reveal(loading)
                val diameter = (40 * loading.resources.displayMetrics.density).roundToInt()
                assertEquals(diameter, loading.width)
                assertEquals(diameter, loading.height)
                val frame = Bitmap.createBitmap(diameter, diameter, Bitmap.Config.ARGB_8888)
                try {
                    loading.draw(Canvas(frame))
                    val pixels = IntArray(diameter * diameter)
                    frame.getPixels(pixels, 0, diameter, 0, 0, diameter, diameter)
                    // Stock indeterminate progress uses Centeral primary, not the system primary or material grain.
                    val primaryInk = 0xff087e82.toInt()
                    assertTrue("No solid active arc", primaryInk in pixels)
                    assertTrue("Unexpected opaque paint on the indicator",
                        pixels.all { Color.alpha(it) < 255 || it == primaryInk })
                    assertEquals(Color.TRANSPARENT, frame.getPixel(diameter / 2, diameter / 2))
                } finally {
                    frame.recycle()
                }
                assertEquals(View.IMPORTANT_FOR_ACCESSIBILITY_YES, loading.importantForAccessibility)
                val node = loading.createAccessibilityNodeInfo()
                assertEquals("android.widget.ProgressBar", node.className.toString())
                assertNull(node.rangeInfo)
                assertEquals(loading.resources.getString(smallthingz.ui.R.string.in_progress), node.stateDescription.toString())
                assertFalse(node.isClickable)
                assertFalse(node.isFocusable)
                reveal(status)
                assertNativeLocalCompleteText(status, "Loading sharing details...")
                assertEquals(pendingCancelBounds, touchTarget(footerButton("Cancel")).nativeLocalBounds())
                val instrumentation = InstrumentationRegistry.getInstrumentation()
                val previousTouchMode = ShadowWindowManagerGlobal.getInTouchMode()
                try {
                    instrumentation.setInTouchMode(false)
                    val oldReview = footerButton("Review sharing")
                    val heldCancel = footerButton("Cancel")
                    assertFalse(oldReview.isEnabled)
                    assertTrue(heldCancel.isEnabled)
                    assertFalse(decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" })
                    assertTrue(heldCancel.requestFocus())
                    assertSame(heldCancel, decor.findFocus())
                    val downTime = SystemClock.uptimeMillis()
                    fun enter(action: Int) = KeyEvent(downTime, SystemClock.uptimeMillis(), action, KeyEvent.KEYCODE_ENTER, 0)
                        .apply { source = InputDevice.SOURCE_KEYBOARD }
                    assertTrue(sheet.dispatchKeyEvent(enter(KeyEvent.ACTION_DOWN)))
                    fixture.advanceFrame()
                    assertTrue(sheet.acceptsContentActions)
                    assertEquals(0, dismissals)
                    assertTrue(releaseRead.complete(Unit))
                    settle("Reviewed new selection") { headings(share.title).isNotEmpty() }
                    assertFalse(loading.isAttachedToWindow)
                    assertFalse(status.isAttachedToWindow)
                    assertFalse(sheet.contentView.nativeLocalDescendants().any { it is NativeCircularProgress })
                    assertFalse(oldReview.isAttachedToWindow)
                    assertSame(heldCancel, footerButton("Cancel"))
                    assertSame(heldCancel, decor.findFocus())
                    val sharedHeading = heading(share.title, NativeTypographyRole.TITLE_MEDIUM)
                    fun releaseCancel(frame: JSONObject?) {
                        heading("Reading list", NativeTypographyRole.TITLE_SMALL)
                        assertTrue(headings(action.title).isEmpty())
                        val sharedResource = sheet.contentView.nativeLocalParagraphs().single { it.getText() == "Browser settings" }
                        assertFalse(ViewCompat.isAccessibilityHeading(sharedResource))
                        assertFalse(sheet.contentView.nativeLocalActions().any { it.nativeLocalLabel() == "Review sharing" })
                        assertTrue(footerButton("Save approval").isEnabled)
                        assertSame(heldCancel, decor.findFocus())
                        assertTrue(sheet.acceptsContentActions)
                        assertEquals(0, saves)
                        assertEquals(0, dismissals)
                        assertTrue(sheet.dispatchKeyEvent(enter(KeyEvent.ACTION_UP)))
                        settle("Cancel") { !sheet.isShowing && dismissals == 1 }
                        assertEquals(2, reads)
                        assertEquals(0, saves)
                        frame?.put("afterKeyUp", JSONObject().put("reads", reads).put("saves", saves)
                            .put("dismissals", dismissals).put("showing", sheet.isShowing))
                    }
                    if (System.getenv("CENTERAL_TEST_CAPTURE_RESELECTED") == "1" &&
                        !System.getenv("CENTERAL_TEST_CAPTURE_DIR").isNullOrBlank()) {
                        captureHeading(sharedHeading, "reselected-action", "Save approval", afterCapture = ::releaseCancel)
                    } else {
                        releaseCancel(null)
                    }
                } finally {
                    instrumentation.setInTouchMode(previousTouchMode)
                }
            }
        }
        // Report placement after the gesture/capture sequence, not in the middle of its first drag.
        footerPlacementChecks.forEach { it() }
    }

    private fun assertMeasuredFooterPlacement(action: String, primary: Rect, cancel: Rect, available: Rect,
        rtl: Boolean, density: Float,
    ) {
        val gap = (8 * density).roundToInt()
        val end = if (rtl) available.left else available.right
        fun endOf(box: Rect) = if (rtl) box.left else box.right
        assertEquals("$action: primary at the logical end of the footer", end, endOf(primary))
        if (cancel.width() + gap + primary.width() <= available.width()) {
            assertEquals("$action: both measured targets fit on one line", primary.top, cancel.top)
            // In the retained FlowRow the spacing is part of Cancel's allocation; RTL reverses
            // the allocations and places at their physical left edges, not with placeRelative.
            val separation = if (rtl) cancel.left - primary.right else primary.left - cancel.right
            assertEquals("$action: single-line Cancel/primary spacing", if (rtl) 0 else gap, separation)
        } else {
            assertEquals("$action: stacked Cancel aligned to the same end", end, endOf(cancel))
            // Lines reverse, but their measured cross-axis offsets do not.
            assertEquals("$action: stacked Cancel offset", cancel.height() + (12 * density).roundToInt(),
                cancel.top - primary.top)
        }
    }

    // A white Save caption over a white panel can pass an ink-only comparison with no text drawn.
    // Check the gaps between solid strokes on the same scanline, not unrelated padding or pill corners.
    private fun assertFooterLineBackdrop(
        description: String, glyphs: IntArray, visible: IntArray, ink: Int, width: Int, top: Int, bottom: Int,
    ) {
        var samples = 0
        var lastBackdrop = Color.TRANSPARENT
        for (y in top until bottom) {
            var first = y * width
            var end = first + width
            while (first < end && glyphs[first] != ink) first++
            while (end > first && glyphs[end - 1] != ink) end--
            for (i in first until end) {
                if (glyphs[i] != Color.TRANSPARENT) continue // Ignore antialiased edges.
                val backdrop = visible[i]
                if (samples == 0 || backdrop != lastBackdrop) {
                    assertEquals("Missing footer backdrop in $description", 255, Color.alpha(backdrop))
                    val contrast = ColorUtils.calculateContrast(ink, backdrop)
                    assertTrue("$description: footer text contrast was $contrast", contrast >= 4.5)
                    lastBackdrop = backdrop
                }
                samples++
            }
        }
        assertTrue("No measurable gap between strokes in $description", samples > 0)
    }

    private fun checkFailurePaintFromDark(label: ParagraphView, panel: View, fixture: NativeLocalUiFixture) {
        // Stock Centeral leaves Material's error role unchanged in both color schemes.
        checkPanelTextTransition(label, panel, 0xfff2b8b5.toInt(), 0xff1d3036.toInt()) { fixture.advanceFrame() }
        fixture.ui.setDark(false)
        checkPanelTextTransition(label, panel, 0xffb3261e.toInt(), Color.WHITE) { fixture.advanceFrame() }
    }

    // Use the isolated glyph mask only to choose coordinates. Both colors under test are
    // sampled from the same composed frame, including ancestor clipping and the moving fill.
    private fun checkPanelTextTransition(
        label: ParagraphView, panel: View, finalInk: Int, finalPaper: Int,
        advance: () -> Unit,
    ) {
        val width = label.width
        val height = label.height
        val image = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
        try {
            val glyphs = IntArray(width * height)
            val paragraph = requireNotNull(label.currentParagraph)
            val lines = List(paragraph.lineCount) { line ->
                val top = label.paddingTop + paragraph.getLineTop(line).roundToInt()
                val bottom = label.paddingTop + paragraph.getLineBottom(line).roundToInt()
                top * width until bottom * width
            }
            assertTrue(lines.isNotEmpty())
            val underlay = requireNotNull(label.paintedTextSurface) { "Text has no panel paint binding" }
            repeat(90) { frame ->
                if (frame != 0) advance()
                image.eraseColor(Color.TRANSPARENT)
                label.draw(Canvas(image))
                image.getPixels(glyphs, 0, width, 0, 0, width, height)
                val root = panel.nativeLocalBounds()
                val box = label.nativeLocalBounds()
                image.eraseColor(Color.TRANSPARENT)
                panel.draw(Canvas(image).apply {
                    translate((root.left - box.left).toFloat(), (root.top - box.top).toFloat())
                })
                var settled = true
                for (line in lines) {
                    val stroke = line.first { Color.alpha(glyphs[it]) == 255 }
                    val gap = line.first { glyphs[it] == Color.TRANSPARENT }
                    val ink = image.getPixel(stroke % width, stroke / width)
                    val paper = image.getPixel(gap % width, gap / width)
                    assertEquals("Clipped text ink", glyphs[stroke], ink)
                    assertEquals("Clipped text background", 255, Color.alpha(paper))
                    assertEquals("Expected the flat panel under the text",
                        smallthingz.ui.controls.textSurfaceRange(paper), underlay.asLong)
                    assertTrue("${label.getText()} lost contrast in frame $frame",
                        ColorUtils.calculateContrast(ink, paper) >= 4.5)
                    if (ink != finalInk || paper != finalPaper) settled = false
                }
                if (settled) return
            }
            fail("Text did not settle to stock ink and fill: ${label.getText()}")
        } finally {
            image.recycle()
        }
    }

    private fun assertParagraphPainted(
        label: ParagraphView, surface: View, ink: Int, checkFooterBackdrop: Boolean = false,
    ) {
        assertEquals("Expected opaque text ink in this fixture", 255, Color.alpha(ink))
        val paragraph = requireNotNull(label.currentParagraph)
        val width = label.width
        val height = label.height
        val surfaceBounds = surface.nativeLocalBounds()
        val bounds = label.nativeLocalBounds().apply { offset(-surfaceBounds.left, -surfaceBounds.top) }
        val bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
        try {
            val glyphs = IntArray(width * height)
            label.draw(Canvas(bitmap))
            bitmap.getPixels(glyphs, 0, width, 0, 0, width, height)

            // Crop the actual mounted surface to the label, retaining ancestor clipping and overlays.
            bitmap.eraseColor(Color.TRANSPARENT)
            val canvas = Canvas(bitmap)
            canvas.translate(-bounds.left.toFloat(), -bounds.top.toFloat())
            surface.draw(canvas)
            val visible = IntArray(glyphs.size)
            bitmap.getPixels(visible, 0, width, 0, 0, width, height)

            repeat(paragraph.lineCount) { line ->
                val top = label.paddingTop + paragraph.getLineTop(line).roundToInt()
                val bottom = label.paddingTop + paragraph.getLineBottom(line).roundToInt()
                val description = "${label.getText()}, line ${line + 1}"
                assertTrue(description, top >= 0 && bottom > top && bottom <= height)
                var solid = 0
                var missing = 0
                for (pixel in top * width until bottom * width) {
                    if (glyphs[pixel] == ink) {
                        solid++
                        if (visible[pixel] != ink) missing++
                    }
                }
                assertTrue("No solid glyph ink in $description", solid > 0)
                assertEquals("Mounted surface lost glyph ink in $description", 0, missing)
                if (checkFooterBackdrop) assertFooterLineBackdrop(description, glyphs, visible, ink, width, top, bottom)
            }
        } finally {
            bitmap.recycle()
        }
    }
}

// getLocalVisibleRect returns scrolled content coordinates, while getLocationOnScreen
// locates the view's frame. Remove this view's scroll only: the location already
// accounts for scrolling ancestors (including the parent of a heading).
private fun View.sharingWindowBounds(window: Rect, clipped: Boolean): Rect {
    val box = Rect(0, 0, width, height)
    if (clipped) {
        if (getLocalVisibleRect(box)) box.offset(-scrollX, -scrollY) else box.setEmpty()
    }
    val position = nativeLocalBounds()
    box.offset(position.left - window.left, position.top - window.top)
    return box
}

/** Dispatch in screen coordinates through the dialog window, not directly to the button or scroll view. */
private class SharingTestPointer(private val dialog: Dialog, private val startX: Float, private val mouse: Boolean = false) {
    private val origin = IntArray(2).also(requireNotNull(dialog.window).decorView::getLocationOnScreen)
    private val downTime = SystemClock.uptimeMillis()
    private val properties = arrayOf(MotionEvent.PointerProperties().apply {
        id = 0
        toolType = if (mouse) MotionEvent.TOOL_TYPE_MOUSE else MotionEvent.TOOL_TYPE_FINGER
    })
    private val coords = arrayOf(MotionEvent.PointerCoords().apply { size = 1f })

    fun send(action: Int, screenY: Float, screenX: Float = startX): Boolean {
        coords[0].x = screenX
        coords[0].y = screenY
        val released = action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL
        coords[0].pressure = if (released) 0f else 1f
        val event = MotionEvent.obtain(downTime, SystemClock.uptimeMillis(), action, 1,
            properties, coords, 0, if (mouse && !released) MotionEvent.BUTTON_PRIMARY else 0, 1f, 1f, 0, 0,
            if (mouse) InputDevice.SOURCE_MOUSE else InputDevice.SOURCE_TOUCHSCREEN, 0)
        return try {
            event.offsetLocation(-origin[0].toFloat(), -origin[1].toFloat())
            dialog.dispatchTouchEvent(event)
        } finally {
            event.recycle()
        }
    }
}

private fun dragSharingWindow(
    dialog: Dialog, x: Float, startY: Float, endY: Float, frame: () -> Unit, whileDown: () -> Unit,
    endX: Float = x, beforeCrossTargetRelease: (() -> Unit)? = null,
) {
    val distance = endY - startY
    val dx = endX - x
    assertTrue("Gesture must exceed touch slop", maxOf(kotlin.math.abs(dx), kotlin.math.abs(distance)) > 2 * ViewConfiguration.get(dialog.context).scaledTouchSlop)
    val finger = SharingTestPointer(dialog, x)
    assertTrue("Finger down in sharing window", finger.send(MotionEvent.ACTION_DOWN, startY))
    var y = startY
    var currentX = x
    fun send(action: Int) {
        // A cancelled button press need not consume later events. Always deliver them.
        val handled = finger.send(action, y, currentX)
        if (beforeCrossTargetRelease == null) assertTrue("Finger " + MotionEvent.actionToString(action), handled)
    }
    var active = true
    try {
        for (step in 1..6) {
            frame()
            currentX = x + dx * step / 6
            y = startY + distance * step / 6
            send(MotionEvent.ACTION_MOVE)
        }
        frame()
        whileDown() // Movement must already be visible; a fling after UP is not the oracle.
        repeat(8) { frame() }
        send(MotionEvent.ACTION_MOVE)
        frame()
        beforeCrossTargetRelease?.invoke()
        active = false
        send(MotionEvent.ACTION_UP)
        frame()
    } catch (failure: Throwable) {
        if (active) try {
            finger.send(MotionEvent.ACTION_CANCEL, y, currentX)
        } catch (cleanup: Throwable) {
            failure.addSuppressed(cleanup)
        }
        throw failure
    }
}
