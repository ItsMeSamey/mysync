package com.smallthingz.centeral.sharedfolders

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.os.Looper
import android.view.View
import android.view.ViewGroup
import androidx.activity.ComponentActivity
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Surface
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.snapshots.Snapshot
import androidx.compose.ui.Modifier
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
import androidx.compose.ui.unit.dp
import com.smallthingz.centeral.CenteralTheme
import com.smallthingz.centeral.OwnedComposeFixture
import com.smallthingz.centeral.ThemeMode
import com.smallthingz.centeral.livefolder.*
import com.smallthingz.centeral.transfer.FilesTabInputEpoch
import com.smallthingz.centeral.transfer.LocalFilesTabInputEpoch
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardOpenOption
import java.time.Duration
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
import org.robolectric.shadows.ShadowWindowManagerGlobal
import org.robolectric.util.ReflectionHelpers

/** Unmounted view with explicitly synthetic owner snapshots; no native IPC, SAF, worker or device. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class SharedFoldersLayoutTest {
    @Test @Config(qualifiers = "w960dp-h720dp-land-mdpi")
    fun overviewAndExplicitActionsRemainBoundAtWideSize() = exercise(960, 720, 1f, ThemeMode.Light)

    @Test @Config(qualifiers = "w412dp-h800dp-port-mdpi")
    fun reviewBrowseAndCleanupRemainReachableAtLargeText() = exercise(412, 800, 2f, ThemeMode.Dark)

    private fun exercise(width: Int, height: Int, scale: Float, theme: ThemeMode) {
        val owner = SharedFoldersOwner("a".repeat(64), 8, "b".repeat(64), "provider-original", "centeral", "runtime-original")
        val context = SharedFoldersContext(owner, 9)
        val export = SharedFolderExport("c".repeat(64), "d".repeat(64), "centeral", "reference-1", 3, "resource-original")
        val own = SharedFolderRow(export.copy(accountId = owner.accountId, deviceId = owner.deviceId, exportId = "photos-1"),
            "Photos", "This device", "Shared with Family", ownerState = SharedFolderOwnerState.Sharing, manageAccessAllowed = true)
        val remote = SharedFolderRow(export, "Reference documents", "Mira's laptop", "Account: ${export.accountId.take(12)}", browseAllowed = true)
        val overview = SharedFoldersPage.Overview(SharedFolderListing.Ready(listOf(own)), SharedFolderListing.Ready(listOf(remote)))
        val browse = SharedFoldersPage.Browse(remote, SharedFolderDirectory("root", "Reference documents"), null,
            SharedFolderListing.Ready(listOf(SharedFolderEntry("file-1", "Project notes.txt", false, 512))))
        val uploadConfirmation = SharedFolderUploadWork("upload-original", 3, SharedUploadState.Confirmation,
            "New project notes.txt", "source-original", 512, "1".repeat(64), null, false, false,
            false, true, true, false, false, 67_108_864, false)
        val upload = SharedFoldersPage.Upload(remote, SharedFolderDirectory("upload-root", "Reference documents"), null,
            SharedFolderListing.Ready(emptyList()), null, uploadConfirmation.copy(state = SharedUploadState.Browsing,
                destinationName = null, pickerId = null, capturedSize = null, capturedSha256 = null,
                canPrepareSource = true, canConfirm = false))
        val review = SharedFoldersPage.Review("draft-original", "Selected photos", "content://local-only/tree/photos",
            listOf(SharedFolderRecipient("e".repeat(64), "family-group", "Family member")), canStart = true,
            linkedDevices = listOf("Home laptop"), connectedAccounts = listOf("e".repeat(64)))
        val recipientStep = review.copy(stage = SharedFolderReviewStage.Recipients, canStart = false, canReview = true,
            groups = listOf(SharedFolderGroupChoice("family-group", "Family", "revision-1", review.recipients)))
        val policyPreview = SharedFolderPolicyPreviewUi("policy-original", true, listOf(
            SharedFolderPolicyAccountUi(owner.accountId, "My linked devices", true, false, true, false, listOf("My account")),
            SharedFolderPolicyAccountUi("e".repeat(64), "Family member", true, false, false, false, listOf("Family"))), false)
        val policy = FolderPolicy(FolderPolicyRights(true, false), listOf(
            FolderPolicyGrant(FolderPolicyPrincipal.Account(owner.accountId), FolderPolicyRights(true, false)),
            FolderPolicyGrant(FolderPolicyPrincipal.Group("family-group"), FolderPolicyRights(true, true)),
            FolderPolicyGrant(FolderPolicyPrincipal.Account("f".repeat(64)), FolderPolicyRights(true, true))))
        val policyAccounts = listOf(FolderPolicyAccount(owner.accountId, null, null, true),
            FolderPolicyAccount("e".repeat(64), "Family member", "connected", false))
        val policyGroups = listOf(FolderAudienceGroup("family-group", "Family", emptyList()))
        val policyEdits = linkedMapOf<String, Boolean>()
        val policyChoices = policyEditorChoices(policy, policyAccounts, policyGroups, policyEdits)
        assertEquals(policy.json().toString(), editedFolderPolicy(policy, policyChoices).json().toString())
        val access = SharedFoldersPage.Access(own, 4, policyChoices, null, false, true, false, false)
        val current = mutableStateOf(SharedFoldersSnapshot(context, owner, overview, SharedFoldersAvailability.Ready, SharedFoldersCapability.entries.toSet()))
        val actions = mutableListOf<SharedFoldersIntent>()
        val epoch = FilesTabInputEpoch()
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val previousScale = RuntimeEnvironment.getFontScale()
        val previousTouch = ShadowWindowManagerGlobal.getInTouchMode()
        val previousPause = ShadowChoreographer.isPaused()
        val previousDelay = ShadowChoreographer.getFrameDelay()
        val instrumentation = androidx.test.platform.app.InstrumentationRegistry.getInstrumentation()
        var compose: ComposeView? = null
        val composition = OwnedComposeFixture(controller.get(), "SharedFoldersLayout")
        var primaryFailure: Throwable? = null
        var observedFont = 0f
        var layoutWidth = width
        var layoutHeight = height
        fun roots(view: View): List<ViewRootForTest> = buildList {
            fun visit(v: View) {
                if (v is ViewRootForTest) add(v)
                if (v is ViewGroup) repeat(v.childCount) { visit(v.getChildAt(it)) }
            }
            visit(view)
        }
        fun nodes(): List<SemanticsNode> = buildList {
            fun visit(node: SemanticsNode) { add(node); node.children.forEach(::visit) }
            roots(controller.get().window.decorView).forEach { visit(it.semanticsOwner.rootSemanticsNode) }
        }
        fun has(node: SemanticsNode, text: String) = node.config.contains(SemanticsProperties.Text) && node.config[SemanticsProperties.Text].any { it.text == text }
        fun action(text: String) = nodes().single { has(it, text) && it.config.contains(SemanticsActions.OnClick) }
        fun text(value: String) = nodes().first { has(it, value) }
        fun tagged(id: String) = nodes().single { it.config.contains(SemanticsProperties.TestTag) && it.config[SemanticsProperties.TestTag] == id }
        fun focused(id: String) = tagged(id).let { it.config.contains(SemanticsProperties.Focused) && it.config[SemanticsProperties.Focused] }
        // Failure-only evidence for the original Review-to-confirmation focus transition.
        val confirmationFocusTrace = ArrayDeque<String>()
        var confirmationInput: Any? = null
        fun recordConfirmationFocus(label: String) {
            if (label != "review" && label != "confirmation safely restores Cancel") return
            val facts = runCatching {
                val all = nodes()
                val rootViews = roots(controller.get().window.decorView)
                val focusedTags = all.filter { it.config.contains(SemanticsProperties.Focused) && it.config[SemanticsProperties.Focused] }
                    .map { node -> if (node.config.contains(SemanticsProperties.TestTag)) node.config[SemanticsProperties.TestTag]
                        else "untagged" }.sorted()
                val cancel = all.singleOrNull { it.config.contains(SemanticsProperties.TestTag) &&
                    it.config[SemanticsProperties.TestTag] == "shared:cancel-draft" }
                val mode = rootViews.singleOrNull()?.let {
                    ReflectionHelpers.callInstanceMethod<InputModeManager>(it, "getInputModeManager").inputMode.toString()
                }
                "label=$label window=${controller.get().window.decorView.hasWindowFocus()} mode=$mode " +
                    "epochUnchanged=${confirmationInput != null && epoch.current === confirmationInput} " +
                    "snapshotStage=${(current.value.page as? SharedFoldersPage.Review)?.stage} " +
                    "confirmationVisible=${all.any { has(it, "Review folder sharing") }} focused=$focusedTags " +
                    "cancelPresent=${cancel != null} cancelDisabled=${cancel?.config?.contains(SemanticsProperties.Disabled)} " +
                    "cancelRequestFocus=${cancel?.config?.contains(SemanticsActions.RequestFocus)}"
            }.getOrElse { "label=$label observation=${it.javaClass.simpleName}: ${it.message}" }
            if (confirmationFocusTrace.lastOrNull() != facts) {
                if (confirmationFocusTrace.size == 12) confirmationFocusTrace.removeFirst()
                confirmationFocusTrace.addLast(facts)
            }
        }
        fun frame(label: String, diagnostics: (() -> String)? = null, ready: () -> Boolean) {
            val end = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            var failure: Throwable? = null
            do {
                Snapshot.sendApplyNotifications()
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                val decor = controller.get().window.decorView
                decor.measure(View.MeasureSpec.makeMeasureSpec(layoutWidth, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(layoutHeight, View.MeasureSpec.EXACTLY))
                decor.layout(0, 0, layoutWidth, layoutHeight)
                roots(decor).forEach { it.measureAndLayoutForTest() }
                recordConfirmationFocus(label)
                val result = runCatching(ready); result.exceptionOrNull()?.let { failure = it }
                if (result.getOrDefault(false)) return
                Thread.sleep(2)
            } while (System.nanoTime() < end)
            if (label == "review" || label == "confirmation safely restores Cancel") {
                println("SHARED_CONFIRMATION_FOCUS_FAILURE " + confirmationFocusTrace.joinToString(" | "))
            }
            fail("Shared folders did not settle: $label; ${failure?.javaClass?.simpleName}: ${failure?.message}; " +
                "${composition.diagnostics()}; page=${current.value.page.javaClass.simpleName}; " +
                "lastIntent=${actions.lastOrNull()?.javaClass?.simpleName}; " +
                runCatching { diagnostics?.invoke().orEmpty() }.getOrElse { "diagnosticFailure=${it.javaClass.simpleName}" })
        }
        fun reveal(label: String) {
            repeat(8) {
                val scroll = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }
                val node = text(label); val bounds = scroll.boundsInRoot
                if (node.positionInRoot.y >= bounds.top && node.positionInRoot.y + node.size.height <= bounds.bottom) return
                val delta = node.positionInRoot.y - bounds.center.y
                val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
                val before = range.value()
                val target = (before + delta).coerceIn(0f, range.maxValue())
                assertTrue(checkNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                frame("reveal $label", diagnostics = {
                    val current = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }
                        .config[SemanticsProperties.VerticalScrollAxisRange]
                    "scrollBefore=$before; scrollCurrent=${current.value()}; target=$target; max=${current.maxValue()}"
                }) { kotlin.math.abs(nodes().single { it.config.contains(SemanticsActions.ScrollBy) }
                    .config[SemanticsProperties.VerticalScrollAxisRange].value() - target) <= 1f }
            }
            fail("Could not reveal $label")
        }
        fun bounds(label: String) {
            val node = action(label); val root = roots(controller.get().window.decorView).single().semanticsOwner.rootSemanticsNode.boundsInRoot
            assertTrue("Full action $label", node.touchBoundsInRoot.left >= root.left && node.touchBoundsInRoot.top >= root.top &&
                node.touchBoundsInRoot.right <= root.right && node.touchBoundsInRoot.bottom <= root.bottom)
            val layouts = mutableListOf<TextLayoutResult>()
            assertTrue(checkNotNull(text(label).config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
            val layout = layouts.single(); assertEquals(scale, layout.layoutInput.density.fontScale, 0f)
            assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1))
            repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
        }
        fun policyScopeBounds() {
            val folderLabel = "Folder permissions / Read-only"
            val audienceLabel = "Accounts and groups"
            val combinedLabel = "Any selected rule may allow access."
            val folder = text(folderLabel)
            val ceiling = tagged("shared:policy-account:$POLICY_READ_CEILING")
            val denied = text("Off denies all folder reads.")
            val audience = text(audienceLabel)
            val combined = text(combinedLabel)
            assertTrue("Folder scope precedes its ceiling", folder.positionInRoot.y + folder.size.height <= ceiling.positionInRoot.y)
            assertTrue("Master-Off consequence stays beside the ceiling", ceiling.positionInRoot.y + ceiling.size.height <= denied.positionInRoot.y)
            assertTrue("Audience scope follows the folder limit", denied.positionInRoot.y + denied.size.height <= audience.positionInRoot.y)
            assertTrue("Combined-rule lead belongs to the audience", audience.positionInRoot.y + audience.size.height <= combined.positionInRoot.y)
            policyChoices.filter { it.accountId != POLICY_READ_CEILING }.forEach { choice ->
                assertTrue("Named rule follows the audience lead: ${choice.accountId}",
                    combined.positionInRoot.y + combined.size.height <= tagged("shared:policy-account:${choice.accountId}").positionInRoot.y)
            }
            for (label in listOf(folderLabel, audienceLabel)) {
                reveal(label)
                val heading = text(label)
                assertTrue("Scope title is an accessible heading: $label", heading.config.contains(SemanticsProperties.Heading))
                assertEquals("The ordinary semantics tree exposes one named scope heading: $label", 1,
                    nodes().count { has(it, label) && it.config.contains(SemanticsProperties.Heading) })
                val viewport = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }.boundsInRoot
                assertTrue("Complete scope heading is reachable: $label", heading.size.width > 0 && heading.size.height > 0 &&
                    heading.positionInRoot.x >= viewport.left && heading.positionInRoot.y >= viewport.top &&
                    heading.positionInRoot.x + heading.size.width <= viewport.right &&
                    heading.positionInRoot.y + heading.size.height <= viewport.bottom)
                val layouts = mutableListOf<TextLayoutResult>()
                assertTrue(checkNotNull(heading.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                val layout = layouts.single()
                assertEquals(scale, layout.layoutInput.density.fontScale, 0f)
                assertTrue("Scope heading has rendered lines", layout.lineCount > 0)
                assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1))
                repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
            }
        }
        fun applyNoticeBounds(ceilingVisible: Boolean = false) {
            val label = "Applying access changes ends current folder transfers. Copies already saved remain on their devices."
            val notice = nodes().single { has(it, label) }
            val root = roots(controller.get().window.decorView).single().semanticsOwner.rootSemanticsNode.boundsInRoot
            val viewport = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }.boundsInRoot
            val left = notice.positionInRoot.x
            val top = notice.positionInRoot.y
            val right = left + notice.size.width
            val bottom = top + notice.size.height
            assertTrue("Full Apply consequence is inside the actual window", notice.size.width > 0 && notice.size.height > 0 &&
                left >= root.left && top >= root.top && right <= root.right && bottom <= root.bottom)
            assertTrue("Apply consequence is outside the scrolling audience", top >= viewport.bottom)
            val layouts = mutableListOf<TextLayoutResult>()
            assertTrue(checkNotNull(notice.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
            val layout = layouts.single()
            assertEquals(scale, layout.layoutInput.density.fontScale, 0f)
            assertTrue("Apply consequence has rendered lines", layout.lineCount > 0)
            assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1))
            repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
            for (caption in listOf("Cancel", "Refresh access", "Apply access")) {
                bounds(caption)
                assertTrue("Full $caption stays below the complete Apply consequence",
                    action(caption).touchBoundsInRoot.top >= bottom)
            }
            if (ceilingVisible) {
                val ceiling = tagged("shared:policy-account:$POLICY_READ_CEILING")
                assertTrue("The remaining body still shows the complete revealed read ceiling",
                    ceiling.positionInRoot.x >= viewport.left && ceiling.positionInRoot.y >= viewport.top &&
                        ceiling.positionInRoot.x + ceiling.size.width <= viewport.right &&
                        ceiling.positionInRoot.y + ceiling.size.height <= viewport.bottom)
            }
        }
        fun click(label: String) { assertTrue(checkNotNull(action(label).config[SemanticsActions.OnClick].action).invoke()) }
        fun entryGeometry(name: String, inline: Boolean): TextLayoutResult {
            val viewport = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }.boundsInRoot
            val title = text(name)
            val size = text("512 bytes")
            val control = tagged("shared:item:file-1")
            listOf(title, size, control).forEach { node ->
                assertTrue("Complete entry summary/action remains visible",
                    node.positionInRoot.x >= viewport.left && node.positionInRoot.x + node.size.width <= viewport.right &&
                        node.positionInRoot.y >= viewport.top && node.positionInRoot.y + node.size.height <= viewport.bottom)
            }
            assertTrue("Entry action retains its minimum touch target", control.touchBoundsInRoot.width >= 48f && control.touchBoundsInRoot.height >= 48f)
            if (inline) {
                assertTrue("Wide entry action follows its summary without overlap",
                    control.positionInRoot.x >= maxOf(title.positionInRoot.x + title.size.width, size.positionInRoot.x + size.size.width) + 11f)
                val actionCenter = control.positionInRoot.y + control.size.height / 2f
                assertTrue("Wide entry action shares the summary's vertical band",
                    actionCenter >= title.positionInRoot.y && actionCenter <= size.positionInRoot.y + size.size.height)
                assertEquals("Wide entry action aligns to the padded card end", viewport.right - 12f,
                    control.positionInRoot.x + control.size.width, 1f)
            } else {
                assertTrue("Compact and enlarged text keep the stacked action", control.positionInRoot.y >= size.positionInRoot.y + size.size.height + 5f)
                assertEquals(title.positionInRoot.x, control.positionInRoot.x, 1f)
            }
            val layouts = mutableListOf<TextLayoutResult>()
            assertTrue(checkNotNull(title.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
            val layout = layouts.single()
            assertEquals(name.length, layout.getLineEnd(layout.lineCount - 1))
            repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
            assertEquals(listOf("$name; item file-1"), control.config[SemanticsProperties.ContentDescription])
            bounds("Save copy...")
            println("SHARED_ENTRY_GEOMETRY width=$layoutWidth height=$layoutHeight font=$scale inline=$inline " +
                "title=${title.positionInRoot}/${title.size} action=${control.positionInRoot}/${control.size}")
            return layout
        }
        fun capture(stage: String, ready: () -> Boolean) {
            var prior: IntArray? = null; var stable = 0
            frame("draw $stage") {
                if (!ready() || observedFont != scale) { stable = 0; false } else {
                    val bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
                    val pixels = IntArray(width * height)
                    try { controller.get().window.decorView.draw(Canvas(bitmap)); bitmap.getPixels(pixels, 0, width, 0, 0, width, height) }
                    finally { bitmap.recycle() }
                    stable = if (prior?.contentEquals(pixels) == true) stable + 1 else 1; prior = pixels; stable >= 3
                }
            }
            val directory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() } ?: return
            val bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
            try {
                controller.get().window.decorView.draw(Canvas(bitmap))
                val path = Path.of(directory).resolve("shared-folders-$stage-${theme.name.lowercase()}-${width}x$height-font${scale.toInt()}.png")
                Files.newOutputStream(path, StandardOpenOption.CREATE_NEW, StandardOpenOption.WRITE).use {
                    assertTrue(bitmap.compress(Bitmap.CompressFormat.PNG, 100, it))
                }
            } finally { bitmap.recycle() }
        }
        try {
            instrumentation.setInTouchMode(false)
            RuntimeEnvironment.setFontScale(scale)
            ShadowChoreographer.setPaused(true); ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            controller.setup().visible()
            compose = ComposeView(controller.get()).apply {
                composition.install(this)
                setContent {
                CompositionLocalProvider(LocalDensity provides Density(1f, scale), LocalFilesTabInputEpoch provides epoch) {
                    CenteralTheme(theme) {
                        SideEffect { observedFont = scale }
                        Surface(Modifier.fillMaxSize()) {
                            SharedFoldersScreen(current.value, onIntent = { intent ->
                                assertTrue(current.value.accepts(intent)); actions += intent
                                current.value = current.value.copy(page = when (intent) {
                                    is SharedFoldersIntent.SelectFolder -> recipientStep
                                    is SharedFoldersIntent.SelectRecipient -> (current.value.page as SharedFoldersPage.Review).copy(selectedGroupId = intent.groupId)
                                    is SharedFoldersIntent.ReviewRecipients -> review
                                    is SharedFoldersIntent.CancelDraft, is SharedFoldersIntent.Start, is SharedFoldersIntent.Back -> overview
                                    is SharedFoldersIntent.Browse -> browse
                                    is SharedFoldersIntent.CheckFileAdditions -> upload
                                    is SharedFoldersIntent.DismissUpload -> overview
                                    is SharedFoldersIntent.ChooseUploadSource -> upload.copy(work = uploadConfirmation)
                                    is SharedFoldersIntent.ConfirmUpload -> upload.copy(work = uploadConfirmation.copy(
                                        state = SharedUploadState.Uploading, canConfirm = false, busy = true, recipientAcceptedBytes = 512))
                                    is SharedFoldersIntent.CancelUpload -> (current.value.page as SharedFoldersPage.Upload).let {
                                        it.copy(work = it.work.copy(state = SharedUploadState.Closing))
                                    }
                                    is SharedFoldersIntent.ManageAccess -> access
                                    is SharedFoldersIntent.PreviewPolicy -> (current.value.page as SharedFoldersPage.Access).copy(preview = policyPreview.copy(kind = SharedFolderPolicyPreviewKind.BeforeApply), canApply = true)
                                    is SharedFoldersIntent.SelectPolicyRead -> (current.value.page as SharedFoldersPage.Access).let { page ->
                                        policyEdits[intent.accountId] = intent.read
                                        page.copy(choices = policyEditorChoices(policy, policyAccounts, policyGroups, policyEdits), canApply = false)
                                    }
                                    is SharedFoldersIntent.ApplyPolicy -> (current.value.page as SharedFoldersPage.Access).copy(canApply = false)
                                    is SharedFoldersIntent.ClosePolicy -> overview
                                    else -> current.value.page
                                })
                            }, modifier = Modifier.padding(12.dp))
                        }
                    }
                }
            } }
            controller.get().setContentView(compose)
            frame("overview") { nodes().any { has(it, "Photos") } && nodes().any { has(it, "Reference documents") } }
            controller.windowFocusChanged(true)
            val manager = ReflectionHelpers.callInstanceMethod<InputModeManager>(roots(controller.get().window.decorView).single(), "getInputModeManager")
            assertTrue(manager.requestInputMode(InputMode.Keyboard))
            frame("owned window keyboard admission") { controller.get().window.decorView.hasWindowFocus() && manager.inputMode == InputMode.Keyboard }
            reveal("Stop sharing"); bounds("Stop sharing")
            capture("own", { nodes().any { has(it, "Sharing") } })
            reveal("Browse"); bounds("Browse")
            capture("available", { nodes().any { has(it, "Reference documents") } })
            click("Browse"); frame("browse") { nodes().any { has(it, "Project notes.txt") } }
            reveal("Save copy..."); bounds("Save copy...")
            entryGeometry("Project notes.txt", inline = width >= 960 && scale == 1f)
            if (width >= 960 && scale == 1f) {
                val priorActions = actions.toList()
                val originalControl = tagged("shared:item:file-1")
                assertTrue(checkNotNull(originalControl.config[SemanticsActions.RequestFocus].action).invoke())
                frame("entry action focused before resize") { focused("shared:item:file-1") }
                layoutWidth = 520; layoutHeight = 480
                frame("same focused entry at compact width") {
                    roots(controller.get().window.decorView).single().semanticsOwner.rootSemanticsNode.size.width == 520 &&
                        focused("shared:item:file-1") && tagged("shared:item:file-1").id == originalControl.id
                }
                entryGeometry("Project notes.txt", inline = false)
                layoutWidth = width; layoutHeight = height
                frame("same focused entry after wide return") {
                    roots(controller.get().window.decorView).single().semanticsOwner.rootSemanticsNode.size.width == width &&
                        focused("shared:item:file-1") && tagged("shared:item:file-1").id == originalControl.id
                }
                entryGeometry("Project notes.txt", inline = true)
                val longName = "Quarterly planning notes and reviewed decisions for the shared project archive ".repeat(3) + "final.txt"
                current.value = current.value.copy(page = browse.copy(entries = SharedFolderListing.Ready(
                    listOf(SharedFolderEntry("file-1", longName, false, 512)))))
                frame("long entry preserves focused action") {
                    nodes().any { has(it, longName) } && focused("shared:item:file-1") && tagged("shared:item:file-1").id == originalControl.id
                }
                assertTrue("Long entry name wraps instead of clipping", entryGeometry(longName, inline = true).lineCount > 1)
                current.value = current.value.copy(page = browse)
                frame("ordinary entry restored without replacing focus") {
                    nodes().any { has(it, "Project notes.txt") } && focused("shared:item:file-1") && tagged("shared:item:file-1").id == originalControl.id
                }
                assertEquals(priorActions, actions)
                assertEquals(context, current.value.context)
                entryGeometry("Project notes.txt", inline = true)
            }
            capture("browse", { nodes().any { has(it, "512 bytes") } })
            click("Save copy...")
            assertEquals(SharedFoldersIntent.ChooseCopyDestination(context, export, "root", "file-1"), actions.last())
            assertEquals(1, actions.filterIsInstance<SharedFoldersIntent.ChooseCopyDestination>().size)
            assertNull((current.value.page as SharedFoldersPage.Browse).copy)
            assertTrue(checkNotNull(action("Back to shared folders").config[SemanticsActions.RequestFocus].action).invoke())
            frame("back focused") { focused("shared:back") }
            epoch.dispatchKey { click("Back to shared folders"); true }
            frame("original Browse focus restored") { current.value.page is SharedFoldersPage.Overview && focused(sharedFolderControlId("browse", export)) }
            reveal("Share folder..."); click("Share folder...")
            frame("recipient choice") { nodes().any { has(it, "Choose who can read this folder") } }
            bounds("Cancel"); bounds("Review access")
            reveal("Family"); click("Family")
            frame("exact group selected") { (current.value.page as SharedFoldersPage.Review).selectedGroupId == "family-group" }
            assertTrue(checkNotNull(action("Review access").config[SemanticsActions.RequestFocus].action).invoke())
            frame("Review focused") { focused("shared:review") }
            epoch.dispatchKey { click("Review access"); true }
            confirmationInput = epoch.current
            frame("review") { nodes().any { has(it, "Review folder sharing") } }
            frame("confirmation safely restores Cancel") { focused("shared:cancel-draft") }
            bounds("Cancel"); bounds("Start sharing")
            val reviewViewport = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }.boundsInRoot
            val accessHeading = text("Shared with")
            val readOnlyWarning = text("This share cannot accept edits.")
            assertTrue("Read-only scope precedes the audience", readOnlyWarning.positionInRoot.y + readOnlyWarning.size.height <= accessHeading.positionInRoot.y)
            listOf(text("Read-only"), readOnlyWarning, accessHeading, text("Your linked devices"), text("Home laptop"), text("Family member")).forEach { node ->
                assertTrue("Read-only scope and named device/group member are visible before any review scroll",
                    node.positionInRoot.x >= reviewViewport.left && node.positionInRoot.x + node.size.width <= reviewViewport.right &&
                        node.positionInRoot.y >= reviewViewport.top && node.positionInRoot.y + node.size.height <= reviewViewport.bottom)
            }
            val accessEnd = text("Start uses this review. If access changes, review the folder again; it will not silently add recipients.")
            val deviceIdentity = text("From this device: ${owner.deviceId}")
            val accountIdentity = text("Account: ${owner.accountId}")
            assertTrue("The complete access review precedes technical identity",
                accessEnd.positionInRoot.y + accessEnd.size.height <= deviceIdentity.positionInRoot.y)
            assertTrue("Both full identities remain in order", deviceIdentity.positionInRoot.y + deviceIdentity.size.height <= accountIdentity.positionInRoot.y)
            listOf("From this device: ${owner.deviceId}", "Account: ${owner.accountId}").forEach { label ->
                val node = text(label)
                assertTrue("Full identity wraps within the review content",
                    node.positionInRoot.x >= reviewViewport.left && node.positionInRoot.x + node.size.width <= reviewViewport.right)
                val layouts = mutableListOf<TextLayoutResult>()
                assertTrue(checkNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                val layout = layouts.single()
                assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1))
                repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
            }
            current.value = current.value.copy(page = review.copy(policyPreview = policyPreview.copy(kind = SharedFolderPolicyPreviewKind.BeforeStart)))
            frame("typed effective access before Start") { nodes().any { has(it, "Access after Start") } }
            bounds("Cancel");bounds("Start sharing")
            assertTrue(text("Access after Start").positionInRoot.y < tagged("shared:local-folder-details").positionInRoot.y)
            capture("review", { nodes().any { has(it, "Effective access: No access") } })
            assertTrue(checkNotNull(action("Cancel").config[SemanticsActions.RequestFocus].action).invoke())
            frame("Cancel focused") { focused("shared:cancel-draft") }
            epoch.dispatchKey { click("Cancel"); true }
            frame("original Share focus restored") { current.value.page is SharedFoldersPage.Overview && focused("shared:select") }
            click("Share folder..."); frame("review again") { (current.value.page as? SharedFoldersPage.Review)?.canReview == true }
            assertTrue(checkNotNull(action("Review access").config[SemanticsActions.RequestFocus].action).invoke())
            frame("Review focused again") { focused("shared:review") }
            epoch.dispatchKey { click("Review access"); true }
            // A distinct user key chooses Details before the pending restoration can run.
            // This must cancel the old Review intention, even though owner and draft are unchanged.
            epoch.dispatchKey {
                assertTrue(checkNotNull(tagged("shared:local-folder-details").config[SemanticsActions.RequestFocus].action).invoke())
                true
            }
            var stableLaterFocusFrames = 0
            frame("later user focus remains on Details") {
                val unchanged = current.value.page as? SharedFoldersPage.Review
                val retainedChoice = unchanged?.draftId == review.draftId && unchanged.stage == SharedFolderReviewStage.Confirmation &&
                    unchanged.canStart && focused("shared:local-folder-details")
                // Pump two more frames after the first ready observation so the pending one-frame effect can run.
                stableLaterFocusFrames = if (retainedChoice) stableLaterFocusFrames + 1 else 0
                stableLaterFocusFrames >= 3
            }
            click("Start sharing"); frame("explicit Start intent") { current.value.page is SharedFoldersPage.Overview }
            assertEquals(SharedFoldersIntent.Start(context, "draft-original"), actions.last())
            reveal("Manage access");click("Manage access")
            frame("owned policy editor") { current.value.page is SharedFoldersPage.Access }
            bounds("Cancel");bounds("Preview access")
            bounds("Allow reading this folder")
            val ceiling = tagged("shared:policy-account:$POLICY_READ_CEILING")
            assertEquals(androidx.compose.ui.semantics.Role.Checkbox, ceiling.config[SemanticsProperties.Role])
            assertEquals(androidx.compose.ui.state.ToggleableState.On, ceiling.config[SemanticsProperties.ToggleableState])
            assertTrue(checkNotNull(ceiling.config[SemanticsActions.RequestFocus].action).invoke())
            frame("read ceiling keyboard focus") { focused("shared:policy-account:$POLICY_READ_CEILING") }
            val ownedDecor = controller.get().window.decorView
            assertTrue(epoch.dispatchKey { ownedDecor.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER)) })
            assertTrue(epoch.dispatchKey { ownedDecor.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER)) })
            frame("read ceiling explicitly off") { tagged("shared:policy-account:$POLICY_READ_CEILING").config[SemanticsProperties.ToggleableState] == androidx.compose.ui.state.ToggleableState.Off }
            assertEquals(SharedFoldersIntent.SelectPolicyRead(context, own.export, 4, POLICY_READ_CEILING, false), actions.last())
            epoch.dispatchKey { click("Allow reading this folder");true }
            frame("read ceiling explicitly restored") { tagged("shared:policy-account:$POLICY_READ_CEILING").config[SemanticsProperties.ToggleableState] == androidx.compose.ui.state.ToggleableState.On }
            policyScopeBounds()
            reveal("Group: Family")
            assertEquals(androidx.compose.ui.semantics.Role.Checkbox, tagged("shared:policy-account:group:family-group").config[SemanticsProperties.Role])
            click("Group: Family")
            frame("group choice explicitly off") { tagged("shared:policy-account:group:family-group").config[SemanticsProperties.ToggleableState] == androidx.compose.ui.state.ToggleableState.Off }
            assertEquals(SharedFoldersIntent.SelectPolicyRead(context, own.export, 4, "group:family-group", false), actions.last())
            click("Group: Family")
            frame("group choice restored") { tagged("shared:policy-account:group:family-group").config[SemanticsProperties.ToggleableState] == androidx.compose.ui.state.ToggleableState.On }
            val unrelatedEdit = editedFolderPolicy(policy, policyEditorChoices(policy, policyAccounts, policyGroups,
                mapOf("e".repeat(64) to true)))
            assertTrue(unrelatedEdit.grants.single { it.principal == FolderPolicyPrincipal.Group("family-group") }.rights.write)
            assertTrue(unrelatedEdit.grants.single { it.principal == FolderPolicyPrincipal.Account("f".repeat(64)) }.rights.write)
            assertTrue(policyChoices.single { it.accountId == "f".repeat(64) }.unavailable)
            assertTrue(checkNotNull(action("Preview access").config[SemanticsActions.RequestFocus].action).invoke())
            frame("Preview focused") { focused("shared:policy-preview") }
            epoch.dispatchKey { click("Preview access");true }
            frame("policy preview restores Cancel") { focused("shared:policy-close") && (current.value.page as SharedFoldersPage.Access).canApply }
            bounds("Cancel");bounds("Apply access")
            assertEquals(0, actions.filterIsInstance<SharedFoldersIntent.ApplyPolicy>().size)
            assertTrue(nodes().any { has(it, "Applying access changes ends current folder transfers. Copies already saved remain on their devices.") })
            applyNoticeBounds()
            // Keep the first real production-derived choice and fixed decisions visible in this existing frame.
            reveal("Allow reading this folder")
            bounds("Allow reading this folder");bounds("Cancel");bounds("Apply access")
            applyNoticeBounds(ceilingVisible = true)
            val firstAudienceChoice = policyChoices.first { it.accountId != POLICY_READ_CEILING }
            val firstAudienceRow = tagged("shared:policy-account:${firstAudienceChoice.accountId}")
            val audienceViewport = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }.boundsInRoot
            assertTrue("The complete first named choice shares the existing ceiling capture viewport",
                firstAudienceRow.size.width > 0 && firstAudienceRow.size.height > 0 &&
                    firstAudienceRow.positionInRoot.x >= audienceViewport.left &&
                    firstAudienceRow.positionInRoot.y >= audienceViewport.top &&
                    firstAudienceRow.positionInRoot.x + firstAudienceRow.size.width <= audienceViewport.right &&
                    firstAudienceRow.positionInRoot.y + firstAudienceRow.size.height <= audienceViewport.bottom)
            val firstAudienceLabel = checkNotNull(firstAudienceChoice.name)
            val firstAudienceLayouts = mutableListOf<TextLayoutResult>()
            assertTrue(checkNotNull(text(firstAudienceLabel).config[SemanticsActions.GetTextLayoutResult].action).invoke(firstAudienceLayouts))
            val firstAudienceLayout = firstAudienceLayouts.single()
            assertEquals(scale, firstAudienceLayout.layoutInput.density.fontScale, 0f)
            assertTrue("First named choice has rendered lines", firstAudienceLayout.lineCount > 0)
            assertEquals(firstAudienceLabel.length, firstAudienceLayout.getLineEnd(firstAudienceLayout.lineCount - 1))
            repeat(firstAudienceLayout.lineCount) { assertFalse(firstAudienceLayout.isLineEllipsized(it)) }
            capture("access", { nodes().any { has(it, "Access after Apply") } })
            val oldApply = SharedFoldersIntent.ApplyPolicy(context, own.export, 4)
            current.value = current.value.copy(page = (current.value.page as SharedFoldersPage.Access).copy(current = false,
                preview = policyPreview.copy(current = false)))
            frame("stale preview cannot Apply") { action("Apply access").config.contains(SemanticsProperties.Disabled) }
            assertFalse(current.value.accepts(oldApply));assertTrue(current.value.accepts(SharedFoldersIntent.ClosePolicy(context, own.export)))
            current.value = current.value.copy(page = access.copy(preview = policyPreview.copy(kind = SharedFolderPolicyPreviewKind.BeforeApply), canApply = true))
            frame("exact preview restored by fixture") { !action("Apply access").config.contains(SemanticsProperties.Disabled) }
            click("Apply access")
            assertEquals(oldApply, actions.last())
            epoch.dispatchKey { click("Cancel");true }
            frame("Manage access focus restored") { current.value.page is SharedFoldersPage.Overview && focused(sharedFolderControlId("manage", own.export)) }
            reveal("Stop sharing"); click("Stop sharing")
            assertEquals(SharedFoldersIntent.Stop(context, own.export), actions.last())
            val copying = SharedFolderCopy("copy-original", "file-1", "Project notes.txt", "Chosen downloads destination",
                SharedCopyState.Copying, copiedBytes = 128, totalBytes = 512)
            current.value = current.value.copy(page = browse.copy(copy = copying, entries = SharedFolderListing.Ready(
                (1..30).map { SharedFolderEntry("long-file-$it", "Directory document $it.txt", false, 512) })))
            frame("active copy strip") { nodes().any { has(it, "Copying: 128 of 512 bytes") } }
            reveal("Directory document 30.txt")
            bounds("Cancel copy")
            val progress = text("Copying: 128 of 512 bytes")
            assertTrue(progress.positionInRoot.y >= 0 && progress.positionInRoot.y + progress.size.height <= height)
            capture("copy", { nodes().single { it.config.contains(SemanticsActions.ScrollBy) }
                .config[SemanticsProperties.VerticalScrollAxisRange].value() > 0 &&
                !action("Cancel copy").config.contains(SemanticsProperties.Disabled) })
            click("Cancel copy")
            assertEquals(SharedFoldersIntent.CancelCopy(context, export, "copy-original"), actions.last())
            val cleanup = SharedFolderCopy("copy-original", "file-1", "Project notes.txt", "Chosen downloads destination", SharedCopyState.ProviderPending)
            current.value = current.value.copy(page = browse.copy(copy = cleanup))
            frame("copy settlement pending") { nodes().any { has(it, "Closing the connection...") } }
            assertTrue(nodes().none { has(it, "Saved") || has(it, "Done") })
            assertTrue(action("Back to shared folders").config.contains(SemanticsProperties.Disabled))
            assertTrue(action("Refresh folder").config.contains(SemanticsProperties.Disabled))
            capture("cleanup", { nodes().any { has(it, "Destination: Chosen downloads destination") } &&
                nodes().any { has(it, "Closing the connection...") } })
            current.value = current.value.copy(page = browse.copy(entries = SharedFolderListing.Failed(SharedFolderFailure.PermissionLost)))
            frame("permission failure distinct from empty") { nodes().any { has(it, SharedFolderFailure.PermissionLost.message) } }
            assertTrue(nodes().none { has(it, "This folder is empty.") })
            assertTrue(action("Refresh folder").config.contains(SemanticsProperties.Disabled))
            reveal(SharedFolderFailure.PermissionLost.message)
            capture("error", { nodes().any { has(it, SharedFolderFailure.PermissionLost.message) } })
            val stale = SharedFoldersIntent.ChooseCopyDestination(context, export, "root", "file-1")
            current.value = current.value.copy(currentOwner = owner.copy(accountGeneration = owner.accountGeneration + 1))
            assertFalse(current.value.accepts(stale))
            assertEquals(1, actions.filterIsInstance<SharedFoldersIntent.Start>().size)
            assertEquals(1, actions.filterIsInstance<SharedFoldersIntent.Stop>().size)
            current.value = current.value.copy(currentOwner = owner, page = overview)
            frame("explicit additions discovery available") { nodes().any { has(it, "Check file additions") } }
            fun pressUploadKey(code: Int) {
                val decor = controller.get().window.decorView
                assertTrue(epoch.dispatchKey { decor.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, code)) })
                epoch.dispatchKey { decor.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, code)) }
            }
            fun tabToUploadControl(id: String) {
                repeat(16) {
                    if (focused(id)) return
                    pressUploadKey(android.view.KeyEvent.KEYCODE_TAB)
                    frame("ordinary upload Tab traversal") { true }
                }
                fail("Keyboard traversal did not reach $id")
            }
            fun uploadLimitBounds() {
                val label = "Maximum file size: 64.0 MiB"
                val node = tagged("shared:upload-limit")
                val viewport = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }.boundsInRoot
                assertTrue(node.size.width > 0 && node.size.height > 0 &&
                    node.positionInRoot.x >= viewport.left && node.positionInRoot.x + node.size.width <= viewport.right &&
                    node.positionInRoot.y >= viewport.top && node.positionInRoot.y + node.size.height <= viewport.bottom)
                val layouts = mutableListOf<TextLayoutResult>()
                assertTrue(checkNotNull(node.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                val layout = layouts.single()
                assertEquals(label, layout.layoutInput.text.text)
                assertEquals(scale, layout.layoutInput.density.fontScale, 0f)
                assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1))
                repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
            }
            reveal("Check file additions")
            val checkAdditionsId = sharedFolderControlId("check-additions", export)
            assertTrue(checkNotNull(tagged(checkAdditionsId).config[SemanticsActions.RequestFocus].action).invoke())
            frame("original Check file additions keyboard focus") { focused(checkAdditionsId) }
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            frame("separate additions entry restores safe Cancel") { nodes().any { has(it, "Add files") } && focused("shared:upload-cancel") }
            reveal("Maximum file size: 64.0 MiB")
            uploadLimitBounds()
            assertTrue(actions.last() is SharedFoldersIntent.CheckFileAdditions)
            assertTrue(actions.none { it is SharedFoldersIntent.ConfirmUpload })
            tabToUploadControl("shared:upload-name")
            reveal("New filename")
            val nameField = tagged("shared:upload-name")
            val sourceFormViewport = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }.boundsInRoot
            assertTrue(nameField.positionInRoot.y >= sourceFormViewport.top && nameField.positionInRoot.y + nameField.size.height <= sourceFormViewport.bottom)
            assertTrue(checkNotNull(nameField.config[SemanticsActions.SetText].action).invoke(
                androidx.compose.ui.text.AnnotatedString("New project notes.txt")))
            frame("new filename enables source choice") { !action("Choose file...").config.contains(SemanticsProperties.Disabled) }
            bounds("Choose file..."); bounds("Cancel")
            tabToUploadControl("shared:upload-choose")
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            assertEquals(SharedFoldersIntent.ChooseUploadSource(context, export, "upload-original", 3, "upload-root", "New project notes.txt"), actions.last())
            frame("captured source awaits explicit confirmation") { nodes().any { has(it, "Review new file") } }
            assertTrue(actions.none { it is SharedFoldersIntent.ConfirmUpload })
            val noOverwrite = "Adds a new file only. Existing files cannot be overwritten."
            fun uploadNoticeBounds() {
                bounds("Cancel"); bounds("Add file")
                val notice = tagged("shared:upload-no-overwrite")
                val viewport = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }.boundsInRoot
                val root = roots(controller.get().window.decorView).single().semanticsOwner.rootSemanticsNode.boundsInRoot
                val left = notice.positionInRoot.x; val top = notice.positionInRoot.y
                val right = left + notice.size.width; val bottom = top + notice.size.height
                assertTrue(notice.size.width > 0 && notice.size.height > 0)
                assertTrue(top >= viewport.bottom && bottom <= root.bottom && left >= root.left && right <= root.right)
                val layouts = mutableListOf<TextLayoutResult>()
                assertTrue(checkNotNull(notice.config[SemanticsActions.GetTextLayoutResult].action).invoke(layouts))
                val layout = layouts.single()
                assertEquals(scale, layout.layoutInput.density.fontScale, 0f)
                assertTrue(layout.lineCount > 0)
                assertEquals(noOverwrite.length, layout.getLineEnd(layout.lineCount - 1))
                repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
                assertTrue(action("Add file").touchBoundsInRoot.top >= bottom)
                assertTrue(action("Cancel").touchBoundsInRoot.top >= bottom)
            }
            val checksum = "SHA-256: ${"1".repeat(64)}"
            fun uploadHashAbsent() = nodes().none {
                has(it, checksum) || (it.config.contains(SemanticsProperties.TestTag) &&
                    it.config[SemanticsProperties.TestTag] == "shared:upload-sha256")
            }
            fun uploadBodyBounds(node: SemanticsNode) {
                val viewport = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }.boundsInRoot
                assertTrue("Full upload content is inside the actual scrolling viewport",
                    node.size.width > 0 && node.size.height > 0 &&
                        node.positionInRoot.x >= viewport.left && node.positionInRoot.x + node.size.width <= viewport.right &&
                        node.positionInRoot.y >= viewport.top && node.positionInRoot.y + node.size.height <= viewport.bottom)
            }
            fun groupedUploadConfirmation() {
                if (width < 960 || scale != 1f) return
                val scroll = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }
                val viewport = scroll.boundsInRoot
                val last = tagged("shared:upload-details")
                val notice = tagged("shared:upload-no-overwrite")
                val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
                assertEquals("Short wide confirmation needs no scrolling", 0f, range.maxValue(), 0f)
                assertEquals(0f, range.value(), 0f)
                assertTrue("Wide confirmation body ends at its last control, without a filled empty middle",
                    kotlin.math.abs(viewport.bottom - (last.positionInRoot.y + last.size.height)) <= 1f)
                assertTrue("The fixed consequence follows the short confirmation body",
                    notice.positionInRoot.y >= viewport.bottom && notice.positionInRoot.y - viewport.bottom <= 1f)
                uploadNoticeBounds()
            }
            assertTrue(uploadHashAbsent())
            val beforeUploadDetails = current.value
            val beforeUploadDetailsActions = actions.toList()
            tabToUploadControl("shared:upload-details")
            reveal("Details"); bounds("Details")
            uploadBodyBounds(tagged("shared:upload-details"))
            assertTrue(focused("shared:upload-details"))
            val uploadDetailsNodeId = tagged("shared:upload-details").id
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            frame("exact upload target identity is inspectable") {
                nodes().any { has(it, "Export: ${export.exportId} (revision ${export.exportRevision})") } &&
                    nodes().any { has(it, "Application: ${export.appId}") } && nodes().any { has(it, checksum) }
            }
            reveal(checksum)
            val digest = tagged("shared:upload-sha256")
            assertTrue(has(digest, checksum))
            uploadBodyBounds(digest)
            val digestLayouts = mutableListOf<TextLayoutResult>()
            assertTrue(checkNotNull(digest.config[SemanticsActions.GetTextLayoutResult].action).invoke(digestLayouts))
            val digestLayout = digestLayouts.single()
            assertEquals(scale, digestLayout.layoutInput.density.fontScale, 0f)
            assertTrue(digestLayout.lineCount > 0)
            assertEquals(checksum.length, digestLayout.getLineEnd(digestLayout.lineCount - 1))
            repeat(digestLayout.lineCount) { assertFalse(digestLayout.isLineEllipsized(it)) }
            assertEquals(beforeUploadDetails, current.value)
            assertEquals(beforeUploadDetailsActions, actions)
            // A focused disclosure can have scrolled away while inspecting its expanded content.
            reveal("Hide details"); bounds("Hide details")
            uploadBodyBounds(tagged("shared:upload-details"))
            assertEquals(uploadDetailsNodeId, tagged("shared:upload-details").id)
            assertTrue(focused("shared:upload-details"))
            if (width >= 960 && scale == 1f) {
                // Change only the actual owned layout constraints: no refocus, reveal,
                // replacement snapshot, or scroll reset during these transitions.
                for ((nextWidth, nextHeight) in listOf(520 to 480, 960 to 480, width to height)) {
                    layoutWidth = nextWidth; layoutHeight = nextHeight
                    frame("same expanded upload Details through ${nextWidth}x$nextHeight") {
                        val root = roots(controller.get().window.decorView).single().semanticsOwner.rootSemanticsNode
                        root.size.width == nextWidth && root.size.height == nextHeight &&
                            focused("shared:upload-details") && tagged("shared:upload-details").id == uploadDetailsNodeId
                    }
                    assertTrue(nodes().any { has(it, checksum) })
                    assertTrue(nodes().any { has(it, "Account: ${export.accountId}") })
                    assertTrue(nodes().any { has(it, "Device: ${export.deviceId}") })
                    uploadBodyBounds(tagged("shared:upload-details")); bounds("Hide details")
                    uploadNoticeBounds()
                    if (nextHeight == 480) {
                        val range = nodes().single { it.config.contains(SemanticsActions.ScrollBy) }
                            .config[SemanticsProperties.VerticalScrollAxisRange]
                        assertTrue("Full expanded identities retain real scrolling at constrained height", range.maxValue() > 0f)
                    }
                    assertEquals(beforeUploadDetails, current.value)
                    assertEquals(beforeUploadDetailsActions, actions)
                }
            }
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            frame("upload identity and digest disclosure closed with original focus") {
                uploadHashAbsent() && nodes().none {
                    has(it, "Application: ${export.appId}") || has(it, "Export: ${export.exportId} (revision ${export.exportRevision})")
                } && focused("shared:upload-details") && tagged("shared:upload-details").id == uploadDetailsNodeId
            }
            reveal("Details"); bounds("Details")
            uploadBodyBounds(tagged("shared:upload-details"))
            assertEquals(beforeUploadDetails, current.value)
            assertEquals(beforeUploadDetailsActions, actions)
            tabToUploadControl("shared:upload-confirm")
            listOf("Destination: Reference documents", "Maximum file size: 64.0 MiB", "New file: New project notes.txt", "Selected file size: 512 bytes")
                .forEach { uploadBodyBounds(text(it)) }
            uploadLimitBounds()
            uploadNoticeBounds()
            groupedUploadConfirmation()
            capture("upload-review", { uploadHashAbsent() && focused("shared:upload-confirm") })
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            current.value = current.value.copy(availability = SharedFoldersAvailability.Unavailable, capabilities = emptySet())
            frame("sending hands focus to safe original Cancel") { nodes().any { has(it, "Sending the new file...") } && focused("shared:upload-cancel") }
            assertEquals(SharedFoldersIntent.ConfirmUpload(context, export, "upload-original", 3, "source-original"), actions.last())
            assertEquals(1, actions.filterIsInstance<SharedFoldersIntent.ConfirmUpload>().size)
            assertTrue(nodes().none { has(it, "Added") })
            bounds("Cancel")
            reveal("Recipient has accepted 512 bytes. Waiting for the final result.")
            capture("upload-sending", { nodes().any { has(it, "Recipient has accepted 512 bytes. Waiting for the final result.") } })
            // The same component fixture can present another confirmation to exercise suppression;
            // this does not replay a backend mutation or claim another native upload.
            current.value = current.value.copy(page = upload.copy(work = uploadConfirmation),
                availability = SharedFoldersAvailability.Ready, capabilities = SharedFoldersCapability.entries.toSet())
            frame("fixture confirmation for later input suppression") { nodes().any { has(it, "Review new file") } }
            tabToUploadControl("shared:upload-confirm")
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            epoch.dispatchKey {
                assertTrue(checkNotNull(tagged("shared:upload-details").config[SemanticsActions.RequestFocus].action).invoke())
                true
            }
            var laterUploadFocusFrames = 0
            frame("later upload Details choice is not stolen") {
                laterUploadFocusFrames = if (focused("shared:upload-details")) laterUploadFocusFrames + 1 else 0
                laterUploadFocusFrames >= 3
            }
            // MainActivity cancels this same production token on window focus loss.
            epoch.cancel(); controller.windowFocusChanged(false)
            frame("upload window focus lost") { !controller.get().window.decorView.hasWindowFocus() }
            controller.windowFocusChanged(true)
            var restoredWindowFrames = 0
            frame("window return does not revive an old upload focus intention") {
                restoredWindowFrames = if (focused("shared:upload-details")) restoredWindowFrames + 1 else 0
                restoredWindowFrames >= 3
            }
            current.value = current.value.copy(currentOwner = null, availability = SharedFoldersAvailability.Unavailable, capabilities = emptySet())
            frame("original upload cancellation survives account withdrawal") { !action("Cancel").config.contains(SemanticsProperties.Disabled) }
            tabToUploadControl("shared:upload-cancel")
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            assertEquals(SharedFoldersIntent.CancelUpload(context, export, "upload-original"), actions.last())
            current.value = current.value.copy(currentOwner = owner, availability = SharedFoldersAvailability.Ready,
                capabilities = SharedFoldersCapability.entries.toSet(), page = upload.copy(work = uploadConfirmation.copy(
                    state = SharedUploadState.Ended, canConfirm = false, cleanupSettled = true, canDismiss = true)))
            frame("fixture original cleanup settled") { nodes().any { has(it, "Back to shared folders") } }
            tabToUploadControl("shared:upload-dismiss")
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            frame("original Check file additions focus restored") { current.value.page is SharedFoldersPage.Overview && focused(checkAdditionsId) }
            assertEquals(SharedFoldersIntent.DismissUpload(context, export, "upload-original"), actions.last())
            assertNull(shadowOf(controller.get()).peekNextStartedActivity())
            assertNull(shadowOf(controller.get()).lastRequestedPermission)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            val failures = mutableListOf<Throwable>()
            fun cleanup(action: () -> Unit) { runCatching(action).exceptionOrNull()?.let(failures::add) }
            cleanup { compose?.disposeComposition() }
            cleanup { controller.pause().stop().destroy() }
            cleanup { composition.close() }
            cleanup { shadowOf(Looper.getMainLooper()).idle() }
            cleanup { RuntimeEnvironment.setFontScale(previousScale) }
            cleanup { instrumentation.setInTouchMode(previousTouch) }
            cleanup { ShadowChoreographer.setFrameDelay(previousDelay) }
            cleanup { ShadowChoreographer.setPaused(previousPause) }
            if (primaryFailure != null) failures.forEach { primaryFailure!!.addSuppressed(it) }
            else if (failures.isNotEmpty()) throw failures.first().also { first -> failures.drop(1).forEach(first::addSuppressed) }
        }
    }
}
