package com.smallthingz.centeral

import android.app.Application
import android.graphics.Rect
import android.os.Looper
import android.view.View
import android.widget.FrameLayout
import androidx.core.view.ViewCompat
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
import smallthingz.ui.components.NativeActionSheet
import smallthingz.ui.scroll.NativeVerticalViewport
import smallthingz.ui.text.NativeTypographyRole

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w320dp-h640dp-port-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class LocalSharingDialogLayoutTest {
    @Test fun sharingHeadingsAndFooterAtDefaultScale() = checkReview(1f)

    @Test fun sharingHeadingsAndFooterAtDoubleScale() = checkReview(2f)

    @Test fun acceptedCancelDiscardsDetailsBeforeSheetCloses() = checkReview(1f, cancelWhileReading = true)

    private fun checkReview(fontScale: Float, cancelWhileReading: Boolean = false) {
        val packageName = "org.example.collaboration.documents.integration"
        val owner = LocalProviderOwner("b".repeat(64), "c".repeat(64))
        val permission = LocalPermissionReview(owner, LocalPackagePrincipal(packageName, 20001, setOf("a".repeat(64))), 0)
        val key = JSONObject().put("app_id", packageName).put("resource_id", "settings")
        val resource = JSONObject().put("key", key).put("display_name", "Browser settings")
            .put("kind", "key_value").put("public_key", "d".repeat(64))
        val group = JSONObject().put("id", "group-1").put("name", "Collaborators")
            .put("members", JSONArray().put(JSONObject().put("public_key", owner.accountId).put("role", "admin")))
            .put("resources", JSONArray().put(key))
        val snapshot = JSONObject().put("local_public_key", owner.accountId)
            .put("resources", JSONArray().put(resource)).put("groups", JSONArray().put(group))
        val response = JSONObject().put("result", "group_access_snapshot")
            .put("provider_generation", owner.providerGeneration)
            .put("data", JSONObject().put("revision", "reviewed").put("group", group))
        val action = LocalSharingAction.Unshare
        val releaseRead = CompletableDeferred<Unit>()
        lateinit var readJob: Job
        var reads = 0
        var saves = 0
        var dismissals = 0

        NativeLocalUiFixture(320, 640, fontScale).use { fixture ->
            fixture.mount(FrameLayout(fixture.activity))
            NativeLocalSharingDialog(fixture.ui, permission, snapshot, existing = null,
                loadReview = { choice, id, selected ->
                    readJob = currentCoroutineContext().job
                    reads++
                    releaseRead.await()
                    localPrepareSharingReview(permission, snapshot, choice, id, response, selected)
                }, onConfirm = { _, _ -> saves++ }, onDismiss = { dismissals++ }).use review@{ dialog ->
                dialog.bind(enabled = true, busy = false, error = null)
                val sheet = ShadowDialog.getShownDialogs().filterIsInstance<NativeActionSheet>().single { it.isShowing }
                val decor = requireNotNull(sheet.window).decorView
                fun settle(description: String, until: () -> Boolean) {
                    repeat(90) {
                        if (sheet.isShowing) fixture.layout(decor)
                        fixture.advanceFrame()
                        if (until()) return
                    }
                    fail("$description did not settle at font scale $fontScale")
                }
                settle("Open sheet") { sheet.acceptsContentActions && sheet.contentView.nativeLocalFullyVisibleIn(decor) }

                fun reveal(view: View) {
                    settle("Layout of ${view.nativeLocalLabel()}") { view.isAttachedToWindow && view.width > 0 && view.height > 0 }
                    val viewport = generateSequence(view.parent as? View) { it.parent as? View }
                        .filterIsInstance<NativeVerticalViewport>().firstOrNull() ?: sheet.contentView
                    if (!view.nativeLocalFullyVisibleIn(viewport)) {
                        view.requestRectangleOnScreen(Rect(0, 0, view.width, view.height), true)
                        settle("Reveal ${view.nativeLocalLabel()}") { view.nativeLocalFullyVisibleIn(viewport) }
                    }
                    assertTrue(view.nativeLocalLabel(), view.nativeLocalFullyVisibleIn(decor))
                }
                fun heading(text: String, role: NativeTypographyRole, mustWrap: Boolean = false) {
                    val view = decor.nativeLocalParagraphs().single { it.getText() == text && ViewCompat.isAccessibilityHeading(it) }
                    reveal(view)
                    assertNativeLocalCompleteText(view, text)
                    val paragraph = requireNotNull(view.currentParagraph)
                    val style = paragraph.paragraphIntrinsics.style
                    assertEquals(role.style.fontSizeSp, style.fontSize.value, 0f)
                    assertEquals(role.style.lineHeightSp, style.lineHeight.value, 0f)
                    assertEquals(role.style.fontWeight, requireNotNull(style.fontWeight).weight)
                    assertEquals(fontScale, paragraph.paragraphIntrinsics.density.fontScale, 0f)
                    assertFalse(text, paragraph.didExceedMaxLines)
                    assertTrue(text, paragraph.lineCount > 0)
                    repeat(paragraph.lineCount) { line ->
                        assertFalse(text, paragraph.isLineEllipsized(line))
                        assertTrue(text, paragraph.getLineBottom(line) <= view.height + 0.5f)
                        assertTrue(text, paragraph.getLineRight(line) <= view.width + 0.5f)
                    }
                    assertEquals(text.length, paragraph.getLineEnd(paragraph.lineCount - 1, visibleEnd = true))
                    if (mustWrap) assertTrue(text, paragraph.lineCount > 1)
                }
                fun button(text: String): View {
                    val view = decor.nativeLocalActions().single { it.nativeLocalLabel() == text }
                    reveal(view)
                    assertNativeLocalCompleteText(view.nativeLocalParagraphs().single { it.getText() == text }, text)
                    return view
                }
                fun click(text: String) {
                    val view = button(text)
                    assertTrue(text, view.isEnabled)
                    assertTrue(text, view.performClick())
                    fixture.advanceFrame()
                    if (sheet.isShowing) fixture.layout(decor)
                }

                heading(packageName, NativeTypographyRole.TITLE_MEDIUM, mustWrap = fontScale == 2f)
                if (!cancelWhileReading) fixture.capture(decor, "sharing-package-heading-320x640-${fontScale.toInt()}x")
                heading("Folder or app data", NativeTypographyRole.TITLE_SMALL)
                assertFalse(button("Review sharing").isEnabled)
                assertTrue(button("Cancel").isEnabled)
                click("Choose: Browser settings")
                click("Choose: Collaborators")
                click("Choose: ${action.title}")
                click("Review sharing")
                settle("Pending review") { reads == 1 }
                assertFalse(button("Review sharing").isEnabled)
                assertFalse(decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" })
                val cancel = button("Cancel")
                assertTrue(cancel.isEnabled)
                if (cancelWhileReading) {
                    assertTrue(cancel.performClick())
                    assertFalse(sheet.acceptsContentActions)
                    assertTrue(releaseRead.complete(Unit))
                    // Drain the read continuation without advancing the exit animation.
                    shadowOf(Looper.getMainLooper()).idle()
                    assertTrue(readJob.isCompleted)
                    assertFalse(readJob.isCancelled)
                    assertTrue(sheet.isShowing)
                    assertFalse(sheet.acceptsContentActions)
                    assertFalse(decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" })
                    settle("Accepted cancel") { !sheet.isShowing && dismissals == 1 }
                    assertEquals(0, saves)
                    return@review
                }
                assertTrue(releaseRead.complete(Unit))
                settle("Completed review") { decor.nativeLocalActions().any { it.nativeLocalLabel() == "Save approval" && it.isEnabled } }
                assertEquals(1, reads)
                heading(action.title, NativeTypographyRole.TITLE_MEDIUM, mustWrap = fontScale == 2f)
                fixture.capture(decor, "sharing-action-heading-320x640-${fontScale.toInt()}x")
                heading("Browser settings", NativeTypographyRole.TITLE_SMALL)
                assertTrue(button("Save approval").isEnabled)
                click("Cancel")
                settle("Cancel") { !sheet.isShowing && dismissals == 1 }
                assertEquals(0, saves)
            }
        }
    }
}
