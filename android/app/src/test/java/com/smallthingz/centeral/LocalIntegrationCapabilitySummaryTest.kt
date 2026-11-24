package com.smallthingz.centeral

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.compose.foundation.layout.padding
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
class LocalIntegrationCapabilitySummaryTest {
    private val principal = LocalPackagePrincipal("test.summary", 12345, setOf("a".repeat(64)))
    private fun grant() = LocalIntegrationGrant(principal, "b".repeat(64), 1, false, emptySet(), emptyList())
    private fun entry(policy: LocalIntegrationGrant = grant()) = LocalGrantEntry(policy, false, "c".repeat(64))
    private fun summary(policy: LocalIntegrationGrant) = requireNotNull(localSavedCapabilitySummary(entry(policy), null, principal))

    @Test
    fun pendingRevokedAndUnverifiedIdentityKeepExistingStatusPresentation() {
        val saved = entry()
        assertNull(localSavedCapabilitySummary(null, null, principal))
        assertNull(localSavedCapabilitySummary(saved.copy(pending = true), null, principal))
        assertNull(localSavedCapabilitySummary(entry(grant().copy(revoked = true)), null, principal))
        assertNull(localSavedCapabilitySummary(saved, null, null))
        val replacement = principal.copy(signerSha256 = setOf("d".repeat(64)))
        assertNull(localSavedCapabilitySummary(saved, null, replacement))
        assertNull(localSavedCapabilitySummary(saved,
            LocalAccessRequest(replacement, grant().accountId, "list_resources"), principal))
        assertNotNull(localSavedCapabilitySummary(saved,
            LocalAccessRequest(principal, grant().accountId, "list_resources"), principal))
    }

    @Test
    fun savedRightsAreExplicitWithoutLeakingResourceIdentifiersOrImplyingNetworkBreadth() {
        val secretResource = "private/" + "x".repeat(900)
        val rights = listOf(
            LocalResourceGrant(secretResource, "e".repeat(64), true, false, false),
            LocalResourceGrant("other", "f".repeat(64), true, true, true),
        )
        val rule = LocalConnectionRule(LocalConnectionTarget("account", publicKey = "1".repeat(64)),
            setOf("ssh"), emptySet(), false, true)
        val result = summary(grant().copy(resources = rights,
            scopes = setOf(LocalIntegrationScope.UseConnections), connectionRules = listOf(rule)))
        assertEquals(listOf("Resources: 2 read · 1 write · 1 share", "Use connections", "1 saved connection rule"), result.visibleItems)
        assertEquals(0, result.remainingItems)
        assertFalse(result.visibleItems.joinToString().contains(secretResource))
    }

    @Test
    fun summaryIsBoundedAndCountsEveryOmittedSavedItem() {
        assertEquals(LocalSavedCapabilitySummary(emptyList(), 0), summary(grant()))
        assertEquals(listOf(LocalIntegrationScope.ManagedSyncRequests.title),
            summary(grant().copy(scopes = setOf(LocalIntegrationScope.ManagedSyncRequests))).visibleItems)
        val target = LocalConnectionTarget("account", publicKey = "1".repeat(64))
        val all = grant().copy(scopes = LocalIntegrationScope.entries.reversed().toSet(),
            connectionRules = listOf(LocalConnectionRule(target, setOf("ssh"), emptySet(), false, true)),
            publicationRules = listOf(LocalPublicationRule("shell", "tcp", "127.0.0.1", 2222, listOf(target))),
            sharingApprovals = listOf(LocalSharingApproval("group-a", "revision-1", LocalSharingAction.Share,
                listOf(LocalSharingResource("resource-a", "e".repeat(64))))))
        val result = summary(all)
        assertEquals(LocalIntegrationScope.entries.take(3).map { it.title }, result.visibleItems)
        // Every scope and all three restricted-rule categories remain represented in the review count.
        assertEquals(LocalIntegrationScope.entries.size + 3 - 3, result.remainingItems)
        assertEquals(listOf("1 saved connection rule", "1 saved publication rule", "1 saved one-change sharing approval"),
            summary(all.copy(scopes = emptySet())).visibleItems)
    }

