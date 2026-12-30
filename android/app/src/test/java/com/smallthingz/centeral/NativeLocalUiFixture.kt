package com.smallthingz.centeral

import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Rect
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.core.view.children
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.robolectric.Robolectric
import org.robolectric.RuntimeEnvironment
import org.robolectric.android.controller.ActivityController
import org.robolectric.Shadows.shadowOf
import org.robolectric.shadows.ShadowChoreographer
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeToggleRow
import smallthingz.ui.text.view.ParagraphView
import smallthingz.ui.util.closePreservingPrimaryFailure
import java.io.File
import java.time.Duration
import java.util.concurrent.TimeUnit

internal class NativeLocalUiFixture(
    val width: Int,
    val height: Int,
    fontScale: Float,
    dark: Boolean = false,
    private val useWindowLayout: Boolean = false,
) : AutoCloseable {
    private val previousScale = RuntimeEnvironment.getApplication().resources.configuration.fontScale
    private val paused = ShadowChoreographer.isPaused()
    private val frameDelay = ShadowChoreographer.getFrameDelay()
    private val controller: ActivityController<ComponentActivity>
    val activity: ComponentActivity get() = controller.get()
    val ui: CenteralNativeUi
    private var closed = false

    init {
        var acquired: ActivityController<ComponentActivity>? = null
        try {
            RuntimeEnvironment.setFontScale(fontScale)
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val created = Robolectric.buildActivity(ComponentActivity::class.java)
            acquired = created
            controller = created.setup().visible()
            ui = CenteralNativeUi(activity, dark)
        } catch (failure: Throwable) {
            // use {} cannot close a fixture whose constructor failed.
            closePreservingPrimaryFailure(failure) { acquired?.close() }
            restoreSettings(failure)
            throw failure
        }
    }

    fun mount(root: View) {
        activity.setContentView(root)
        ui.bindWindow(root)
        if (!useWindowLayout) layout(activity.window.decorView)
        advanceFrame()
    }

    fun layout(root: View) {
        root.forceLayout()
        root.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
        root.layout(0, 0, width, height)
    }

    fun advanceFrame() = shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)

    fun capture(root: View, name: String) {
        val directory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() } ?: return
        val path = File(directory, "$name.png").also { it.parentFile.mkdirs() }.toPath()
        val bitmap = Bitmap.createBitmap(
            if (useWindowLayout) root.width else width,
            if (useWindowLayout) root.height else height,
            Bitmap.Config.ARGB_8888,
        )
        try {
            root.draw(Canvas(bitmap))
            java.nio.file.Files.newOutputStream(path, java.nio.file.StandardOpenOption.CREATE_NEW,
                java.nio.file.StandardOpenOption.WRITE).use { output ->
                check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, output))
            }
        } finally {
            bitmap.recycle()
        }
    }

    private fun restoreSettings(primary: Throwable?): Throwable? {
        var failure = closePreservingPrimaryFailure(primary) { ShadowChoreographer.setFrameDelay(frameDelay) }
        failure = closePreservingPrimaryFailure(failure) { ShadowChoreographer.setPaused(paused) }
        return closePreservingPrimaryFailure(failure) { RuntimeEnvironment.setFontScale(previousScale) }
    }

    override fun close() {
        if (closed) return
        closed = true
        var failure = closePreservingPrimaryFailure(null, ui::close)
        failure = closePreservingPrimaryFailure(failure) {
            controller.pause().stop().destroy()
            // Drain canceled frame work only after normal activity teardown.
            repeat(3) { advanceFrame() }
        }
        restoreSettings(failure)?.let { throw it }
    }
}

internal fun View.nativeLocalDescendants(): Sequence<View> = sequence {
    yield(this@nativeLocalDescendants)
    if (this@nativeLocalDescendants is ViewGroup) {
        children.forEach { yieldAll(it.nativeLocalDescendants()) }
    }
}

internal fun View.nativeLocalParagraphs(): List<ParagraphView> =
    nativeLocalDescendants().filterIsInstance<ParagraphView>().toList()

internal fun View.nativeLocalActions(): Sequence<View> = nativeLocalDescendants().filter {
    it is NativeMaterialButtonView || it is NativeToggleRow
}

internal fun View.nativeLocalLabel(): String? = when (this) {
    is NativeMaterialButtonView -> label.getText()
    is NativeToggleRow -> nativeLocalParagraphs().firstOrNull()?.getText()
    is ParagraphView -> getText()
    else -> null
}

internal fun View.nativeLocalBounds(): Rect {
    val coordinates = IntArray(2)
    getLocationOnScreen(coordinates)
    return Rect(coordinates[0], coordinates[1], coordinates[0] + width, coordinates[1] + height)
}

internal fun View.nativeLocalFullyVisibleIn(viewport: View): Boolean {
    val bounds = nativeLocalBounds()
    if (bounds.isEmpty || !viewport.nativeLocalBounds().contains(bounds)) return false
    val visible = Rect()
    if (!getGlobalVisibleRect(visible)) return false
    // Android global-visible coordinates are relative to the root view, whereas
    // nativeLocalBounds() is in screen coordinates. Convert the nominal box to
    // the same root coordinates, then require containment, not pixel equality.
    // getGlobalVisibleRect rounds transformed edges outward (a fully visible
    // 220px QR can report 222px), but a clipped edge must still fail.
    val rootOnScreen = IntArray(2)
    rootView.getLocationOnScreen(rootOnScreen)
    val nominalGlobal = Rect(bounds).apply { offset(-rootOnScreen[0], -rootOnScreen[1]) }
    return visible.contains(nominalGlobal)
}

internal fun assertNativeLocalCompleteText(label: ParagraphView, expected: String) {
    assertEquals(expected, label.getText())
    assertNativeLocalCompleteTextLayout(label, expected)
}

internal fun assertNativeLocalCompleteTextLayout(label: ParagraphView, expected: String) {
    val paragraph = label.createOriginalSemanticsParagraph()
        ?: throw AssertionError("No native semantics layout for $expected")
    assertTrue(expected, paragraph.lineCount > 0 && !paragraph.didExceedMaxLines && paragraph.height <= label.height)
    var covered = 0
    repeat(paragraph.lineCount) { line ->
        val start = paragraph.getLineStart(line)
        val end = paragraph.getLineEnd(line)
        val visibleEnd = paragraph.getLineEnd(line, visibleEnd = true)
        assertEquals(expected, covered, start)
        assertTrue(expected, visibleEnd in start..end && end <= expected.length)
        assertTrue(expected, expected.substring(visibleEnd, end).all(Char::isWhitespace))
        assertTrue(expected, !paragraph.isLineEllipsized(line))
        assertTrue(expected, paragraph.getLineLeft(line) >= -0.5f && paragraph.getLineRight(line) <= label.width + 0.5f)
        assertTrue(expected, paragraph.getLineTop(line) >= -0.5f && paragraph.getLineBottom(line) <= label.height + 0.5f)
        covered = end
    }
    assertEquals(expected, expected.length, covered)
}
