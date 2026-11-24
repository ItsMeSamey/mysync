package com.smallthingz.centeral

import android.app.Dialog
import android.content.ContextWrapper
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.input.InputModeManager
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import com.smallthingz.centeral.transfer.FileTransferRuntime
import com.smallthingz.centeral.transfer.FileTransferProvider
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import com.smallthingz.centeral.transfer.TransferForegroundSession
import com.smallthingz.centeral.transfer.TRANSFER_PROTOCOL
import com.smallthingz.centeral.livefolder.SafCopyProcessEnvironment
import com.smallthingz.centeral.livefolder.SafCopyProcessOwner
import com.smallthingz.centeral.livefolder.SafUploadProcessEnvironment
import com.smallthingz.centeral.livefolder.SafUploadProcessOwner
import com.smallthingz.centeral.livefolder.SafExportProcessOwner
import com.smallthingz.centeral.livefolder.SafExportDraftProcessOwner
import com.smallthingz.centeral.sharedfolders.SharedFoldersController
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryGateway
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryModel
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryOwner
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryRow
import com.smallthingz.centeral.managedsync.ManagedRemovalRecoverySubmission
import java.time.Duration
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.ExecutorService
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.job
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.android.controller.ActivityController
import org.robolectric.android.controller.ServiceController
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.LooperMode
import org.robolectric.shadow.api.Shadow
import org.robolectric.shadows.ShadowChoreographer
import org.robolectric.shadows.ShadowDialog
import org.robolectric.util.ReflectionHelpers

