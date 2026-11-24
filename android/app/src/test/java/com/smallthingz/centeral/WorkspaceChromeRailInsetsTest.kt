package com.smallthingz.centeral

import android.app.Application
import android.graphics.Insets
import android.os.Looper
import android.view.DisplayCutout
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets as PlatformWindowInsets
import androidx.activity.ComponentActivity
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.systemBars
import androidx.compose.foundation.layout.statusBars
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.text.TextLayoutResult
import androidx.compose.ui.unit.Density
import androidx.core.view.WindowCompat
import com.smallthingz.centeral.transfer.LocalSharedFileActivity
import com.smallthingz.centeral.transfer.OwnedTransferRuntimeFixture
import com.smallthingz.centeral.transfer.SharedFileActivity
import com.smallthingz.centeral.transfer.SharedFileInbox
import com.smallthingz.centeral.transfer.SharedFileLoggedOutNotice
import com.smallthingz.centeral.transfer.SharedFileReviewHost
import com.smallthingz.centeral.transfer.SharedFileSource
import com.smallthingz.centeral.transfer.TransferAccountTransition
import java.time.Duration
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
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

/** Actual WorkspaceChrome layout and semantic actions with modeled platform system bars. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w900dp-h412dp-land-mdpi")
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class WorkspaceChromeRailInsetsTest {
    @Test
    @Config(qualifiers = "w360dp-h640dp-port-mdpi")
    fun accountWorkspaceConsumesTopInsetOnceAcrossNoticesAndHeader() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val compose = OwnedComposeFixture(controller.get(), "WorkspaceChrome account notices")
        val transfer = OwnedTransferRuntimeFixture(RuntimeEnvironment.getApplication())
        var share: SharedFileActivity? = null
        var host: ComposeView? = null
        var primaryFailure: Throwable? = null
        val loggedOut = mutableStateOf(false)
        val cleanup = mutableStateOf(false)
        val observedTop = AtomicReference(-1)
        var currentTop: (() -> Int)? = null
        fun diagnostics() = "observedTop=${observedTop.get()},currentTop=${currentTop?.invoke()}; ${compose.diagnostics()}"
        val wasPaused = ShadowChoreographer.isPaused()
        val frameDelay = ShadowChoreographer.getFrameDelay()
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val activity = controller.setup().visible().get()
            WindowCompat.setDecorFitsSystemWindows(activity.window, false)
            transfer.acquire()
            val inbox = SharedFileInbox()
            val owner = inbox.createOwner(activity.taskId)
            val ownedShare = SharedFileActivity(activity, owner, null, inbox = inbox).also { share = it }
            val draft = inbox.receive(owner, SharedFileSource(android.net.Uri.parse("content://owned.test/file")), null)
            val ownedHost = ComposeView(activity).also { host = it; compose.install(it) }
            activity.setContentView(ownedHost)
            ownedHost.setContent {
                val bars = WindowInsets.statusBars
                val density = LocalDensity.current
                val statusTop = bars.getTop(density)
                SideEffect { observedTop.set(statusTop); currentTop = { bars.getTop(density) } }
                CompositionLocalProvider(LocalSharedFileActivity provides ownedShare) {
                    AccountWorkspaceColumn {
                        if (loggedOut.value) SharedFileLoggedOutNotice()
                        ConnectionCleanupNotice(TransferAccountTransition(null, null, cleanupPending = cleanup.value)) {}
                        if (!loggedOut.value) {
                            SharedFileReviewHost("a".repeat(64), 1, true, { "Account" }, { "Device" }, {})
                            WorkspaceChrome(MobileTab.Apps, {}, null) { padding -> Box(Modifier.padding(padding)) }
                        }
                    }
                }
            }
            val decor = activity.window.decorView
            fun top(label: String): Float? = roots(decor).singleOrNull()?.let { root ->
                nodes(root, unmerged = true).singleOrNull { hasText(it, label) }?.boundsInRoot?.top
            }
            fun checkScene(vararg labels: String) {
                fun setTop(pixels: Int) {
                    val bars = PlatformWindowInsets.Type.statusBars()
                    val inset = Insets.of(0, pixels, 0, 0)
                    decor.dispatchApplyWindowInsets(PlatformWindowInsets.Builder().setInsets(bars, inset)
                        .setInsetsIgnoringVisibility(bars, inset).setVisible(bars, pixels > 0).build())
                }
                setTop(0)
                awaitFrame(decor, "zero-inset notice layout", 360, 640, true, ::diagnostics) {
                    observedTop.get() == 0 && labels.all { top(it) != null }
                }
                val baseline = labels.map { checkNotNull(top(it)) }
                setTop(32)
                awaitFrame(decor, "each notice and header moves down exactly one 32px inset", 360, 640, true, ::diagnostics) {
                    observedTop.get() == 32 && labels.indices.all { index -> top(labels[index]) == baseline[index] + 32f }
                }
                assertTrue(checkNotNull(top(labels.first())) >= 32f)
            }
            awaitFrame(decor, "attached account workspace", 360, 640, diagnostics = ::diagnostics) { roots(decor).size == 1 }
            val pending = "A shared file is ready to review."
            val header = "App integrations"
            checkScene(pending, header)
            cleanup.value = true
            checkScene("Connection cleanup needs attention", pending, header)
            loggedOut.value = true
            checkScene("A file is waiting. Sign in to review it and choose a recipient.", "Connection cleanup needs attention")
            assertEquals(draft, inbox.snapshot(owner).slot?.id)
            assertTrue(inbox.cancel(owner, draft))
            loggedOut.value = false
            cleanup.value = false
            checkScene(header)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            for (close in listOf<() -> Unit>(
                { host?.disposeComposition() }, { controller.get().finish() },
                { share?.finish() }, { share?.destroy() }, { controller.close() },
                { compose.close() }, { transfer.close() },
                { ShadowChoreographer.setFrameDelay(frameDelay) }, { ShadowChoreographer.setPaused(wasPaused) },
            )) try { close() } catch (failure: Throwable) {
                val previous = cleanupFailure
                if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
            }
            cleanupFailure?.let { primaryFailure?.addSuppressed(it) ?: throw it }
        }
    }

    @Test
    fun previousClientDestinationsRestoreToDevicesWithoutReactivatingClients() {
        for (oldDestination in listOf(MobileTab.Ssh, MobileTab.Desktops)) {
            assertEquals(MobileTab.Overview, oldDestination.visibleDestination())
            assertEquals(MobileTab.Overview, mobileDestination(oldDestination.name))
            assertFalse(mobileDestinations.contains(oldDestination))
        }
        assertEquals(MobileTab.Overview, mobileDestination("Home"))
        assertEquals(MobileTab.Account, mobileDestination("Account"))
        assertEquals(MobileTab.Tunnels, mobileDestination("Tunnels"))
        assertEquals(MobileTab.Files, mobileDestination("Files"))
        assertEquals(MobileTab.Apps, mobileDestination("Integrations"))
    }

    @Test
    fun scrollingRailKeepsSystemBarsOutsideViewportAndAccountReachable() {
        verifyScrollingRail(startInset = 0)
        // The phone's 93px safe start at 421dpi is round(93 * 160 / 421) = 35px at mdpi.
        // Model it through the display-cutout channel included by the rail's visual insets.
        verifyScrollingRail(startInset = 35)
        verifyScrollingRail(startInset = 35, initialDestination = MobileTab.Apps)
    }

    @Test
    @Config(qualifiers = "w412dp-h800dp-port-mdpi")
    fun compactNavigationKeepsFullLabelsSelectionAndDismissalAtLargeText() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val compose = OwnedComposeFixture(controller.get(), "WorkspaceChrome compact navigation")
        val wasPaused = ShadowChoreographer.isPaused()
        val frameDelay = ShadowChoreographer.getFrameDelay()
        var host: ComposeView? = null
        var primaryFailure: Throwable? = null
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val activity = controller.setup().visible().get()
            WindowCompat.setDecorFitsSystemWindows(activity.window, false)
            val selected = mutableStateOf(MobileTab.Overview)
            val fontScale = mutableStateOf(1f)
            val accountId = mutableStateOf("a".repeat(64))
            val dark = mutableStateOf(false)
            var viewportWidth = 412
            var viewportHeight = 800
            val selections = mutableListOf<MobileTab>()
            val contentOwner = AtomicReference<Any>()
            val actualFontScale = AtomicReference(0f)
            host = ComposeView(activity).also { view ->
                compose.install(view)
                activity.setContentView(view)
                view.setContent {
                    CompositionLocalProvider(LocalDensity provides Density(1f, fontScale.value)) {
                        val density = LocalDensity.current
                        SideEffect { actualFontScale.set(density.fontScale) }
                        CenteralTheme(if (dark.value) ThemeMode.Dark else ThemeMode.Light) {
                            WorkspaceChrome(selected.value, { selections += it; selected.value = it }, null,
                                accountId = accountId.value) { padding ->
                                val owner = remember { Any() }
                                SideEffect { contentOwner.set(owner) }
                                Box(Modifier.fillMaxSize().padding(padding)) { Text("Chosen: ${selected.value.label}") }
                            }
                        }
                    }
                }
            }
            val decor = activity.window.decorView
            fun dialogs() = ShadowDialog.getShownDialogs().filter { it.isShowing }
            fun views() = listOf(decor) + dialogs().mapNotNull { it.window?.decorView }
            fun activityNodes(unmerged: Boolean = false) = roots(decor).flatMap { nodes(it, unmerged) }
            fun dialogNodes(unmerged: Boolean = false) = roots(requireNotNull(dialogs().single().window).decorView)
                .flatMap { nodes(it, unmerged) }
            fun frame(label: String, ready: () -> Boolean) {
                val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
                var previousGeometry: List<List<Int>>? = null
                do {
                    androidx.compose.runtime.snapshots.Snapshot.sendApplyNotifications()
                    shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                    views().forEach { view ->
                        roots(view).forEach { root ->
                            generateSequence(root.view) { it.parent as? View }.forEach { it.forceLayout() }
                        }
                        view.forceLayout()
                        view.measure(View.MeasureSpec.makeMeasureSpec(viewportWidth, View.MeasureSpec.EXACTLY),
                            View.MeasureSpec.makeMeasureSpec(viewportHeight, View.MeasureSpec.EXACTLY))
                        view.layout(0, 0, viewportWidth, viewportHeight)
                        roots(view).forEach { it.measureAndLayoutForTest() }
                    }
                    val geometry = views().flatMap { view -> roots(view).flatMap { root ->
                        generateSequence(root.view) { it.parent as? View }.map {
                            listOf(it.left, it.top, it.width, it.height, it.measuredWidth, it.measuredHeight)
                        }.toList()
                    } }
                    val settled = views().all { view -> roots(view).all { root ->
                        generateSequence(root.view) { it.parent as? View }.all {
                            !it.isLayoutRequested && it.width > 0 && it.height > 0 &&
                                it.width == it.measuredWidth && it.height == it.measuredHeight
                        }
                    } }
                    if (settled && geometry == previousGeometry && ready()) return
                    previousGeometry = geometry
                    Thread.sleep(2)
                } while (System.nanoTime() < deadline)
                val focusDiagnostics = runCatching {
                    views().mapIndexed { index, view ->
                        roots(view).map { root ->
                            val manager = org.robolectric.util.ReflectionHelpers.callInstanceMethod<androidx.compose.ui.input.InputModeManager>(
                                root, "getInputModeManager")
                            val focused = nodes(root).filter { node ->
                                node.config.contains(SemanticsProperties.Focused) && node.config[SemanticsProperties.Focused]
                            }.take(4).map { node ->
                                if (node.config.contains(SemanticsProperties.Text)) node.config[SemanticsProperties.Text].joinToString { it.text }.take(120)
                                else "node=${node.id}"
                            }
                            "window=$index mode=${manager.inputMode} focused=$focused"
                        }
                    }.toString()
                }.getOrElse { "focus diagnostics unavailable: ${it.javaClass.simpleName}" }
                fail("Navigation did not reach $label; scale=${actualFontScale.get()}, selected=${selected.value}, callbacks=$selections; $focusDiagnostics; ${compose.diagnostics()}")
            }
            fun opener() = activityNodes().single {
                hasText(it, "Choose section") && it.config.contains(SemanticsActions.OnClick)
            }
            // Width and measured labels determine the adaptive mode, not font scale alone.
            // Incomplete/mixed trees are not a valid alternative to either navigation mode.
            fun accountNavigation(): List<SemanticsNode>? {
                val all = activityNodes()
                val labels = mobileDestinations.filter { it.primary }.map { it.label }
                val tabs = all.filter { node ->
                    node.config.contains(SemanticsProperties.Selected) &&
                        node.config.contains(SemanticsActions.OnClick) &&
                        node.config.contains(SemanticsProperties.ContentDescription) &&
                        node.config[SemanticsProperties.ContentDescription].any { it in labels }
                }
                val choosers = all.filter {
                    hasText(it, "Choose section") && it.config.contains(SemanticsActions.OnClick)
                }
                if (choosers.isEmpty() && tabs.size == labels.size && labels.all { label ->
                    tabs.count { it.config[SemanticsProperties.ContentDescription] == listOf(label) } == 1
                } && tabs.all { node ->
                    node.config[SemanticsProperties.Selected] ==
                        (node.config[SemanticsProperties.ContentDescription] == listOf(selected.value.label))
                }) return labels.map { label ->
                    tabs.single { it.config[SemanticsProperties.ContentDescription] == listOf(label) }
                }
                if (tabs.isEmpty() && choosers.size == 1) {
                    val chooser = choosers.single()
                    if (chooser.config.contains(SemanticsProperties.StateDescription) &&
                        chooser.config[SemanticsProperties.StateDescription] == "Current section: ${selected.value.label}" &&
                        chooser.config.contains(SemanticsProperties.Role) &&
                        chooser.config[SemanticsProperties.Role] == androidx.compose.ui.semantics.Role.Button &&
                        hasText(chooser, selected.value.label)) return choosers
                }
                return null
            }
            fun click(node: SemanticsNode) {
                assertFalse(node.config.contains(SemanticsProperties.Disabled))
                assertTrue(requireNotNull(node.config[SemanticsActions.OnClick].action).invoke())
            }
            fun assertFullLabel(all: List<SemanticsNode>, label: String, target: SemanticsNode) {
                val node = all.single { hasText(it, label) && it.config.contains(SemanticsActions.GetTextLayoutResult) }
                val layouts = mutableListOf<TextLayoutResult>()
                assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                val layout = layouts.single()
                assertEquals(label, layout.layoutInput.text.text)
                val geometry = buildString {
                    append("label=$label; scale=${actualFontScale.get()}; size=${layout.size}; ")
                    append("constraints=${layout.layoutInput.constraints}; density=${layout.layoutInput.density}; style=${layout.layoutInput.style}; ")
                    append("paragraph=${layout.multiParagraph.width}x${layout.multiParagraph.height}; ")
                    append("overflowWidth=${layout.didOverflowWidth}; overflowHeight=${layout.didOverflowHeight}; ")
                    append("exceededMaxLines=${layout.multiParagraph.didExceedMaxLines}; lines=${layout.lineCount}; ")
                    append("position=${node.positionInRoot}; textBounds=${node.boundsInRoot}; ")
                    append("target=${target.boundsInRoot}; touch=${target.touchBoundsInRoot}; ")
                    for (line in 0 until layout.lineCount) {
                        append("line$line[start=${layout.getLineStart(line)}, end=${layout.getLineEnd(line)}, ")
                        append("visibleEnd=${layout.getLineEnd(line, visibleEnd = true)}, ellipsis=${layout.isLineEllipsized(line)}, ").append("left=${layout.getLineLeft(line)}, right=${layout.getLineRight(line)}, top=${layout.getLineTop(line)}, bottom=${layout.getLineBottom(line)}]; ")
                    }
                }
                // Paragraph allocation can exceed the tight text node even when every
                // logical line fits. Check actual line extents and complete visible text.
                val lineOutside = (0 until layout.lineCount).any { line ->
                    layout.getLineLeft(line) < -0.5f || layout.getLineRight(line) > layout.size.width + 0.5f ||
                        layout.getLineTop(line) < -0.5f || layout.getLineBottom(line) > layout.size.height + 0.5f
                }
                val incompleteLayout = layout.didOverflowHeight || layout.multiParagraph.didExceedMaxLines || lineOutside
                if (incompleteLayout) println("Navigation label failure: $geometry")
                assertFalse("Full label lines must fit: $geometry", incompleteLayout)
                assertTrue(layout.lineCount > 0)
                var coveredCharacters = 0
                for (line in 0 until layout.lineCount) {
                    assertEquals("Visible lines must cover the label without gaps: $geometry",
                        coveredCharacters, layout.getLineStart(line))
                    assertFalse("Label line must not be ellipsized: $geometry", layout.isLineEllipsized(line))
                    coveredCharacters = layout.getLineEnd(line, visibleEnd = true)
                }
                assertEquals("All label characters must remain visible: $geometry", label.length, coveredCharacters)
                val p = node.positionInRoot
                assertInside("Full $label layout", Rect(p.x, p.y, p.x + layout.size.width, p.y + layout.size.height), target.boundsInRoot)
                assertTrue(target.touchBoundsInRoot.width >= 48f && target.touchBoundsInRoot.height >= 48f)
            }
            frame("ordinary five-destination bar") { activityNodes().count {
                it.config.contains(SemanticsProperties.Selected) && it.config.contains(SemanticsActions.OnClick)
            } == 5 }
            val modeledInsets = PlatformWindowInsets.Builder()
                .setInsets(PlatformWindowInsets.Type.statusBars(), Insets.of(0, 32, 0, 0))
                .setInsetsIgnoringVisibility(PlatformWindowInsets.Type.statusBars(), Insets.of(0, 32, 0, 0))
                .setVisible(PlatformWindowInsets.Type.statusBars(), true)
                .setInsets(PlatformWindowInsets.Type.navigationBars(), Insets.of(0, 0, 0, 24))
                .setInsetsIgnoringVisibility(PlatformWindowInsets.Type.navigationBars(), Insets.of(0, 0, 0, 24))
                .setVisible(PlatformWindowInsets.Type.navigationBars(), true).build()
            decor.dispatchApplyWindowInsets(modeledInsets)
            frame("ordinary bar above system navigation") {
                mobileDestinations.filter { it.primary }.all { destination(roots(decor).single(), it.label).touchBoundsInRoot.bottom <= 776.5f }
            }
            // Use the same owned Compose input-mode request as the existing folder
            // keyboard fixture; touch mode does not promise Material button focus.
            val inputMode = org.robolectric.util.ReflectionHelpers.callInstanceMethod<androidx.compose.ui.input.InputModeManager>(
                roots(decor).single(), "getInputModeManager")
            val previousInputMode = inputMode.inputMode
            val keyboardAccepted = inputMode.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard)
            println("Owned navigation keyboard setup: prior=$previousInputMode accepted=$keyboardAccepted current=${inputMode.inputMode}")
            assertTrue("Owned navigation must accept keyboard input mode", keyboardAccepted)
            frame("keyboard input mode") { inputMode.inputMode == androidx.compose.ui.input.InputMode.Keyboard }
            val contentBefore = contentOwner.get()
            mobileDestinations.filter { it.primary }.forEach { item ->
                assertFullLabel(activityNodes(true), item.label, destination(roots(decor).single(), item.label))
            }
            click(destination(roots(decor).single(), "People"))
            frame("ordinary selection callback") { selections == listOf(MobileTab.People) &&
                activityNodes().any { hasText(it, "Chosen: People") } }
            viewportWidth = 360
            fontScale.value = 2f
            frame("full-label large-text opener") { actualFontScale.get() == 2f && activityNodes().any {
                hasText(it, "Choose section") && it.config.contains(SemanticsActions.OnClick)
            } }
            assertEquals("Current section: People", opener().config[SemanticsProperties.StateDescription])
            assertEquals(androidx.compose.ui.semantics.Role.Button, opener().config[SemanticsProperties.Role])
            assertInside("Navigation opener", opener().touchBoundsInRoot, Rect(0f, 32f, viewportWidth.toFloat(), 776f))
            assertSame(contentBefore, contentOwner.get())
            fun openChooser() {
                assertTrue("Opener focus request in mode=${inputMode.inputMode}",
                    requireNotNull(opener().config[SemanticsActions.RequestFocus].action).invoke())
                click(opener())
                frame("five full-label choices") { dialogs().size == 1 && dialogNodes().count {
                    it.config.contains(SemanticsProperties.Selected) && it.config.contains(SemanticsActions.OnClick)
                } == 5 }
                val root = roots(requireNotNull(dialogs().single().window).decorView).single()
                val chooserInputMode = org.robolectric.util.ReflectionHelpers.callInstanceMethod<androidx.compose.ui.input.InputModeManager>(
                    root, "getInputModeManager")
                val previousChooserMode = chooserInputMode.inputMode
                val chooserKeyboardAccepted = chooserInputMode.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard)
                println("Owned chooser keyboard setup: prior=$previousChooserMode accepted=$chooserKeyboardAccepted current=${chooserInputMode.inputMode}")
                assertTrue("Owned chooser must accept keyboard input mode", chooserKeyboardAccepted)
                frame("chooser keyboard input mode") { chooserInputMode.inputMode == androidx.compose.ui.input.InputMode.Keyboard }
                mobileDestinations.filter { it.primary }.forEach { item ->
                    val target = destination(root, item.label)
                    assertFullLabel(dialogNodes(true), item.label, target)
                    assertEquals(androidx.compose.ui.semantics.Role.Tab, target.config[SemanticsProperties.Role])
                    assertEquals(item == selected.value, target.config[SemanticsProperties.Selected])
                }
            }
            fun closed(label: String) = frame(label) { dialogs().isEmpty() &&
                opener().config.contains(SemanticsProperties.Focused) && opener().config[SemanticsProperties.Focused] }
            openChooser()
            val first = destination(roots(requireNotNull(dialogs().single().window).decorView).single(), "Devices")
            val dialogInputMode = org.robolectric.util.ReflectionHelpers.callInstanceMethod<androidx.compose.ui.input.InputModeManager>(
                roots(requireNotNull(dialogs().single().window).decorView).single(), "getInputModeManager")
            assertTrue("Dialog choice focus request in mode=${dialogInputMode.inputMode}",
                requireNotNull(first.config[SemanticsActions.RequestFocus].action).invoke())
            val dialog = dialogs().single()
            dialog.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ESCAPE))
            dialog.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ESCAPE))
            closed("Escape restores opener focus")
            assertEquals(listOf(MobileTab.People), selections)
            openChooser()
            @Suppress("DEPRECATION")
            dialogs().single().onBackPressed()
            closed("Back restores opener focus")
            assertEquals(listOf(MobileTab.People), selections)
            openChooser()
            click(dialogNodes().single { hasText(it, "Cancel") && it.config.contains(SemanticsActions.OnClick) })
            closed("Cancel restores opener focus")
            assertEquals(listOf(MobileTab.People), selections)
            assertSame(contentBefore, contentOwner.get())
            for (item in mobileDestinations.filter { it.primary }) {
                openChooser()
                click(destination(roots(requireNotNull(dialogs().single().window).decorView).single(), item.label))
                closed("selection closes chooser and restores focus")
                assertEquals(item, selected.value)
                assertEquals(item, selections.last())
                assertTrue(activityNodes().any { hasText(it, "Chosen: ${item.label}") })
                assertSame("Chooser must not recreate ordinary page content", contentBefore, contentOwner.get())
            }
            assertEquals(listOf(MobileTab.People) + mobileDestinations.filter { it.primary }, selections)
            fun settings() = activityNodes().single {
                it.config.contains(SemanticsProperties.ContentDescription) &&
                    it.config[SemanticsProperties.ContentDescription] == listOf("Settings") &&
                    it.config.contains(SemanticsActions.OnClick)
            }
            assertEquals(androidx.compose.ui.semantics.Role.Button, settings().config[SemanticsProperties.Role])
            assertFalse(settings().config.contains(SemanticsProperties.Disabled))
            assertTrue(activityNodes().none { hasText(it, "More") })
            assertTrue(requireNotNull(settings().config[SemanticsActions.RequestFocus].action).invoke())
            frame("direct Settings receives keyboard focus") {
                settings().config.contains(SemanticsProperties.Focused) && settings().config[SemanticsProperties.Focused]
            }
            val selectionsBeforeSettings = selections.toList()
            click(settings())
            frame("direct Settings uses the original destination callback without a popup") {
                selected.value == MobileTab.Account && dialogs().isEmpty() &&
                    activityNodes().any { hasText(it, "Chosen: Settings") }
            }
            assertEquals(selectionsBeforeSettings + MobileTab.Account, selections)
            assertSame(contentBefore, contentOwner.get())
            openChooser()
            click(destination(roots(requireNotNull(dialogs().single().window).decorView).single(), "Apps"))
            closed("restore Apps through original chooser after Settings")
            assertEquals(2f, actualFontScale.get(), 0f)
            // Keep the mounted page and selected navigation while the actual
            // current account changes; no remembered previous identity may leak.
            viewportHeight = 480
            for (scale in listOf(1f, 2f)) {
                fontScale.value = scale
                for (darkMode in listOf(false, true)) {
                    dark.value = darkMode
                    var focusedTarget: Int? = null
                    var navigationIds: List<Int>? = null
                    for ((id, label) in listOf("a".repeat(64) to "Account · aaaaaa…aaaa",
                        "b".repeat(64) to "Account · bbbbbb…bbbb")) {
                        accountId.value = id
                        var previousNavigation: List<Int>? = null
                        frame("current account and complete adaptive navigation at compact height") {
                            val observed = accountNavigation()?.map { it.id }
                            val stable = observed != null && observed == previousNavigation
                            previousNavigation = observed
                            actualFontScale.get() == scale && activityNodes(true).any { hasText(it, label) } && stable
                        }
                        val navigation = requireNotNull(accountNavigation())
                        val observedIds = navigation.map { it.id }
                        if (navigationIds == null) navigationIds = observedIds
                        else assertEquals("Account changes must retain navigation controls", navigationIds, observedIds)
                        val focusTarget = if (navigation.size == 1) navigation.single() else navigation.single {
                            it.config[SemanticsProperties.Selected]
                        }
                        println("Owned account navigation: mode=${if (navigation.size == 1) "chooser" else "bar"} " +
                            "client=${viewportWidth}x$viewportHeight scale=$scale controls=$observedIds")
                        if (focusedTarget == null) {
                            assertTrue(requireNotNull(focusTarget.config[SemanticsActions.RequestFocus].action).invoke())
                            focusedTarget = focusTarget.id
                            frame("account context navigation focus") { activityNodes().any {
                                it.id == focusedTarget && it.config.contains(SemanticsProperties.Focused) &&
                                    it.config[SemanticsProperties.Focused]
                            } }
                        }
                        val retainedFocus = activityNodes().single { it.id == focusedTarget }
                        assertTrue(retainedFocus.config[SemanticsProperties.Focused])
                        val accountNodes = activityNodes(true).filter { node ->
                            node.config.contains(SemanticsProperties.Text) &&
                                node.config[SemanticsProperties.Text].any { it.text.startsWith("Account · ") }
                        }
                        assertEquals(1, accountNodes.size)
                        val account = accountNodes.single()
                        assertTrue(hasText(account, label))
                        val layouts = mutableListOf<TextLayoutResult>()
                        assertTrue(requireNotNull(account.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                        // Retain the exact failing layout and owned pixels while checking
                        // complete account text and visible lines.
                        val accountLayout = layouts.single()
                        val completeLayout = completeTextLayout(accountLayout, account, label)
                        val diagnosticFailure = if (!completeLayout) runCatching {
                            println(buildString {
                                append("Account overflow diagnostic: viewport=${viewportWidth}x$viewportHeight; ")
                                append("scale=$scale actualScale=${actualFontScale.get()} dark=$darkMode; ")
                                append("expected=$label actual=${accountLayout.layoutInput.text.text}; ")
                                append("size=${accountLayout.size} constraints=${accountLayout.layoutInput.constraints}; ")
                                append("density=${accountLayout.layoutInput.density} style=${accountLayout.layoutInput.style}; ")
                                append("paragraph=${accountLayout.multiParagraph.width}x${accountLayout.multiParagraph.height}; ")
                                append("overflowWidth=${accountLayout.didOverflowWidth} overflowHeight=${accountLayout.didOverflowHeight}; ")
                                append("maxLines=${accountLayout.layoutInput.maxLines} exceeded=${accountLayout.multiParagraph.didExceedMaxLines}; ")
                                append("position=${account.positionInRoot} bounds=${account.boundsInRoot}; ")
                                append("decor=${decor.width}x${decor.height} layoutRequested=${decor.isLayoutRequested}; ")
                                for (line in 0 until accountLayout.lineCount) {
                                    append("line$line[start=${accountLayout.getLineStart(line)}, end=${accountLayout.getLineEnd(line)}, ")
                                    append("visibleEnd=${accountLayout.getLineEnd(line, visibleEnd = true)}, ellipsis=${accountLayout.isLineEllipsized(line)}, ")
                                    append("left=${accountLayout.getLineLeft(line)}, right=${accountLayout.getLineRight(line)}, ")
                                    append("top=${accountLayout.getLineTop(line)}, bottom=${accountLayout.getLineBottom(line)}]; ")
                                }
                            })
                            System.getenv("CENTERAL_WORKSPACE_CAPTURE_DIR")?.let { directory ->
                                val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                                    android.graphics.Bitmap.Config.ARGB_8888)
                                try {
                                    decor.draw(android.graphics.Canvas(bitmap))
                                    val file = java.io.File(directory,
                                        "account-overflow-${if (darkMode) "dark" else "light"}-${viewportWidth}x${viewportHeight}-${scale.toInt()}x-${id.first()}.png")
                                    check(file.createNewFile()) { "Diagnostic capture path already exists" }
                                    file.outputStream().use { check(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                                    println("Account overflow diagnostic capture: ${file.name}")
                                } finally { bitmap.recycle() }
                            }
                        }.exceptionOrNull() else null
                        try { assertTrue("Complete account text and visible lines must fit the unclipped node", completeLayout) }
                        catch (failure: Throwable) {
                            diagnosticFailure?.let { failure.addSuppressed(it) }
                            throw failure
                        }
                        assertInside("Current account", account.boundsInRoot,
                            Rect(0f, 32f, viewportWidth.toFloat(), (viewportHeight - 24).toFloat()))
                        assertInside("Unclipped current account", Rect(account.positionInRoot.x, account.positionInRoot.y,
                            account.positionInRoot.x + account.size.width, account.positionInRoot.y + account.size.height),
                            Rect(0f, 32f, viewportWidth.toFloat(), (viewportHeight - 24).toFloat()))
                        val page = activityNodes(true).single { hasText(it, "Chosen: Apps") }
                        assertTrue("Page body must remain below account context", page.boundsInRoot.top >= account.boundsInRoot.bottom)
                        navigation.forEach { target ->
                            assertInside("Navigation at compact height", target.touchBoundsInRoot,
                                Rect(0f, 32f, viewportWidth.toFloat(), (viewportHeight - 24).toFloat()))
                            assertTrue(target.touchBoundsInRoot.width >= 48f && target.touchBoundsInRoot.height >= 48f)
                        }
                        val settingsAction = settings()
                        assertInside("Direct Settings at compact height", settingsAction.touchBoundsInRoot,
                            Rect(0f, 32f, viewportWidth.toFloat(), (viewportHeight - 24).toFloat()))
                        assertTrue(settingsAction.touchBoundsInRoot.width >= 48f && settingsAction.touchBoundsInRoot.height >= 48f)
                        assertEquals(androidx.compose.ui.semantics.Role.Button, settingsAction.config[SemanticsProperties.Role])
                        assertFalse(settingsAction.config.contains(SemanticsProperties.Disabled))
                        assertSame(contentBefore, contentOwner.get())
                        assertEquals(MobileTab.Apps, selected.value)
                    }
                    System.getenv("CENTERAL_WORKSPACE_CAPTURE_DIR")?.let { directory ->
                        val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                            android.graphics.Bitmap.Config.ARGB_8888)
                        try {
                            decor.draw(android.graphics.Canvas(bitmap))
                            val file = java.io.File(directory, "account-context-${if (darkMode) "dark" else "light"}-360x480-${scale.toInt()}x.png")
                            assertTrue("Capture must use a fresh path", file.createNewFile())
                            file.outputStream().use { assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                        } finally { bitmap.recycle() }
                    }
                    accountId.value = ""
                    frame("cleared current account") { activityNodes(true).none { node ->
                        node.config.contains(SemanticsProperties.Text) &&
                            node.config[SemanticsProperties.Text].any { it.text.startsWith("Account · ") }
                    } && accountNavigation()?.map { it.id } == navigationIds }
                    assertEquals(navigationIds, requireNotNull(accountNavigation()).map { it.id })
                    assertSame(contentBefore, contentOwner.get())
                    assertTrue(activityNodes().single { it.id == focusedTarget }.config[SemanticsProperties.Focused])
                }
            }
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            for (cleanup in listOf<() -> Unit>(
                { controller.close() }, { host?.disposeComposition() }, { compose.close() },
                { shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS) },
                { ShadowChoreographer.setFrameDelay(frameDelay) }, { ShadowChoreographer.setPaused(wasPaused) },
            )) try { cleanup() } catch (failure: Throwable) {
                val previous = cleanupFailure
                if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
            }
            cleanupFailure?.let { failure -> primaryFailure?.addSuppressed(failure) ?: throw failure }
        }
    }

    @Test
    fun shortFilesHeaderPreservesAccountAndFocusWhileRecoveringContentSpace() {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val compose = OwnedComposeFixture(controller.get(), "WorkspaceChrome Files header")
        val wasPaused = ShadowChoreographer.isPaused()
        val frameDelay = ShadowChoreographer.getFrameDelay()
        var host: ComposeView? = null
        var primaryFailure: Throwable? = null
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val activity = controller.setup().visible().get()
            WindowCompat.setDecorFitsSystemWindows(activity.window, false)
            val selected = mutableStateOf(MobileTab.Files)
            val accountId = mutableStateOf("a".repeat(64))
            val fontScale = mutableStateOf(1f)
            val selections = mutableListOf<MobileTab>()
            val contentOwner = AtomicReference<Any>()
            val observedInsets = AtomicReference(Triple(0, 0, 0))
            var currentInsets: (() -> Triple<Int, Int, Int>)? = null
            val actualFontScale = AtomicReference(0f)
            var viewportWidth = 900
            var viewportHeight = 412
            host = ComposeView(activity).also { view ->
                compose.install(view)
                activity.setContentView(view)
                view.setContent {
                    CompositionLocalProvider(LocalDensity provides Density(1f, fontScale.value)) {
                        val density = LocalDensity.current
                        val bars = WindowInsets.systemBars
                        val cutout = WindowInsets.displayCutout
                        val direction = LocalLayoutDirection.current
                        val top = bars.getTop(density)
                        val bottom = bars.getBottom(density)
                        val start = cutout.getLeft(density, direction)
                        SideEffect {
                            observedInsets.set(Triple(top, bottom, start)); actualFontScale.set(density.fontScale)
                            currentInsets = { Triple(bars.getTop(density), bars.getBottom(density), cutout.getLeft(density, direction)) }
                        }
                        CenteralTheme(ThemeMode.Dark) {
                            WorkspaceChrome(selected.value, { selections += it; selected.value = it }, null,
                                accountId = accountId.value) { padding ->
                                val owner = remember { Any() }
                                SideEffect { contentOwner.set(owner) }
                                Box(Modifier.fillMaxSize().padding(padding)) { Text("Files content begins here") }
                            }
                        }
                    }
                }
            }
            val decor = activity.window.decorView
            fun frame(description: String, ready: () -> Boolean) = awaitFrame(
                decor, description, width = viewportWidth, height = viewportHeight,
                refreshLayout = true, diagnostics = {
                    "observedInsets=${observedInsets.get()},currentInsets=${currentInsets?.invoke()}," +
                        "font=${actualFontScale.get()},expectedFont=${fontScale.value}; ${compose.diagnostics()}"
                }, ready = {
                    actualFontScale.get() == fontScale.value && roots(decor).singleOrNull()?.let {
                        it.view.width == viewportWidth && it.view.height == viewportHeight
                    } == true && ready()
                },
            )
            fun all() = roots(decor).flatMap { nodes(it, unmerged = true) }
            fun body() = all().single { hasText(it, "Files content begins here") }
            fun title() = all().single { node ->
                hasText(node, "Files") && node.config.contains(SemanticsActions.GetTextLayoutResult) &&
                    generateSequence(node.parent) { it.parent }.none {
                        it.config.contains(SemanticsProperties.Selected) && it.config.contains(SemanticsActions.OnClick)
                    }
            }
            fun account(expected: String) = all().filter { node ->
                node.config.contains(SemanticsProperties.Text) &&
                    node.config[SemanticsProperties.Text].any { it.text.startsWith("Account · ") }
            }.single().also { assertTrue(hasText(it, expected)) }
            fun fullText(node: SemanticsNode, expected: String): TextLayoutResult {
                val layouts = mutableListOf<TextLayoutResult>()
                assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                assertTrue("Complete visible text is required: $expected", completeTextLayout(layouts.single(), node, expected))
                val safe = Rect(35f, 32f, viewportWidth.toFloat(), (viewportHeight - 24).toFloat())
                assertInside(expected, node.boundsInRoot, safe)
                assertInside("Unclipped $expected", Rect(node.positionInRoot.x, node.positionInRoot.y,
                    node.positionInRoot.x + node.size.width, node.positionInRoot.y + node.size.height), safe)
                return layouts.single()
            }
            data class HeaderGeometry(val title: Rect, val account: Rect, val content: Rect, val accountTextHeight: Int)
            fun header(expected: String, inline: Boolean): HeaderGeometry {
                val heading = title()
                val caption = account(expected)
                fullText(heading, "Files")
                val captionLayout = fullText(caption, expected)
                val headingBounds = heading.boundsInRoot
                val captionBounds = caption.boundsInRoot
                val contentBounds = body().boundsInRoot
                if (inline) {
                    assertTrue("Title and account share one horizontal header band",
                        headingBounds.top < captionBounds.bottom && captionBounds.top < headingBounds.bottom)
                    assertTrue("The account follows the complete title with breathing room",
                        captionBounds.left >= headingBounds.right + 15.5f)
                    assertTrue("The fitted account retains at least 16dp of trailing space",
                        viewportWidth - captionBounds.right >= 15.5f)
                } else {
                    assertTrue("The fallback keeps the account below the title",
                        captionBounds.top >= headingBounds.bottom - .5f)
                    assertEquals("The stacked title and account share the same inset-adjusted start",
                        headingBounds.left, captionBounds.left, .5f)
                }
                assertTrue(contentBounds.top >= maxOf(headingBounds.bottom, captionBounds.bottom))
                assertEquals(MobileTab.Files, selected.value)
                assertTrue("Layout/account changes must not select a destination", selections.isEmpty())
                return HeaderGeometry(headingBounds, captionBounds, contentBounds, captionLayout.size.height)
            }
            fun capture(name: String) {
                System.getenv("CENTERAL_WORKSPACE_CAPTURE_DIR")?.let { directory ->
                    val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                        android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        decor.draw(android.graphics.Canvas(bitmap))
                        val file = java.io.File(directory, name)
                        assertTrue("Capture must use a fresh path", file.createNewFile())
                        file.outputStream().use { assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                    } finally { bitmap.recycle() }
                }
            }
            frame("owned Files workspace is attached") { roots(decor).size == 1 && contentOwner.get() != null }
            val modeledInsets = PlatformWindowInsets.Builder()
                .setInsets(PlatformWindowInsets.Type.statusBars(), Insets.of(0, 32, 0, 0))
                .setInsetsIgnoringVisibility(PlatformWindowInsets.Type.statusBars(), Insets.of(0, 32, 0, 0))
                .setVisible(PlatformWindowInsets.Type.statusBars(), true)
                .setInsets(PlatformWindowInsets.Type.navigationBars(), Insets.of(0, 0, 0, 24))
                .setInsetsIgnoringVisibility(PlatformWindowInsets.Type.navigationBars(), Insets.of(0, 0, 0, 24))
                .setVisible(PlatformWindowInsets.Type.navigationBars(), true)
                .setDisplayCutout(DisplayCutout(Insets.of(35, 0, 0, 0),
                    android.graphics.Rect(0, 180, 35, 232), null, null, null))
                .build()
            decor.dispatchApplyWindowInsets(modeledInsets)
            frame("Files header observes the real safe insets") {
                observedInsets.get() == Triple(32, 24, 35) && all().any { hasText(it, "Account · aaaaaa…aaaa") }
            }
            val originalOwner = contentOwner.get()
            val fitted = header("Account · aaaaaa…aaaa", inline = true)
            val root = roots(decor).single()
            controller.windowFocusChanged(true)
            frame("owned window receives focus") {
                root.view.hasWindowFocus() && org.robolectric.util.ReflectionHelpers
                    .callInstanceMethod<androidx.compose.ui.platform.WindowInfo>(root, "getWindowInfo").isWindowFocused
            }
            val inputMode = org.robolectric.util.ReflectionHelpers
                .callInstanceMethod<androidx.compose.ui.input.InputModeManager>(root, "getInputModeManager")
            assertTrue(inputMode.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
            val filesControl = destination(root, "Files")
            assertTrue(requireNotNull(filesControl.config[SemanticsActions.RequestFocus].action).invoke())
            frame("the existing Files navigation control has keyboard focus") {
                destination(roots(decor).single(), "Files").config[SemanticsProperties.Focused]
            }
            accountId.value = "b".repeat(64)
            frame("the fitted header reflects the replacement account") {
                all().any { hasText(it, "Account · bbbbbb…bbbb") } &&
                    all().none { hasText(it, "Account · aaaaaa…aaaa") }
            }
            val replacement = header("Account · bbbbbb…bbbb", inline = true)
            assertEquals(fitted.content.top, replacement.content.top, .5f)
            val retained = destination(roots(decor).single(), "Files")
            assertEquals(filesControl.id, retained.id)
            assertTrue(retained.config[SemanticsProperties.Focused])
            assertTrue(retained.config[SemanticsProperties.Selected])
            assertSame(originalOwner, contentOwner.get())
            capture("files-header-fitted-900x412-font1.png")

            // Same width/type/insets, taller window: compare the original stacked header directly.
            viewportHeight = 720
            frame("tall Files workspace retains the stacked account") {
                account("Account · bbbbbb…bbbb").boundsInRoot.top >= title().boundsInRoot.bottom
            }
            val tall = header("Account · bbbbbb…bbbb", inline = false)
            val gained = tall.content.top - replacement.content.top
            assertTrue("The short Files layout must recover real content space", gained > 0f)
            assertEquals("Recovered space is the removed account line and its existing bottom padding",
                tall.accountTextHeight + 8f, gained, 1f)
            assertSame(originalOwner, contentOwner.get())
            assertEquals(filesControl.id, destination(roots(decor).single(), "Files").id)
            assertTrue(destination(roots(decor).single(), "Files").config[SemanticsProperties.Focused])

            viewportHeight = 412
            fontScale.value = 2f
            frame("large text uses the original stacked Files header") {
                account("Account · bbbbbb…bbbb").boundsInRoot.top >= title().boundsInRoot.bottom
            }
            header("Account · bbbbbb…bbbb", inline = false)
            assertSame(originalOwner, contentOwner.get())
            assertEquals(filesControl.id, destination(roots(decor).single(), "Files").id)
            assertTrue(destination(roots(decor).single(), "Files").config[SemanticsProperties.Focused])
            capture("files-header-stacked-900x412-font2.png")

            // Narrow fallback is checked without adding another capture or navigation matrix.
            viewportWidth = 412
            viewportHeight = 800
            fontScale.value = 1f
            frame("narrow Files workspace retains the stacked account") {
                account("Account · bbbbbb…bbbb").boundsInRoot.top >= title().boundsInRoot.bottom
            }
            header("Account · bbbbbb…bbbb", inline = false)
            assertSame(originalOwner, contentOwner.get())
            assertNull(shadowOf(activity).peekNextStartedActivity())
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            for (cleanup in listOf<() -> Unit>(
                { controller.close() },
                { host?.disposeComposition() },
                { compose.close() },
                { shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS) },
                { ShadowChoreographer.setFrameDelay(frameDelay) },
                { ShadowChoreographer.setPaused(wasPaused) },
            )) {
                try { cleanup() } catch (failure: Throwable) {
                    val previous = cleanupFailure
                    if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
                }
            }
            cleanupFailure?.let { failure -> primaryFailure?.addSuppressed(failure) ?: throw failure }
        }
    }

    private fun verifyScrollingRail(startInset: Int, initialDestination: MobileTab = MobileTab.Overview) {
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val compose = OwnedComposeFixture(controller.get(), "WorkspaceChrome rail")
        val wasPaused = ShadowChoreographer.isPaused()
        val frameDelay = ShadowChoreographer.getFrameDelay()
        var host: ComposeView? = null
        var primaryFailure: Throwable? = null
        try {
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val activity = controller.setup().visible().get()
            WindowCompat.setDecorFitsSystemWindows(activity.window, false)
            assertEquals(1f, activity.resources.displayMetrics.density, 0.001f)
            val selected = mutableStateOf(initialDestination)
            val railFontScale = mutableStateOf(1f)
            val railDensity = mutableStateOf(1f)
            val selections = mutableListOf<MobileTab>()
            val observedInsets = AtomicReference(Triple(0, 0, 0))
            var currentInsets: (() -> Triple<Int, Int, Int>)? = null
            fun diagnostics() = "observedInsets=${observedInsets.get()},currentInsets=${currentInsets?.invoke()}," +
                "expectedInsets=${Triple(32, 24, startInset)}; ${compose.diagnostics()}"
            host = ComposeView(activity).also { view ->
                compose.install(view)
                activity.setContentView(view)
                view.setContent {
                    val density = LocalDensity.current
                    val bars = WindowInsets.systemBars
                    val cutout = WindowInsets.displayCutout
                    val direction = LocalLayoutDirection.current
                    val top = bars.getTop(density)
                    val bottom = bars.getBottom(density)
                    val start = cutout.getLeft(density, direction)
                    SideEffect {
                        observedInsets.set(Triple(top, bottom, start))
                        currentInsets = { Triple(bars.getTop(density), bars.getBottom(density), cutout.getLeft(density, direction)) }
                    }
                    CompositionLocalProvider(LocalDensity provides Density(railDensity.value, railFontScale.value)) {
                        MaterialTheme {
                            WorkspaceChrome(
                                destination = selected.value,
                                onSelect = { selections += it; selected.value = it },
                                progress = null,
                            ) { padding ->
                                Box(Modifier.fillMaxSize().padding(padding)) {
                                    Text("Chosen: ${selected.value.label}")
                                }
                            }
                        }
                    }
                }
            }
            val decor = activity.window.decorView
            awaitFrame(decor, "attached WorkspaceChrome rail", diagnostics = ::diagnostics) { roots(decor).size == 1 }
            val modeledInsets = PlatformWindowInsets.Builder()
                .setInsets(PlatformWindowInsets.Type.statusBars(), Insets.of(0, 32, 0, 0))
                .setInsetsIgnoringVisibility(PlatformWindowInsets.Type.statusBars(), Insets.of(0, 32, 0, 0))
                .setVisible(PlatformWindowInsets.Type.statusBars(), true)
                .setInsets(PlatformWindowInsets.Type.navigationBars(), Insets.of(0, 0, 0, 24))
                .setInsetsIgnoringVisibility(PlatformWindowInsets.Type.navigationBars(), Insets.of(0, 0, 0, 24))
                .setVisible(PlatformWindowInsets.Type.navigationBars(), true)
                .apply {
                    if (startInset > 0) {
                        setDisplayCutout(DisplayCutout(
                            Insets.of(startInset, 0, 0, 0),
                            android.graphics.Rect(0, 180, startInset, 232), null, null, null,
                        ))
                    }
                }
                .build()
            decor.dispatchApplyWindowInsets(modeledInsets)
            awaitFrame(decor, "real Compose system-bar inset delivery", diagnostics = ::diagnostics) {
                observedInsets.get() == Triple(32, 24, startInset)
            }
            val root = roots(decor).single()
            assertEquals(900, root.view.width)
            assertEquals(412, root.view.height)
            val initialRail = rail(root)
            assertSafeViewport(initialRail.boundsInRoot, startInset)
            val initialRange = initialRail.config[SemanticsProperties.VerticalScrollAxisRange]
            assertTrue("The destinations must actually overflow the landscape rail",
                initialRange.maxValue().isFinite() && initialRange.maxValue() > 0f)
            if (initialDestination == MobileTab.Overview) assertEquals(0f, initialRange.value(), 0.5f)
            assertVisibleDestinationsAreClipped(root, initialRail.boundsInRoot)
            fun selectedLabelVisible(): Boolean {
                val current = roots(decor).single()
                val viewport = rail(current).boundsInRoot
                val target = destination(current, selected.value.label)
                val text = nodes(current, unmerged = true).single {
                    hasText(it, selected.value.label) && it.config.contains(SemanticsActions.GetTextLayoutResult)
                }
                val layouts = mutableListOf<TextLayoutResult>()
                if (text.config[SemanticsActions.GetTextLayoutResult].action?.invoke(layouts) != true) return false
                val layout = layouts.single()
                fun inside(bounds: Rect) = bounds.width > 0f && bounds.height > 0f &&
                    bounds.left >= viewport.left - 0.5f && bounds.right <= viewport.right + 0.5f &&
                    bounds.top >= viewport.top - 0.5f && bounds.bottom <= viewport.bottom + 0.5f
                val position = text.positionInRoot
                val targetPosition = target.positionInRoot
                return target.config[SemanticsProperties.Selected] &&
                    layout.layoutInput.density.fontScale == railFontScale.value &&
                    layout.layoutInput.density.density == railDensity.value &&
                    completeTextLayout(layout, text, selected.value.label) &&
                    inside(Rect(position.x, position.y, position.x + layout.size.width, position.y + layout.size.height)) &&
                    inside(Rect(targetPosition.x, targetPosition.y,
                        targetPosition.x + target.size.width, targetPosition.y + target.size.height)) &&
                    inside(target.touchBoundsInRoot) && target.touchBoundsInRoot.width >= 48f * railDensity.value &&
                    target.touchBoundsInRoot.height >= 48f * railDensity.value
            }
            fun captureRail(name: String) {
                System.getenv("CENTERAL_WORKSPACE_CAPTURE_DIR")?.let { directory ->
                    val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                        android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        decor.draw(android.graphics.Canvas(bitmap))
                        val file = java.io.File(directory, name)
                        assertTrue("Capture must use a fresh path", file.createNewFile())
                        file.outputStream().use { assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                    } finally { bitmap.recycle() }
                }
            }
            fun awaitSelected(label: String, height: Int = 412, width: Int = 900) {
                var stableFrames = 0
                awaitFrame(decor, label, height = height, width = width, refreshLayout = true, diagnostics = ::diagnostics) {
                    val view = roots(decor).single().view
                    stableFrames = if (view.height == height && view.width == width && selectedLabelVisible())
                        stableFrames + 1 else 0
                    stableFrames >= 4
                }
            }
            selected.value = MobileTab.Apps
            awaitSelected("selected Apps fully revealed without manual rail scroll")
            assertTrue("Restoring selection must not invoke navigation", selections.isEmpty())
            mobileDestinations.forEach { destination(roots(decor).single(), it.label) }
            if (initialDestination == MobileTab.Apps) {
                captureRail("rail-selected-apps-restored-900x412-font1.png")
                val viewportBeforeDensity = rail(roots(decor).single()).boundsInRoot
                // Same 900x412dp viewport and font scale, different physical density.
                // Remembered ScrollState offsets are pixels and must be reconciled too.
                railDensity.value = 2f
                val doubledInsets = PlatformWindowInsets.Builder()
                    .setInsets(PlatformWindowInsets.Type.statusBars(), Insets.of(0, 64, 0, 0))
                    .setInsetsIgnoringVisibility(PlatformWindowInsets.Type.statusBars(), Insets.of(0, 64, 0, 0))
                    .setVisible(PlatformWindowInsets.Type.statusBars(), true)
                    .setInsets(PlatformWindowInsets.Type.navigationBars(), Insets.of(0, 0, 0, 48))
                    .setInsetsIgnoringVisibility(PlatformWindowInsets.Type.navigationBars(), Insets.of(0, 0, 0, 48))
                    .setVisible(PlatformWindowInsets.Type.navigationBars(), true)
                    .setDisplayCutout(DisplayCutout(Insets.of(startInset * 2, 0, 0, 0),
                        android.graphics.Rect(0, 360, startInset * 2, 464), null, null, null))
                    .build()
                decor.dispatchApplyWindowInsets(doubledInsets)
                awaitSelected("selected Apps after density-only change", height = 824, width = 1800)
                val doubledViewport = rail(roots(decor).single()).boundsInRoot
                assertEquals(viewportBeforeDensity.height * 2f, doubledViewport.height, 0.5f)
                assertEquals(viewportBeforeDensity.width * 2f, doubledViewport.width, 0.5f)
                assertTrue(doubledViewport.top >= 63.5f && doubledViewport.bottom <= 776.5f)
                assertEquals(Triple(64, 48, startInset * 2), observedInsets.get())
                captureRail("rail-selected-apps-density2-1800x824-font1.png")
                railDensity.value = 1f
                decor.dispatchApplyWindowInsets(modeledInsets)
                awaitSelected("original density restored")
                railFontScale.value = 2f
                awaitSelected("selected Apps after font increase")
                captureRail("rail-selected-apps-restored-900x412-font2.png")
                awaitSelected("selected Apps after shorter viewport", height = 360)
                captureRail("rail-selected-apps-resized-900x360-font2.png")
                railFontScale.value = 1f
                awaitSelected("original rail geometry restored")
            }
            val selectedRail = rail(roots(decor).single())
            assertTrue(requireNotNull(selectedRail.config[SemanticsActions.ScrollBy].action)
                .invoke(0f, -selectedRail.config[SemanticsProperties.VerticalScrollAxisRange].maxValue()))
            var stableManualFrames = 0
            awaitFrame(decor, "manual rail browsing stays at its chosen position", refreshLayout = true) {
                val range = rail(roots(decor).single()).config[SemanticsProperties.VerticalScrollAxisRange]
                stableManualFrames = if (range.value() <= 0.5f) stableManualFrames + 1 else 0
                stableManualFrames >= 4
            }
            assertEquals(MobileTab.Apps, selected.value)
            assertTrue("Revealing or browsing destinations must not navigate", selections.isEmpty())
            val browsingRail = rail(roots(decor).single())
            assertTrue(requireNotNull(browsingRail.config[SemanticsActions.ScrollBy].action)
                .invoke(0f, browsingRail.config[SemanticsProperties.VerticalScrollAxisRange].maxValue()))
            awaitFrame(decor, "actual rail scroll reaching its end") {
                val range = rail(roots(decor).single()).config[SemanticsProperties.VerticalScrollAxisRange]
                range.maxValue().isFinite() && range.value().isFinite() &&
                    range.maxValue() > 0f && range.maxValue() - range.value() <= 0.5f
            }
            val finalRoot = roots(decor).single()
            val viewport = rail(finalRoot).boundsInRoot
            assertSafeViewport(viewport, startInset)
            assertVisibleDestinationsAreClipped(finalRoot, viewport)
            val apps = destination(finalRoot, "Apps")
            assertInside("Apps visual target", apps.boundsInRoot, viewport)
            assertInside("Apps touch target", apps.touchBoundsInRoot, viewport)
            assertTrue("Apps must keep a 48dp touch target at mdpi",
                apps.touchBoundsInRoot.width >= 48f && apps.touchBoundsInRoot.height >= 48f)
            val label = nodes(finalRoot, unmerged = true).single {
                hasText(it, "Apps") && it.config.contains(SemanticsActions.GetTextLayoutResult)
            }
            val layouts = mutableListOf<TextLayoutResult>()
            assertTrue(requireNotNull(label.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
            val layout = layouts.single()
            assertEquals("Apps", layout.layoutInput.text.text)
            val labelGeometry = buildString {
                append("modeledStartInset=$startInset; constraints=${layout.layoutInput.constraints}; size=${layout.size}; ")
                append("paragraphWidth=${layout.multiParagraph.width}; paragraphHeight=${layout.multiParagraph.height}; ")
                append("exceededMaxLines=${layout.multiParagraph.didExceedMaxLines}; ")
                append("overflowWidth=${layout.didOverflowWidth}; overflowHeight=${layout.didOverflowHeight}; ")
                append("maxLines=${layout.layoutInput.maxLines}; softWrap=${layout.layoutInput.softWrap}; ")
                append("fontSize=${layout.layoutInput.style.fontSize}; lineHeight=${layout.layoutInput.style.lineHeight}; ")
                append("fontScale=${activity.resources.configuration.fontScale}; lineCount=${layout.lineCount}; ")
                append("position=${label.positionInRoot}; textBounds=${label.boundsInRoot}; ")
                append("target=${apps.boundsInRoot}; touch=${apps.touchBoundsInRoot}; viewport=$viewport; ")
                for (line in 0 until layout.lineCount) {
                    append("line$line[start=${layout.getLineStart(line)}, end=${layout.getLineEnd(line)}, ")
                    append("visibleEnd=${layout.getLineEnd(line, visibleEnd = true)}, ")
                    append("ellipsized=${layout.isLineEllipsized(line)}]; ")
                }
            }
            println("Apps label geometry: $labelGeometry")
            assertFalse("The complete Apps label must fit without visual overflow: $labelGeometry",
                layout.hasVisualOverflow)
            assertTrue("The Apps label must have rendered lines", layout.lineCount > 0)
            assertEquals("The Apps word must remain on one line without an orphan character: $labelGeometry",
                1, layout.lineCount)
            var coveredCharacters = 0
            for (line in 0 until layout.lineCount) {
                assertEquals("Rendered lines must cover the label without gaps", coveredCharacters, layout.getLineStart(line))
                assertFalse("Apps line $line must not be ellipsized", layout.isLineEllipsized(line))
                coveredCharacters = layout.getLineEnd(line, visibleEnd = true)
            }
            assertEquals("All Apps characters must remain visible", "Apps".length, coveredCharacters)
            // boundsInRoot can be clipped: also require the full actual text layout
            // at its unmerged node position to fit, not just its clipped semantics.
            val position = label.positionInRoot
            val textBounds = Rect(position.x, position.y,
                position.x + layout.size.width, position.y + layout.size.height)
            assertInside("Complete Apps text", textBounds, viewport)
            assertInside("Apps text within destination", textBounds, apps.boundsInRoot)
            assertInside("Apps text without semantic clipping", textBounds, label.boundsInRoot)
            assertFalse("Removed clients must not remain in navigation", nodes(finalRoot).any {
                hasText(it, "SSH") || hasText(it, "Desktops")
            })
            val account = destination(finalRoot, "Settings")
            assertInside("Account visual target", account.boundsInRoot, viewport)
            assertInside("Account touch target", account.touchBoundsInRoot, viewport)
            assertTrue("Account must keep a 48dp touch target at mdpi",
                account.touchBoundsInRoot.width >= 48f && account.touchBoundsInRoot.height >= 48f)
            assertFalse(account.config.contains(SemanticsProperties.Disabled))
            assertTrue(requireNotNull(account.config[SemanticsActions.OnClick].action).invoke())
            awaitFrame(decor, "actual Account selection callback and content") {
                selections == listOf(MobileTab.Account) &&
                    nodes(roots(decor).single()).any { hasText(it, "Chosen: Settings") } &&
                    destination(roots(decor).single(), "Settings").config[SemanticsProperties.Selected]
            }
            assertSafeViewport(rail(roots(decor).single()).boundsInRoot, startInset)
            assertEquals(Triple(32, 24, startInset), observedInsets.get())
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            for (cleanup in listOf<() -> Unit>(
                { controller.close() },
                { host?.disposeComposition() },
                { compose.close() },
                { shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS) },
                { ShadowChoreographer.setFrameDelay(frameDelay) },
                { ShadowChoreographer.setPaused(wasPaused) },
            )) {
                try { cleanup() } catch (failure: Throwable) {
                    val previous = cleanupFailure
                    if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
                }
            }
            cleanupFailure?.let { failure ->
                primaryFailure?.addSuppressed(failure) ?: throw failure
            }
        }
    }

    private fun assertSafeViewport(bounds: Rect, startInset: Int) {
        assertTrue("Rail viewport must exclude the ${startInset}px start inset: $bounds", bounds.left >= startInset - 0.5f)
        assertTrue("Rail must retain 104dp of usable content width at mdpi: $bounds", bounds.width >= 103.5f)
        assertTrue("Rail viewport must exclude the 32px status bar: $bounds", bounds.top >= 31.5f)
        assertTrue("Rail viewport must exclude the 24px navigation bar: $bounds", bounds.bottom <= 388.5f)
        assertTrue("Rail viewport must remain usable", bounds.width > 0f && bounds.height > 200f)
    }

    private fun assertInside(label: String, bounds: Rect, viewport: Rect) {
        assertTrue("$label must have visible area: $bounds", bounds.width > 0f && bounds.height > 0f)
        assertTrue("$label must stay inside the rail viewport: $bounds within $viewport",
            bounds.left >= viewport.left - 0.5f && bounds.right <= viewport.right + 0.5f &&
                bounds.top >= viewport.top - 0.5f && bounds.bottom <= viewport.bottom + 0.5f)
    }

    private fun assertVisibleDestinationsAreClipped(root: ViewRootForTest, viewport: Rect) {
        val visible = mobileDestinations.map { destination(root, it.label).boundsInRoot }
            .filter { it.width > 0f && it.height > 0f }
        assertTrue("At least one navigation destination must be visible", visible.isNotEmpty())
        visible.forEach { assertInside("Visible destination", it, viewport) }
    }

    private fun rail(root: ViewRootForTest): SemanticsNode = nodes(root).single {
        it.config.contains(SemanticsProperties.VerticalScrollAxisRange) &&
            it.config.contains(SemanticsActions.ScrollBy)
    }

    private fun destination(root: ViewRootForTest, label: String): SemanticsNode = nodes(root)
        .filter { hasText(it, label) }.mapNotNull { start ->
            var current: SemanticsNode? = start
            while (current != null) {
                val node = current
                if (node.config.contains(SemanticsProperties.Selected) &&
                    node.config.contains(SemanticsActions.OnClick)) return@mapNotNull node
                current = node.parent
            }
            null
        }.distinctBy { it.id }.single()

    private fun hasText(node: SemanticsNode, text: String): Boolean =
        node.config.contains(SemanticsProperties.Text) &&
            node.config[SemanticsProperties.Text].any { it.text == text }

    private fun nodes(root: ViewRootForTest, unmerged: Boolean = false): List<SemanticsNode> = buildList {
        fun visit(node: SemanticsNode) {
            add(node)
            node.children.forEach(::visit)
        }
        visit(if (unmerged) root.semanticsOwner.unmergedRootSemanticsNode else root.semanticsOwner.rootSemanticsNode)
    }

    private fun roots(view: View): List<ViewRootForTest> = buildList {
        fun visit(current: View) {
            if (current is ViewRootForTest) add(current)
            if (current is ViewGroup) repeat(current.childCount) { visit(current.getChildAt(it)) }
        }
        visit(view)
    }

    private fun awaitFrame(decor: View, description: String,
        width: Int = 900, height: Int = 412, refreshLayout: Boolean = false,
        diagnostics: () -> String = { "" }, ready: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
        var previousGeometry: List<List<Int>>? = null
        do {
            if (refreshLayout) androidx.compose.runtime.snapshots.Snapshot.sendApplyNotifications()
            shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            if (refreshLayout) {
                roots(decor).forEach { root ->
                    generateSequence(root.view) { it.parent as? View }.forEach { it.forceLayout() }
                }
                decor.forceLayout()
            }
            decor.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
            decor.layout(0, 0, width, height)
            roots(decor).forEach { it.measureAndLayoutForTest() }
            val geometry = if (refreshLayout) roots(decor).flatMap { root ->
                generateSequence(root.view) { it.parent as? View }.map {
                    listOf(it.left, it.top, it.width, it.height, it.measuredWidth, it.measuredHeight)
                }.toList()
            } else null
            val settled = !refreshLayout || (geometry == previousGeometry && roots(decor).all { root ->
                generateSequence(root.view) { it.parent as? View }.all {
                    !it.isLayoutRequested && it.width > 0 && it.height > 0 &&
                        it.width == it.measuredWidth && it.height == it.measuredHeight
                }
            })
            if (settled && ready()) return
            previousGeometry = geometry
            Thread.sleep(2)
        } while (System.nanoTime() < deadline)
        fail("Timed out waiting for $description; no rail geometry or activation pass established; ${diagnostics()}")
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