    @Test
    fun savedCapabilitiesWrapAtCompactSizeAndRemainReadOnlyAtLargeText() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val paused = ShadowChoreographer.isPaused()
        val delay = ShadowChoreographer.getFrameDelay()
        val dark = mutableStateOf(false)
        val scale = mutableStateOf(1f)
        val value = mutableStateOf(summary(grant().copy(scopes = LocalIntegrationScope.entries.toSet())))
        var renderedScale = 0f
        var renderedDark = false
        var host: ComposeView? = null
        val composition = OwnedComposeFixture(controller.get(), "SavedCapabilitySummary")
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
        fun frame(expected: String) {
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
                    renderedScale == scale.value && renderedDark == dark.value) return
                lastGeometry = geometry
                Thread.sleep(2)
            } while (System.nanoTime() < deadline)
            val decor = controller.get().window.decorView
            val views = roots(decor).flatMap { root -> generateSequence(root.view) { it.parent as? View }.toList() }
            val diagnostic = "expected=$expected; labels=${labels()}; " +
                "requestedScale=${scale.value}, renderedScale=$renderedScale; " +
                "requestedDark=${dark.value}, renderedDark=$renderedDark; ${composition.diagnostics()}; " +
                "views=${views.map { view -> listOf(view.javaClass.simpleName, view.width, view.height,
                    view.measuredWidth, view.measuredHeight, view.isLayoutRequested) }}"
            val failure = AssertionError("Saved capability presentation did not settle: $diagnostic")
            runCatching {
                System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                    val prefix = "local-saved-capabilities-${if (dark.value) "dark" else "light"}-360x480-${scale.value.toInt()}x-unsettled"
                    java.nio.file.Files.writeString(File(directory, "$prefix.txt").toPath(), diagnostic,
                        java.nio.file.StandardOpenOption.CREATE_NEW)
                    val bitmap = Bitmap.createBitmap(360, 480, Bitmap.Config.ARGB_8888)
                    try {
                        decor.draw(Canvas(bitmap))
                        java.nio.file.Files.newOutputStream(File(directory, "$prefix.png").toPath(),
                            java.nio.file.StandardOpenOption.CREATE_NEW).use {
                            check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it))
                        }
                    } finally { bitmap.recycle() }
                }
            }.exceptionOrNull()?.let(failure::addSuppressed)
            throw failure
        }
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val activity = controller.setup().visible().get()
            host = ComposeView(activity).also { view ->
                composition.install(view)
                activity.setContentView(view)
                view.setContent {
                    CompositionLocalProvider(LocalDensity provides Density(1f, scale.value)) {
                        SideEffect { renderedScale = scale.value; renderedDark = dark.value }
                        CenteralTheme(if (dark.value) ThemeMode.Dark else ThemeMode.Light) {
                            Surface(color = MaterialTheme.colorScheme.surfaceContainerLow) {
                                androidx.compose.foundation.layout.Box(Modifier.padding(12.dp)) { LocalSavedCapabilities(value.value) }
                            }
                        }
                    }
                }
            }
            for (night in listOf(false, true)) for (font in listOf(1f, 2f)) {
                dark.value = night; scale.value = font
                frame("${value.value.remainingItems} more saved items · Review permissions")
                assertEquals(listOf("Saved capabilities") + value.value.visibleItems +
                    "${value.value.remainingItems} more saved items · Review permissions", labels())
                assertTrue(nodes().none { it.config.contains(SemanticsActions.OnClick) })
                val client = roots(activity.window.decorView).single().view
                assertTrue(client.width > 0 && client.height > 0)
                texts().forEach { node ->
                    assertTrue(node.size.width > 0 && node.size.height > 0)
                    assertTrue(node.positionInRoot.x >= 0 && node.positionInRoot.y >= 0)
                    assertTrue(node.positionInRoot.x + node.size.width <= client.width)
                    assertTrue(node.positionInRoot.y + node.size.height <= client.height)
                    val layouts = mutableListOf<TextLayoutResult>()
                    assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                    assertTrue(layouts.isNotEmpty())
                    // Retain owned failure evidence while checking complete text and visible lines.
                    val expectedTexts = node.config[SemanticsProperties.Text].map { it.text }
                    val completeLayout = layouts.size == expectedTexts.size &&
                        layouts.zip(expectedTexts).all { (layout, expected) -> completeTextLayout(layout, node, expected) }
                    val diagnosticFailure = if (!completeLayout) runCatching {
                        val geometry = buildString {
                            append("theme=$night; requestedScale=$font; renderedScale=$renderedScale; renderedDark=$renderedDark; ")
                            append("client=${client.width}x${client.height}; decor=${activity.window.decorView.width}x${activity.window.decorView.height}; ")
                            append("nodeId=${node.id}; position=${node.positionInRoot}; size=${node.size}; bounds=${node.boundsInRoot}; ")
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
                            val prefix = "local-saved-capabilities-${if (night) "dark" else "light"}-360x480-${font.toInt()}x-overflow"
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
                }
                System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                    val file = File(directory, "local-saved-capabilities-${if (night) "dark" else "light"}-360x480-${font.toInt()}x.png")
                    requireNotNull(file.parentFile).mkdirs(); check(!file.exists())
                    val bitmap = Bitmap.createBitmap(360, 480, Bitmap.Config.ARGB_8888)
                    try {
                        activity.window.decorView.draw(Canvas(bitmap))
                        file.outputStream().use { check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it)) }
                    } finally { bitmap.recycle() }
                }
            }
            value.value = summary(grant().copy(scopes = LocalIntegrationScope.entries.take(4).toSet()))
            frame("1 more saved item · Review permissions")
            assertFalse(labels().contains("1 more saved items · Review permissions"))
            value.value = summary(grant())
            frame("No capabilities saved")
            assertEquals(listOf("Saved capabilities", "No capabilities saved"), labels())
        } catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            val failures = mutableListOf<Throwable>()
            fun cleanup(action: () -> Unit) { runCatching(action).exceptionOrNull()?.let(failures::add) }
            cleanup { host?.disposeComposition() }
            cleanup { controller.pause().stop().destroy() }
            cleanup { composition.close() }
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