/** Real Activity/Compose focus and callbacks with a local, synthetic JNI snapshot. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], qualifiers = "w480dp-h800dp-mdpi", shadows = [DashboardRowIdentityTest.NoNativeLibrary::class])
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class DashboardRowIdentityTest {
    @Test
    @Config(shadows = [NoNativeLibrary::class, DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
    fun sendShortcutsKeepContentAndPrimarySelectionTogether() {
        withDashboard(snapshot(), initializeSyncScheduler = true, initializeTransferService = true) { controller, owner ->
            val provider = checkNotNull(NoNativeLibrary.shortcutProvider.get())
            val activityShadow = shadowOf(controller.get())
            val startupIntent = activityShadow.peekNextStartedActivity()
            val startupPermission = activityShadow.lastRequestedPermission
            fun navigation(label: String): SemanticsNode? = activityNodes(controller).singleOrNull {
                it.config.contains(SemanticsActions.OnClick) &&
                    it.config.contains(SemanticsProperties.Selected) &&
                    it.config.contains(SemanticsProperties.ContentDescription) &&
                    it.config[SemanticsProperties.ContentDescription] == listOf(label)
            }
            fun shortcut(label: String): SemanticsNode? = activityNodes(controller).singleOrNull {
                hasText(it, label) && it.config.contains(SemanticsActions.OnClick) &&
                    !it.config.contains(SemanticsProperties.Selected)
            }
            fun assertSelection(expected: String) {
                val labels = mobileDestinations.filter { it.primary }.map { it.label }
                for (label in labels) {
                    val item = requireNotNull(navigation(label)) { "Missing primary navigation: $label" }
                    assertEquals("Primary selection must agree with visible $expected content: $label",
                        label == expected, item.config[SemanticsProperties.Selected])
                }
            }
            fun assertNoMutation() {
                assertTrue("Navigation must not send a request", NoNativeLibrary.requests.isEmpty())
                assertEquals("Navigation reuses the registered transfer listener", 1, provider.registrations.get())
                assertTrue("Only registration and read operations are admitted: ${provider.unexpectedOperations}",
                    provider.unexpectedOperations.isEmpty())
                assertNull(owner.snapshot().dashboard.operation)
                assertSame("Navigation must not open a picker", startupIntent, activityShadow.peekNextStartedActivity())
                assertSame("Navigation must not request permissions", startupPermission, activityShadow.lastRequestedPermission)
            }
            for ((destination, content) in listOf("People" to "Connect another account", "Devices" to "Your devices")) {
                awaitFrame(controller, "Files primary navigation") { navigation("Files") != null }
                click(requireNotNull(navigation("Files")))
                awaitFrame(controller, "Files content") { button(activityNodes(controller), "Send files") != null }
                assertSelection("Files")
                click(requireNotNull(button(activityNodes(controller), "Send files")))
                awaitFrame(controller, "Send empty-recipient $destination shortcut") { shortcut(destination) != null }
                assertTrue("The empty-recipient shortcut follows a successful Provider read", provider.recipientReads.get() > 0)
                click(requireNotNull(shortcut(destination)))
                // Wait for content, never for the selection being asserted: a stale bar must fail.
                awaitFrame(controller, "$destination content after Send shortcut") {
                    activityNodes(controller).any { hasText(it, content) }
                }
                assertSelection(destination)
                assertNoMutation()
                // The physical observation frame was captured near the start of the Material animation.
                // Pump a bounded 512ms of fixture frames, then keep semantics and rendered evidence separate.
                repeat(32) { awaitFrame(controller, "settled shortcut frame") { true } }
                assertTrue(activityNodes(controller).any { hasText(it, content) })
                assertSelection(destination)
                assertNoMutation()
                if (destination == "Devices") {
                    assertTrue(activityNodes(controller).any { hasText(it, "No linked devices") })
                    assertFalse(activityNodes(controller).any { hasText(it, "Add another device to connect your devices.") })
                }
                val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")
                if (!captureDirectory.isNullOrBlank()) {
                    val decor = controller.get().window.decorView
                    check(decor.width in 1..480 && decor.height in 1..800)
                    val image = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                        android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        decor.draw(android.graphics.Canvas(image))
                        val directory = java.io.File(captureDirectory).toPath()
                        check(java.nio.file.Files.isDirectory(directory))
                        val output = directory.resolve("send-shortcut-${destination.lowercase()}-settled-480x800.png")
                        java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                            java.nio.file.StandardOpenOption.WRITE).use {
                            check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                        }
                        println("Owned Send shortcut PNG: $output")
                    } finally { image.recycle() }
                }
            }
            // The same live page shows one first-use instruction once a current device exists.
            NoNativeLibrary.snapshot.set(JSONObject(snapshot()).put("devices", JSONArray().put(
                JSONObject().put("id", "a".repeat(64)).put("name", "This phone")
                    .put("platform", "android").put("current", true).put("revoked", false),
            )).toString())
            awaitFrame(controller, "current device connection guidance") {
                activityNodes(controller).any { hasText(it, "Add another device to share files and app settings between your devices.") }
            }
            assertFalse(activityNodes(controller).any { hasText(it, "Add another device to connect your devices.") })
            assertTrue(activityNodes(controller).any { hasText(it, "Other accounts receive only the access you share.") })
            assertFalse(activityNodes(controller).any { hasText(it, "No linked devices") })
            assertSelection("Devices")
            assertNoMutation()
        }
    }

    @Test
    @Config(qualifiers = "w960dp-h480dp-land-mdpi")
    fun embeddedSyncTransportFailureUsesSafeFeedbackAndKeepsRecoveryControls() {
        val injected = IllegalStateException("IPC protocol error: fixture-private-payload")
        check(NoNativeLibrary.syncIdentityFailure.compareAndSet(null, injected))
        NoNativeLibrary.syncIdentityCalls.set(0)
        try {
            withDashboard(snapshot(), initializeSyncScheduler = true) { controller, owner ->
                val activityShadow = shadowOf(controller.get())
                val originalIntent = activityShadow.peekNextStartedActivity()
                val originalPermission = activityShadow.lastRequestedPermission
                val originalGeneration = owner.snapshot().accountGeneration
                fun filesNavigation() = activityNodes(controller).singleOrNull {
                    hasText(it, "Files") && it.config.contains(SemanticsActions.OnClick) &&
                        it.config.contains(SemanticsProperties.Selected)
                }
                awaitFrame(controller, "Files navigation for sync failure") { filesNavigation() != null }
                click(requireNotNull(filesNavigation()))
                val message = BuiltinSyncFailureKind.Unavailable.presentation
                fun feedbackReady(): Boolean {
                    val nodes = activityNodes(controller)
                    val refresh = button(nodes, "Refresh and sync")
                    val add = button(nodes, "Add folder")
                    return nodes.any { hasText(it, message) } && refresh != null && add != null &&
                        !refresh.config.contains(SemanticsProperties.Disabled) &&
                        add.config.contains(SemanticsProperties.Disabled)
                }
                awaitFrame(controller, "safe built-in transport failure and recovery controls", ::feedbackReady)
                assertTrue("The real built-in owner capture must reach the synthetic JNI failure",
                    NoNativeLibrary.syncIdentityCalls.get() > 0)
                // Match the existing fixture's bounded Material draw settlement, not a new deadline.
                repeat(32) { awaitFrame(controller, "settled sync failure frame", ::feedbackReady) }
                val nodes = activityNodes(controller)
                assertFalse(nodes.any { node -> node.config.contains(SemanticsProperties.Text) &&
                    node.config[SemanticsProperties.Text].any { text ->
                        text.text.contains("fixture-private") || text.text.contains("IPC protocol error") ||
                            text.text.contains("parseBuiltinSyncOwner")
                    }
                })
                val decor = controller.get().window.decorView
                val feedback = nodes.single { hasText(it, message) }.boundsInRoot
                assertTrue(feedback.width > 0f && feedback.height > 0f && feedback.left >= 0f &&
                    feedback.top >= 0f && feedback.right <= decor.width && feedback.bottom <= decor.height)
                assertTrue(requireNotNull(filesNavigation()).config[SemanticsProperties.Selected])
                assertTrue("Failure presentation must not mutate provider state", NoNativeLibrary.requests.isEmpty())
                assertNull(owner.snapshot().dashboard.operation)
                assertEquals(originalGeneration, owner.snapshot().accountGeneration)
                assertSame(originalIntent, activityShadow.peekNextStartedActivity())
                assertSame(originalPermission, activityShadow.lastRequestedPermission)
                val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")
                if (!captureDirectory.isNullOrBlank()) {
                    check(decor.width == 960 && decor.height == 480)
                    val image = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                        android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        decor.draw(android.graphics.Canvas(image))
                        val directory = java.io.File(captureDirectory).toPath()
                        check(java.nio.file.Files.isDirectory(directory))
                        val output = directory.resolve("files-sync-unavailable-landscape.png")
                        java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                            java.nio.file.StandardOpenOption.WRITE).use {
                            check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                        }
                        println("Owned synthetic Sync failure PNG: $output")
                    } finally { image.recycle() }
                }
            }
        } finally {
            check(NoNativeLibrary.syncIdentityFailure.compareAndSet(injected, null))
            NoNativeLibrary.syncIdentityCalls.set(0)
        }
    }

    @Test
    @Config(qualifiers = "w960dp-h480dp-land-mdpi")
    fun filesToolbarKeepsActualTabsAndFocusAcrossEmbeddedModeChanges() {
        withDashboard(snapshot(), initializeSyncScheduler = true) { controller, owner ->
            val initialIntent = shadowOf(controller.get()).peekNextStartedActivity()
            val initialPermission = shadowOf(controller.get()).lastRequestedPermission
            val initialBootstrap = NoNativeLibrary.bootstrapCalls.get()
            val labels = listOf("Folder sync", "Send files", "App folders")
            fun tabs() = labels.associateWith { label -> activityNodes(controller).single {
                hasText(it, label) && it.config.contains(SemanticsActions.OnClick) &&
                    it.config.contains(SemanticsProperties.Selected)
            } }
            fun focused(node: SemanticsNode) = node.config.contains(SemanticsProperties.Focused) && node.config[SemanticsProperties.Focused]
            // The expanded rail labels its selectable item with Text, unlike the compact bar's description.
            fun filesNavigation() = activityNodes(controller).singleOrNull {
                hasText(it, "Files") && it.config.contains(SemanticsActions.OnClick) &&
                    it.config.contains(SemanticsProperties.Selected)
            }
            awaitFrame(controller, "actual landscape Files navigation") { filesNavigation() != null }
            click(requireNotNull(filesNavigation()))
            awaitFrame(controller, "actual Files toolbar contributes all tabs and Sync actions") {
                button(activityNodes(controller), "Refresh and sync") != null && button(activityNodes(controller), "Add folder") != null
            }
            val originalIds = tabs().mapValues { it.value.id }
            val refresh = requireNotNull(button(activityNodes(controller), "Refresh and sync"))
            val controls = tabs().values.toList() + refresh + requireNotNull(button(activityNodes(controller), "Add folder"))
            val viewport = roots(controller.get().window.decorView).single().semanticsOwner.rootSemanticsNode.boundsInRoot
            controls.forEach { control ->
                assertTrue("Measured complete landscape controls share a row", kotlin.math.abs(control.boundsInRoot.center.y - refresh.boundsInRoot.center.y) < 1f)
                val target = control.touchBoundsInRoot
                assertTrue(target.width >= 48f && target.height >= 48f && target.left >= viewport.left &&
                    target.top >= viewport.top && target.right <= viewport.right && target.bottom <= viewport.bottom)
                val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                assertTrue(requireNotNull(control.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                val text = layouts.single()
                assertEquals(text.layoutInput.text.length, text.getLineEnd(text.lineCount - 1))
                repeat(text.lineCount) { assertFalse(text.isLineEllipsized(it)) }
            }
            val toolbarDecor = controller.get().window.decorView
            val toolbarRoot = roots(toolbarDecor).single()
            // Admit this actual Activity window once, as in the shared toolbar fixture.
            // This never selects a semantic target or restores focus after a route change.
            controller.windowFocusChanged(true)
            awaitFrame(controller, "actual Files toolbar window has focus") {
                toolbarDecor.hasWindowFocus() && toolbarRoot.view.hasWindowFocus() &&
                    ReflectionHelpers.callInstanceMethod<androidx.compose.ui.platform.WindowInfo>(
                        toolbarRoot, "getWindowInfo").isWindowFocused
            }
            fun tabObservation(stage: String, expected: String) {
                val all = activityNodes(controller)
                val observed = labels.joinToString { label ->
                    val matches = all.filter { hasText(it, label) && it.config.contains(SemanticsActions.OnClick) &&
                        it.config.contains(SemanticsProperties.Selected) }
                    "$label=" + matches.joinToString { "id=${it.id},selected=${it.config[SemanticsProperties.Selected]},focused=${focused(it)}" }
                }
                val target = all.singleOrNull { hasText(it, expected) && it.config.contains(SemanticsActions.OnClick) &&
                    it.config.contains(SemanticsProperties.Selected) }
                println("toolbar[$stage;expected=$expected;$observed;" +
                    "selected=${target?.config?.get(SemanticsProperties.Selected)},focused=${target?.let(::focused)}," +
                    "syncActions=${button(all, "Refresh and sync") != null}," +
                    "peopleActions=${all.count { hasText(it, "People") && it.config.contains(SemanticsActions.OnClick) }}," +
                    "windowFocus=${toolbarDecor.hasWindowFocus()}/${toolbarRoot.view.hasWindowFocus()}]")
            }
            for (selected in listOf("Send files", "Folder sync", "App folders", "Folder sync")) {
                val tab = tabs().getValue(selected)
                assertTrue(requireNotNull(tab.config[SemanticsActions.RequestFocus].action).invoke())
                awaitFrame(controller, "explicit $selected keyboard focus") { focused(tabs().getValue(selected)) }
                tabObservation("before-enter", selected)
                var keyFailure: Throwable? = null
                try {
                    assertTrue(controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER)))
                } catch (failure: Throwable) { keyFailure = failure; throw failure }
                finally {
                    try { assertTrue(controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                    catch (failure: Throwable) { keyFailure?.addSuppressed(failure) ?: throw failure }
                }
                try {
                    // Preserve the original one-deadline compound acceptance condition.
                    awaitFrame(controller, "actual $selected route keeps its selected focused tab") {
                        val current = tabs()
                        current.getValue(selected).config[SemanticsProperties.Selected] && focused(current.getValue(selected)) &&
                            (selected != "Folder sync" || button(activityNodes(controller), "Refresh and sync") != null)
                    }
                } catch (failure: Throwable) {
                    try {
                        tabObservation("failed-after-enter", selected)
                        System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                            val image = android.graphics.Bitmap.createBitmap(toolbarDecor.width, toolbarDecor.height,
                                android.graphics.Bitmap.Config.ARGB_8888)
                            try {
                                toolbarDecor.draw(android.graphics.Canvas(image))
                                java.nio.file.Files.newOutputStream(java.io.File(directory).toPath().resolve(
                                    "files-toolbar-composed-landscape-failure.png"), java.nio.file.StandardOpenOption.CREATE_NEW,
                                    java.nio.file.StandardOpenOption.WRITE).use { check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it)) }
                            } finally { image.recycle() }
                        }
                    } catch (diagnosticFailure: Throwable) { failure.addSuppressed(diagnosticFailure) }
                    throw failure
                }
                tabObservation("after-enter", selected)
                val current = tabs()
                assertEquals("The same three tabs move without duplicate composition", originalIds, current.mapValues { it.value.id })
                labels.forEach { assertEquals(it == selected, current.getValue(it).config[SemanticsProperties.Selected]) }
                assertTrue(NoNativeLibrary.requests.isEmpty())
                assertNull(owner.snapshot().dashboard.operation)
                assertEquals(initialBootstrap, NoNativeLibrary.bootstrapCalls.get())
                assertSame(initialIntent, shadowOf(controller.get()).peekNextStartedActivity())
                assertSame(initialPermission, shadowOf(controller.get()).lastRequestedPermission)
            }
            val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }
            if (captureDirectory != null) {
                val decor = controller.get().window.decorView
                val image = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                try {
                    decor.draw(android.graphics.Canvas(image))
                    java.nio.file.Files.newOutputStream(java.io.File(captureDirectory).toPath().resolve("files-toolbar-composed-landscape.png"),
                        java.nio.file.StandardOpenOption.CREATE_NEW, java.nio.file.StandardOpenOption.WRITE).use {
                        check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                    }
                } finally { image.recycle() }
            }
            fun activateSendBeforePlacement() {
                val tab = tabs().getValue("Send files")
                assertTrue(requireNotNull(tab.config[SemanticsActions.RequestFocus].action).invoke())
                awaitFrame(controller, "Send tab focused before cancellation scenario") { focused(tabs().getValue("Send files")) }
                var primary: Throwable? = null
                try { assertTrue(controller.get().dispatchKeyEvent(android.view.KeyEvent(
                    android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))) }
                catch (failure: Throwable) { primary = failure; throw failure }
                finally {
                    try { assertTrue(controller.get().dispatchKeyEvent(android.view.KeyEvent(
                        android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))) }
                    catch (failure: Throwable) { primary?.addSuppressed(failure) ?: throw failure }
                }
            }
            fun restoreSyncWithoutFocusRepair() {
                click(tabs().getValue("Folder sync"))
                awaitFrame(controller, "Sync restored after cancellation scenario") {
                    tabs().getValue("Folder sync").config[SemanticsProperties.Selected] &&
                        button(activityNodes(controller), "Refresh and sync") != null
                }
                assertEquals(originalIds, tabs().mapValues { it.value.id })
            }
            // Input delivered after activation but before layout owns the next choice.
            // Do not request the expected tab's focus after either route change.
            activateSendBeforePlacement()
            controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_TAB))
            controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_TAB))
            // Read the actual result of the complete Tab down/up before any fixture layout pump.
            val newerFocusedTab = tabs().values.single(::focused)
            assertTrue("Tab must choose a newer control before the pending move",
                newerFocusedTab.id != tabs().getValue("Send files").id)
            println("toolbar[newer-key-choice;id=${newerFocusedTab.id};selectedSend=${tabs().getValue("Send files").config[SemanticsProperties.Selected]}]")
            awaitFrame(controller, "Send route preserves the actual newer Tab focus choice") {
                val current = tabs()
                current.getValue("Send files").config[SemanticsProperties.Selected] &&
                    current.values.singleOrNull { it.id == newerFocusedTab.id }?.let(::focused) == true
            }
            assertEquals("A newer keyboard choice must survive the same tab movement", originalIds, tabs().mapValues { it.value.id })
            assertFalse("An older tab move must not override later keyboard input", focused(tabs().getValue("Send files")))
            restoreSyncWithoutFocusRepair()
            activateSendBeforePlacement()
            controller.windowFocusChanged(false)
            awaitFrame(controller, "Send route while original window loses focus") {
                !toolbarDecor.hasWindowFocus() && tabs().getValue("Send files").config[SemanticsProperties.Selected]
            }
            controller.windowFocusChanged(true)
            awaitFrame(controller, "Owned window returns without replaying old tab focus") { toolbarDecor.hasWindowFocus() }
            assertFalse("Window return must not replay an expired tab move", focused(tabs().getValue("Send files")))
            restoreSyncWithoutFocusRepair()
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
            assertEquals(initialBootstrap, NoNativeLibrary.bootstrapCalls.get())
            assertSame(initialIntent, shadowOf(controller.get()).peekNextStartedActivity())
            assertSame(initialPermission, shadowOf(controller.get()).lastRequestedPermission)
        }
    }

    @Test
    @Config(qualifiers = "w360dp-h480dp-mdpi")
    fun deviceSearchKeepsInventorySelectionAndRecoveryAtCompactSize() = inspectDeviceSearch(1f, "font-1")

    @Test
    @Config(qualifiers = "w360dp-h480dp-mdpi")
    fun deviceSearchKeepsInventorySelectionAndRecoveryAtLargeText() = inspectDeviceSearch(2f, "font-2")

    @Test
    @Config(qualifiers = "w360dp-h640dp-mdpi")
    fun renameDeviceEditorValidatesCancelsAndKeepsARejectedDraftAtLargeText() {
        val priorScale = org.robolectric.RuntimeEnvironment.getApplication().resources.configuration.fontScale
        org.robolectric.RuntimeEnvironment.setFontScale(2f)
        val deviceId = publicId("a")
        val original = "This phone"
        val rejection = "The provider could not save this name."
        val initial = JSONObject(snapshot()).put("devices", JSONArray().put(JSONObject()
            .put("id", deviceId).put("name", original).put("platform", "android")
            .put("current", true).put("revoked", false))).toString()
        NoNativeLibrary.renameRejection.set(rejection)
        try {
            withDashboard(initial) { controller, owner ->
                assertEquals(2f, controller.get().resources.configuration.fontScale, 0.001f)
                fun rename() = button(activityNodes(controller), "Rename device")
                fun dialog() = removeDialog("Rename device")
                fun dialogButton(label: String) = button(dialog()?.second.orEmpty(), label)
                fun field() = dialog()?.second.orEmpty().singleOrNull { it.config.contains(SemanticsActions.SetText) }
                fun edit(value: String) {
                    assertTrue(requireNotNull(requireNotNull(field()).config[SemanticsActions.SetText].action)
                        .invoke(androidx.compose.ui.text.AnnotatedString(value)))
                    awaitFrame(controller, "renaming draft updated") {
                        field()?.config?.get(SemanticsProperties.EditableText)?.text == value
                    }
                }
                fun deviceDetails() = activityNodes(controller).singleOrNull {
                    it.config.contains(SemanticsActions.OnClick) &&
                        it.config.contains(SemanticsProperties.ContentDescription) &&
                        it.config[SemanticsProperties.ContentDescription] == listOf("Details for $original")
                }
                awaitFrame(controller, "current device details") { deviceDetails() != null }
                click(requireNotNull(deviceDetails()))
                awaitFrame(controller, "eligible rename action") {
                    rename()?.let { !it.config.contains(SemanticsProperties.Disabled) } == true
                }
                val trigger = requireNotNull(rename())
                focus(controller, trigger)
                fun open() {
                    click(requireNotNull(rename()))
                    awaitFrame(controller, "rename editor with current name") {
                        field()?.config?.get(SemanticsProperties.EditableText)?.text == original
                    }
                    val decor = requireNotNull(dialog()?.first?.window).decorView
                    assertEquals(360, decor.width)
                    assertEquals(640, decor.height)
                    val input = ReflectionHelpers.callInstanceMethod<InputModeManager>(roots(decor).single(), "getInputModeManager")
                    assertTrue(input.requestInputMode(InputMode.Keyboard))
                    assertTrue(requireNotNull(requireNotNull(field()).config[SemanticsActions.RequestFocus].action).invoke())
                    awaitFrame(controller, "device name field focused") { field()?.let(::isFocused) == true }
                }
                fun cancel() {
                    click(requireNotNull(dialogButton("Cancel")))
                    awaitFrame(controller, "rename dialog closed") { dialog() == null }
                    controller.windowFocusChanged(true)
                    awaitFrame(controller, "focus returns to the same rename action") {
                        rename()?.let { it.id == trigger.id && isFocused(it) } == true
                    }
                }
                open()
                edit("  ")
                awaitFrame(controller, "inline blank device name error") {
                    dialog()?.second.orEmpty().any { hasText(it, "Enter a device name.") } &&
                        dialogButton("Save")?.config?.contains(SemanticsProperties.Disabled) == true
                }
                cancel()
                assertTrue(NoNativeLibrary.requests.isEmpty())

                open()
                val draft = "  Work phone  "
                edit(draft)
                val save = requireNotNull(dialogButton("Save"))
                click(save)
                requireNotNull(save.config[SemanticsActions.OnClick].action).invoke()
                awaitFrame(controller, "one rejection with the original draft") {
                    owner.snapshot().dashboard.operation == null && dialog()?.second.orEmpty().any { hasText(it, rejection) }
                }
                assertEquals(draft, requireNotNull(field()).config[SemanticsProperties.EditableText].text)
                val request = JSONObject(NoNativeLibrary.requests.single())
                assertEquals("rename_device", request.getString("operation"))
                assertEquals(deviceId, request.getString("device_id"))
                assertEquals("Work phone", request.getString("name"))
                System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                    val decor = requireNotNull(dialog()?.first?.window).decorView
                    val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                    try {
                        decor.draw(android.graphics.Canvas(bitmap))
                        val path = java.nio.file.Path.of(directory).resolve("device-rename-rejected-font-2-360x640.png")
                        java.nio.file.Files.newOutputStream(path, java.nio.file.StandardOpenOption.CREATE_NEW).use {
                            assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                        }
                    } finally { bitmap.recycle() }
                }
                cancel()
                assertEquals(1, NoNativeLibrary.requests.size)
                assertTrue(activityNodes(controller).any { hasText(it, original) })
            }
        } finally {
            NoNativeLibrary.renameRejection.set(null)
            org.robolectric.RuntimeEnvironment.setFontScale(priorScale)
        }
    }

    @Test
    @Config(qualifiers = "w360dp-h480dp-mdpi")
    fun confirmedLocalAddressIsReadableAtLargeText() {
        val priorScale = org.robolectric.RuntimeEnvironment.getApplication().resources.configuration.fontScale
        org.robolectric.RuntimeEnvironment.setFontScale(2f)
        val deviceId = publicId("a")
        val initial = JSONObject(snapshot()).put("devices", JSONArray().put(JSONObject()
            .put("id", deviceId).put("name", "Studio laptop").put("platform", "linux"))).toString()
        val endpoint = "192.0.2.3:4242"
        val response = JSONObject().put("result", "connection_metrics")
            .put("provider_generation", NoNativeLibrary.renderProviderGeneration)
            .put("data", JSONArray().put(JSONObject().put("account_public_key", publicId("f"))
                .put("device_id", deviceId).put("route", "direct").put("remote_endpoint", endpoint)
                .put("selected_local_candidate", JSONObject().put("endpoint", endpoint))))
        try {
            check(NoNativeLibrary.renderConnectionMetrics.compareAndSet(null, response.toString()))
            withDashboard(initial) { controller, _ ->
                val decor = controller.get().window.decorView
                val label = "Linux · Connected · Direct · local address"
                fun status(text: String = label): SemanticsNode? {
                    fun find(node: SemanticsNode): SemanticsNode? {
                        if (hasText(node, text) && node.config.contains(SemanticsActions.GetTextLayoutResult)) return node
                        return node.children.firstNotNullOfOrNull(::find)
                    }
                    return find(roots(decor).single().semanticsOwner.unmergedRootSemanticsNode)
                }
                val condensed = "Connected · Direct · local address"
                awaitFrame(controller, "generation-bound confirmed local address") { status(condensed) != null }
                assertEquals(listOf(label), requireNotNull(status(condensed)).config[SemanticsProperties.ContentDescription])
                val details = activityNodes(controller).single {
                    it.config.contains(SemanticsProperties.ContentDescription) &&
                        it.config[SemanticsProperties.ContentDescription] == listOf("Details for Studio laptop") &&
                        it.config.contains(SemanticsActions.OnClick)
                }
                click(details)
                awaitFrame(controller, "expanded platform and confirmed local address") { status() != null }
                val node = requireNotNull(status("Studio laptop"))
                fun scrollFor(item: SemanticsNode) = generateSequence(item.parent) { it.parent }.first {
                    it.config.contains(SemanticsActions.ScrollBy) && it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
                }
                val scroll = scrollFor(node)
                val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
                val delta = (node.positionInRoot.y - scroll.boundsInRoot.top)
                    .coerceIn(-range.value(), range.maxValue() - range.value())
                if (delta != 0f) {
                    val destination = java.lang.Math.round(range.value() + delta).toFloat()
                    assertTrue(requireNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                    awaitFrame(controller, "ordinary scroll settles on local address") {
                        status()?.let { scrollFor(it).config[SemanticsProperties.VerticalScrollAxisRange].value() == destination } == true
                    }
                }
                val shown = requireNotNull(status())
                val layout = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                assertTrue(requireNotNull(shown.config[SemanticsActions.GetTextLayoutResult].action).invoke(layout))
                val text = layout.single()
                assertEquals(360, decor.width)
                assertEquals(480, decor.height)
                assertEquals(2f, text.layoutInput.density.fontScale, 0.001f)
                val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                try {
                    decor.draw(android.graphics.Canvas(bitmap))
                    val title = requireNotNull(status("Studio laptop"))
                    val titleLayouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                    assertTrue(requireNotNull(title.config[SemanticsActions.GetTextLayoutResult].action).invoke(titleLayouts))
                    val titleLayout = titleLayouts.single()
                    val lineHeight = with(titleLayout.layoutInput.density) { titleLayout.layoutInput.style.lineHeight.toPx() }
                    val x = title.positionInRoot.x.toInt() - 6 // mdpi, LTR fixture
                    val y = (title.positionInRoot.y + lineHeight / 2).toInt()
                    val ink = android.graphics.Color.luminance(bitmap.getPixel(x, y))
                    val surface = android.graphics.Color.luminance(bitmap.getPixel(x, y + 5))
                    assertTrue("Live mark contrasts against the title gutter at 2×",
                        (maxOf(ink, surface) + 0.05f) / (minOf(ink, surface) + 0.05f) >= 3f)
                    System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                        val path = java.nio.file.Path.of(directory).resolve("device-confirmed-local-address-font-2-360x480.png")
                        java.nio.file.Files.newOutputStream(path, java.nio.file.StandardOpenOption.CREATE_NEW).use {
                            assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                        }
                    }
                } finally { bitmap.recycle() }
                assertFalse("Full status must wrap within the row", text.hasVisualOverflow)
                assertEquals(label.length, text.getLineEnd(text.lineCount - 1, visibleEnd = true))
                val viewport = scrollFor(shown).boundsInRoot
                for (line in 0 until text.lineCount) {
                    assertFalse("Status line $line must not be ellipsized", text.isLineEllipsized(line))
                    val left = shown.positionInRoot.x + text.getLineLeft(line)
                    val right = shown.positionInRoot.x + text.getLineRight(line)
                    val top = shown.positionInRoot.y + text.getLineTop(line)
                    val bottom = shown.positionInRoot.y + text.getLineBottom(line)
                    assertTrue("Status line $line ($left, $top, $right, $bottom) must fit $viewport",
                        left >= viewport.left - 0.5f && right <= viewport.right + 0.5f &&
                            top >= viewport.top - 0.5f && bottom <= viewport.bottom + 0.5f)
                }
                assertTrue("Renderer fixture must not invoke a native mutation", NoNativeLibrary.requests.isEmpty())
            }
        } finally {
            NoNativeLibrary.renderConnectionMetrics.set(null)
            org.robolectric.RuntimeEnvironment.setFontScale(priorScale)
        }
    }

    private fun inspectDeviceSearch(fontScale: Float, captureName: String) {
        val priorScale = org.robolectric.RuntimeEnvironment.getApplication().resources.configuration.fontScale
        org.robolectric.RuntimeEnvironment.setFontScale(fontScale)
        try {
            val initial = JSONObject(snapshot()).put("devices", JSONArray().apply {
                fun device(id: String, name: String, platform: String, current: Boolean = false, revoked: Boolean = false) =
                    JSONObject().put("id", id.repeat(64)).put("name", name).put("platform", platform)
                        .put("current", current).put("revoked", revoked)
                put(device("a", "This phone", "android", current = true))
                put(device("b", "Work laptop", "linux"))
                put(device("c", "Work laptop", "windows"))
                repeat(8) { index -> put(device(index.toString(), "Studio $index", if (index % 2 == 0) "linux" else "android")) }
                put(device("9", "Retired tablet", "android", revoked = true))
            }).toString()
            val recoveryScanFailure = "Saved integration removal records could not be read.\n\n" +
                "The previous removal may still need attention. Its saved request and files have been retained. " +
                "No integration was removed again, and no cleanup has been marked complete.\n\n" +
                "Check again to read the original records when they are available. " +
                "Do not create another removal request for the same integration while this check is unresolved."
            withDashboard(initial, recoveryScanFailure = recoveryScanFailure) { controller, owner ->
                assertEquals(fontScale, controller.get().resources.configuration.fontScale, 0.001f)
                val activityShadow = shadowOf(controller.get())
                val startupIntent = activityShadow.peekNextStartedActivity()
                val startupPermission = activityShadow.lastRequestedPermission
                fun field() = activityNodes(controller).single { it.config.contains(SemanticsActions.SetText) }
                fun details() = activityNodes(controller).filter { node ->
                    node.config.contains(SemanticsActions.OnClick) && node.config.contains(SemanticsProperties.ContentDescription) &&
                        node.config[SemanticsProperties.ContentDescription].any { it.startsWith("Details for ") }
                }
                fun clearActions() = activityNodes(controller).filter { node ->
                    node.config.contains(SemanticsActions.OnClick) && node.config.contains(SemanticsProperties.ContentDescription) &&
                        node.config[SemanticsProperties.ContentDescription] == listOf("Clear device search")
                }
                fun selection(id: String) = activityNodes(controller).single { node ->
                    node.config.contains(SemanticsProperties.ToggleableState) && node.config.contains(SemanticsProperties.ContentDescription) &&
                        node.config[SemanticsProperties.ContentDescription] == listOf("Select Work laptop, ID ${id.repeat(12)}")
                }
                fun assertNoSideEffects() {
                    assertTrue("Search and selection must not invoke a native mutation", NoNativeLibrary.requests.isEmpty())
                    assertSame(startupIntent, activityShadow.peekNextStartedActivity())
                    assertSame(startupPermission, activityShadow.lastRequestedPermission)
                    assertNull(owner.snapshot().operation)
                    assertNull(owner.snapshot().dashboard.operation)
                }
                val nextStep = "Add another device to share files and app settings between your devices."
                awaitFrame(controller, "all eleven active device rows") { details().size == 11 }
                val fieldId = field().id
                fun query(value: String, count: Int) {
                    focus(controller, field())
                    assertTrue(requireNotNull(field().config[SemanticsActions.SetText].action)
                        .invoke(androidx.compose.ui.text.AnnotatedString(value)))
                    awaitFrame(controller, "filtered device rows for $value") {
                        details().size == count && field().config[SemanticsProperties.EditableText].text == value
                    }
                    assertEquals("Filtering must retain the input node", fieldId, field().id)
                    assertTrue("Filtering must retain keyboard focus", isFocused(field()))
                    assertNoSideEffects()
                }
                fun unmergedText(label: String): SemanticsNode {
                    val all = mutableListOf<SemanticsNode>()
                    fun visit(node: SemanticsNode) { all += node; node.children.forEach(::visit) }
                    roots(controller.get().window.decorView).forEach { visit(it.semanticsOwner.unmergedRootSemanticsNode) }
                    return all.single { hasText(it, label) && it.config.contains(SemanticsActions.GetTextLayoutResult) }
                }
                fun fullBounds(node: SemanticsNode) = androidx.compose.ui.geometry.Rect(
                    node.positionInRoot.x, node.positionInRoot.y,
                    node.positionInRoot.x + node.size.width, node.positionInRoot.y + node.size.height,
                )
                fun scrollingAncestor(node: SemanticsNode) = generateSequence(node.parent) { it.parent }.first {
                    it.config.contains(SemanticsProperties.VerticalScrollAxisRange) && it.config.contains(SemanticsActions.ScrollBy)
                }
                fun assertInside(label: String, bounds: androidx.compose.ui.geometry.Rect,
                    viewport: androidx.compose.ui.geometry.Rect) {
                    assertTrue("$label full geometry $bounds must be inside $viewport", bounds.width > 0f && bounds.height > 0f &&
                        bounds.left >= viewport.left - 0.5f && bounds.right <= viewport.right + 0.5f &&
                        bounds.top >= viewport.top - 0.5f && bounds.bottom <= viewport.bottom + 0.5f)
                }
                fun assertTextVisible(label: String, viewport: androidx.compose.ui.geometry.Rect) {
                    val node = unmergedText(label)
                    assertInside(label, fullBounds(node), viewport)
                    val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                    assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                    val layout = layouts.single()
                    assertEquals(label, layout.layoutInput.text.text)
                    // Paragraph allocation can exceed a wrap-content node even when every line fits.
                    assertFalse("$label must not overflow vertically", layout.didOverflowHeight)
                    assertFalse("$label must not omit lines", layout.multiParagraph.didExceedMaxLines)
                    assertTrue(layout.lineCount > 0)
                    assertEquals(0, layout.getLineStart(0))
                    assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1, visibleEnd = false))
                    assertEquals(label.trimEnd().length, layout.getLineEnd(layout.lineCount - 1, visibleEnd = true))
                    for (line in 0 until layout.lineCount) {
                        assertFalse("$label must not be ellipsized", layout.isLineEllipsized(line))
                        val glyphs = androidx.compose.ui.geometry.Rect(
                            node.positionInRoot.x + layout.getLineLeft(line), node.positionInRoot.y + layout.getLineTop(line),
                            node.positionInRoot.x + layout.getLineRight(line), node.positionInRoot.y + layout.getLineBottom(line),
                        )
                        assertInside("$label line $line in text node", glyphs, fullBounds(node))
                        assertInside("$label line $line in viewport", glyphs, viewport)
                    }
                }
                fun awaitSettledSearch() {
                    var previous: List<Float>? = null
                    var stable = 0
                    awaitFrame(controller, "settled search focus, label and page scrolling") {
                        val input = field()
                        val label = unmergedText("Search devices")
                        val page = scrollingAncestor(input)
                        val geometry = listOf(fullBounds(input), fullBounds(label), page.boundsInRoot)
                            .flatMap { listOf(it.left, it.top, it.right, it.bottom) } +
                            page.config[SemanticsProperties.VerticalScrollAxisRange].value()
                        stable = if (geometry == previous) stable + 1 else 0
                        previous = geometry
                        stable >= 3 && isFocused(input)
                    }
                }
                fun revealText(label: String) {
                    var previous: List<Float>? = null
                    var stable = 0
                    awaitFrame(controller, "settled text before scrolling") {
                        val current = unmergedText(label)
                        val scrolling = scrollingAncestor(current)
                        val geometry = listOf(fullBounds(current), scrolling.boundsInRoot)
                            .flatMap { listOf(it.left, it.top, it.right, it.bottom) } +
                            scrolling.config[SemanticsProperties.VerticalScrollAxisRange].value()
                        stable = if (geometry == previous) stable + 1 else 0
                        previous = geometry
                        stable >= 3
                    }
                    val errorNode = unmergedText(label)
                    val scrolling = scrollingAncestor(errorNode)
                    val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                    val delta = errorNode.positionInRoot.y - scrolling.boundsInRoot.top
                    val destination = java.lang.Math.round((range.value() + delta).coerceIn(0f, range.maxValue())).toFloat()
                    assertTrue(requireNotNull(scrolling.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                    awaitFrame(controller, "text scroll destination") {
                        scrollingAncestor(unmergedText(label)).config[SemanticsProperties.VerticalScrollAxisRange].value() == destination
                    }
                    assertTextVisible(label, scrollingAncestor(unmergedText(label)).boundsInRoot)
                    assertTrue("Revealing feedback must retain search focus", isFocused(field()))
                    assertTrue("Do not clear synthetic cleanup to make room", activityNodes(controller).any {
                        hasText(it, "Review cleanup")
                    })
                }
                fun writeSearchCapture(decor: View, state: String) {
                    System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                        val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                        try {
                            decor.draw(android.graphics.Canvas(bitmap))
                            val path = java.nio.file.Path.of(directory).resolve("device-search-$captureName-$state-360x480.png")
                            java.nio.file.Files.newOutputStream(path, java.nio.file.StandardOpenOption.CREATE_NEW).use {
                                assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                            }
                        } finally { bitmap.recycle() }
                    }
                }
                fun capture(state: String, visibleError: String? = null, visibleGuidance: String? = null) {
                    awaitSettledSearch()
                    val decor = controller.get().window.decorView
                    val input = field()
                    val viewport = scrollingAncestor(input).boundsInRoot
                    try {
                        assertInside("Focused search", fullBounds(input), viewport)
                        assertTextVisible("Search devices", viewport)
                        if (input.config[SemanticsProperties.EditableText].text.isEmpty()) {
                            assertTrue("Empty search has no Clear control", clearActions().isEmpty())
                        } else {
                            val clear = clearActions().single()
                            assertFalse(clear.config.contains(SemanticsProperties.Disabled))
                            assertInside("Clear layout", fullBounds(clear), viewport)
                            assertInside("Clear touch target", clear.touchBoundsInRoot, viewport)
                            val density = controller.get().resources.displayMetrics.density
                            assertTrue(clear.touchBoundsInRoot.width >= 48f * density && clear.touchBoundsInRoot.height >= 48f * density)
                        }
                        visibleError?.let { assertTextVisible(it, scrollingAncestor(unmergedText(it)).boundsInRoot) }
                        // Search was checked at its ordinary focused position.
                        // The affected guidance frame shows its own full text;
                        // the whole search/header need not remain onscreen.
                        visibleGuidance?.let {
                            assertTrue("First-device guidance follows search", fullBounds(unmergedText(it)).top >= fullBounds(input).bottom)
                            if (fontScale == 2f) {
                                assertTrue("Focused search capture retains keyboard focus", isFocused(input))
                                writeSearchCapture(decor, "$state-focused-search")
                            }
                            revealText(it)
                        }
                    } catch (failure: Throwable) {
                        runCatching {
                            val page = scrollingAncestor(input)
                            val range = page.config[SemanticsProperties.VerticalScrollAxisRange]
                            val label = unmergedText("Search devices")
                            val labelLayouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                            val labelLayoutRead = requireNotNull(label.config[SemanticsActions.GetTextLayoutResult].action).invoke(labelLayouts)
                            println(buildString {
                                append("Search layout failure: state=$state fontScale=$fontScale; ")
                                append("decor=${decor.width}x${decor.height} layoutRequested=${decor.isLayoutRequested}; ")
                                append("inputId=${input.id} focused=${isFocused(input)} full=${fullBounds(input)} clipped=${input.boundsInRoot}; ")
                                append("pageFull=${fullBounds(page)} pageClipped=${page.boundsInRoot} scroll=${range.value()} max=${range.maxValue()}; ")
                                append("labelFull=${fullBounds(label)} labelClipped=${label.boundsInRoot} layoutRead=$labelLayoutRead; ")
                                if (input.config.contains(SemanticsProperties.TextSelectionRange))
                                    append("selection=${input.config[SemanticsProperties.TextSelectionRange]}; ")
                                labelLayouts.forEach { layout ->
                                    append("labelLayout[size=${layout.size} constraints=${layout.layoutInput.constraints} ")
                                    append("text=${layout.layoutInput.text.text} density=${layout.layoutInput.density} ")
                                    append("overflowWidth=${layout.didOverflowWidth} overflowHeight=${layout.didOverflowHeight}]; ")
                                    for (line in 0 until layout.lineCount)
                                        append("line$line[left=${layout.getLineLeft(line)} right=${layout.getLineRight(line)} ")
                                            .append("top=${layout.getLineTop(line)} bottom=${layout.getLineBottom(line)} ")
                                            .append("start=${layout.getLineStart(line)} end=${layout.getLineEnd(line)} ")
                                            .append("visibleEnd=${layout.getLineEnd(line, visibleEnd = true)} ellipsis=${layout.isLineEllipsized(line)}]; ")
                                }
                            })
                        }.exceptionOrNull()?.let { failure.addSuppressed(it) }
                        // Keep the image attempt independent of semantic diagnostics.
                        runCatching {
                            System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                                val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                                try {
                                    decor.draw(android.graphics.Canvas(bitmap))
                                    val path = java.nio.file.Path.of(directory)
                                        .resolve("device-search-$captureName-$state-layout-failure-360x480.png")
                                    java.nio.file.Files.newOutputStream(path, java.nio.file.StandardOpenOption.CREATE_NEW).use {
                                        check(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                                    }
                                } finally { bitmap.recycle() }
                            }
                        }.exceptionOrNull()?.let { failure.addSuppressed(it) }
                        throw failure
                    }
                    writeSearchCapture(decor, state)
                }
                query("  work LAPTOP  ", 2)
                assertTrue(details().all { it.config[SemanticsProperties.ContentDescription] == listOf("Details for Work laptop") })
                query("B".repeat(64), 1)
                assertFalse(activityNodes(controller).any { hasText(it, nextStep) })
                query("a".repeat(64), 1)
                assertFalse("A single local match must not hide the rest of the inventory",
                    activityNodes(controller).any { hasText(it, nextStep) })
                query("B".repeat(64), 1)
                assertTrue(activityNodes(controller).any { node -> node.config.contains(SemanticsProperties.Text) &&
                    node.config[SemanticsProperties.Text].any { it.text.contains("ID " + "b".repeat(12)) } })
                awaitFrame(controller, "ordinary selection admission") { !selection("b").config.contains(SemanticsProperties.Disabled) }
                focus(controller, selection("b"))
                controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_SPACE))
                controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_SPACE))
                awaitFrame(controller, "selected matching device") {
                    selection("b").config[SemanticsProperties.ToggleableState] == androidx.compose.ui.state.ToggleableState.On
                }
                query(" linux ", 5)
                assertTrue(details().any { it.config[SemanticsProperties.ContentDescription] == listOf("Details for Studio 6") })
                query("c".repeat(64), 1)
                assertEquals(androidx.compose.ui.state.ToggleableState.Off, selection("c").config[SemanticsProperties.ToggleableState])
                assertNotNull(button(activityNodes(controller), "Review selected devices (1)"))
                query("  work LAPTOP  ", 2)
                assertEquals(androidx.compose.ui.state.ToggleableState.On, selection("b").config[SemanticsProperties.ToggleableState])
                capture("duplicate-results")
                query("not-a-device", 0)
                assertTrue(activityNodes(controller).any { hasText(it, "No matching devices. Try a different name, platform or device ID.") })
                assertFalse(activityNodes(controller).any { hasText(it, "No linked devices") })
                assertFalse(activityNodes(controller).any { node -> node.config.contains(SemanticsProperties.Text) &&
                    node.config[SemanticsProperties.Text].any { it.text.startsWith("Selected device unavailable") } })
                assertNotNull(button(activityNodes(controller), "Review selected devices (1)"))
                capture("no-results")
                // Fail only the owned synthetic snapshot read. Existing feedback
                // must remain visible alongside no-results, then recover in place.
                NoNativeLibrary.snapshot.set(null)
                try {
                    awaitFrame(controller, "provider read error with an active filter") {
                        activityNodes(controller).any { hasText(it, "Snapshot fixture is not installed") }
                    }
                    assertTrue(activityNodes(controller).any { hasText(it,
                        "No matching devices. Try a different name, platform or device ID.") })
                    assertEquals("not-a-device", field().config[SemanticsProperties.EditableText].text)
                    assertEquals(fieldId, field().id)
                    assertTrue(isFocused(field()))
                    assertEquals(0, details().size)
                    revealText("Snapshot fixture is not installed")
                    capture("no-results-refresh-error", visibleError = "Snapshot fixture is not installed")
                    assertNoSideEffects()
                } finally { NoNativeLibrary.snapshot.set(initial) }
                awaitFrame(controller, "provider read recovery preserves filter") {
                    activityNodes(controller).none { hasText(it, "Snapshot fixture is not installed") } &&
                        field().config[SemanticsProperties.EditableText].text == "not-a-device"
                }
                assertEquals(fieldId, field().id)
                assertEquals(0, details().size)
                assertTrue(isFocused(field()))
                val clear = clearActions().single()
                focus(controller, clear)
                controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER))
                controller.get().dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER))
                awaitFrame(controller, "clear restores all rows") { details().size == 11 && field().config[SemanticsProperties.EditableText].text.isEmpty() }
                assertEquals(fieldId, field().id)
                assertTrue("Clear restores input focus", isFocused(field()))
                assertTrue("Keyboard clearing removes the Clear control", clearActions().isEmpty())
                assertEquals(androidx.compose.ui.state.ToggleableState.On, selection("b").config[SemanticsProperties.ToggleableState])
                assertNoSideEffects()
                val currentOnly = JSONObject(initial).apply {
                    put("devices", JSONArray().put(getJSONArray("devices").getJSONObject(0)))
                }.toString()
                assertTrue("Search is already focused before the inventory changes", isFocused(field()))
                assertTrue(field().config[SemanticsProperties.EditableText].text.isEmpty())
                NoNativeLibrary.snapshot.set(currentOnly)
                awaitFrame(controller, "accepted current-only inventory offers the existing Add device next step") {
                    details().size == 1 && activityNodes(controller).any { hasText(it, nextStep) }
                }
                assertEquals("Inventory guidance retains the original search node", fieldId, field().id)
                assertTrue("Inventory guidance retains search focus", isFocused(field()))
                assertTrue("Inventory guidance retains the empty query", field().config[SemanticsProperties.EditableText].text.isEmpty())
                assertFalse(activityNodes(controller).any { hasText(it, "Add another device to connect your devices.") })
                capture("current-only", visibleGuidance = nextStep)
                assertEquals(1, activityNodes(controller).count { hasText(it, "Add device") &&
                    it.config.contains(SemanticsActions.OnClick) })
                assertNoSideEffects()
                val recovery = (controller.get().application as CenteralApplication).managedRemovalRecovery
                awaitFrame(controller, "saved recovery failure settled before presentation") {
                    !recovery.state.value.scanning && recovery.state.value.error != null
                }
                val retainedRecovery = recovery.state.value
                val recoveryError = requireNotNull(retainedRecovery.error)
                assertEquals(recoveryScanFailure, recoveryError)
                val review = requireNotNull(button(activityNodes(controller), "Review cleanup"))
                val screen = androidx.compose.ui.geometry.Rect(0f, 0f, 360f, 480f)
                assertEquals("Cleanup needs review", review.config[SemanticsProperties.StateDescription])
                assertTextVisible("Review cleanup", screen)
                assertInside("Review cleanup", fullBounds(review), screen)
                assertInside("Review cleanup target", review.touchBoundsInRoot, screen)
                assertTrue(review.touchBoundsInRoot.height >= 48f)
                assertTrue("Review is outside both independent scroll regions",
                    generateSequence(review.parent) { it.parent }.none {
                        it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
                    })
                focus(controller, review)
                click(review)
                awaitFrame(controller, "owned recovery details with original failure") {
                    removeDialog("Integration cleanup")?.second?.any { hasText(it, recoveryError) } == true
                }
                fun recoveryDialog() = requireNotNull(removeDialog("Integration cleanup"))
                fun recoveryScroll() = recoveryDialog().second.single {
                    it.config.contains(SemanticsProperties.VerticalScrollAxisRange) &&
                        it.config.contains(SemanticsActions.ScrollBy)
                }
                fun recoveryErrorLayout(): androidx.compose.ui.text.TextLayoutResult {
                    val node = recoveryDialog().second.single { hasText(it, recoveryError) }
                    val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                    assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                    return layouts.single()
                }
                fun captureRecovery(state: String) {
                    System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }?.let { directory ->
                        val decor = requireNotNull(recoveryDialog().first.window).decorView
                        val bitmap = android.graphics.Bitmap.createBitmap(decor.width, decor.height, android.graphics.Bitmap.Config.ARGB_8888)
                        try {
                            decor.draw(android.graphics.Canvas(bitmap))
                            val path = java.nio.file.Path.of(directory)
                                .resolve("device-search-$captureName-$state-${decor.width}x${decor.height}.png")
                            java.nio.file.Files.newOutputStream(path, java.nio.file.StandardOpenOption.CREATE_NEW).use {
                                assertTrue(bitmap.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                            }
                        } finally { bitmap.recycle() }
                    }
                }
                fun assertRecoveryFooter() {
                    val scroll = recoveryScroll()
                    val decor = requireNotNull(recoveryDialog().first.window).decorView
                    val viewport = roots(decor).single().semanticsOwner.rootSemanticsNode.boundsInRoot
                    for (label in listOf("Check again", "Close")) {
                        val control = requireNotNull(button(recoveryDialog().second, label))
                        assertFalse(control.config.contains(SemanticsProperties.Disabled))
                        assertInside(label, fullBounds(control), viewport)
                        assertInside("$label target", control.touchBoundsInRoot, viewport)
                        assertTrue(control.touchBoundsInRoot.height >= 48f)
                        assertTrue("$label remains outside the scrolling details",
                            generateSequence(control.parent) { it.parent }.none { it.id == scroll.id })
                    }
                }
                var previousRecoveryGeometry: List<Float>? = null
                var stableRecoveryFrames = 0
                try {
                    awaitFrame(controller, "settled owned recovery dialog measurement") {
                        val decor = requireNotNull(recoveryDialog().first.window).decorView
                        val scroll = recoveryScroll()
                        val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
                        val layout = recoveryErrorLayout()
                        val geometry = listOf(
                            roots(decor).single().semanticsOwner.rootSemanticsNode.boundsInRoot,
                            scroll.boundsInRoot,
                            fullBounds(recoveryDialog().second.single { hasText(it, recoveryError) }),
                            fullBounds(requireNotNull(button(recoveryDialog().second, "Check again"))),
                            fullBounds(requireNotNull(button(recoveryDialog().second, "Close"))),
                        ).flatMap { listOf(it.left, it.top, it.right, it.bottom) } + listOf(
                            decor.width.toFloat(), decor.height.toFloat(), range.value(), range.maxValue(),
                            layout.layoutInput.density.density, layout.layoutInput.density.fontScale, layout.size.height.toFloat(),
                        )
                        stableRecoveryFrames = if (geometry == previousRecoveryGeometry) stableRecoveryFrames + 1 else 0
                        previousRecoveryGeometry = geometry
                        stableRecoveryFrames >= 3 && geometry.all { it.isFinite() } &&
                            scroll.boundsInRoot.width > 0f && scroll.boundsInRoot.height > 0f
                    }
                    assertEquals("Recovery dialog effective text font scale", fontScale,
                        recoveryErrorLayout().layoutInput.density.fontScale, .001f)
                    assertRecoveryFooter()
                    val measured = recoveryScroll().config[SemanticsProperties.VerticalScrollAxisRange]
                    if (fontScale == 2f) assertTrue("Large-text details must exercise actual scrolling", measured.maxValue() > 0f)
                } catch (failure: Throwable) {
                    runCatching {
                        val decor = requireNotNull(recoveryDialog().first.window).decorView
                        val scroll = recoveryScroll()
                        val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
                        val layout = recoveryErrorLayout()
                        println("Recovery dialog layout failure: expectedFontScale=$fontScale; " +
                            "resourceFontScale=${decor.resources.configuration.fontScale}; " +
                            "textFontScale=${layout.layoutInput.density.fontScale}; density=${layout.layoutInput.density.density}; " +
                            "decor=${decor.width}x${decor.height}; scrollBounds=${scroll.boundsInRoot}; " +
                            "scroll=${range.value()}; max=${range.maxValue()}; textSize=${layout.size}; " +
                            "lines=${layout.lineCount}; error=$recoveryError; geometry=$previousRecoveryGeometry")
                    }.exceptionOrNull()?.let { failure.addSuppressed(it) }
                    runCatching { captureRecovery("recovery-details-layout-failure") }
                        .exceptionOrNull()?.let { failure.addSuppressed(it) }
                    throw failure
                }
                val range = recoveryScroll().config[SemanticsProperties.VerticalScrollAxisRange]
                if (range.maxValue() > range.value()) {
                    assertTrue(requireNotNull(recoveryScroll().config[SemanticsActions.ScrollBy].action)
                        .invoke(0f, range.maxValue() - range.value()))
                    awaitFrame(controller, "end of original recovery failure") {
                        val current = recoveryScroll().config[SemanticsProperties.VerticalScrollAxisRange]
                        current.maxValue() - current.value() <= .5f
                    }
                }
                val visibleFailure = recoveryDialog().second.single { hasText(it, recoveryError) }
                val errorLayouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                assertTrue(requireNotNull(visibleFailure.config[SemanticsActions.GetTextLayoutResult].action).invoke(errorLayouts))
                assertEquals(recoveryError, errorLayouts.single().layoutInput.text.text)
                assertFalse(errorLayouts.single().didOverflowHeight)
                assertFalse(errorLayouts.single().multiParagraph.didExceedMaxLines)
                assertTrue((0 until errorLayouts.single().lineCount).none(errorLayouts.single()::isLineEllipsized))
                assertTrue("The final error line can be reached by scrolling",
                    fullBounds(visibleFailure).bottom <= recoveryScroll().boundsInRoot.bottom + .5f)
                assertRecoveryFooter()
                val recoveryDecor = requireNotNull(recoveryDialog().first.window).decorView
                assertEquals("Owned fixture dialog capture width", 360, recoveryDecor.width)
                assertEquals("Owned fixture dialog capture height", 480, recoveryDecor.height)
                captureRecovery("recovery-details")
                val close = requireNotNull(button(recoveryDialog().second, "Close"))
                val dialogRoot = roots(requireNotNull(recoveryDialog().first.window).decorView).single()
                val inputMode = ReflectionHelpers.callInstanceMethod<InputModeManager>(dialogRoot, "getInputModeManager")
                assertTrue(inputMode.requestInputMode(InputMode.Keyboard))
                assertTrue(requireNotNull(close.config[SemanticsActions.RequestFocus].action).invoke())
                awaitFrame(controller, "keyboard-focusable normal Close") {
                    button(recoveryDialog().second, "Close")?.let(::isFocused) == true
                }
                click(requireNotNull(button(recoveryDialog().second, "Close")))
                awaitFrame(controller, "ordinary recovery dialog close") { removeDialog("Integration cleanup") == null }
                controller.windowFocusChanged(true)
                awaitFrame(controller, "same Review control retains focus") {
                    button(activityNodes(controller), "Review cleanup")?.let { it.id == review.id && isFocused(it) } == true
                }
                assertEquals("Disclosure/Close must not retry or clear recovery", retainedRecovery, recovery.state.value)
                assertNoSideEffects()
                focus(controller, field())
                NoNativeLibrary.snapshot.set(null)
                try {
                    awaitFrame(controller, "failed refresh invalidates current-only guidance") {
                        activityNodes(controller).any { hasText(it, "Snapshot fixture is not installed") }
                    }
                    assertEquals("The retained current row still renders", 1, details().size)
                    assertFalse(activityNodes(controller).any { hasText(it, nextStep) })
                    assertNoSideEffects()
                } finally { NoNativeLibrary.snapshot.set(currentOnly) }
                awaitFrame(controller, "successful current read restores guidance") {
                    activityNodes(controller).any { hasText(it, nextStep) }
                }
                NoNativeLibrary.snapshot.set(JSONObject(currentOnly).apply {
                    getJSONArray("devices").getJSONObject(0).put("current", false)
                }.toString())
                awaitFrame(controller, "remote-only inventory does not offer current-only guidance") {
                    details().size == 1 && activityNodes(controller).none { hasText(it, nextStep) }
                }
                assertNoSideEffects()
                NoNativeLibrary.snapshot.set(initial)
                awaitFrame(controller, "restore original full inventory") { details().size == 11 }
                query("Retired tablet", 0)
                click(requireNotNull(button(activityNodes(controller), "Review cleanup")))
                awaitFrame(controller, "reopen recovery before owner replacement") {
                    removeDialog("Integration cleanup") != null
                }
                val oldSession = owner.snapshot().sessionGeneration
                NoNativeLibrary.snapshot.set(JSONObject(initial).put("local_public_key", "e".repeat(64)).toString())
                // Exercise the real owner/identity key with a synthetic bootstrap
                // result; no credential operation or JNI mutation is invoked.
                assertTrue(owner.submit(AccountOperation.Bootstrap) { Identity(true, "e".repeat(64)) })
                awaitFrame(controller, "replacement account has a fresh query") {
                    owner.snapshot().operation == null && owner.snapshot().sessionGeneration > oldSession &&
                        activityNodes(controller).any { it.config.contains(SemanticsActions.SetText) } &&
                        field().config[SemanticsProperties.EditableText].text.isEmpty() && details().size == 11
                }
                assertEquals("e".repeat(64), (owner.snapshot().identity as Identity).publicId)
                assertNull("Recovery disclosure cannot cross account/session replacement", removeDialog("Integration cleanup"))
                assertEquals(androidx.compose.ui.state.ToggleableState.Off, selection("b").config[SemanticsProperties.ToggleableState])
                assertNoSideEffects()
            }
        } finally { org.robolectric.RuntimeEnvironment.setFontScale(priorScale) }
    }

    @Test
    fun deviceDetailsOfferSendOnlyForAnotherDeviceWithoutOpeningAPicker() {
        val initial = JSONObject(snapshot()).put("devices", JSONArray().apply {
            put(JSONObject().put("id", "a".repeat(64)).put("name", "This phone")
                .put("platform", "android").put("current", true).put("revoked", false))
            put(JSONObject().put("id", "b".repeat(64)).put("name", "Other phone")
                .put("platform", "android").put("current", false).put("revoked", false))
        }).toString()
        fun details(nodes: List<SemanticsNode>, title: String) = nodes.singleOrNull {
            it.config.contains(SemanticsActions.OnClick) && it.config.contains(SemanticsProperties.ContentDescription) &&
                it.config[SemanticsProperties.ContentDescription] == listOf("Details for $title")
        }
        withDashboard(initial) { controller, _ ->
            // Fresh Activity startup requests notifications before any device action. Observe, do not consume or grant it.
            val activityShadow = shadowOf(controller.get())
            val startupIntent = requireNotNull(activityShadow.peekNextStartedActivity())
            assertEquals("android.content.pm.action.REQUEST_PERMISSIONS", startupIntent.action)
            assertEquals("org.robolectric.permissioncontroller", startupIntent.`package`)
            val startupIntentContents = startupIntent.toUri(0)
            val startupPermission = requireNotNull(activityShadow.lastRequestedPermission)
            assertEquals(1001, startupPermission.requestCode)
            val notificationPermission = arrayOf(android.Manifest.permission.POST_NOTIFICATIONS)
            assertArrayEquals(notificationPermission, startupPermission.requestedPermissions)
            fun assertNoNewActivity(phase: String) {
                assertSame("$phase must not start a picker or another activity", startupIntent,
                    activityShadow.peekNextStartedActivity())
                assertEquals("$phase must preserve the startup intent", startupIntentContents, startupIntent.toUri(0))
                assertSame("$phase must not request permissions again", startupPermission,
                    activityShadow.lastRequestedPermission)
                assertArrayEquals(notificationPermission, startupPermission.requestedPermissions)
            }
            awaitFrame(controller, "device disclosures") { details(activityNodes(controller), "This phone") != null }
            click(requireNotNull(details(activityNodes(controller), "This phone")))
            awaitFrame(controller, "current device details expanded") {
                details(activityNodes(controller), "This phone")?.config?.get(SemanticsProperties.StateDescription) == "Expanded"
            }
            assertNull(button(activityNodes(controller), "Send files"))
            assertNoNewActivity("Opening current device details")
            click(requireNotNull(details(activityNodes(controller), "This phone")))
            awaitFrame(controller, "current device details collapsed") {
                details(activityNodes(controller), "This phone")?.config?.get(SemanticsProperties.StateDescription) == "Collapsed"
            }
            click(requireNotNull(details(activityNodes(controller), "Other phone")))
            awaitFrame(controller, "other device contextual Send action") { button(activityNodes(controller), "Send files") != null }
            val send = requireNotNull(button(activityNodes(controller), "Send files"))
            val density = controller.get().resources.displayMetrics.density
            val viewport = generateSequence(send.parent) { it.parent }.firstOrNull {
                it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
            }?.boundsInRoot
            fun finite(bounds: androidx.compose.ui.geometry.Rect): Boolean =
                listOf(bounds.left, bounds.top, bounds.right, bounds.bottom).all { it.isFinite() }
            fun inside(bounds: androidx.compose.ui.geometry.Rect): Boolean = viewport?.let {
                finite(it) && finite(bounds) && bounds.width > 0f && bounds.height > 0f &&
                    bounds.left >= it.left && bounds.top >= it.top &&
                    bounds.right <= it.right && bounds.bottom <= it.bottom
            } == true
            // Material may draw a 40dp container while retaining the required 48dp touch target.
            val visualLayout = androidx.compose.ui.geometry.Rect(send.positionInRoot.x, send.positionInRoot.y,
                send.positionInRoot.x + send.size.width, send.positionInRoot.y + send.size.height)
            val targetValid = density.isFinite() && density > 0f &&
                send.touchBoundsInRoot.width >= 48f * density && send.touchBoundsInRoot.height >= 48f * density &&
                inside(visualLayout) && inside(send.boundsInRoot) && inside(send.touchBoundsInRoot)
            var targetDiagnostic = ""
            var targetEvidenceFailure: Throwable? = null
            if (!targetValid) {
                try {
                    val decor = controller.get().window.decorView
                    val scrolling = activityNodes(controller).filter {
                        it.config.contains(SemanticsProperties.VerticalScrollAxisRange)
                    }.take(4).joinToString("; ") {
                        val range = it.config[SemanticsProperties.VerticalScrollAxisRange]
                        "viewport=${it.boundsInRoot},offset=${range.value()},max=${range.maxValue()}"
                    }
                    targetDiagnostic = "bounds=${send.boundsInRoot},window=${send.boundsInWindow}," +
                        "touch=${send.touchBoundsInRoot},position=${send.positionInRoot},size=${send.size}," +
                        "density=$density,ownViewport=$viewport,decor=${decor.width}x${decor.height},scroll=[$scrolling]"
                    println("Device Send target: $targetDiagnostic")
                    val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")
                    if (!captureDirectory.isNullOrBlank()) {
                        check(decor.width in 1..480 && decor.height in 1..800)
                        val image = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                            android.graphics.Bitmap.Config.ARGB_8888)
                        try {
                            decor.draw(android.graphics.Canvas(image))
                            val directory = java.io.File(captureDirectory).toPath()
                            check(java.nio.file.Files.isDirectory(directory))
                            val output = directory.resolve("device-send-target-failure-480x800.png")
                            java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                                java.nio.file.StandardOpenOption.WRITE).use {
                                check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                            }
                            println("Owned Device Send target PNG: $output")
                        } finally { image.recycle() }
                    }
                } catch (failure: Throwable) { targetEvidenceFailure = failure }
            }
            try { assertTrue("Send retains a fully visible 48dp touch target: $targetDiagnostic", targetValid) }
            catch (failure: Throwable) { targetEvidenceFailure?.let(failure::addSuppressed); throw failure }
            awaitFrame(controller, "current snapshot enables device Send before keyboard activation") {
                button(activityNodes(controller), "Send files")?.let {
                    !it.config.contains(SemanticsProperties.Disabled)
                } == true
            }
            focus(controller, requireNotNull(button(activityNodes(controller), "Send files")))
            assertTrue(isFocused(requireNotNull(button(activityNodes(controller), "Send files"))))
            assertNoNewActivity("Opening other device details and focusing Send")
            assertTrue("Opening details must not send an offer or mutate a device", NoNativeLibrary.requests.isEmpty())
            // This fixture has no legitimate transfer foreground owner. Exercise rejection, not a forged ready route.
            assertNull(com.smallthingz.centeral.transfer.FileTransferRuntime.get(controller.get()).snapshot().transfer?.owner)
            click(requireNotNull(button(activityNodes(controller), "Send files")))
            awaitFrame(controller, "unavailable transfer owner rejected without leaving Devices") {
                activityNodes(controller).any { hasText(it,
                    "This device or file sending is not ready. Refresh Devices before trying again.") }
            }
            assertNotNull(details(activityNodes(controller), "Other phone"))
            assertNoNewActivity("Rejected Send")
            assertTrue("Rejected Send must not send an offer", NoNativeLibrary.requests.isEmpty())
        }
    }

    @Test
    fun connectionRowFocusSurvivesSnapshotChangesAndClearsWhenRemoved() =
        withDashboard(snapshot(people = listOf("b", "c"), peopleStatuses = mapOf("b" to "connected", "c" to "pending_outgoing"))) { controller, owner ->
            openPeople(controller)
            awaitRows(controller, "Details", listOf("Connection b", "Connection c"))
            val original = rowButtons(controller, "Details").first()
            assertTrue("Accepted relationship is saved, not live presence", hasText(original, "Connection saved"))
            assertFalse(hasText(original, "Connected"))
            assertTrue(activityNodes(controller).any { hasText(it, "Waiting for approval") })
            focus(controller, original)

            NoNativeLibrary.snapshot.set(snapshot(people = listOf("a", "b", "c"), peopleStatuses = mapOf("a" to "pending_incoming", "b" to "connected", "c" to "blocked")))
            awaitRows(controller, "Details", listOf("Connection a", "Connection b", "Connection c"))
            assertFocusedRow(controller, "Details", 1, original.id)
            assertTrue(activityNodes(controller).any { hasText(it, "Connection request received") })
            assertTrue(activityNodes(controller).any { hasText(it, "Connection blocked") })

            NoNativeLibrary.snapshot.set(snapshot(people = listOf("b", "c"), peopleStatuses = mapOf("b" to "connected", "c" to "future_state")))
            awaitRows(controller, "Details", listOf("Connection b", "Connection c"))
            assertFalse(activityNodes(controller).any { hasText(it, "Connection a") })
            assertFocusedRow(controller, "Details", 0, original.id)
            assertTrue(activityNodes(controller).any { hasText(it, "Connection status unavailable") })

            click(requireNotNull(rowButtons(controller, "Details").singleOrNull(::isFocused)))
            awaitFrame(controller, "selected person detail surface") {
                removeDialog("Configured sharing")?.second?.let { detail ->
                    detail.any { hasText(it, "Connection b") } && button(detail, "Remove connection…") != null
                } == true
            }
            assertTrue(NoNativeLibrary.requests.isEmpty())
            val detail = requireNotNull(removeDialog("Configured sharing")).second
            assertTrue(detail.any { hasText(it, "Connection saved") })
            assertFalse(detail.any { hasText(it, "Connected") })
            click(requireNotNull(button(detail, "Remove connection…")))
            awaitFrame(controller, "same connection confirmation without stacked person dialog") {
                removeDialog("Configured sharing") == null &&
                removeDialog()?.second?.any { hasText(it, "Account ID\n" + publicId("b")) } == true
            }
            val confirmation = requireNotNull(removeDialog())
            assertTrue("A real connection name remains visible",
                confirmation.second.any { hasText(it, "Connection b") })
            assertFalse(confirmation.second.any { hasText(it, "Account ID\n" + publicId("a")) })
            assertTrue(NoNativeLibrary.requests.isEmpty())
            click(requireNotNull(button(confirmation.second, "Cancel")))
            awaitFrame(controller, "normal confirmation dismissal returns the same person") {
                removeDialog() == null && removeDialog("Configured sharing")?.second?.any {
                    hasText(it, "Connection b")
                } == true
            }
            click(requireNotNull(button(requireNotNull(removeDialog("Configured sharing")).second, "Close")))
            awaitFrame(controller, "detail dismissal restores the original person focus") {
                removeDialog("Configured sharing") == null && rowButtons(controller, "Details").any {
                    it.id == original.id && isFocused(it)
                }
            }

            val restored = rowButtons(controller, "Details").first()
            focus(controller, restored)
            NoNativeLibrary.snapshot.set(snapshot(people = listOf("c")))
            awaitRows(controller, "Details", listOf("Connection c"))
            assertFalse(activityNodes(controller).any { hasText(it, "Connection b") })
            assertFalse("Removing the focused entity must not focus its replacement",
                rowButtons(controller, "Details").any(::isFocused))
            assertFalse("Removed entity's semantic node must be retired",
                rowButtons(controller, "Details").any { it.id == restored.id })
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
        }

    @Test
    fun expandedPersonIdentityShowsKeyboardFocusWithoutAddingAnActionOrMovingText() =
        withDashboard(snapshot(people = listOf("b"))) { controller, owner ->
            openPeople(controller)
            awaitRows(controller, "Details", listOf("Connection b"))
            click(rowButtons(controller, "Details").single())
            awaitFrame(controller, "person details") { removeDialog("Configured sharing") != null }
            fun shown() = requireNotNull(removeDialog("Configured sharing"))
            fun identity() = shown().second.single { hasText(it, publicId("b")) }
            fun dispatchTab(shift: Boolean = false) {
                val downTime = android.os.SystemClock.uptimeMillis()
                val modifiers = if (shift) android.view.KeyEvent.META_SHIFT_ON or
                    android.view.KeyEvent.META_SHIFT_LEFT_ON else 0
                fun event(action: Int) = android.view.KeyEvent(
                    downTime, android.os.SystemClock.uptimeMillis(), action, android.view.KeyEvent.KEYCODE_TAB,
                    0, modifiers, android.view.KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0,
                    android.view.InputDevice.SOURCE_KEYBOARD,
                )
                try { shown().first.dispatchKeyEvent(event(android.view.KeyEvent.ACTION_DOWN)) }
                finally { shown().first.dispatchKeyEvent(event(android.view.KeyEvent.ACTION_UP)) }
            }
            fun outlinePixels(): List<Int> {
                val decor = requireNotNull(shown().first.window).decorView
                val bounds = identity().boundsInWindow
                val density = controller.get().resources.displayMetrics.density
                // Sample the straight left border, outside the selectable text's fixed padding.
                val x = (bounds.left - 5 * density).toInt()
                val image = android.graphics.Bitmap.createBitmap(decor.width, decor.height,
                    android.graphics.Bitmap.Config.ARGB_8888)
                return try {
                    decor.draw(android.graphics.Canvas(image))
                    listOf(0.25f, 0.5f, 0.75f).map { fraction ->
                        image.getPixel(x, (bounds.top + bounds.height * fraction).toInt())
                    }
                } finally { image.recycle() }
            }
            fun hasOutline(): Boolean = outlinePixels().all {
                it == 0xFF087E82.toInt() || it == 0xFF76D3CC.toInt()
            }
            click(requireNotNull(button(shown().second, "Identity details")))
            awaitFrame(controller, "full selectable identity") {
                shown().second.any { hasText(it, publicId("b")) }
            }
            val decor = requireNotNull(shown().first.window).decorView
            val inputMode = ReflectionHelpers.callInstanceMethod<InputModeManager>(roots(decor).single(), "getInputModeManager")
            assertTrue(inputMode.requestInputMode(InputMode.Keyboard))
            val toggle = requireNotNull(button(shown().second, "Hide identity"))
            assertTrue(requireNotNull(toggle.config[SemanticsActions.RequestFocus].action).invoke())
            awaitFrame(controller, "identity toggle focused before Tab") {
                button(shown().second, "Hide identity")?.let(::isFocused) == true
            }
            val beforeBounds = identity().boundsInWindow
            assertFalse(hasOutline())
            assertFalse(identity().config.contains(SemanticsActions.OnClick))
            assertFalse(identity().config.contains(SemanticsProperties.Role))
            dispatchTab()
            awaitFrame(controller, "visible account ID keyboard focus") { hasOutline() }
            assertEquals("Focus indication must not shift or rewrap identity text", beforeBounds, identity().boundsInWindow)
            assertFalse(requireNotNull(button(shown().second, "Hide identity")).let(::isFocused))
            assertFalse(requireNotNull(button(shown().second, "Remove connection…")).let(::isFocused))
            dispatchTab()
            awaitFrame(controller, "next Tab reaches existing removal action once") {
                button(shown().second, "Remove connection…")?.let(::isFocused) == true && !hasOutline()
            }
            dispatchTab(shift = true)
            awaitFrame(controller, "Shift-Tab returns to visible identity focus") { hasOutline() }
            dispatchTab(shift = true)
            awaitFrame(controller, "previous Tab reaches existing identity toggle once") {
                button(shown().second, "Hide identity")?.let(::isFocused) == true && !hasOutline()
            }
            click(requireNotNull(button(shown().second, "Hide identity")))
            awaitFrame(controller, "identity collapsed") { shown().second.none { hasText(it, publicId("b")) } }
            click(requireNotNull(button(shown().second, "Identity details")))
            awaitFrame(controller, "identity reopens without stale focus") {
                shown().second.any { hasText(it, publicId("b")) } && !hasOutline()
            }
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
            click(requireNotNull(button(shown().second, "Close")))
            awaitFrame(controller, "ordinary person dialog close") { removeDialog("Configured sharing") == null }
        }

    @Test
    fun requestRowFocusKeepsTheSameActivationTargetAcrossSnapshotChanges() =
        withDashboard(snapshot(requests = listOf("b", "c"))) { controller, owner ->
            openPeople(controller)
            awaitRows(controller, "Accept", listOf("Request b", "Request c"))
            val original = rowButtons(controller, "Accept").first()
            focus(controller, original)

            NoNativeLibrary.snapshot.set(snapshot(requests = listOf("a", "b", "c")))
            awaitRows(controller, "Accept", listOf("Request a", "Request b", "Request c"))
            assertFocusedRow(controller, "Accept", 1, original.id)

            NoNativeLibrary.snapshot.set(snapshot(requests = listOf("b", "c")))
            awaitRows(controller, "Accept", listOf("Request b", "Request c"))
            assertFalse(activityNodes(controller).any { hasText(it, "Request a") })
            assertFocusedRow(controller, "Accept", 0, original.id)

            val focused = rowButtons(controller, "Accept").single(::isFocused)
            assertFalse(focused.config.contains(SemanticsProperties.Disabled))
            click(focused)
            awaitFrame(controller, "same request dispatched and completed") {
                NoNativeLibrary.requests.size == 1 && owner.snapshot().dashboard.operation == null
            }
            val request = JSONObject(NoNativeLibrary.requests.single())
            assertEquals("respond_to_connection", request.getString("operation"))
            assertEquals("request-b", request.getString("request_id"))
            assertTrue(request.getBoolean("accept"))
            assertEquals("Only one explicit response must be dispatched", 1, NoNativeLibrary.requests.size)
        }


    @Test
    fun staleAcceptCallbackShowsFeedbackWithoutSendingAndFreshExplicitRetrySucceeds() =
        withDashboard(snapshot(requests = listOf("b"))) { controller, owner ->
            openPeople(controller)
            awaitRows(controller, "Accept", listOf("Request b"))
            val identity = requireNotNull(owner.snapshot().identity)
            val ui = ReflectionHelpers.getField<Map<Any, Long>>(owner, "dashboardViews").keys.single()
            assertTrue(owner.submitDashboard(identity, ui, DashboardRequest.Mutation) {
                error("Earlier request failed")
            })
            awaitFrame(controller, "earlier failure and freshly enabled request") {
                owner.snapshot().dashboard.operation == null &&
                    activityNodes(controller).any { hasText(it, "Earlier request failed") } &&
                    rowButtons(controller, "Accept").singleOrNull()?.let {
                        !it.config.contains(SemanticsProperties.Disabled)
                    } == true
            }
            val original = rowButtons(controller, "Accept").single()
            val staleClick = requireNotNull(original.config[SemanticsActions.OnClick].action)
            val rendered = ReflectionHelpers.getField<Map<Any, DashboardSnapshot<*>>>(owner, "dashboardSnapshots").getValue(ui)
            assertTrue(owner.requestResponsesReady(identity, ui, rendered))
            val preservedFeedback = owner.snapshot().dashboard
            // A real accepted read retires the rendered ticket, even with identical rows.
            val readOwner = SupervisorJob()
            val replacementRead = CoroutineScope(readOwner + Dispatchers.Default).async {
                withTimeout(3_000) {
                    owner.readDashboardSnapshot(identity, ui, JSONObject::incomingRequestRows) {
                        JSONObject(checkNotNull(NoNativeLibrary.snapshot.get()))
                    }
                }
            }
            var readFailure: Throwable? = null
            val replacement = try {
                // Pump Main while another read may hold admission awaiting its Main continuation.
                awaitFrame(controller, "controlled replacement snapshot completed") { replacementRead.isCompleted }
                runBlocking { replacementRead.await() }!!.getOrThrow()
            } catch (failure: Throwable) {
                readFailure = failure
                throw failure
            } finally {
                readOwner.cancel()
                try {
                    runBlocking { withTimeout(3_000) { readOwner.join() } }
                } catch (cleanupFailure: Throwable) {
                    readFailure?.addSuppressed(cleanupFailure) ?: throw cleanupFailure
                }
            }
            assertNotSame(rendered, replacement)
            assertFalse(owner.requestResponsesReady(identity, ui, rendered))
            assertTrue(staleClick())
            assertTrue("Rejected callback must not invoke JNI", NoNativeLibrary.requests.isEmpty())
            assertEquals("Admission feedback must not replace an earlier operation failure",
                preservedFeedback, owner.snapshot().dashboard)
            val feedback = "This response was not sent. Requests changed or the account is busy. Wait for the list to refresh, then try again."
            awaitFrame(controller, "visible stale-response feedback") {
                activityNodes(controller).any { hasText(it, feedback) && it.boundsInRoot.height > 0f } &&
                    activityNodes(controller).any { hasText(it, "Earlier request failed") }
            }
            assertTrue("Refreshing must not retry the rejected action", NoNativeLibrary.requests.isEmpty())
            awaitFrame(controller, "fresh request ready for an explicit retry") {
                rowButtons(controller, "Accept").singleOrNull()?.let {
                    !it.config.contains(SemanticsProperties.Disabled)
                } == true
            }
            click(rowButtons(controller, "Accept").single())
            awaitFrame(controller, "one explicit fresh response and admission feedback cleared") {
                NoNativeLibrary.requests.size == 1 && owner.snapshot().dashboard.operation == null &&
                    activityNodes(controller).none { hasText(it, feedback) }
            }
            val request = JSONObject(NoNativeLibrary.requests.single())
            assertEquals("respond_to_connection", request.getString("operation"))
            assertEquals("request-b", request.getString("request_id"))
            assertTrue(request.getBoolean("accept"))
        }

    @Test
    fun outgoingRequestCancelRequiresConfirmationAndDispatchesOneDisconnect() =
        withDashboard(snapshot(outgoing = listOf("pending-b" to "b"))) { controller, owner ->
            openPeople(controller)
            awaitFrame(controller, "pending row has an enabled Cancel request") {
                rowButtons(controller, "Cancel request").singleOrNull()?.let {
                    !it.config.contains(SemanticsProperties.Disabled)
                } == true
            }
            click(rowButtons(controller, "Cancel request").single())
            awaitFrame(controller, "outgoing request confirmation") {
                removeDialog("Cancel connection request?") != null
            }
            val first = requireNotNull(removeDialog("Cancel connection request?"))
            assertTrue(first.second.any { hasText(it, "Account ID\n" + publicId("b")) })
            val fallbackName = publicId("b").chunked(8).joinToString("\u200B")
            assertFalse("The labelled account ID must not be repeated as a fallback name",
                first.second.any { hasText(it, fallbackName) || hasText(it, publicId("b")) })
            assertFalse(first.second.any { hasText(it, "Remove connection?") })
            assertTrue(NoNativeLibrary.requests.isEmpty())
            click(requireNotNull(button(first.second, "Keep request")))
            awaitFrame(controller, "Keep request dismisses without mutation") {
                removeDialog("Cancel connection request?") == null
            }
            assertTrue(NoNativeLibrary.requests.isEmpty())
            click(rowButtons(controller, "Cancel request").single())
            awaitFrame(controller, "fresh outgoing cancellation consent") {
                removeDialog("Cancel connection request?") != null
            }
            val confirm = requireNotNull(button(requireNotNull(removeDialog("Cancel connection request?")).second, "Cancel request"))
            click(confirm)
            // A retained callback from the same confirmation cannot dispatch twice.
            requireNotNull(confirm.config[SemanticsActions.OnClick].action).invoke()
            awaitFrame(controller, "one normal disconnect completed") {
                NoNativeLibrary.requests.size == 1 && owner.snapshot().dashboard.operation == null
            }
            val request = JSONObject(NoNativeLibrary.requests.single())
            assertEquals("disconnect", request.getString("operation"))
            assertEquals(publicId("b"), request.getString("public_key"))
            assertFalse("Normal disconnect has no invented request-id API", request.has("request_id"))
            assertEquals(1, NoNativeLibrary.requests.size)
        }

    @Test
    fun outgoingCancellationDialogRejectsReplacedPendingTarget() =
        rejectReplacedOutgoingCancellation(snapshot(outgoing = listOf("replacement-b" to "b")))

    @Test
    fun outgoingCancellationDialogRejectsNowConnectedTarget() =
        rejectReplacedOutgoingCancellation(snapshot(people = listOf("b")))

    private fun rejectReplacedOutgoingCancellation(replacement: String) {
        withDashboard(snapshot(outgoing = listOf("pending-b" to "b"))) { controller, owner ->
            openPeople(controller)
            awaitFrame(controller, "original outgoing cancellation control") {
                rowButtons(controller, "Cancel request").size == 1
            }
            click(rowButtons(controller, "Cancel request").single())
            awaitFrame(controller, "original request consent") {
                removeDialog("Cancel connection request?") != null
            }
            val oldConfirm = requireNotNull(button(requireNotNull(removeDialog("Cancel connection request?")).second, "Cancel request"))
            NoNativeLibrary.snapshot.set(replacement)
            awaitFrame(controller, "stale pending consent disabled after fresh snapshot") {
                removeDialog("Cancel connection request?")?.second?.let { all ->
                    button(all, "Cancel request")?.config?.contains(SemanticsProperties.Disabled) == true &&
                        all.any { hasText(it, "This request is no longer pending. Close this dialog and refresh.") }
                } == true
            }
            // Even an already queued click from the formerly enabled button revalidates.
            requireNotNull(oldConfirm.config[SemanticsActions.OnClick].action).invoke()
            assertNull(owner.snapshot().dashboard.operation)
            assertTrue(NoNativeLibrary.requests.isEmpty())
        }
    }

    @Test
    @Config(qualifiers = "w320dp-h480dp-mdpi")
    fun groupDetailsShowsExactPublicFieldsWithoutMutationAndDropsRemovedGroup() {
        val groupId = "a1".repeat(32)
        val memberId = "b2".repeat(32)
        val appId = "com.example.public.group"
        val resourceId = "public-resource/" + "c3".repeat(80)
        val group = JSONObject().put("id", groupId).put("name", "Shared project").put("created_at", 1)
            .put("members", JSONArray()
                .put(JSONObject().put("public_key", publicId("f")).put("role", "admin"))
                .put(JSONObject().put("public_key", memberId).put("role", "spectator")))
            .put("resources", JSONArray().put(JSONObject().put("app_id", appId).put("resource_id", resourceId)))
        val initial = JSONObject(snapshot()).put("groups", JSONArray().put(group)).toString()
        withDashboard(initial) { controller, owner ->
            openPeople(controller)
            assertEquals("Measured minimum-layout fixture width", 320, controller.get().window.decorView.measuredWidth)
            assertEquals("Measured minimum-layout fixture height", 480, controller.get().window.decorView.measuredHeight)
            awaitFrame(controller, "read-only group Details action") {
                rowButtons(controller, "Details").size == 1
            }
            val action = rowButtons(controller, "Details").single()
            assertEquals(listOf("View details for Shared project"), action.config[SemanticsProperties.ContentDescription])
            click(action)
            awaitFrame(controller, "current group details") { removeDialog("Group details") != null }
            val detail = requireNotNull(removeDialog("Group details")).second
            val resourceText = "App ID\n$appId\nResource ID\n$resourceId"
            for (text in listOf(groupId, publicId("f"), memberId, resourceText, "Admin", "Spectator")) {
                assertTrue("Complete public field remains visible in semantics: $text", detail.any { hasText(it, text) })
            }
            for (text in listOf(groupId, memberId, resourceText)) {
                val node = detail.first { hasText(it, text) && it.config.contains(SemanticsActions.GetTextLayoutResult) }
                val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
                assertTrue(requireNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                val layout = layouts.single()
                assertEquals("Selectable text retains the exact raw public value", text, layout.layoutInput.text.text)
                assertFalse("Long public identifiers must not overflow horizontally", layout.didOverflowWidth)
                assertTrue("Long public identifiers must wrap", layout.lineCount > 1)
            }
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
            click(requireNotNull(button(detail, "Close")))
            awaitFrame(controller, "ordinary Details dismissal") { removeDialog("Group details") == null }
            assertTrue(NoNativeLibrary.requests.isEmpty())

            click(rowButtons(controller, "Details").single())
            awaitFrame(controller, "reopened group details") { removeDialog("Group details") != null }
            NoNativeLibrary.snapshot.set(snapshot())
            awaitFrame(controller, "removed group no longer exposes cached public fields") {
                removeDialog("Group details")?.second?.let { nodes ->
                    nodes.any { hasText(it, "This group is no longer available in the current account view.") } &&
                        nodes.none { hasText(it, groupId) || hasText(it, memberId) || hasText(it, resourceText) }
                } == true
            }
            click(requireNotNull(button(requireNotNull(removeDialog("Group details")).second, "Close")))
            awaitFrame(controller, "missing group Details dismissal") { removeDialog("Group details") == null }
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
        }
    }

    @Test
    fun appResourcesStaySubordinateAndFollowTheirCurrentRegistration() {
        val alpha = "fixture.alpha"
        val beta = "fixture.beta"
        val firstId = "resource-alpha-" + "a".repeat(64)
        val secondId = "resource-alpha-" + "b".repeat(64)
        val betaId = "resource-beta-" + "c".repeat(64)
        fun appSnapshot(includeAlpha: Boolean = true): String = JSONObject(snapshot()).apply {
            put("apps", JSONArray().apply {
                if (includeAlpha) put(JSONObject().put("id", alpha).put("display_name", "Alpha integration"))
                put(JSONObject().put("id", beta).put("display_name", "Beta integration"))
            })
            put("resources", JSONArray().apply {
                fun resource(app: String, id: String, name: String) = JSONObject()
                    .put("key", JSONObject().put("app_id", app).put("resource_id", id))
                    .put("display_name", name).put("kind", "key_value")
                if (includeAlpha) {
                    put(resource(alpha, firstId, "Alpha files"))
                    put(resource(alpha, secondId, "Alpha manifest"))
                }
                put(resource(beta, betaId, "Beta data"))
            })
        }.toString()
        fun detailsAction(nodes: List<SemanticsNode>, title: String): SemanticsNode? = nodes.singleOrNull {
            it.config.contains(SemanticsActions.OnClick) && it.config.contains(SemanticsProperties.ContentDescription) &&
                it.config[SemanticsProperties.ContentDescription] == listOf("Details for $title")
        }
        withDashboard(appSnapshot()) { controller, owner ->
            awaitFrame(controller, "Apps navigation available") { button(activityNodes(controller), "Apps") != null }
            click(requireNotNull(button(activityNodes(controller), "Apps")))
            awaitFrame(controller, "saved integrations with collapsed resource disclosures") {
                detailsAction(activityNodes(controller), "Alpha integration") != null &&
                    detailsAction(activityNodes(controller), "Beta integration") != null
            }
            assertFalse(activityNodes(controller).any { hasText(it, "Alpha files") || hasText(it, "Beta data") })
            val toggle = requireNotNull(detailsAction(activityNodes(controller), "Alpha integration"))
            assertEquals("Collapsed", toggle.config[SemanticsProperties.StateDescription])
            assertTrue("Details retains a 48dp visible target in the mdpi fixture", toggle.boundsInRoot.height >= 48f)
            assertTrue(activityNodes(controller).any { hasText(it, "1 resource") })
            assertFalse(activityNodes(controller).any { hasText(it, "Remove saved integration data…") })
            focus(controller, toggle)
            click(toggle)
            awaitFrame(controller, "only Alpha resource names and full selectable identities expanded") {
                detailsAction(activityNodes(controller), "Alpha integration") != null &&
                    activityNodes(controller).any { hasText(it, firstId) }
            }
            val expanded = requireNotNull(detailsAction(activityNodes(controller), "Alpha integration"))
            assertEquals(toggle.id, expanded.id)
            assertTrue(isFocused(expanded))
            assertEquals("Expanded", expanded.config[SemanticsProperties.StateDescription])
            assertTrue(activityNodes(controller).any { hasText(it, secondId) })
            assertTrue(activityNodes(controller).any { hasText(it, alpha) })
            assertNotNull(button(activityNodes(controller), "Remove saved integration data…"))
            assertFalse(activityNodes(controller).any { hasText(it, betaId) || hasText(it, "Beta data") })
            val identity = activityNodes(controller).first { hasText(it, firstId) && it.config.contains(SemanticsActions.GetTextLayoutResult) }
            val layouts = mutableListOf<androidx.compose.ui.text.TextLayoutResult>()
            assertTrue(requireNotNull(identity.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
            assertEquals(firstId, layouts.single().layoutInput.text.text)
            assertFalse(layouts.single().didOverflowWidth)
            click(expanded)
            awaitFrame(controller, "resource details collapse without changing saved data") {
                detailsAction(activityNodes(controller), "Alpha integration") != null &&
                    activityNodes(controller).none { hasText(it, firstId) }
            }
            click(requireNotNull(detailsAction(activityNodes(controller), "Alpha integration")))
            awaitFrame(controller, "Alpha details reopened") { activityNodes(controller).any { hasText(it, firstId) } }
            NoNativeLibrary.snapshot.set(appSnapshot(includeAlpha = false))
            awaitFrame(controller, "removed app cannot leave details attached to another app") {
                activityNodes(controller).none { hasText(it, "Alpha integration") || hasText(it, firstId) || hasText(it, secondId) } &&
                    detailsAction(activityNodes(controller), "Beta integration") != null
            }
            assertFalse(activityNodes(controller).any { hasText(it, betaId) })
            assertTrue(NoNativeLibrary.requests.isEmpty())
            assertNull(owner.snapshot().dashboard.operation)
        }
    }

    private fun openPeople(controller: ActivityController<MainActivity>) {
        awaitFrame(controller, "idle compact dashboard navigation") {
            (button(activityNodes(controller), "People") ?: button(activityNodes(controller), "Choose section"))?.let {
                !it.config.contains(SemanticsProperties.Disabled)
            } == true
        }
        val direct = button(activityNodes(controller), "People")
        if (direct != null) click(direct) else {
            click(requireNotNull(button(activityNodes(controller), "Choose section")))
            awaitFrame(controller, "People choice in compact navigation") {
                button(removeDialog("Choose section")?.second.orEmpty(), "People") != null
            }
            click(requireNotNull(button(removeDialog("Choose section")?.second.orEmpty(), "People")))
        }
        awaitFrame(controller, "People destination from primary navigation") {
            ownedPopupViews(controller).isEmpty() && removeDialog("Choose section") == null &&
                button(activityNodes(controller), "Connect another account") != null
        }
    }

    /** Only Compose popup roots belonging to this fixture's Activity. */
    private fun ownedPopupViews(controller: ActivityController<MainActivity>): List<View> {
        val owner = controller.get()
        val global = ReflectionHelpers.callStaticMethod<Any>(
            Class.forName("android.view.WindowManagerGlobal"), "getInstance")
        return ReflectionHelpers.getField<List<View>>(global, "mViews").filter { root ->
            var context = root.context
            while (context is ContextWrapper && context !== owner) context = context.baseContext
            context === owner && root.javaClass.name == "androidx.compose.ui.window.PopupLayout"
        }
    }

    private fun awaitRows(controller: ActivityController<MainActivity>, action: String, labels: List<String>) {
        // Do not wait for the expected focus: the unkeyed baseline must reach a focus assertion.
        awaitFrame(controller, "delivered snapshot rows " + labels.joinToString()) {
            val all = activityNodes(controller)
            labels.all { label -> all.any { hasText(it, label) } } &&
                rowButtons(controller, action).size == labels.size
        }
    }

    private fun focus(controller: ActivityController<MainActivity>, node: SemanticsNode) {
        assertFalse(node.config.contains(SemanticsProperties.Disabled))
        val decor = controller.get().window.decorView
        val before = "targetCurrentInRoot=${activityNodes(controller).any { it.id == node.id }}," +
            "targetEnabled=${!node.config.contains(SemanticsProperties.Disabled)}," +
            "requestFocusAction=${node.config.contains(SemanticsActions.RequestFocus)}," +
            "focusSemantics=${node.config.contains(SemanticsProperties.Focused)},focused=${isFocused(node)}," +
            "decorAttached=${decor.isAttachedToWindow},windowFocus=${decor.hasWindowFocus()}," +
            "rootAttached=${roots(decor).map { (it as? View)?.isAttachedToWindow }}," +
            "rootHasFocus=${roots(decor).map { (it as? View)?.hasFocus() }}"
        val accepted = requireNotNull(node.config[SemanticsActions.RequestFocus].action).invoke()
        assertTrue(
            if (accepted) "Initial RequestFocus accepted"
            else "Initial RequestFocus returned false; before[$before]; " + failureDiagnostics(controller, node),
            accepted,
        )
        awaitFrame(controller, "actual row focus") {
            activityNodes(controller).any { it.id == node.id && isFocused(it) }
        }
    }

    private fun assertFocusedRow(
        controller: ActivityController<MainActivity>, action: String, index: Int, expectedId: Int,
    ) {
        val rows = rowButtons(controller, action)
        assertEquals("Surviving row must keep its semantic identity", expectedId, rows[index].id)
        assertTrue("Focus must follow the surviving entity, not its old position", isFocused(rows[index]))
        assertEquals("Only the same entity's action remains focused",
            listOf(expectedId), rows.filter(::isFocused).map { it.id })
    }

    private fun isFocused(node: SemanticsNode): Boolean =
        node.config.contains(SemanticsProperties.Focused) && node.config[SemanticsProperties.Focused]

    private fun click(node: SemanticsNode) {
        assertFalse(node.config.contains(SemanticsProperties.Disabled))
        assertTrue(requireNotNull(node.config[SemanticsActions.OnClick].action).invoke())
    }

    private fun rowButtons(controller: ActivityController<MainActivity>, label: String): List<SemanticsNode> =
        activityNodes(controller).filter { hasText(it, label) && it.config.contains(SemanticsActions.OnClick) }

    private fun removeDialog(title: String = "Remove connection?"): Pair<Dialog, List<SemanticsNode>>? = ShadowDialog.getShownDialogs()
        .filter { it.isShowing }.mapNotNull { dialog ->
            val all = dialog.window?.decorView?.let(::nodes).orEmpty()
            if (all.none { hasText(it, title) }) null else dialog to all
        }.singleOrNull()

    private fun activityNodes(controller: ActivityController<MainActivity>) = nodes(controller.get().window.decorView)

    private fun hasText(node: SemanticsNode, text: String): Boolean =
        node.config.contains(SemanticsProperties.Text) && node.config[SemanticsProperties.Text].any { it.text == text }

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

    private fun awaitFrame(controller: ActivityController<MainActivity>, description: String, ready: () -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
        val clockStartMs = android.os.SystemClock.uptimeMillis()
        var iterations = 0
        var idleNanos = 0L
        var longestIdleNanos = 0L
        var layoutNanos = 0L
        var longestLayoutNanos = 0L
        do {
            iterations++
            val idleStart = System.nanoTime()
            shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            val idleDuration = System.nanoTime() - idleStart
            idleNanos += idleDuration
            longestIdleNanos = maxOf(longestIdleNanos, idleDuration)
            val layoutStart = System.nanoTime()
            val metrics = controller.get().resources.displayMetrics
            val width = metrics.widthPixels
            val height = metrics.heightPixels
            check(width > 0 && height > 0) { "Fixture display dimensions must be available" }
            val views = listOf(controller.get().window.decorView) +
                ShadowDialog.getShownDialogs().filter { it.isShowing }.mapNotNull { it.window?.decorView }
            views.forEach { view ->
                view.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
                view.layout(0, 0, width, height)
                roots(view).forEach { it.measureAndLayoutForTest() }
            }
            ownedPopupViews(controller).forEach { view ->
                view.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.AT_MOST),
                    View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.AT_MOST))
                view.layout(0, 0, view.measuredWidth, view.measuredHeight)
                roots(view).forEach { it.measureAndLayoutForTest() }
            }
            val layoutDuration = System.nanoTime() - layoutStart
            layoutNanos += layoutDuration
            longestLayoutNanos = maxOf(longestLayoutNanos, layoutDuration)
            if (ready()) return
            Thread.sleep(2)
        } while (System.nanoTime() < deadline)
        val pump = "iterations=$iterations,clockAdvanceMs=${android.os.SystemClock.uptimeMillis() - clockStartMs}," +
            "idleNs=$idleNanos,longestIdleNs=$longestIdleNanos,layoutNs=$layoutNanos," +
            "longestLayoutNs=$longestLayoutNanos,deadlineOverrunNs=${System.nanoTime() - deadline}"
        fail("Timed out waiting for $description; no focus result established; pump[$pump]; " +
            "scheduler[${schedulerDiagnostics()}]; " + failureDiagnostics(controller))
    }

    /** Read existing fixture schedulers only; never creates a Choreographer or dispatches a frame. */
    private fun schedulerDiagnostics(): String {
        val clocks = "uptimeMs=${android.os.SystemClock.uptimeMillis()}," +
            "choreographerPaused=${ShadowChoreographer.isPaused()}," +
            "frameDelayNs=${ShadowChoreographer.getFrameDelay().toNanos()}," +
            "nextVsyncNs=${ShadowChoreographer.getNextVsyncTimeNanos()}"
        val existing = runCatching {
            val type = Class.forName("org.robolectric.shadows.ShadowPausedChoreographer")
            val active = ReflectionHelpers.getStaticField<Set<Any>>(type, "activeChoreographers")
            val states = active.take(4).map { choreographer ->
                runCatching {
                    val looper = ReflectionHelpers.getField<Looper>(choreographer, "mLooper")
                    val queues = ReflectionHelpers.getField<Array<Any>>(choreographer, "mCallbackQueues")
                    val heads = queues.take(5).mapIndexed { index, queue ->
                        val head = ReflectionHelpers.getField<Any?>(queue, "mHead")
                        val due = head?.let { ReflectionHelpers.getField<Long>(it, "dueTime") }
                        "queue$index:headPresent=${head != null},dueMs=$due"
                    }
                    "mainLooper=${looper === Looper.getMainLooper()},threadAlive=${looper.thread.isAlive}," +
                        "frameScheduled=${ReflectionHelpers.getField<Boolean>(choreographer, "mFrameScheduled")}," +
                        "callbacksRunning=${ReflectionHelpers.getField<Boolean>(choreographer, "mCallbacksRunning")}," +
                        "lastFrameNs=${ReflectionHelpers.getField<Long>(choreographer, "mLastFrameTimeNanos")}," +
                        "queueHeads=$heads"
                }.getOrElse { "existingSchedulerUnavailable:${it.javaClass.simpleName}" }
            }
            "activeCount=${active.size},sample=$states"
        }.getOrElse { "existingSchedulersUnavailable:${it.javaClass.simpleName}" }
        return "$clocks;$existing"
    }

    /** Failure-only observations; never pumps frames, changes input mode or requests focus. */
    private fun failureDiagnostics(
        controller: ActivityController<MainActivity>, target: SemanticsNode? = null,
    ): String = runCatching {
        val activity = controller.get()
        val decor = activity.window.decorView
        val composeRoots = roots(decor)
        val all = activityNodes(controller)
        val owner = processAccountOwner().snapshot()
        val authenticated = owner.identity?.let { ReflectionHelpers.getField<Boolean>(it, "authenticated") }
        fun viewState(view: View): String =
            "attached=${view.isAttachedToWindow},shown=${view.isShown},visibility=${view.visibility}," +
                "windowFocus=${view.hasWindowFocus()},hasFocus=${view.hasFocus()},focused=${view.isFocused}," +
                "focusable=${view.isFocusable},focusableInTouch=${view.isFocusableInTouchMode}," +
                "touchMode=${view.isInTouchMode},size=${view.width}x${view.height}"
        val rootStates = composeRoots.take(4).mapIndexed { index, root ->
            val inputMode = runCatching {
                ReflectionHelpers.callInstanceMethod<InputModeManager>(root, "getInputModeManager").inputMode.toString()
            }.getOrElse { "unavailable:${it.javaClass.simpleName}" }
            "root$index[${(root as? View)?.let(::viewState) ?: "notAView"},composeInputMode=$inputMode]"
        }
        val targetState = target?.let {
            "id=${it.id},currentInRoot=${all.any { current -> current.id == it.id }}," +
                "enabled=${!it.config.contains(SemanticsProperties.Disabled)}," +
                "requestFocusAction=${it.config.contains(SemanticsActions.RequestFocus)}," +
                "focusSemantics=${it.config.contains(SemanticsProperties.Focused)},focused=${isFocused(it)}"
        } ?: "none"
        val render = runCatching { renderDiagnostic(decor, all) }
            .getOrElse { "renderDiagnosticError=${it.javaClass.simpleName}" }
        "mainLooper=${Looper.myLooper() === Looper.getMainLooper()},lifecycle=${activity.lifecycle.currentState}," +
            "ownerOperation=${owner.operation},identityPresent=${owner.identity != null},authenticated=$authenticated," +
            "ownerRevision=${owner.revision},ownerErrorPresent=${owner.error != null}," +
            "dashboardOperation=${owner.dashboard.operation},bootstrapCalls=${NoNativeLibrary.bootstrapCalls.get()}," +
            "roots=${composeRoots.size},nodes=${all.size}," +
            "devicesLabels=${all.count { hasText(it, "Devices") }}," +
            "peopleActions=${all.count { hasText(it, "People") && it.config.contains(SemanticsActions.OnClick) }}," +
            "checkingAccountLabels=${all.count { hasText(it, "Checking account…") }}," +
            "decor[${viewState(decor)}],${rootStates.joinToString(";")},target[$targetState],render[$render]"
    }.getOrElse { "diagnosticUnavailable:${it.javaClass.simpleName}" }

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

    private fun withDashboard(
        initial: String,
        initializeSyncScheduler: Boolean = false,
        initializeTransferService: Boolean = false,
        recoveryScanFailure: String? = null,
        block: (ActivityController<MainActivity>, AccountOperationOwner<Any>) -> Unit,
    ) {
        requireNoFixtureTransferRuntime()
        requireNoFixtureSharedFolders()
        check(NoNativeLibrary.shortcutProvider.get() == null) { "Previous shortcut Provider fixture must close" }
        resetProcessAccountOwner()
        clearPendingProviderReady()
        NoNativeLibrary.bootstrapCalls.set(0)
        NoNativeLibrary.snapshot.set(initial)
        NoNativeLibrary.requests.clear()
        val fixtureApplication = org.robolectric.RuntimeEnvironment.getApplication() as CenteralApplication
        val controller = Robolectric.buildActivity(MainActivity::class.java)
        val choreographerWasPaused = ShadowChoreographer.isPaused()
        val choreographerFrameDelay = ShadowChoreographer.getFrameDelay()
        var nativeBridgeFixture: AutoCloseable? = null
        var fixtureTransferRuntime: FileTransferRuntime? = null
        var fixtureCopies: SafCopyProcessOwner? = null
        var fixtureUploads: SafUploadProcessOwner? = null
        var fixtureExports: SafExportProcessOwner? = null
        var fixtureDrafts: SafExportDraftProcessOwner? = null
        var fixtureSharedFolders: SharedFoldersController? = null
        var syncWorkManager: androidx.work.WorkManager? = null
        var transferService: ServiceController<ShortcutTransferService>? = null
        val shortcutProvider = if (initializeTransferService) ShortcutProviderFixture() else null
        var primaryFailure: Throwable? = null
        try {
            // Popup position polling requests infinite animation frames; give each a bounded tick.
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            nativeBridgeFixture = installFixtureRustBridge()
            shortcutProvider?.let { check(NoNativeLibrary.shortcutProvider.compareAndSet(null, it)) }
            if (initializeSyncScheduler) {
                // Files mounts the real SyncRoot, including its ordinary scheduling effect.
                syncWorkManager = androidx.startup.AppInitializer.getInstance(fixtureApplication)
                    .initializeComponent(androidx.work.WorkManagerInitializer::class.java)
            }
            // Capture this fixture's process owner before Activity setup can fail.
            fixtureTransferRuntime = synchronized(FileTransferRuntime.Companion) {
                requireNoFixtureTransferRuntime()
                FileTransferRuntime.get(fixtureApplication)
            }
            fixtureCopies = synchronized(SafCopyProcessOwner.Companion) {
                requireEmptyFixtureSingleton(SafCopyProcessOwner::class.java, "process", "filesPath")
                SafCopyProcessOwner.get(fixtureApplication)
            }
            fixtureUploads = synchronized(SafUploadProcessOwner.Companion) {
                requireEmptyFixtureSingleton(SafUploadProcessOwner::class.java, "process", "path")
                SafUploadProcessOwner.get(fixtureApplication)
            }
            fixtureExports = fixtureApplication.liveFolders
            fixtureDrafts = fixtureApplication.liveFolderDrafts
            fixtureSharedFolders = synchronized(SharedFoldersController.Companion) {
                requireEmptyFixtureSingleton(SharedFoldersController::class.java, "instance", "filesPath")
                SharedFoldersController.get(fixtureApplication)
            }
            if (recoveryScanFailure != null) synchronized(ManagedRemovalRecoveryModel.Companion) {
                check(ReflectionHelpers.getStaticField<Any?>(ManagedRemovalRecoveryModel::class.java, "instance") == null &&
                    ReflectionHelpers.getStaticField<Any?>(ManagedRemovalRecoveryModel::class.java, "application") == null) {
                    "Previous removal recovery fixture must close before installing a scan failure"
                }
                val model = ManagedRemovalRecoveryModel(object : ManagedRemovalRecoveryGateway {
                    override suspend fun discover(owner: ManagedRemovalRecoveryOwner): List<ManagedRemovalRecoveryRow> {
                        val current = processAccountOwner().snapshot()
                        check((current.identity as? Identity)?.publicId == owner.accountId &&
                            current.accountGeneration == owner.accountGeneration) { "Recovery fixture owner changed" }
                        throw IllegalStateException(recoveryScanFailure)
                    }
                    override fun recover(owner: ManagedRemovalRecoveryOwner, uiToken: Any,
                        row: ManagedRemovalRecoveryRow): ManagedRemovalRecoverySubmission? =
                        error("Recovery fixture must not submit a removal")
                })
                ReflectionHelpers.setStaticField(ManagedRemovalRecoveryModel::class.java, "application", fixtureApplication)
                ReflectionHelpers.setStaticField(ManagedRemovalRecoveryModel::class.java, "instance", model)
            }
            controller.setup().visible()
            val owner = processAccountOwner()
            awaitFrame(controller, "authenticated Bootstrap completion") {
                owner.snapshot().operation == null && owner.snapshot().identity?.let {
                    ReflectionHelpers.getField<Boolean>(it, "authenticated")
                } == true && activityNodes(controller).any { hasText(it, "Devices") }
            }
            if (shortcutProvider != null) {
                // Robolectric records startForegroundService; it does not create the service.
                // Run its ordinary promotion, account observation and listener admission here.
                val service = Robolectric.buildService(ShortcutTransferService::class.java)
                    .also { transferService = it }.create().get()
                assertEquals(android.app.Service.START_STICKY, service.onStartCommand(null, 0, 1))
                assertNotNull(shadowOf(service).getLastForegroundNotification())
                assertEquals(android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING,
                    service.foregroundServiceType)
                val runtime = checkNotNull(fixtureTransferRuntime)
                awaitFrame(controller, "owned foreground transfer listener ready") {
                    val current = runtime.snapshot()
                    val transfer = current.transfer
                    val transferOwner = transfer?.owner
                    owner.snapshot().operation == null && !current.attaching && !current.retiring &&
                        current.error == null && transfer != null && transferOwner != null &&
                        transfer.error == null && transfer.canStartTransfer &&
                        transferOwner.accountId == "f".repeat(64) &&
                        transferOwner.accountGeneration == owner.snapshot().accountGeneration &&
                        transferOwner.providerGeneration == ShortcutProviderFixture.GENERATION &&
                        shortcutProvider.registrations.get() == 1
                }
            }
            // This fixture exercises keyboard focus; ordinary clickables reject Touch mode.
            val composeRoot = roots(controller.get().window.decorView).single()
            val inputModeManager = ReflectionHelpers.callInstanceMethod<InputModeManager>(composeRoot, "getInputModeManager")
            val keyboardAccepted = inputModeManager.requestInputMode(InputMode.Keyboard)
            assertTrue(
                if (keyboardAccepted) "Keyboard input mode accepted"
                else "Keyboard input mode refused; " + failureDiagnostics(controller),
                keyboardAccepted,
            )
            val observedInputMode = inputModeManager.inputMode
            assertEquals(
                if (observedInputMode == InputMode.Keyboard) "Keyboard input mode observed"
                else "Keyboard input mode was not observed; " + failureDiagnostics(controller),
                InputMode.Keyboard,
                observedInputMode,
            )
            block(controller, owner)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            val compositionCleanupDeadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
            var fixtureRecomposers = emptyList<androidx.compose.runtime.Recomposer>()
            var cleanupFailure: Throwable? = null
            var recoveryOwnerJoined = false
            for (cleanup in listOf<() -> Unit>(
                { fixtureRecomposers = captureFixtureRecomposers(controller.get().window.decorView) },
                { controller.close() },
                { awaitFixtureCompositionShutdown(fixtureRecomposers, compositionCleanupDeadline) },
                {
                    syncWorkManager?.let { manager ->
                        // Await this fixture's scheduling cancellation before account/bridge reset.
                        // Operation completion and terminal WorkInfo are not a worker-thread join.
                        manager.cancelUniqueWork("centeralsync").result.get(5, TimeUnit.SECONDS)
                        assertTrue("Fixture sync scheduling must be terminal",
                            manager.getWorkInfosForUniqueWork("centeralsync")
                                .get(5, TimeUnit.SECONDS).all { it.state.isFinished })
                    }
                },
                {
                    check(cleanupFailure == null) { "Activity and Compose must close before shortcut service cleanup" }
                    transferService?.destroy()
                },
                {
                    check(cleanupFailure == null) { "Activity and Compose must close before transfer fixture cleanup" }
                    fixtureTransferRuntime?.let { closeFixtureTransferRuntime(fixtureApplication, it) }
                },
                {
                    check(cleanupFailure == null) { "Activity and Compose must close before shared-folder fixture cleanup" }
                    closeFixtureSharedFolders(fixtureApplication, checkNotNull(fixtureSharedFolders),
                        checkNotNull(fixtureCopies), checkNotNull(fixtureUploads),
                        checkNotNull(fixtureExports), checkNotNull(fixtureDrafts))
                },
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
                { shortcutProvider?.let {
                    check(cleanupFailure == null) { "Shortcut Provider restoration owed: prior owned cleanup failed" }
                    check(NoNativeLibrary.shortcutProvider.compareAndSet(it, null))
                } },
                { nativeBridgeFixture?.let {
                    check(cleanupFailure == null) { "Fixture RustBridge restoration owed: prior owned cleanup failed" }
                    it.close()
                } },
                { ShadowChoreographer.setFrameDelay(choreographerFrameDelay) },
                { ShadowChoreographer.setPaused(choreographerWasPaused) },
            )) {
                try { cleanup() } catch (failure: Throwable) {
                    val previous = cleanupFailure
                    if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
                }
            }
            NoNativeLibrary.snapshot.set(null)
            NoNativeLibrary.requests.clear()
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

    private fun requireNoFixtureTransferRuntime() = synchronized(FileTransferRuntime.Companion) {
        check(ReflectionHelpers.getStaticField<Any?>(FileTransferRuntime::class.java, "instance") == null &&
            ReflectionHelpers.getStaticField<String?>(FileTransferRuntime::class.java, "path") == null) {
            "Previous transfer fixture owner must close before a new app profile"
        }
    }

    private fun closeFixtureTransferRuntime(
        fixtureApplication: android.app.Application,
        runtime: FileTransferRuntime,
    ) {
        val singleton = FileTransferRuntime::class.java
        fun checkOwner() {
            check(ReflectionHelpers.getStaticField<Any?>(singleton, "instance") === runtime &&
                ReflectionHelpers.getStaticField<String?>(singleton, "path") == fixtureApplication.filesDir.absolutePath &&
                ReflectionHelpers.getField<Any?>(runtime, "app") === fixtureApplication.applicationContext) {
                "Transfer fixture Application ownership changed"
            }
        }
        synchronized(FileTransferRuntime.Companion) { checkOwner() }
        check(ReflectionHelpers.getField<Any?>(runtime, "foreground") == null) {
            "Transfer fixture still has a foreground owner"
        }
        val retirement = runtime.retire()
        val outcome = retirement.get(3, TimeUnit.SECONDS)
        check(outcome.safeForAccountShutdown && outcome.errors.isEmpty()) {
            "Transfer fixture retirement remains unresolved: ${outcome.errors}"
        }
        val coordinator = ReflectionHelpers.getField<ExecutorService>(runtime, "coordinator")
        coordinator.shutdown()
        check(coordinator.awaitTermination(3, TimeUnit.SECONDS)) { "Transfer coordinator must be joined" }
        synchronized(FileTransferRuntime.Companion) {
            checkOwner()
            check(runtime.snapshot().transfer == null && !runtime.snapshot().attaching &&
                !runtime.snapshot().retiring &&
                ReflectionHelpers.getField<Any?>(runtime, "foreground") == null &&
                ReflectionHelpers.getField<Collection<*>>(runtime, "listeners").isEmpty()) {
                "Transfer fixture still has active state or observers"
            }
            ReflectionHelpers.setStaticField(singleton, "instance", null)
            ReflectionHelpers.setStaticField(singleton, "path", null)
        }
    }

    private fun requireEmptyFixtureSingleton(type: Class<*>, owner: String, path: String) {
        check(ReflectionHelpers.getStaticField<Any?>(type, owner) == null &&
            ReflectionHelpers.getStaticField<String?>(type, path) == null) {
            "Previous ${type.simpleName} fixture owner must close before a new app profile"
        }
    }

    private fun requireNoFixtureSharedFolders() {
        synchronized(SharedFoldersController.Companion) {
            requireEmptyFixtureSingleton(SharedFoldersController::class.java, "instance", "filesPath")
        }
        synchronized(SafCopyProcessOwner.Companion) {
            requireEmptyFixtureSingleton(SafCopyProcessOwner::class.java, "process", "filesPath")
        }
        synchronized(SafUploadProcessOwner.Companion) {
            requireEmptyFixtureSingleton(SafUploadProcessOwner::class.java, "process", "path")
        }
    }

    private fun closeFixtureSharedFolders(
        application: CenteralApplication,
        controller: SharedFoldersController,
        copies: SafCopyProcessOwner,
        uploads: SafUploadProcessOwner,
        exports: SafExportProcessOwner,
        drafts: SafExportDraftProcessOwner,
    ) {
        fun checkOwners() {
            check(ReflectionHelpers.getStaticField<Any?>(SharedFoldersController::class.java, "instance") === controller &&
                ReflectionHelpers.getStaticField<String?>(SharedFoldersController::class.java, "filesPath") == application.filesDir.absolutePath &&
                ReflectionHelpers.getField<Any?>(controller, "application") === application)
            check(ReflectionHelpers.getStaticField<Any?>(SafCopyProcessOwner::class.java, "process") === copies &&
                ReflectionHelpers.getStaticField<String?>(SafCopyProcessOwner::class.java, "filesPath") == application.filesDir.absolutePath &&
                ReflectionHelpers.getField<SafCopyProcessEnvironment>(copies, "environment").context === application)
            check(ReflectionHelpers.getStaticField<Any?>(SafUploadProcessOwner::class.java, "process") === uploads &&
                ReflectionHelpers.getStaticField<String?>(SafUploadProcessOwner::class.java, "path") == application.filesDir.absolutePath &&
                ReflectionHelpers.getField<SafUploadProcessEnvironment>(uploads, "environment").context === application)
            check(ReflectionHelpers.getField<Any?>(controller, "process") === copies &&
                ReflectionHelpers.getField<Any?>(controller, "uploads") === uploads &&
                ReflectionHelpers.getField<Any?>(controller, "exports") === exports &&
                ReflectionHelpers.getField<Any?>(controller, "drafts") === drafts &&
                ReflectionHelpers.getField<Any?>(exports, "application") === application &&
                ReflectionHelpers.getField<Any?>(drafts, "application") === application &&
                ReflectionHelpers.getField<Any?>(controller, "account") === processAccountOwner())
        }
        fun checkIdle() {
            check(ReflectionHelpers.getField<Int>(controller, "visibleHosts") == 0 &&
                !ReflectionHelpers.getField<Boolean>(controller, "capturing") &&
                !ReflectionHelpers.getField<Boolean>(controller, "preparingFolder"))
            val pickers = ReflectionHelpers.getField<Any>(controller, "pickerAttachments")
            for (field in listOf("active", "retained")) {
                check(ReflectionHelpers.getField<Collection<*>>(pickers, field).isEmpty())
            }
            for (field in listOf("draftBusy", "draftCleanupRequested", "draftCleanupBusy", "policyBusy", "stoppingExports")) {
                check(ReflectionHelpers.getField<Collection<*>>(controller, field).isEmpty())
            }
            check(copies.snapshot().operations.isEmpty() && uploads.snapshot().operations.isEmpty() &&
                drafts.currentView().drafts.isEmpty() && !drafts.currentView().capturePending)
            check(ReflectionHelpers.getField<Map<*, *>>(exports, "owners").isEmpty() &&
                ReflectionHelpers.getField<Any?>(exports, "retirement") == null)
            for (original in listOf(copies, uploads, exports, drafts)) {
                check(ReflectionHelpers.getField<Any?>(original, "foreground") == null)
            }
        }
        checkOwners()
        checkIdle()
        for (field in listOf("processSubscription", "accountSubscription", "exportSubscription", "draftSubscription", "uploadSubscription")) {
            ReflectionHelpers.getField<AutoCloseable>(controller, field).close()
        }
        val copyRetirement = copies.settleAll(3_000)
        val uploadRetirement = uploads.settleAll(3_000)
        val draftRetirement = drafts.settleAll()
        val copyClosure = copyRetirement.get(3, TimeUnit.SECONDS)
        val uploadClosure = uploadRetirement.get(3, TimeUnit.SECONDS)
        val draftClosure = draftRetirement.get(3, TimeUnit.SECONDS)
        check(copyClosure.settled && copyClosure.snapshot.captureTasksCompleted && copyClosure.snapshot.operations.isEmpty())
        check(uploadClosure.settled && uploadClosure.snapshot.operations.isEmpty())
        check(draftClosure.settled && draftClosure.jobsJoined && draftClosure.view.inventoryObserved &&
            draftClosure.view.inventoryIssue == null && draftClosure.view.coldDebt.isEmpty() && draftClosure.view.drafts.isEmpty())
        // No export was admitted. Dispose only its observer scope: uninitialized roots do not authorize cleanup.
        val scopes = listOf(copies, uploads, exports, drafts).map {
            ReflectionHelpers.getField<CoroutineScope>(it, "scope")
        }
        runBlocking { withTimeout(3_000) { scopes.forEach { it.coroutineContext.job.cancelAndJoin() } } }
        // Producer joins fence new posts; finish already queued controller callbacks before owner reset.
        shadowOf(Looper.getMainLooper()).idleFor(Duration.ofMillis(16))
        check(scopes.all { it.coroutineContext.job.isCompleted })
        checkOwners()
        checkIdle()
        check(ReflectionHelpers.getField<Collection<*>>(copies, "listeners").isEmpty() &&
            ReflectionHelpers.getField<Collection<*>>(uploads, "listeners").isEmpty() &&
            ReflectionHelpers.getField<Collection<*>>(exports, "observers").isEmpty() &&
            ReflectionHelpers.getField<Collection<*>>(drafts, "listeners").isEmpty())
        synchronized(SharedFoldersController.Companion) {
            synchronized(SafCopyProcessOwner.Companion) {
                synchronized(SafUploadProcessOwner.Companion) {
                    checkOwners()
                    checkIdle()
                    ReflectionHelpers.setStaticField(SharedFoldersController::class.java, "instance", null)
                    ReflectionHelpers.setStaticField(SharedFoldersController::class.java, "filesPath", null)
                    ReflectionHelpers.setStaticField(SafCopyProcessOwner::class.java, "process", null)
                    ReflectionHelpers.setStaticField(SafCopyProcessOwner::class.java, "filesPath", null)
                    ReflectionHelpers.setStaticField(SafUploadProcessOwner::class.java, "process", null)
                    ReflectionHelpers.setStaticField(SafUploadProcessOwner::class.java, "path", null)
                }
            }
        }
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

    private fun publicId(letter: String): String = letter.repeat(64)

    private fun snapshot(
        people: List<String> = emptyList(), requests: List<String> = emptyList(),
        outgoing: List<Pair<String, String>> = emptyList(),
        peopleStatuses: Map<String, String> = emptyMap(),
    ): String =
        JSONObject().apply {
            listOf("apps", "resources", "tunnels", "groups", "devices", "device_pairing_requests")
                .forEach { put(it, JSONArray()) }
            put("local_public_key", "f".repeat(64))
            put("connection_policy", "mutual")
            put("people", JSONArray().apply {
                people.forEach { letter -> put(JSONObject()
                    .put("public_key", publicId(letter)).put("display_name", "Connection $letter").put("status", peopleStatuses[letter] ?: "offline")) }
            })
            put("connection_requests", JSONArray().apply {
                requests.forEach { letter -> put(JSONObject()
                    .put("id", "request-$letter").put("public_key", publicId(letter))
                    .put("incoming", true).put("message", "Request $letter")) }
                outgoing.forEach { (id, letter) -> put(JSONObject()
                    .put("id", id).put("public_key", publicId(letter)).put("incoming", false)) }
            })
        }.toString()

    /** Exercise the actual service/transfer boundary without admitting unrelated folder owners. */
    class ShortcutTransferService : CenteralBackgroundService() {
        internal override fun announceTransferForeground(session: TransferForegroundSession) {
            FileTransferRuntime.get(applicationContext).foregroundStarted(session)
        }
        internal override fun retireTransferForeground(session: TransferForegroundSession) {
            FileTransferRuntime.get(applicationContext).foregroundLost(session)
        }
        internal override fun announceManagedAccount(accountId: String, generation: Long) = Unit
    }

    class ShortcutProviderFixture {
        val registrations = AtomicInteger()
        val recipientReads = AtomicInteger()
        val unexpectedOperations = ConcurrentLinkedQueue<String>()

        fun identity(request: String, account: String): String {
            check(account == "f".repeat(64))
            check(JSONObject(request).getString("operation") == "get_identity")
            return response("identity", JSONObject().put("public_key", account))
        }

        fun request(request: String, account: String, generation: String): String {
            check(account == "f".repeat(64) && generation == GENERATION)
            val value = JSONObject(request)
            return when (val operation = value.getString("operation")) {
                "register_app" -> {
                    check(value.getJSONArray("protocols").toString() == JSONArray().put(TRANSFER_PROTOCOL).toString())
                    check(registrations.incrementAndGet() == 1) { "Transfer app registered twice" }
                    response("app", JSONObject().put("id", FileTransferProvider.applicationId())
                        .put("protocols", JSONArray().put(TRANSFER_PROTOCOL)))
                }
                "get_connection_metrics" -> {
                    recipientReads.incrementAndGet()
                    response("connection_metrics", JSONArray())
                }
                "wait_events" -> response("events", JSONArray())
                else -> {
                    unexpectedOperations += operation
                    error("Unexpected shortcut fixture transfer operation: $operation")
                }
            }
        }

        private fun response(result: String, data: Any): String = JSONObject().put("result", result)
            .put("provider_generation", GENERATION).put("data", data).toString()

        companion object { const val GENERATION = "shortcut-fixture-provider" }
    }

    @Implements(value = RustBridge::class, isInAndroidSdk = false)
    class NoNativeLibrary {
        @Implementation
        fun nativeBootstrap(filesDir: String): String {
            bootstrapCalls.incrementAndGet()
            return """{"authenticated":true,"public_id":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"}"""
        }

        @Implementation
        fun nativeSnapshot(): String = checkNotNull(snapshot.get()) { "Snapshot fixture is not installed" }

        @Implementation
        fun nativeRequestForAccount(appId: String, requestJson: String, expectedAccount: String): String? {
            shortcutProvider.get()?.takeIf { appId == FileTransferProvider.applicationId() }?.let {
                return it.identity(requestJson, expectedAccount)
            }
            renameRejection.get()?.takeIf { JSONObject(requestJson).optString("operation") == "rename_device" }?.let {
                check(appId == "com.smallthingz.centeral.android" && expectedAccount == "f".repeat(64))
                requests.add(requestJson)
                return JSONObject().put("result", "error").put("data", JSONObject()
                    .put("code", "storage").put("message", it)).toString()
            }
            if (appId == "com.smallthingz.centeral.android" && renderConnectionMetrics.get() != null) {
                check(JSONObject(requestJson).getString("operation") == "get_identity")
                check(expectedAccount == "f".repeat(64))
                return JSONObject().put("result", "identity").put("provider_generation", renderProviderGeneration)
                    .put("data", JSONObject().put("public_key", expectedAccount)).toString()
            }
            // Opt-in only: other fixture methods retain the original unimplemented native null response.
            val failure = syncIdentityFailure.get() ?: return null
            check(appId == BuildConfig.BUILTIN_SYNC_APP_ID)
            check(JSONObject(requestJson).getString("operation") == "get_identity")
            check(expectedAccount == "f".repeat(64))
            syncIdentityCalls.incrementAndGet()
            throw failure
        }

        @Implementation
        fun nativeRequestForOwner(appId: String, requestJson: String, expectedAccount: String,
            expectedProviderGeneration: String): String? {
            shortcutProvider.get()?.takeIf { appId == FileTransferProvider.applicationId() }?.let {
                return it.request(requestJson, expectedAccount, expectedProviderGeneration)
            }
            val response = renderConnectionMetrics.get() ?: return null
            check(appId == "com.smallthingz.centeral.android")
            check(JSONObject(requestJson).getString("operation") == "get_connection_metrics")
            check(expectedAccount == "f".repeat(64) && expectedProviderGeneration == renderProviderGeneration)
            return response
        }

        @Implementation
        fun nativeRequest(appId: String, requestJson: String): String {
            val request = JSONObject(requestJson)
            when (request.getString("operation")) {
                "respond_to_connection" -> Unit
                "disconnect" -> check(request.getString("public_key") == "b".repeat(64)) {
                    "Unexpected outgoing cancellation target"
                }
                else -> error("Unexpected fixture mutation")
            }
            requests.add(requestJson)
            return """{"result":"applied"}"""
        }

        companion object {
            val shortcutProvider = AtomicReference<ShortcutProviderFixture?>()
            const val renderProviderGeneration = "layout-fixture-provider"
            val renderConnectionMetrics = AtomicReference<String?>()
            val renameRejection = AtomicReference<String?>()
            val syncIdentityFailure = AtomicReference<RuntimeException?>()
            val syncIdentityCalls = AtomicInteger()
            val bootstrapCalls = AtomicInteger()
            val snapshot = AtomicReference<String?>()
            val requests = ConcurrentLinkedQueue<String>()
            @JvmStatic @Implementation fun __staticInitializer__() {
                ReflectionHelpers.setStaticField(RustBridge::class.java, "INSTANCE",
                    Shadow.newInstanceOf(RustBridge::class.java))
            }
        }
    }
}
