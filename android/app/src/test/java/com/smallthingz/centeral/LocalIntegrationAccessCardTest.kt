package com.smallthingz.centeral

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.mutableStateOf
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.text.TextLayoutResult
import androidx.compose.ui.unit.Density
import androidx.compose.ui.unit.dp
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowChoreographer
import java.io.File
import java.time.Duration
import java.util.concurrent.TimeUnit

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w360dp-h480dp-port-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class LocalIntegrationAccessCardTest {
    private val principal = LocalPackagePrincipal("test.summary", 12345, setOf("a".repeat(64)))
    private fun grant() = LocalIntegrationGrant(principal, "b".repeat(64), 1, false, emptySet(), emptyList())
    private fun entry(policy: LocalIntegrationGrant = grant()) = LocalGrantEntry(policy, false, "c".repeat(64))

    @Test
    fun installedIdentityWarningKeepsFullCardPrecedenceAndReviewReachable() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val paused = ShadowChoreographer.isPaused()
        val delay = ShadowChoreographer.getFrameDelay()
        val dark = mutableStateOf(false)
        val scale = mutableStateOf(1f)
        val replacement = principal.copy(signerSha256 = setOf("d".repeat(64)))
        fun catalog(saved: LocalGrantEntry? = entry(), installed: LocalPackagePrincipal? = replacement,
            request: LocalAccessRequest? = null, labelAvailable: Boolean = true): LocalAccessCatalog {
            val binding = LocalAccessCatalogBinding(grant().accountId, 1, listOf(principal.packageName))
            return loadLocalAccessCatalog(binding,
                { LocalPermissionState(2, listOfNotNull(saved), listOfNotNull(request)) }, { installed })
                .copy(installedLabels = if (installed != null && labelAvailable)
                    mapOf(principal.packageName to LocalInstalledAppLabel(installed, "Test application")) else emptyMap())
        }
        val value = mutableStateOf(catalog())
        val enabled = mutableStateOf(true)
        var reviews = 0
        var sharingReviews = 0
        var renderedScale = 0f
        var renderedDark = false
        var host: ComposeView? = null
        var primary: Throwable? = null
        fun roots(view: View): List<ViewRootForTest> = buildList {
            fun visit(current: View) {
                if (current is ViewRootForTest) add(current)
                if (current is ViewGroup) repeat(current.childCount) { visit(current.getChildAt(it)) }
            }
            visit(view)
        }
        fun nodes(): List<SemanticsNode> = buildList {
            fun visit(node: SemanticsNode) { add(node); node.children.forEach(::visit) }
            roots(controller.get().window.decorView).forEach { visit(it.semanticsOwner.rootSemanticsNode) }
        }
        fun texts() = nodes().filter { it.config.contains(SemanticsProperties.Text) }
        fun labels() = texts().flatMap { it.config[SemanticsProperties.Text].map { text -> text.text } }
        fun frame(expected: String, ready: () -> Boolean = { true }) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            var lastGeometry: List<List<Int>>? = null
            do {
                androidx.compose.runtime.snapshots.Snapshot.sendApplyNotifications()
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                val decor = controller.get().window.decorView
                roots(decor).forEach { root -> generateSequence(root.view) { it.parent as? View }.forEach { it.forceLayout() } }
                decor.measure(View.MeasureSpec.makeMeasureSpec(360, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(480, View.MeasureSpec.EXACTLY))
                decor.layout(0, 0, 360, 480)
                roots(decor).forEach { it.measureAndLayoutForTest() }
                val views = roots(decor).flatMap { root -> generateSequence(root.view) { it.parent as? View }.toList() }
                val geometry = views.map { listOf(it.left, it.top, it.width, it.height, it.measuredWidth, it.measuredHeight) }
                val settled = views.isNotEmpty() && views.all { !it.isLayoutRequested && it.width > 0 && it.height > 0 &&
                    it.width == it.measuredWidth && it.height == it.measuredHeight }
                if (settled && geometry == lastGeometry && expected in labels() &&
                    renderedScale == scale.value && renderedDark == dark.value && ready()) return
                lastGeometry = geometry
                Thread.sleep(2)
            } while (System.nanoTime() < deadline)
            fail("Full permission card did not settle: $expected; labels=${labels()}")
        }
        fun action(label: String) = nodes().single {
            it.config.contains(SemanticsActions.OnClick) && it.config.contains(SemanticsProperties.Text) &&
                it.config[SemanticsProperties.Text].any { text -> text.text == label }
        }
        fun scrollNode() = nodes().single { it.config.contains(SemanticsActions.ScrollBy) &&
            it.config.contains(SemanticsProperties.VerticalScrollAxisRange) }
        fun scrollBy(delta: Float, expected: String) {
            val scrolling = scrollNode()
            val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
            val destination = java.lang.Math.round((range.value() + delta).coerceIn(0f, range.maxValue())).toFloat()
            assertTrue(requireNotNull(scrolling.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
            // ScrollBy completes asynchronously; do not capture or dispatch the next action early.
            frame(expected) { scrollNode().config[SemanticsProperties.VerticalScrollAxisRange].value() == destination }
        }
        fun clickVisible(label: String, expected: String) {
            val client = roots(controller.get().window.decorView).single().view
            fun visible(): Boolean {
                val target = action(label)
                val viewport = scrollNode().boundsInRoot
                val touch = target.touchBoundsInRoot
                return target.positionInRoot.y >= viewport.top &&
                    target.positionInRoot.y + target.size.height <= viewport.bottom &&
                    target.positionInRoot.x >= viewport.left &&
                    target.positionInRoot.x + target.size.width <= viewport.right &&
                    touch.left >= maxOf(0f, viewport.left) && touch.right <= minOf(client.width.toFloat(), viewport.right) &&
                    touch.top >= maxOf(0f, viewport.top) && touch.bottom <= minOf(client.height.toFloat(), viewport.bottom)
            }
            repeat(20) {
                if (!visible()) {
                    scrollBy(80f, expected)
                }
            }
            assertTrue("$label must remain scroll-reachable", visible())
            val target = action(label)
            assertFalse(target.config.contains(SemanticsProperties.Disabled))
            assertTrue(target.touchBoundsInRoot.width >= 48f && target.touchBoundsInRoot.height >= 48f)
            assertTrue(requireNotNull(target.config[SemanticsActions.OnClick].action).invoke())
        }
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val activity = controller.setup().visible().get()
            host = ComposeView(activity).also { view ->
                activity.setContentView(view)
                view.setContent {
                    CompositionLocalProvider(LocalDensity provides Density(1f, scale.value)) {
                        SideEffect { renderedScale = scale.value; renderedDark = dark.value }
                        CenteralTheme(if (dark.value) ThemeMode.Dark else ThemeMode.Light) {
                            val current = value.value
                            val saved = current.permissions.entries.singleOrNull()
                            val requested = current.permissions.requests.singleOrNull()
                            val installed = principal.packageName in current.installedPackages
                            androidx.compose.foundation.layout.Column(Modifier
                                .verticalScroll(androidx.compose.foundation.rememberScrollState()).padding(12.dp)) {
                                LocalIntegrationAccessCard("Test application", principal.packageName, saved, requested,
                                    current.installedLabels[principal.packageName]?.principal?.takeIf { installed }, installed,
                                    reviewEnabled = enabled.value && (saved != null || installed),
                                    sharingEnabled = enabled.value && saved?.pending != true && installed,
                                    onReview = { reviews++ }, onSharing = { sharingReviews++ })
                            }
                        }
                    }
                }
            }
            val warning = "Installed package identity needs review"
            for (night in listOf(false, true)) for (font in listOf(1f, 2f)) {
                dark.value = night; scale.value = font
                value.value = catalog()
                assertTrue(value.value.permissions.requests.isEmpty())
                assertTrue(principal.packageName in value.value.installedPackages)
                frame(warning)
                assertFalse(labels().contains("Local permissions saved"))
                assertFalse(labels().contains("Saved capabilities"))
                assertTrue(labels().contains("Application ID: ${principal.packageName}"))
                // Reset only the owned scrolling fixture before inspecting the warning itself.
                scrollBy(-10000f, warning)
                val text = texts().single { it.config[SemanticsProperties.Text].any { t -> t.text == warning } }
                val client = roots(activity.window.decorView).single().view
                assertTrue(text.positionInRoot.x >= 0 && text.positionInRoot.y >= 0)
                assertTrue(text.positionInRoot.x + text.size.width <= client.width)
                assertTrue(text.positionInRoot.y + text.size.height <= client.height)
                val layouts = mutableListOf<TextLayoutResult>()
                assertTrue(requireNotNull(text.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                assertTrue(layouts.isNotEmpty())
                // Retain owned failure evidence while checking complete text and visible lines.
                val expectedTexts = text.config[SemanticsProperties.Text].map { it.text }
                val completeLayout = layouts.size == expectedTexts.size &&
                    layouts.zip(expectedTexts).all { (layout, expected) -> completeTextLayout(layout, text, expected) }
                val diagnosticFailure = if (!completeLayout) runCatching {
                    val geometry = buildString {
                        append("theme=$night; requestedScale=$font; renderedScale=$renderedScale; renderedDark=$renderedDark; ")
                        append("client=${client.width}x${client.height}; decor=${activity.window.decorView.width}x${activity.window.decorView.height}; ")
                        append("nodeId=${text.id}; position=${text.positionInRoot}; size=${text.size}; bounds=${text.boundsInRoot}; ")
                        layouts.forEachIndexed { index, layout ->
                            append("layout$index[text=${layout.layoutInput.text.text}; size=${layout.size}; ")
                            append("constraints=${layout.layoutInput.constraints}; density=${layout.layoutInput.density}; style=${layout.layoutInput.style}; ")
                            append("paragraph=${layout.multiParagraph.width}x${layout.multiParagraph.height}; ")
                            append("overflowWidth=${layout.didOverflowWidth}; overflowHeight=${layout.didOverflowHeight}; ")
                            append("exceededMaxLines=${layout.multiParagraph.didExceedMaxLines}; lines=${layout.lineCount}; ")
                            for (line in 0 until layout.lineCount) {
                                append("line$line[start=${layout.getLineStart(line)}, end=${layout.getLineEnd(line)}, ")
                                append("visibleEnd=${layout.getLineEnd(line, visibleEnd = true)}, ellipsis=${layout.isLineEllipsized(line)}, ")
                                append("left=${layout.getLineLeft(line)}, right=${layout.getLineRight(line)}, top=${layout.getLineTop(line)}, bottom=${layout.getLineBottom(line)}]; ")
                            }
                            append("] ")
                        }
                    }
                    println("Owned integration text overflow: $geometry")
                    System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                        val prefix = "local-identity-warning-${if (night) "dark" else "light"}-360x480-${font.toInt()}x-overflow"
                        val folder = File(directory).also { it.mkdirs() }
                        java.nio.file.Files.writeString(File(folder, "$prefix.txt").toPath(), geometry,
                            java.nio.file.StandardOpenOption.CREATE_NEW, java.nio.file.StandardOpenOption.WRITE)
                        val bitmap = Bitmap.createBitmap(360, 480, Bitmap.Config.ARGB_8888)
                        try {
                            activity.window.decorView.draw(Canvas(bitmap))
                            java.nio.file.Files.newOutputStream(File(folder, "$prefix.png").toPath(),
                                java.nio.file.StandardOpenOption.CREATE_NEW, java.nio.file.StandardOpenOption.WRITE).use {
                                check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it))
                            }
                        } finally { bitmap.recycle() }
                    }
                }.exceptionOrNull() else null
                try { assertTrue("Complete text and visible lines must fit the unclipped node", completeLayout) }
                catch (failure: Throwable) {
                    diagnosticFailure?.let { failure.addSuppressed(it) }
                    throw failure
                }
                System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                    val file = File(directory, "local-identity-warning-${if (night) "dark" else "light"}-360x480-${font.toInt()}x.png")
                    file.parentFile.mkdirs(); check(!file.exists())
                    val bitmap = Bitmap.createBitmap(360, 480, Bitmap.Config.ARGB_8888)
                    try {
                        activity.window.decorView.draw(Canvas(bitmap))
                        file.outputStream().use { check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it)) }
                    } finally { bitmap.recycle() }
                }
                val before = reviews; clickVisible("Review permissions", warning); assertEquals(before + 1, reviews)
                val sharingBefore = sharingReviews
                clickVisible("Approve one sharing change", warning); assertEquals(sharingBefore + 1, sharingReviews)
            }
            value.value = catalog(entry().copy(pending = true))
            frame("Permission change needs reconciliation") {
                "Approve one sharing change" !in labels()
            }
            assertFalse(labels().contains(warning)); assertFalse(labels().contains("Saved capabilities"))
            assertFalse(labels().contains("Approve one sharing change"))
            val beforeReconciliationReview = reviews
            clickVisible("Review permissions", "Permission change needs reconciliation")
            assertEquals(beforeReconciliationReview + 1, reviews)
            value.value = catalog(entry(grant().copy(revoked = true)), installed = principal)
            frame("App access revoked")
            assertFalse(labels().contains(warning)); assertFalse(labels().contains("Saved capabilities"))
            assertFalse(action("Approve one sharing change").config.contains(SemanticsProperties.Disabled))
            value.value = catalog(installed = principal)
            frame("Saved capabilities")
            assertTrue(labels().contains("No capabilities saved")); assertFalse(labels().contains(warning))
            val catalogWarning = "Centeral could not verify this app at the last refresh. Use Refresh to check again. Saved permissions can still be reviewed."
            dark.value = true; scale.value = 2f
            value.value = catalog(installed = null)
            frame(catalogWarning) { "Approve one sharing change" !in labels() }
            assertFalse(labels().contains(warning)); assertFalse(labels().contains("Saved capabilities"))
            assertFalse(labels().contains("Approve one sharing change"))
            // Inspect the changed unavailable state, not the different identity-warning captures above.
            scrollBy(-10000f, catalogWarning)
            fun catalogWarningNode() = texts().single {
                it.config[SemanticsProperties.Text].any { text -> text.text == catalogWarning }
            }
            val beforeScroll = catalogWarningNode()
            scrollBy(beforeScroll.positionInRoot.y - scrollNode().boundsInRoot.top, catalogWarning)
            val catalogText = catalogWarningNode()
            val catalogViewport = scrollNode().boundsInRoot
            val catalogClient = roots(activity.window.decorView).single().view
            assertTrue(catalogText.positionInRoot.x >= maxOf(0f, catalogViewport.left))
            assertTrue(catalogText.positionInRoot.y >= maxOf(0f, catalogViewport.top))
            assertTrue(catalogText.positionInRoot.x + catalogText.size.width <= minOf(catalogClient.width.toFloat(), catalogViewport.right))
            assertTrue(catalogText.positionInRoot.y + catalogText.size.height <= minOf(catalogClient.height.toFloat(), catalogViewport.bottom))
            val catalogLayouts = mutableListOf<TextLayoutResult>()
            assertTrue(requireNotNull(catalogText.config[SemanticsActions.GetTextLayoutResult].action).invoke(catalogLayouts))
            assertTrue("The complete last-refresh message must remain visible without ellipsis or clipped lines",
                catalogLayouts.size == 1 && completeTextLayout(catalogLayouts.single(), catalogText, catalogWarning))
            assertFalse(action("Review permissions").config.contains(SemanticsProperties.Disabled))
            System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                val file = File(directory, "local-catalog-unverified-dark-360x480-2x.png")
                file.parentFile.mkdirs(); check(!file.exists())
                val bitmap = Bitmap.createBitmap(360, 480, Bitmap.Config.ARGB_8888)
                try {
                    activity.window.decorView.draw(Canvas(bitmap))
                    file.outputStream().use { check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it)) }
                } finally { bitmap.recycle() }
            }
            val beforeUnavailableReview = reviews
            clickVisible("Review permissions", catalogWarning)
            assertEquals(beforeUnavailableReview + 1, reviews)
            value.value = catalog(saved = null, installed = null,
                request = LocalAccessRequest(principal, grant().accountId, "list_resources"))
            frame("This app is unavailable on this device. Refresh after it becomes available.") {
                "Approve one sharing change" !in labels()
            }
            assertTrue(labels().contains("Local access request needs review"))
            assertTrue(action("Review permissions").config.contains(SemanticsProperties.Disabled))
            assertFalse(labels().contains("Approve one sharing change"))
            value.value = catalog(installed = principal, labelAvailable = false)
            frame("Local permissions saved") {
                catalogWarning !in labels()
            }
            assertFalse(labels().contains(warning)); assertFalse(labels().contains("Saved capabilities"))
            assertFalse(action("Approve one sharing change").config.contains(SemanticsProperties.Disabled))
            value.value = catalog(saved = null, installed = principal)
            frame("No local permissions saved")
            assertFalse(labels().contains(warning))
            value.value = catalog(installed = principal,
                request = LocalAccessRequest(replacement, grant().accountId, "list_resources"))
            frame(warning)
            assertFalse(labels().contains("Saved capabilities"))
            val sharingBeforeBusy = action("Approve one sharing change")
            val sharingIdBeforeBusy = sharingBeforeBusy.id
            val sharingSizeBeforeBusy = sharingBeforeBusy.size
            enabled.value = false
            frame(warning) {
                action("Review permissions").config.contains(SemanticsProperties.Disabled) &&
                    action("Approve one sharing change").config.contains(SemanticsProperties.Disabled)
            }
            assertTrue(action("Review permissions").config.contains(SemanticsProperties.Disabled))
            assertTrue(action("Approve one sharing change").config.contains(SemanticsProperties.Disabled))
            assertEquals("Transient disablement retains the sharing action", sharingIdBeforeBusy,
                action("Approve one sharing change").id)
            assertEquals("Transient disablement preserves action size", sharingSizeBeforeBusy,
                action("Approve one sharing change").size)
        } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            val failures = mutableListOf<Throwable>()
            fun cleanup(action: () -> Unit) { runCatching(action).exceptionOrNull()?.let(failures::add) }
            cleanup { host?.disposeComposition() }
            cleanup { controller.pause().stop().destroy() }
            cleanup { ShadowChoreographer.setFrameDelay(delay) }
            cleanup { ShadowChoreographer.setPaused(paused) }
            if (primary != null) failures.forEach { primary!!.addSuppressed(it) }
            else if (failures.isNotEmpty()) throw failures.first().also { first -> failures.drop(1).forEach(first::addSuppressed) }
        }
    }
    // Paragraph allocation can be wider than the text node. Check visible lines
    // and complete logical text coverage against the actual, unclipped node.
    private fun completeTextLayout(layout: TextLayoutResult, node: SemanticsNode, expected: String): Boolean {
        if (layout.layoutInput.text.text != expected || layout.lineCount <= 0 ||
            layout.didOverflowHeight || layout.multiParagraph.didExceedMaxLines ||
            layout.size.width <= 0 || layout.size.height <= 0 ||
            layout.size.width > node.size.width || layout.size.height > node.size.height) return false
        var covered = 0
        for (line in 0 until layout.lineCount) {
            val start = layout.getLineStart(line)
            val end = layout.getLineEnd(line)
            val visibleEnd = layout.getLineEnd(line, visibleEnd = true)
            if (start != covered || end < start || end > expected.length ||
                visibleEnd < start || visibleEnd > end || layout.isLineEllipsized(line) ||
                !expected.substring(visibleEnd, end).all { it.isWhitespace() }) return false
            if (layout.getLineLeft(line) < 0f || layout.getLineRight(line) > layout.size.width.toFloat() ||
                layout.getLineTop(line) < 0f || layout.getLineBottom(line) > layout.size.height.toFloat()) return false
            covered = end
        }
        return covered == expected.length
    }

}
