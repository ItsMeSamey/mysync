package com.smallthingz.centeral.sharedfolders

import android.app.Application
import android.graphics.Bitmap
import android.graphics.Canvas
import android.os.Looper
import android.os.SystemClock
import android.view.InputDevice
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.inputmethod.BaseInputConnection
import android.view.View
import android.view.ViewGroup
import android.graphics.Rect
import android.graphics.RectF
import android.os.Bundle
import android.view.accessibility.AccessibilityNodeInfo
import android.widget.ScrollView
import android.widget.TextView
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeToggleRow
import smallthingz.ui.text.Paragraph
import smallthingz.ui.text.view.ParagraphView
import androidx.activity.ComponentActivity
import com.smallthingz.centeral.ThemeMode
import com.smallthingz.centeral.livefolder.*
import com.smallthingz.centeral.transfer.FilesTabInputEpoch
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

/** Unmounted view with explicitly synthetic owner snapshots; no native IPC, SAF, worker or device. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
@LooperMode(LooperMode.Mode.PAUSED)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class SharedFoldersLayoutTest {
    private fun descendants(root: View): List<View> = buildList {
        fun visit(view: View) {
            if (view.visibility != View.VISIBLE) return
            add(view)
            if (view is ViewGroup) repeat(view.childCount) { visit(view.getChildAt(it)) }
        }
        visit(root)
    }

    private val View.boundsInRoot: RectF get() {
        val xy = IntArray(2)
        getLocationOnScreen(xy)
        return RectF(xy[0].toFloat(), xy[1].toFloat(), (xy[0] + width).toFloat(), (xy[1] + height).toFloat())
    }

    private val View.touchBoundsInRoot: RectF get() {
        val bounds = Rect()
        requireNotNull(createAccessibilityNodeInfo()).getBoundsInScreen(bounds)
        return RectF(bounds)
    }

    private val ScrollView.maximumScroll: Float get() =
        (getChildAt(0).height - height + paddingTop + paddingBottom).coerceAtLeast(0).toFloat()

    private fun paragraph(view: View): Paragraph = requireNotNull((view as ParagraphView).currentParagraph)

    @Test @Config(qualifiers = "w960dp-h720dp-land-mdpi")
    fun overviewAndExplicitActionsRemainBoundAtWideSize() = exercise(960, 720, 1f, ThemeMode.Light)

    @Test @Config(sdk = [28, 35], qualifiers = "w412dp-h800dp-port-mdpi")
    fun reviewBrowseAndCleanupRemainReachableAtLargeText() = exercise(412, 800, 2f, ThemeMode.Dark)

    @Test @Config(sdk = [28, 35], qualifiers = "w960dp-h720dp-land-mdpi")
    fun browseEntryAccessibilityNamesIncludeActionsAndRetainTargets() {
        val owner = SharedFoldersOwner("a".repeat(64), 8, "b".repeat(64), "provider-original", "centeral", "runtime-original")
        val context = SharedFoldersContext(owner, 9)
        val export = SharedFolderExport("c".repeat(64), "d".repeat(64), "centeral", "reference-1", 3, "resource-original")
        val share = SharedFolderRow(export, "Reference documents", "Mira's laptop", "Reference documents", browseAllowed = true)
        val browse = SharedFoldersPage.Browse(share, SharedFolderDirectory("root", "Reference documents"), null,
            SharedFolderListing.Ready(listOf(
                SharedFolderEntry("folder-1", "Design notes", true),
                SharedFolderEntry("file-1", "Project notes.txt", false, 512))))
        val snapshot = SharedFoldersSnapshot(context, owner, browse, SharedFoldersAvailability.Ready,
            setOf(SharedFoldersCapability.Browse, SharedFoldersCapability.SaveCopy))
        val actions = mutableListOf<SharedFoldersIntent>()
        val epoch = FilesTabInputEpoch()
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val previousScale = RuntimeEnvironment.getFontScale()
        val previousPause = ShadowChoreographer.isPaused()
        val previousDelay = ShadowChoreographer.getFrameDelay()
        val accessibility = RuntimeEnvironment.getApplication()
            .getSystemService(android.view.accessibility.AccessibilityManager::class.java)
        val previousAccessibility = accessibility.isEnabled
        val previousExploration = accessibility.isTouchExplorationEnabled
        val previousTouch = ShadowWindowManagerGlobal.getInTouchMode()
        val instrumentation = androidx.test.platform.app.InstrumentationRegistry.getInstrumentation()
        var ui: CenteralNativeUi? = null
        var workspace: SharedFoldersWorkspaceView? = null
        try {
            instrumentation.setInTouchMode(false)
            RuntimeEnvironment.setFontScale(1f)
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val visibilityProperty = "robolectric.areWindowsMarkedVisible"
            val previousVisibility = System.setProperty(visibilityProperty, "true")
            try {
                controller.setup().visible()
            } finally {
                if (previousVisibility == null) System.clearProperty(visibilityProperty)
                else System.setProperty(visibilityProperty, previousVisibility)
            }
            val native = CenteralNativeUi(controller.get(), dark = false)
            ui = native
            val mounted = SharedFoldersWorkspaceView(native, snapshot, epoch, onIntent = { intent ->
                when (intent) {
                    is SharedFoldersIntent.ListDirectory, is SharedFoldersIntent.ChooseCopyDestination -> actions += intent
                    else -> error("Unexpected browse action: ${intent.javaClass.simpleName}")
                }
            })
            workspace = mounted
            mounted.setPadding(12, 12, 12, 12)
            controller.get().setContentView(mounted)
            native.bindWindow(mounted)
            val folder = descendants(mounted).single { it.tag == "shared:item:folder-1" }
            val file = descendants(mounted).single { it.tag == "shared:item:file-1" }
            val controls = listOf(folder, file)
            val end = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            do {
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                val decor = controller.get().window.decorView
                decor.measure(View.MeasureSpec.makeMeasureSpec(960, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(720, View.MeasureSpec.EXACTLY))
                decor.layout(0, 0, 960, 720)
                if (controls.all { it.isAttachedToWindow && it.width > 0 && it.height > 0 &&
                        it.createAccessibilityNodeInfo().isVisibleToUser }) break
                Thread.sleep(2)
            } while (System.nanoTime() < end)
            assertTrue(mounted.isAttachedToWindow)
            controller.windowFocusChanged(true)
            // Admit keyboard input only after the initial window-focus delivery has completed.
            shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
            assertTrue("Keyboard admission: window=${mounted.hasWindowFocus()} touch=${mounted.isInTouchMode}",
                mounted.hasWindowFocus() && !mounted.isInTouchMode)
            val descriptions = listOf("Open folder Design notes; item folder-1", "Save copy of Project notes.txt; item file-1")
            controls.zip(descriptions).forEach { (control, description) ->
                val node = requireNotNull(control.createAccessibilityNodeInfo())
                assertTrue(node.isVisibleToUser)
                assertTrue(node.isEnabled)
                assertTrue(node.isClickable)
                assertEquals("android.widget.Button", node.className.toString())
                assertEquals(description, node.contentDescription.toString())
                assertTrue(node.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK })
            }
            assertTrue(actions.isEmpty())
            assertTrue(folder.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
            assertEquals(listOf(SharedFoldersIntent.ListDirectory(context, export, "folder-1")), actions)
            assertTrue(file.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null))
            assertEquals(listOf(
                SharedFoldersIntent.ListDirectory(context, export, "folder-1"),
                SharedFoldersIntent.ChooseCopyDestination(context, export, "root", "file-1")), actions)

            run {
                fun disclosure(label: String) = descendants(mounted).filterIsInstance<NativeMaterialButtonView>()
                    .single { it.isShown && it.label.getText() == label }
                val details = disclosure("Details")
                val priorActions = actions.toList()
                var detachments = 0
                val listener = object : View.OnAttachStateChangeListener {
                    override fun onViewAttachedToWindow(view: View) = Unit
                    override fun onViewDetachedFromWindow(view: View) { detachments++ }
                }
                details.addOnAttachStateChangeListener(listener)
                try {
                    val initialNode = requireNotNull(details.createAccessibilityNodeInfo())
                    try { assertTrue(initialNode.isVisibleToUser) } finally { initialNode.recycle() }
                    assertTrue(details.requestFocus())
                    assertTrue(details.hasFocus())
                    for (expanded in listOf(true, false)) {
                        val decor = controller.get().window.decorView
                        for (phase in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) {
                            assertTrue(epoch.dispatchKey { decor.dispatchKeyEvent(KeyEvent(phase, KeyEvent.KEYCODE_ENTER)) })
                        }
                        shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                        decor.measure(View.MeasureSpec.makeMeasureSpec(960, View.MeasureSpec.EXACTLY),
                            View.MeasureSpec.makeMeasureSpec(720, View.MeasureSpec.EXACTLY))
                        decor.layout(0, 0, 960, 720)
                        val drawn = Bitmap.createBitmap(decor.width, decor.height, Bitmap.Config.ARGB_8888)
                        try { decor.draw(Canvas(drawn)) } finally { drawn.recycle() }
                        assertEquals("Browse disclosure content must follow Enter", expanded,
                            descendants(mounted).filterIsInstance<ParagraphView>().any {
                                it.getText() == "Directory: ${browse.directory.handle}"
                            })
                        assertSame("Toggling Browse details must retain its action", details,
                            disclosure(if (expanded) "Hide details" else "Details"))
                        assertTrue("Browse details must keep keyboard focus", details.hasFocus())
                        assertEquals("Browse details must stay attached", 0, detachments)
                        assertEquals("Disclosure must not emit a folder intent", priorActions, actions)
                    }
                } finally {
                    details.removeOnAttachStateChangeListener(listener)
                }
            }

            mounted.isFocusableInTouchMode = true
            assertTrue(mounted.requestFocusFromTouch())
            shadowOf(accessibility).setEnabled(true)
            shadowOf(accessibility).setTouchExplorationEnabled(true)
            assertTrue(file.performAccessibilityAction(AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS, null))
            assertTrue(file.createAccessibilityNodeInfo().isAccessibilityFocused)
            assertFalse("Screen-reader focus must be independent of keyboard focus", file.hasFocus())
            var detachments = 0
            file.addOnAttachStateChangeListener(object : View.OnAttachStateChangeListener {
                override fun onViewAttachedToWindow(view: View) = Unit
                override fun onViewDetachedFromWindow(view: View) { detachments++ }
            })
            val reordered = browse.copy(entries = SharedFolderListing.Ready(listOf(
                SharedFolderEntry("file-1", "Project notes.txt", false, 512),
                SharedFolderEntry("folder-1", "Design notes", true))))
            mounted.bind(snapshot.copy(page = reordered), actions::add)
            repeat(2) {
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                val decor = controller.get().window.decorView
                decor.measure(View.MeasureSpec.makeMeasureSpec(960, View.MeasureSpec.EXACTLY),
                    View.MeasureSpec.makeMeasureSpec(720, View.MeasureSpec.EXACTLY))
                decor.layout(0, 0, 960, 720)
            }
            assertSame(file, descendants(mounted).single { it.tag == "shared:item:file-1" })
            assertTrue("The file action must actually move above the folder action",
                file.boundsInRoot.top < folder.boundsInRoot.top)
            assertTrue("Reordering must retain screen-reader focus on the same file action",
                file.createAccessibilityNodeInfo().isAccessibilityFocused)
            assertEquals("Retained rows must stay attached during reordering", 0, detachments)
            assertEquals("A snapshot update must not activate a file action", 2, actions.size)
        } finally {
            workspace?.close()
            ui?.close()
            controller.pause().stop().destroy()
            RuntimeEnvironment.setFontScale(previousScale)
            ShadowChoreographer.setFrameDelay(previousDelay)
            ShadowChoreographer.setPaused(previousPause)
            shadowOf(accessibility).setTouchExplorationEnabled(previousExploration)
            shadowOf(accessibility).setEnabled(previousAccessibility)
            instrumentation.setInTouchMode(previousTouch)
        }
    }

    @Test @Config(sdk = [28, 35], qualifiers = "w960dp-h720dp-land-mdpi")
    fun uploadDestinationAccessibilityNamesTrackHandlesAndRetainedRename() {
        val owner = SharedFoldersOwner("a".repeat(64), 8, "b".repeat(64), "provider-original", "centeral", "runtime-original")
        val context = SharedFoldersContext(owner, 9)
        val export = SharedFolderExport("c".repeat(64), "d".repeat(64), "centeral", "destination-1", 3, "resource-original")
        val work = SharedFolderUploadWork(operationId = "upload-original", operationRevision = 3,
            state = SharedUploadState.Browsing, destinationName = null, pickerId = null, capturedSize = null,
            capturedSha256 = null, recipientAcceptedBytes = null, committed = false, cleanupSettled = false,
            canPrepareSource = true, canConfirm = false, canReconcile = false, canDismiss = false, busy = false,
            maxFileBytes = null, failed = false)
        val folders = listOf(SharedFolderEntry("folder-1", "Design notes", true), SharedFolderEntry("folder-2", "Design notes", true))
        val upload = SharedFoldersPage.Upload(SharedFolderRow(export, "Destination", "Mira's laptop", "Destination"),
            SharedFolderDirectory("root", "Destination"), null, SharedFolderListing.Ready(folders), null, work)
        val snapshot = SharedFoldersSnapshot(context, owner, upload, SharedFoldersAvailability.Ready,
            setOf(SharedFoldersCapability.AddFiles))
        val actions = mutableListOf<SharedFoldersIntent>()
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val previousScale = RuntimeEnvironment.getFontScale()
        val previousPause = ShadowChoreographer.isPaused()
        val previousDelay = ShadowChoreographer.getFrameDelay()
        var ui: CenteralNativeUi? = null
        var workspace: SharedFoldersWorkspaceView? = null
        try {
            RuntimeEnvironment.setFontScale(1f)
            ShadowChoreographer.setPaused(true)
            ShadowChoreographer.setFrameDelay(Duration.ofMillis(16))
            val visibilityProperty = "robolectric.areWindowsMarkedVisible"
            val previousVisibility = System.setProperty(visibilityProperty, "true")
            try { controller.setup().visible() } finally {
                if (previousVisibility == null) System.clearProperty(visibilityProperty)
                else System.setProperty(visibilityProperty, previousVisibility)
            }
            val native = CenteralNativeUi(controller.get(), dark = false)
            ui = native
            val mounted = SharedFoldersWorkspaceView(native, snapshot, FilesTabInputEpoch(), actions::add)
            workspace = mounted
            controller.get().setContentView(mounted)
            native.bindWindow(mounted)
            fun control(handle: String) = descendants(mounted).single { it.tag == "shared:upload-item:$handle" }
            val controls = folders.map { control(it.handle) }
            fun settle() {
                val end = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
                do {
                    shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                    val decor = controller.get().window.decorView
                    decor.measure(View.MeasureSpec.makeMeasureSpec(960, View.MeasureSpec.EXACTLY),
                        View.MeasureSpec.makeMeasureSpec(720, View.MeasureSpec.EXACTLY))
                    decor.layout(0, 0, 960, 720)
                    if (controls.all { control ->
                            val visible = Rect()
                            control.isAttachedToWindow && control.width > 0 && control.height > 0 && !control.isLayoutRequested &&
                                control.getLocalVisibleRect(visible) && visible == Rect(0, 0, control.width, control.height) &&
                                mounted.boundsInRoot.contains(control.boundsInRoot)
                        }) return
                    Thread.sleep(2)
                } while (System.nanoTime() < end)
                fail("Upload destination buttons did not become visible in the mounted window")
            }
            fun accessibleName(control: View): String? {
                val node = requireNotNull(control.createAccessibilityNodeInfo())
                try {
                    assertTrue(node.isVisibleToUser && node.isEnabled && node.isClickable)
                    assertEquals("android.widget.Button", node.className.toString())
                    assertTrue(node.actionList.any { it.id == AccessibilityNodeInfo.ACTION_CLICK })
                    val visible = Rect()
                    assertTrue(control.getLocalVisibleRect(visible))
                    assertEquals(Rect(0, 0, control.width, control.height), visible)
                    return node.contentDescription?.toString()
                } finally { node.recycle() }
            }
            settle()
            controller.windowFocusChanged(true)
            val names = controls.map(::accessibleName)
            assertTrue(actions.isEmpty())
            controls.forEach { assertTrue(it.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null)) }
            val originalActions = folders.map {
                SharedFoldersIntent.ListUploadDirectory(context, export, work.operationId, work.operationRevision, it.handle)
            }
            assertEquals(originalActions, actions)
            assertEquals(folders.map { "Open folder ${it.name}; item ${it.handle}" }, names)

            val nextContext = context.copy(revision = 10)
            val nextWork = work.copy(operationRevision = 4)
            val renamed = listOf(folders[0].copy(name = "Design archive"), folders[1])
            mounted.bind(snapshot.copy(context = nextContext,
                page = upload.copy(entries = SharedFolderListing.Ready(renamed), work = nextWork)), actions::add)
            renamed.forEachIndexed { index, entry -> assertSame(controls[index], control(entry.handle)) }
            settle()
            assertEquals("Rebinding must not dispatch an upload action", originalActions, actions)
            assertEquals(renamed.map { "Open folder ${it.name}; item ${it.handle}" }, controls.map(::accessibleName))
            controls.forEach { assertTrue(it.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null)) }
            assertEquals(originalActions + renamed.map {
                SharedFoldersIntent.ListUploadDirectory(nextContext, export, nextWork.operationId, nextWork.operationRevision, it.handle)
            }, actions)
        } finally {
            workspace?.close()
            ui?.close()
            controller.pause().stop().destroy()
            RuntimeEnvironment.setFontScale(previousScale)
            ShadowChoreographer.setFrameDelay(previousDelay)
            ShadowChoreographer.setPaused(previousPause)
        }
    }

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
        val upload = SharedFoldersPage.Upload(
            remote.copy(name = if (scale == 2f) "W".repeat(240) else remote.name),
            SharedFolderDirectory("upload-root", "Reference documents"), null,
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
        var current = SharedFoldersSnapshot(context, owner, overview, SharedFoldersAvailability.Ready, SharedFoldersCapability.entries.toSet())
        val actions = mutableListOf<SharedFoldersIntent>()
        val epoch = FilesTabInputEpoch()
        val controller = Robolectric.buildActivity(ComponentActivity::class.java)
        val previousScale = RuntimeEnvironment.getFontScale()
        val previousTouch = ShadowWindowManagerGlobal.getInTouchMode()
        val previousPause = ShadowChoreographer.isPaused()
        val previousDelay = ShadowChoreographer.getFrameDelay()
        val instrumentation = androidx.test.platform.app.InstrumentationRegistry.getInstrumentation()
        var ui: CenteralNativeUi? = null
        lateinit var workspace: SharedFoldersWorkspaceView
        lateinit var dispatch: (SharedFoldersIntent) -> Unit
        var layoutWidth = width
        var layoutHeight = height
        fun nodes() = descendants(workspace)
        fun has(node: View, text: String) = when (node) {
            is ParagraphView -> node.getText() == text
            is android.widget.EditText -> node.text.toString() == text || node.createAccessibilityNodeInfo()?.hintText?.toString() == text
            is TextView -> node.text.toString() == text
            else -> false
        }
        fun text(value: String) = nodes().first { has(it, value) }
        fun action(label: String): View = nodes().single { view ->
            (view is NativeMaterialButtonView || view is NativeToggleRow) && descendants(view).any { has(it, label) }
        }
        fun tagged(id: String) = nodes().single { it.tag == id }
        fun focused(id: String) = tagged(id).isFocused
        fun viewport() = nodes().filterIsInstance<ScrollView>().single()
        // Failure-only evidence for the original Review-to-confirmation focus transition.
        val confirmationFocusTrace = ArrayDeque<String>()
        var confirmationInput: Any? = null
        fun recordConfirmationFocus(label: String) {
            if (label != "review" && label != "confirmation safely restores Cancel") return
            val facts = runCatching {
                val all = nodes()
                val focusedTags = all.filter { it.isFocused }.map { it.tag ?: "untagged" }
                val cancel = all.singleOrNull { it.tag == "shared:cancel-draft" }
                val mode = if (workspace.isInTouchMode) "touch" else "keyboard"
                "label=$label window=${controller.get().window.decorView.hasWindowFocus()} mode=$mode " +
                    "epochUnchanged=${confirmationInput != null && epoch.current === confirmationInput} " +
                    "snapshotStage=${(current.page as? SharedFoldersPage.Review)?.stage} " +
                    "confirmationVisible=${all.any { has(it, "Review folder sharing") }} focused=$focusedTags " +
                    "cancelPresent=${cancel != null} cancelDisabled=${cancel?.isEnabled == false} " +
                    "cancelRequestFocus=${cancel?.isFocusable}"
            }.getOrElse { "label=$label observation=${it.javaClass.simpleName}: ${it.message}" }
            if (confirmationFocusTrace.lastOrNull() != facts) {
                if (confirmationFocusTrace.size == 12) confirmationFocusTrace.removeFirst()
                confirmationFocusTrace.addLast(facts)
            }
        }
        fun frame(label: String, ready: () -> Boolean) {
            val end = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            var failure: Throwable? = null
            do {
                workspace.bind(current, dispatch)
                shadowOf(Looper.getMainLooper()).idleFor(16, TimeUnit.MILLISECONDS)
                val decor = controller.get().window.decorView
                decor.measure(View.MeasureSpec.makeMeasureSpec(layoutWidth, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(layoutHeight, View.MeasureSpec.EXACTLY))
                decor.layout(0, 0, layoutWidth, layoutHeight)
                recordConfirmationFocus(label)
                val result = runCatching(ready); result.exceptionOrNull()?.let { failure = it }
                if (result.getOrDefault(false)) return
                Thread.sleep(2)
            } while (System.nanoTime() < end)
            if (label == "review" || label == "confirmation safely restores Cancel") {
                println("SHARED_CONFIRMATION_FOCUS_FAILURE " + confirmationFocusTrace.joinToString(" | "))
            }
            fail("Shared folders did not settle: $label; ${failure?.javaClass?.simpleName}: ${failure?.message}")
        }
        fun reveal(label: String) {
            repeat(8) {
                val scroll = viewport()
                val node = text(label); val bounds = scroll.boundsInRoot
                if (node.boundsInRoot.top >= bounds.top && node.boundsInRoot.top + node.height <= bounds.bottom) return
                val delta = node.boundsInRoot.top - bounds.centerY()
                val target = (scroll.scrollY + kotlin.math.round(delta)).coerceIn(0f, scroll.maximumScroll)
                scroll.scrollBy(0, kotlin.math.round(delta).toInt())
                frame("reveal $label") { kotlin.math.abs(viewport().scrollY.toFloat() - target) <= 1f }
            }
            fail("Could not reveal $label")
        }
        fun bounds(label: String) {
            val node = action(label); val root = workspace.boundsInRoot
            assertTrue("Full action $label", node.touchBoundsInRoot.left >= root.left && node.touchBoundsInRoot.top >= root.top &&
                node.touchBoundsInRoot.right <= root.right && node.touchBoundsInRoot.bottom <= root.bottom)
            assertTrue("Full rendered action $label is inside the window", root.contains(node.boundsInRoot))
            val layout = paragraph(text(label)); assertEquals(scale, layout.paragraphIntrinsics.density.fontScale, 0f)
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
            assertTrue("Folder scope precedes its ceiling", folder.boundsInRoot.top + folder.height <= ceiling.boundsInRoot.top)
            assertTrue("Master-Off consequence stays beside the ceiling", ceiling.boundsInRoot.top + ceiling.height <= denied.boundsInRoot.top)
            assertTrue("Audience scope follows the folder limit", denied.boundsInRoot.top + denied.height <= audience.boundsInRoot.top)
            assertTrue("Combined-rule lead belongs to the audience", audience.boundsInRoot.top + audience.height <= combined.boundsInRoot.top)
            policyChoices.filter { it.accountId != POLICY_READ_CEILING }.forEach { choice ->
                assertTrue("Named rule follows the audience lead: ${choice.accountId}",
                    combined.boundsInRoot.top + combined.height <= tagged("shared:policy-account:${choice.accountId}").boundsInRoot.top)
            }
            for (label in listOf(folderLabel, audienceLabel)) {
                reveal(label)
                val heading = text(label)
                assertTrue("Scope title is an accessible heading: $label", heading.createAccessibilityNodeInfo().isHeading)
                assertEquals("The ordinary semantics tree exposes one named scope heading: $label", 1,
                    nodes().count { has(it, label) && it.createAccessibilityNodeInfo().let { info -> info.isHeading && info.isImportantForAccessibility } })
                val viewport = viewport().boundsInRoot
                assertTrue("Complete scope heading is reachable: $label", heading.width > 0 && heading.height > 0 &&
                    heading.boundsInRoot.left >= viewport.left && heading.boundsInRoot.top >= viewport.top &&
                    heading.boundsInRoot.left + heading.width <= viewport.right &&
                    heading.boundsInRoot.top + heading.height <= viewport.bottom)
                val layout = paragraph(heading)
                assertEquals(scale, layout.paragraphIntrinsics.density.fontScale, 0f)
                assertTrue("Scope heading has rendered lines", layout.lineCount > 0)
                assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1))
                repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
            }
        }
        fun applyNoticeBounds(ceilingVisible: Boolean = false) {
            val label = "Applying access changes ends current folder transfers. Copies already saved remain on their devices."
            val notice = nodes().single { has(it, label) }
            val root = workspace.boundsInRoot
            val viewport = viewport().boundsInRoot
            val left = notice.boundsInRoot.left
            val top = notice.boundsInRoot.top
            val right = left + notice.width
            val bottom = top + notice.height
            assertTrue("Full Apply consequence is inside the actual window", notice.width > 0 && notice.height > 0 &&
                left >= root.left && top >= root.top && right <= root.right && bottom <= root.bottom)
            assertTrue("Apply consequence is outside the scrolling audience", top >= viewport.bottom)
            val layout = paragraph(notice)
            assertEquals(scale, layout.paragraphIntrinsics.density.fontScale, 0f)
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
                    ceiling.boundsInRoot.left >= viewport.left && ceiling.boundsInRoot.top >= viewport.top &&
                        ceiling.boundsInRoot.left + ceiling.width <= viewport.right &&
                        ceiling.boundsInRoot.top + ceiling.height <= viewport.bottom)
            }
        }
        fun click(label: String) { assertTrue(action(label).performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null)) }
        fun enter(label: String) {
            val control = action(label)
            if (!control.isFocused) assertTrue(control.requestFocus())
            val decor = controller.get().window.decorView
            for (phase in listOf(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.ACTION_UP)) {
                assertTrue(epoch.dispatchKey { decor.dispatchKeyEvent(android.view.KeyEvent(phase, android.view.KeyEvent.KEYCODE_ENTER)) })
            }
        }
        fun entryGeometry(name: String, inline: Boolean): Paragraph {
            val scroll = viewport()
            val viewport = scroll.boundsInRoot
            val content = scroll.getChildAt(0).boundsInRoot
            val indicator = requireNotNull(ui).environment.appearance.scrollIndicator
            assertEquals(indicator.contentGutterPx(scroll.resources.displayMetrics.density), scroll.paddingRight)
            assertEquals("Measured content ends at the native indicator gutter",
                viewport.right - scroll.paddingRight, content.right, 0f)
            val title = text(name)
            val size = text("512 bytes")
            val control = tagged("shared:item:file-1")
            listOf(title, size, control).forEach { node ->
                assertTrue("Complete entry summary/action remains visible",
                    node.boundsInRoot.left >= content.left && node.boundsInRoot.left + node.width <= content.right &&
                        node.boundsInRoot.top >= viewport.top && node.boundsInRoot.top + node.height <= viewport.bottom)
            }
            assertTrue("Entry action retains its minimum touch target", control.touchBoundsInRoot.width() >= 48f && control.touchBoundsInRoot.height() >= 48f)
            if (inline) {
                assertTrue("Wide entry action follows its summary without overlap",
                    control.boundsInRoot.left >= maxOf(title.boundsInRoot.left + title.width, size.boundsInRoot.left + size.width) + 11f)
                val actionCenter = control.boundsInRoot.top + control.height / 2f
                assertTrue("Wide entry action shares the summary's vertical band",
                    actionCenter >= title.boundsInRoot.top && actionCenter <= size.boundsInRoot.top + size.height)
                assertEquals("Wide entry action aligns to the padded card end", content.right - 12f,
                    control.boundsInRoot.left + control.width, 1f)
            } else {
                assertTrue("Compact and enlarged text keep the stacked action", control.boundsInRoot.top >= size.boundsInRoot.top + size.height + 5f)
                assertEquals(title.boundsInRoot.left, control.boundsInRoot.left, 1f)
            }
            val layout = paragraph(title)
            assertEquals(name.length, layout.getLineEnd(layout.lineCount - 1))
            repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
            assertEquals("Save copy of $name; item file-1", control.createAccessibilityNodeInfo().contentDescription.toString())
            bounds("Save copy...")
            println("SHARED_ENTRY_GEOMETRY width=$layoutWidth height=$layoutHeight font=$scale inline=$inline " +
                "title=${title.boundsInRoot} action=${control.boundsInRoot}")
            return layout
        }
        fun capture(stage: String, ready: () -> Boolean) {
            var prior: IntArray? = null; var stable = 0
            frame("draw $stage") {
                if (!ready() || workspace.resources.configuration.fontScale != scale) { stable = 0; false } else {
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
            val native = CenteralNativeUi(controller.get(), theme == ThemeMode.Dark)
            dispatch = { intent ->
                assertTrue(current.accepts(intent)); actions += intent
                current = current.copy(page = when (intent) {
                    is SharedFoldersIntent.SelectFolder -> recipientStep
                    is SharedFoldersIntent.SelectRecipient -> (current.page as SharedFoldersPage.Review).copy(selectedGroupId = intent.groupId)
                    is SharedFoldersIntent.ReviewRecipients -> review
                    is SharedFoldersIntent.CancelDraft, is SharedFoldersIntent.Start, is SharedFoldersIntent.Back -> overview
                    is SharedFoldersIntent.Browse -> browse
                    is SharedFoldersIntent.CheckFileAdditions -> upload
                    is SharedFoldersIntent.DismissUpload -> overview
                    is SharedFoldersIntent.ChooseUploadSource -> upload.copy(work = uploadConfirmation)
                    is SharedFoldersIntent.ConfirmUpload -> upload.copy(work = uploadConfirmation.copy(
                        state = SharedUploadState.Uploading, canConfirm = false, busy = true, recipientAcceptedBytes = 512))
                    is SharedFoldersIntent.CancelUpload -> (current.page as SharedFoldersPage.Upload).let {
                        it.copy(work = it.work.copy(state = SharedUploadState.Closing))
                    }
                    is SharedFoldersIntent.ManageAccess -> access
                    is SharedFoldersIntent.PreviewPolicy -> (current.page as SharedFoldersPage.Access).copy(preview = policyPreview.copy(kind = SharedFolderPolicyPreviewKind.BeforeApply), canApply = true)
                    is SharedFoldersIntent.SelectPolicyRead -> (current.page as SharedFoldersPage.Access).let { page ->
                        policyEdits[intent.accountId] = intent.read
                        page.copy(choices = policyEditorChoices(policy, policyAccounts, policyGroups, policyEdits), canApply = false)
                    }
                    is SharedFoldersIntent.ApplyPolicy -> (current.page as SharedFoldersPage.Access).copy(canApply = false)
                    is SharedFoldersIntent.ClosePolicy -> overview
                    else -> current.page
                })
            }
            workspace = SharedFoldersWorkspaceView(native, current, epoch, dispatch)
            ui = native
            workspace.setPadding(12, 12, 12, 12)
            controller.get().setContentView(workspace)
            native.bindWindow(workspace)
            frame("overview") { nodes().any { has(it, "Photos") } && nodes().any { has(it, "Reference documents") } }
            controller.windowFocusChanged(true)
            instrumentation.setInTouchMode(false)
            frame("owned window keyboard admission") { workspace.hasWindowFocus() && !workspace.isInTouchMode }
            reveal("Stop sharing"); bounds("Stop sharing")
            capture("own", { nodes().any { has(it, "Sharing") } })
            reveal("Browse"); bounds("Browse")
            capture("available", { nodes().any { has(it, "Reference documents") } })
            click("Browse"); frame("browse") { nodes().any { has(it, "Project notes.txt") } }
            reveal("Save copy..."); bounds("Save copy...")
            entryGeometry("Project notes.txt", inline = width >= 960 && scale == 1f)
            if (scale == 2f) {
                val longName = "W".repeat(240)
                val originalControl = tagged("shared:item:file-1")
                val priorActions = actions.toList()
                current = current.copy(page = browse.copy(share = remote.copy(name = longName),
                    directory = browse.directory.copy(name = longName)))
                frame("long folder title laid out") { nodes().any { has(it, longName) } && text(longName).height > 0 }
                assertTrue("Long folder title leaves room to browse files",
                    viewport().height >= 48 * workspace.resources.displayMetrics.density)
                bounds("Back to shared folders")
                val title = paragraph(text(longName))
                assertTrue("Full folder name wraps", title.lineCount > 1)
                assertEquals(longName.length, title.getLineEnd(title.lineCount - 1))
                repeat(title.lineCount) { assertFalse(title.isLineEllipsized(it)) }
                reveal("Save copy..."); bounds("Save copy...")
                entryGeometry("Project notes.txt", inline = false)
                assertSame("The file action survives the longer folder title", originalControl, tagged("shared:item:file-1"))
                assertEquals(priorActions, actions)
                current = current.copy(page = browse)
                frame("ordinary folder title restored") { nodes().none { has(it, longName) } }
                reveal("Save copy..."); bounds("Save copy...")
            }
            if (width >= 960 && scale == 1f) {
                val priorActions = actions.toList()
                val originalControl = tagged("shared:item:file-1")
                assertTrue(originalControl.requestFocus())
                frame("entry action focused before resize") { focused("shared:item:file-1") }
                layoutWidth = 520; layoutHeight = 480
                frame("same focused entry at compact width") {
                    workspace.width == 520 &&
                        focused("shared:item:file-1") && tagged("shared:item:file-1") === originalControl
                }
                entryGeometry("Project notes.txt", inline = false)
                layoutWidth = width; layoutHeight = height
                frame("same focused entry after wide return") {
                    workspace.width == width &&
                        focused("shared:item:file-1") && tagged("shared:item:file-1") === originalControl
                }
                entryGeometry("Project notes.txt", inline = true)
                val longName = "Quarterly planning notes and reviewed decisions for the shared project archive ".repeat(3) + "final.txt"
                current = current.copy(page = browse.copy(entries = SharedFolderListing.Ready(
                    listOf(SharedFolderEntry("file-1", longName, false, 512)))))
                frame("long entry preserves focused action") {
                    nodes().any { has(it, longName) } && focused("shared:item:file-1") && tagged("shared:item:file-1") === originalControl
                }
                assertTrue("Long entry name wraps instead of clipping", entryGeometry(longName, inline = true).lineCount > 1)
                current = current.copy(page = browse)
                frame("ordinary entry restored without replacing focus") {
                    nodes().any { has(it, "Project notes.txt") } && focused("shared:item:file-1") && tagged("shared:item:file-1") === originalControl
                }
                assertEquals(priorActions, actions)
                assertEquals(context, current.context)
                entryGeometry("Project notes.txt", inline = true)
            }
            capture("browse", { nodes().any { has(it, "512 bytes") } })
            click("Save copy...")
            assertEquals(SharedFoldersIntent.ChooseCopyDestination(context, export, "root", "file-1"), actions.last())
            assertEquals(1, actions.filterIsInstance<SharedFoldersIntent.ChooseCopyDestination>().size)
            assertNull((current.page as SharedFoldersPage.Browse).copy)
            assertTrue(action("Back to shared folders").requestFocus())
            frame("back focused") { focused("shared:back") }
            enter("Back to shared folders")
            frame("original Browse focus restored") { current.page is SharedFoldersPage.Overview && focused(sharedFolderControlId("browse", export)) }
            reveal("Share folder..."); click("Share folder...")
            frame("recipient choice") { nodes().any { has(it, "Choose who can read this folder") } }
            bounds("Cancel"); bounds("Review access")
            reveal("Family"); click("Family")
            frame("exact group selected") { (current.page as SharedFoldersPage.Review).selectedGroupId == "family-group" }
            assertTrue(action("Review access").requestFocus())
            frame("Review focused") { focused("shared:review") }
            enter("Review access")
            confirmationInput = epoch.current
            frame("review") { nodes().any { has(it, "Review folder sharing") } }
            frame("confirmation safely restores Cancel") { focused("shared:cancel-draft") }
            bounds("Cancel"); bounds("Start sharing")
            val reviewViewport = viewport().boundsInRoot
            val accessHeading = text("Shared with")
            val readOnlyWarning = text("This share cannot accept edits.")
            assertTrue("Read-only scope precedes the audience", readOnlyWarning.boundsInRoot.top + readOnlyWarning.height <= accessHeading.boundsInRoot.top)
            listOf(text("Read-only"), readOnlyWarning, accessHeading, text("Your linked devices"), text("Home laptop"), text("Family member")).forEach { node ->
                assertTrue("Read-only scope and named device/group member are visible before any review scroll",
                    node.boundsInRoot.left >= reviewViewport.left && node.boundsInRoot.left + node.width <= reviewViewport.right &&
                        node.boundsInRoot.top >= reviewViewport.top && node.boundsInRoot.top + node.height <= reviewViewport.bottom)
            }
            val accessEnd = text("Start uses this review. If access changes, review the folder again; it will not silently add recipients.")
            val deviceIdentity = text("From this device: ${owner.deviceId}")
            val accountIdentity = text("Account: ${owner.accountId}")
            assertTrue("The complete access review precedes technical identity",
                accessEnd.boundsInRoot.top + accessEnd.height <= deviceIdentity.boundsInRoot.top)
            assertTrue("Both full identities remain in order", deviceIdentity.boundsInRoot.top + deviceIdentity.height <= accountIdentity.boundsInRoot.top)
            listOf("From this device: ${owner.deviceId}", "Account: ${owner.accountId}").forEach { label ->
                val node = text(label)
                assertTrue("Full identity wraps within the review content",
                    node.boundsInRoot.left >= reviewViewport.left && node.boundsInRoot.left + node.width <= reviewViewport.right)
                val layout = paragraph(node)
                assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1))
                repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
            }
            current = current.copy(page = review.copy(policyPreview = policyPreview.copy(kind = SharedFolderPolicyPreviewKind.BeforeStart)))
            frame("typed effective access before Start") { nodes().any { has(it, "Access after Start") } }
            bounds("Cancel");bounds("Start sharing")
            assertTrue(text("Access after Start").boundsInRoot.top < tagged("shared:local-folder-details").boundsInRoot.top)
            capture("review", { nodes().any { has(it, "Effective access: No access") } })
            assertTrue(action("Cancel").requestFocus())
            frame("Cancel focused") { focused("shared:cancel-draft") }
            enter("Cancel")
            frame("original Share focus restored") { current.page is SharedFoldersPage.Overview && focused("shared:select") }
            click("Share folder..."); frame("review again") { (current.page as? SharedFoldersPage.Review)?.canReview == true }
            assertTrue(action("Review access").requestFocus())
            frame("Review focused again") { focused("shared:review") }
            enter("Review access")
            // A distinct user key chooses Details before the pending restoration can run.
            // This must cancel the old Review intention, even though owner and draft are unchanged.
            epoch.dispatchKey {
                assertTrue(tagged("shared:local-folder-details").requestFocus())
                true
            }
            var stableLaterFocusFrames = 0
            frame("later user focus remains on Details") {
                val unchanged = current.page as? SharedFoldersPage.Review
                val retainedChoice = unchanged?.draftId == review.draftId && unchanged.stage == SharedFolderReviewStage.Confirmation &&
                    unchanged.canStart && focused("shared:local-folder-details")
                // Pump two more frames after the first ready observation so the pending one-frame effect can run.
                stableLaterFocusFrames = if (retainedChoice) stableLaterFocusFrames + 1 else 0
                stableLaterFocusFrames >= 3
            }
            click("Start sharing"); frame("explicit Start intent") { current.page is SharedFoldersPage.Overview }
            assertEquals(SharedFoldersIntent.Start(context, "draft-original"), actions.last())
            reveal("Manage access");click("Manage access")
            frame("owned policy editor") { current.page is SharedFoldersPage.Access }
            bounds("Cancel");bounds("Preview access")
            bounds("Allow reading this folder")
            val ceiling = tagged("shared:policy-account:$POLICY_READ_CEILING")
            assertEquals(android.widget.CheckBox::class.java.name, ceiling.createAccessibilityNodeInfo().className)
            assertTrue(ceiling.createAccessibilityNodeInfo().isCheckable)
            assertTrue(ceiling.createAccessibilityNodeInfo().isChecked)
            assertTrue(ceiling.requestFocus())
            frame("read ceiling keyboard focus") { focused("shared:policy-account:$POLICY_READ_CEILING") }
            val ownedDecor = controller.get().window.decorView
            assertTrue(epoch.dispatchKey { ownedDecor.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER)) })
            assertTrue(epoch.dispatchKey { ownedDecor.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER)) })
            frame("read ceiling explicitly off") { tagged("shared:policy-account:$POLICY_READ_CEILING").createAccessibilityNodeInfo().isChecked == false }
            assertEquals(SharedFoldersIntent.SelectPolicyRead(context, own.export, 4, POLICY_READ_CEILING, false), actions.last())
            enter("Allow reading this folder")
            frame("read ceiling explicitly restored") { tagged("shared:policy-account:$POLICY_READ_CEILING").createAccessibilityNodeInfo().isChecked == true }
            policyScopeBounds()
            reveal("Group: Family")
            assertEquals(android.widget.CheckBox::class.java.name, tagged("shared:policy-account:group:family-group").createAccessibilityNodeInfo().className)
            click("Group: Family")
            frame("group choice explicitly off") { tagged("shared:policy-account:group:family-group").createAccessibilityNodeInfo().isChecked == false }
            assertEquals(SharedFoldersIntent.SelectPolicyRead(context, own.export, 4, "group:family-group", false), actions.last())
            click("Group: Family")
            frame("group choice restored") { tagged("shared:policy-account:group:family-group").createAccessibilityNodeInfo().isChecked == true }
            val unrelatedEdit = editedFolderPolicy(policy, policyEditorChoices(policy, policyAccounts, policyGroups,
                mapOf("e".repeat(64) to true)))
            assertTrue(unrelatedEdit.grants.single { it.principal == FolderPolicyPrincipal.Group("family-group") }.rights.write)
            assertTrue(unrelatedEdit.grants.single { it.principal == FolderPolicyPrincipal.Account("f".repeat(64)) }.rights.write)
            assertTrue(policyChoices.single { it.accountId == "f".repeat(64) }.unavailable)
            assertTrue(action("Preview access").requestFocus())
            frame("Preview focused") { focused("shared:policy-preview") }
            enter("Preview access")
            frame("policy preview restores Cancel") { focused("shared:policy-close") && (current.page as SharedFoldersPage.Access).canApply }
            bounds("Cancel");bounds("Apply access")
            assertEquals(0, actions.filterIsInstance<SharedFoldersIntent.ApplyPolicy>().size)
            assertTrue(nodes().any { has(it, "Applying access changes ends current folder transfers. Copies already saved remain on their devices.") })
            applyNoticeBounds()
            // Keep the first real production-derived choice and fixed decisions visible in this existing frame.
            reveal("Allow reading this folder")
            val firstAudienceChoice = policyChoices.first { it.accountId != POLICY_READ_CEILING }
            val firstAudienceRow = tagged("shared:policy-account:${firstAudienceChoice.accountId}")
            // Reveal the pair in the same capture. An already-visible ceiling alone does not
            // determine where native ScrollView left the rest of the audience after preview.
            val audienceScroll = viewport()
            val bottomOverflow = firstAudienceRow.boundsInRoot.bottom - audienceScroll.boundsInRoot.bottom
            if (bottomOverflow > 0) audienceScroll.scrollBy(0, kotlin.math.ceil(bottomOverflow).toInt())
            bounds("Allow reading this folder");bounds("Cancel");bounds("Apply access")
            applyNoticeBounds(ceilingVisible = true)
            val audienceViewport = viewport().boundsInRoot
            assertTrue("The complete first named choice shares the existing ceiling capture viewport: " +
                "row=${firstAudienceRow.boundsInRoot}, viewport=$audienceViewport",
                firstAudienceRow.width > 0 && firstAudienceRow.height > 0 &&
                    firstAudienceRow.boundsInRoot.left >= audienceViewport.left &&
                    firstAudienceRow.boundsInRoot.top >= audienceViewport.top &&
                    firstAudienceRow.boundsInRoot.left + firstAudienceRow.width <= audienceViewport.right &&
                    firstAudienceRow.boundsInRoot.top + firstAudienceRow.height <= audienceViewport.bottom)
            val firstAudienceLabel = checkNotNull(firstAudienceChoice.name)
            val firstAudienceLayout = paragraph(text(firstAudienceLabel))
            assertEquals(scale, firstAudienceLayout.paragraphIntrinsics.density.fontScale, 0f)
            assertTrue("First named choice has rendered lines", firstAudienceLayout.lineCount > 0)
            assertEquals(firstAudienceLabel.length, firstAudienceLayout.getLineEnd(firstAudienceLayout.lineCount - 1))
            repeat(firstAudienceLayout.lineCount) { assertFalse(firstAudienceLayout.isLineEllipsized(it)) }
            capture("access", { nodes().any { has(it, "Access after Apply") } })
            val oldApply = SharedFoldersIntent.ApplyPolicy(context, own.export, 4)
            current = current.copy(page = (current.page as SharedFoldersPage.Access).copy(current = false,
                preview = policyPreview.copy(current = false)))
            frame("stale preview cannot Apply") { !action("Apply access").isEnabled }
            assertFalse(current.accepts(oldApply));assertTrue(current.accepts(SharedFoldersIntent.ClosePolicy(context, own.export)))
            current = current.copy(page = access.copy(preview = policyPreview.copy(kind = SharedFolderPolicyPreviewKind.BeforeApply), canApply = true))
            frame("exact preview restored by fixture") { action("Apply access").isEnabled }
            click("Apply access")
            assertEquals(oldApply, actions.last())
            enter("Cancel")
            frame("Manage access focus restored") { current.page is SharedFoldersPage.Overview && focused(sharedFolderControlId("manage", own.export)) }
            reveal("Stop sharing"); click("Stop sharing")
            assertEquals(SharedFoldersIntent.Stop(context, own.export), actions.last())
            val copying = SharedFolderCopy("copy-original", "file-1",
                if (scale == 2f) "W".repeat(240) else "Project notes.txt",
                if (scale == 2f) "Downloads/" + "W".repeat(240) else "Chosen downloads destination",
                SharedCopyState.Copying, copiedBytes = 128, totalBytes = 512)
            current = current.copy(page = browse.copy(copy = copying, entries = SharedFolderListing.Ready(
                (1..30).map { SharedFolderEntry("long-file-$it", "Directory document $it.txt", false, 512) })))
            frame("active copy strip") { nodes().any { has(it, "Copying: 128 of 512 bytes") } }
            assertTrue("Long copy names leave room to browse files",
                viewport().height >= 48 * workspace.resources.displayMetrics.density)
            bounds("Cancel copy")
            for (value in listOf(copying.fileName, "Destination: ${copying.destinationLabel}")) {
                val layout = paragraph(text(value))
                assertTrue(layout.lineCount > 0)
                assertEquals(value.length, layout.getLineEnd(layout.lineCount - 1))
                repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
            }
            reveal("Directory document 30.txt")
            bounds("Cancel copy")
            val progress = text("Copying: 128 of 512 bytes")
            assertTrue(progress.boundsInRoot.top >= 0 && progress.boundsInRoot.top + progress.height <= height)
            capture("copy", { viewport().scrollY.toFloat() > 0 &&
                action("Cancel copy").isEnabled })
            click("Cancel copy")
            assertEquals(SharedFoldersIntent.CancelCopy(context, export, "copy-original"), actions.last())
            val cleanup = SharedFolderCopy("copy-original", "file-1", "Project notes.txt", "Chosen downloads destination", SharedCopyState.ProviderPending)
            current = current.copy(page = browse.copy(copy = cleanup))
            frame("copy settlement pending") { nodes().any { has(it, "Closing the connection...") } }
            assertTrue(nodes().none { has(it, "Saved") || has(it, "Done") })
            assertTrue(!action("Back to shared folders").isEnabled)
            assertTrue(!action("Refresh folder").isEnabled)
            capture("cleanup", { nodes().any { has(it, "Destination: Chosen downloads destination") } &&
                nodes().any { has(it, "Closing the connection...") } })
            current = current.copy(page = browse.copy(entries = SharedFolderListing.Failed(SharedFolderFailure.PermissionLost)))
            frame("permission failure distinct from empty") { nodes().any { has(it, SharedFolderFailure.PermissionLost.message) } }
            assertTrue(nodes().none { has(it, "This folder is empty.") })
            assertTrue(!action("Refresh folder").isEnabled)
            reveal(SharedFolderFailure.PermissionLost.message)
            capture("error", { nodes().any { has(it, SharedFolderFailure.PermissionLost.message) } })
            val stale = SharedFoldersIntent.ChooseCopyDestination(context, export, "root", "file-1")
            current = current.copy(currentOwner = owner.copy(accountGeneration = owner.accountGeneration + 1))
            assertFalse(current.accepts(stale))
            assertEquals(1, actions.filterIsInstance<SharedFoldersIntent.Start>().size)
            assertEquals(1, actions.filterIsInstance<SharedFoldersIntent.Stop>().size)
            current = current.copy(currentOwner = owner, page = overview)
            frame("explicit additions discovery available") { nodes().any { has(it, "Check file additions") } }
            fun pressUploadKey(code: Int) {
                val decor = controller.get().window.decorView
                if (code == KeyEvent.KEYCODE_TAB) {
                    // Let the window traverse focus after the focused child declines Tab.
                    val input = BaseInputConnection(decor, false)
                    val downTime = SystemClock.uptimeMillis()
                    fun send(action: Int) = epoch.dispatchKey {
                        input.sendKeyEvent(KeyEvent(downTime, SystemClock.uptimeMillis(), action, code,
                            0, 0, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, 0, InputDevice.SOURCE_KEYBOARD))
                    }
                    try {
                        send(KeyEvent.ACTION_DOWN)
                    } finally {
                        send(KeyEvent.ACTION_UP)
                    }
                    return
                }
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
                val viewport = viewport().boundsInRoot
                assertTrue(node.width > 0 && node.height > 0 &&
                    node.boundsInRoot.left >= viewport.left && node.boundsInRoot.left + node.width <= viewport.right &&
                    node.boundsInRoot.top >= viewport.top && node.boundsInRoot.top + node.height <= viewport.bottom)
                val layout = paragraph(node)
                assertEquals(label, layout.paragraphIntrinsics.text)
                assertEquals(scale, layout.paragraphIntrinsics.density.fontScale, 0f)
                assertEquals(label.length, layout.getLineEnd(layout.lineCount - 1))
                repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
            }
            reveal("Check file additions")
            val checkAdditionsId = sharedFolderControlId("check-additions", export)
            assertTrue(tagged(checkAdditionsId).requestFocus())
            frame("original Check file additions keyboard focus") { focused(checkAdditionsId) }
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            frame("separate additions entry restores safe Cancel") { nodes().any { has(it, "Add files") } && focused("shared:upload-cancel") }
            assertTrue("Long upload folder name leaves room for the filename editor",
                viewport().height >= 48 * workspace.resources.displayMetrics.density)
            reveal("Maximum file size: 64.0 MiB")
            uploadLimitBounds()
            assertTrue(actions.last() is SharedFoldersIntent.CheckFileAdditions)
            assertTrue(actions.none { it is SharedFoldersIntent.ConfirmUpload })
            tabToUploadControl("shared:upload-name")
            reveal("New filename")
            val nameField = tagged("shared:upload-name")
            val sourceFormViewport = viewport().boundsInRoot
            assertTrue(nameField.boundsInRoot.top >= sourceFormViewport.top && nameField.boundsInRoot.top + nameField.height <= sourceFormViewport.bottom)
            fun editName(value: String) = nameField.performAccessibilityAction(AccessibilityNodeInfo.ACTION_SET_TEXT,
                Bundle().apply { putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, value) })
            assertTrue(editName("invalid/name"))
            frame("invalid filename explains disabled source choice") {
                !action("Choose file...").isEnabled && nodes().any {
                    has(it, "Use a single filename without path separators or reserved characters.")
                }
            }
            assertTrue(editName("New project notes.txt"))
            frame("new filename enables source choice") { action("Choose file...").isEnabled }
            val input = nameField as android.widget.EditText
            input.setSelection(4, 11)
            val nextRevision = current.copy(context = context.copy(revision = context.revision + 1))
            workspace.bind(nextRevision, dispatch)
            assertSame(input, tagged("shared:upload-name"))
            assertEquals(4, input.selectionStart)
            assertEquals(11, input.selectionEnd)
            val beforeRestore = actions.toList()
            val saved = workspace.save()
            val recreated = SharedFoldersWorkspaceView(native, nextRevision, epoch, dispatch, saved)
            try {
                val restored = descendants(recreated).single { it.tag == "shared:upload-name" } as android.widget.EditText
                assertEquals("New project notes.txt", restored.text.toString())
                assertEquals(4, restored.selectionStart)
                assertEquals(11, restored.selectionEnd)
            } finally {
                recreated.close()
            }
            workspace.bind(current, dispatch)
            assertEquals(beforeRestore, actions)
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
                val viewport = viewport().boundsInRoot
                val root = workspace.boundsInRoot
                val left = notice.boundsInRoot.left; val top = notice.boundsInRoot.top
                val right = left + notice.width; val bottom = top + notice.height
                assertTrue(notice.width > 0 && notice.height > 0)
                assertTrue(top >= viewport.bottom && bottom <= root.bottom && left >= root.left && right <= root.right)
                val layout = paragraph(notice)
                assertEquals(scale, layout.paragraphIntrinsics.density.fontScale, 0f)
                assertTrue(layout.lineCount > 0)
                assertEquals(noOverwrite.length, layout.getLineEnd(layout.lineCount - 1))
                repeat(layout.lineCount) { assertFalse(layout.isLineEllipsized(it)) }
                assertTrue(action("Add file").touchBoundsInRoot.top >= bottom)
                assertTrue(action("Cancel").touchBoundsInRoot.top >= bottom)
            }
            val checksum = "SHA-256: ${"1".repeat(64)}"
            fun uploadHashAbsent() = nodes().none {
                has(it, checksum) || (it.tag == "shared:upload-sha256")
            }
            fun uploadBodyBounds(node: View) {
                val viewport = viewport().boundsInRoot
                assertTrue("Full upload content is inside the actual scrolling viewport",
                    node.width > 0 && node.height > 0 &&
                        node.boundsInRoot.left >= viewport.left && node.boundsInRoot.left + node.width <= viewport.right &&
                        node.boundsInRoot.top >= viewport.top && node.boundsInRoot.top + node.height <= viewport.bottom)
            }
            fun groupedUploadConfirmation() {
                if (width < 960 || scale != 1f) return
                val scroll = viewport()
                val viewport = scroll.boundsInRoot
                val last = tagged("shared:upload-details")
                val notice = tagged("shared:upload-no-overwrite")
                val range = scroll
                assertEquals("Short wide confirmation needs no scrolling", 0f, range.maximumScroll, 0f)
                assertEquals(0f, range.scrollY.toFloat(), 0f)
                assertTrue("Wide confirmation body ends at its last control, without a filled empty middle",
                    kotlin.math.abs(viewport.bottom - (last.boundsInRoot.top + last.height)) <= 1f)
                assertTrue("The fixed consequence follows the short confirmation body",
                    notice.boundsInRoot.top >= viewport.bottom && notice.boundsInRoot.top - viewport.bottom <= 1f)
                uploadNoticeBounds()
            }
            assertTrue(uploadHashAbsent())
            val beforeUploadDetails = current
            val beforeUploadDetailsActions = actions.toList()
            tabToUploadControl("shared:upload-details")
            reveal("Details"); bounds("Details")
            uploadBodyBounds(tagged("shared:upload-details"))
            assertTrue(focused("shared:upload-details"))
            val originalUploadDetails = tagged("shared:upload-details")
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            frame("exact upload target identity is inspectable") {
                nodes().any { has(it, "Export: ${export.exportId} (revision ${export.exportRevision})") } &&
                    nodes().any { has(it, "Application: ${export.appId}") } && nodes().any { has(it, checksum) }
            }
            reveal(checksum)
            val digest = tagged("shared:upload-sha256")
            assertTrue(has(digest, checksum))
            uploadBodyBounds(digest)
            val digestLayout = paragraph(digest)
            assertEquals(scale, digestLayout.paragraphIntrinsics.density.fontScale, 0f)
            assertTrue(digestLayout.lineCount > 0)
            assertEquals(checksum.length, digestLayout.getLineEnd(digestLayout.lineCount - 1))
            repeat(digestLayout.lineCount) { assertFalse(digestLayout.isLineEllipsized(it)) }
            assertEquals(beforeUploadDetails, current)
            assertEquals(beforeUploadDetailsActions, actions)
            // A focused disclosure can have scrolled away while inspecting its expanded content.
            reveal("Hide details"); bounds("Hide details")
            uploadBodyBounds(tagged("shared:upload-details"))
            assertEquals(originalUploadDetails, tagged("shared:upload-details"))
            assertTrue(focused("shared:upload-details"))
            if (width >= 960 && scale == 1f) {
                // Change only the actual owned layout constraints: no refocus, reveal,
                // replacement snapshot, or scroll reset during these transitions.
                for ((nextWidth, nextHeight) in listOf(520 to 480, 960 to 480, width to height)) {
                    layoutWidth = nextWidth; layoutHeight = nextHeight
                    frame("same expanded upload Details through ${nextWidth}x$nextHeight") {
                        val root = workspace
                        root.width == nextWidth && root.height == nextHeight &&
                            focused("shared:upload-details") && tagged("shared:upload-details") === originalUploadDetails
                    }
                    assertTrue(nodes().any { has(it, checksum) })
                    assertTrue(nodes().any { has(it, "Account: ${export.accountId}") })
                    assertTrue(nodes().any { has(it, "Device: ${export.deviceId}") })
                    uploadBodyBounds(tagged("shared:upload-details")); bounds("Hide details")
                    uploadNoticeBounds()
                    if (nextHeight == 480) {
                        val range = viewport()
                        assertTrue("Full expanded identities retain real scrolling at constrained height", range.maximumScroll > 0f)
                    }
                    assertEquals(beforeUploadDetails, current)
                    assertEquals(beforeUploadDetailsActions, actions)
                }
            }
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            frame("upload identity and digest disclosure closed with original focus") {
                uploadHashAbsent() && nodes().none {
                    has(it, "Application: ${export.appId}") || has(it, "Export: ${export.exportId} (revision ${export.exportRevision})")
                } && focused("shared:upload-details") && tagged("shared:upload-details") === originalUploadDetails
            }
            reveal("Details"); bounds("Details")
            uploadBodyBounds(tagged("shared:upload-details"))
            assertEquals(beforeUploadDetails, current)
            assertEquals(beforeUploadDetailsActions, actions)
            tabToUploadControl("shared:upload-confirm")
            listOf("Destination: Reference documents", "Maximum file size: 64.0 MiB", "New file: New project notes.txt", "Selected file size: 512 bytes")
                .forEach { uploadBodyBounds(text(it)) }
            uploadLimitBounds()
            uploadNoticeBounds()
            groupedUploadConfirmation()
            capture("upload-review", { uploadHashAbsent() && focused("shared:upload-confirm") })
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            current = current.copy(availability = SharedFoldersAvailability.Unavailable, capabilities = emptySet())
            frame("sending hands focus to safe original Cancel") { nodes().any { has(it, "Sending the new file...") } && focused("shared:upload-cancel") }
            assertEquals(SharedFoldersIntent.ConfirmUpload(context, export, "upload-original", 3, "source-original"), actions.last())
            assertEquals(1, actions.filterIsInstance<SharedFoldersIntent.ConfirmUpload>().size)
            assertTrue(nodes().none { has(it, "Added") })
            bounds("Cancel")
            reveal("Recipient has accepted 512 bytes. Waiting for the final result.")
            capture("upload-sending", { nodes().any { has(it, "Recipient has accepted 512 bytes. Waiting for the final result.") } })
            // The same component fixture can present another confirmation to exercise suppression;
            // this does not replay a backend mutation or claim another native upload.
            current = current.copy(page = upload.copy(work = uploadConfirmation),
                availability = SharedFoldersAvailability.Ready, capabilities = SharedFoldersCapability.entries.toSet())
            frame("fixture confirmation for later input suppression") { nodes().any { has(it, "Review new file") } }
            tabToUploadControl("shared:upload-confirm")
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            epoch.dispatchKey {
                assertTrue(tagged("shared:upload-details").requestFocus())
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
            current = current.copy(currentOwner = null, availability = SharedFoldersAvailability.Unavailable, capabilities = emptySet())
            frame("original upload cancellation survives account withdrawal") { action("Cancel").isEnabled }
            tabToUploadControl("shared:upload-cancel")
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            assertEquals(SharedFoldersIntent.CancelUpload(context, export, "upload-original"), actions.last())
            current = current.copy(currentOwner = owner, availability = SharedFoldersAvailability.Ready,
                capabilities = SharedFoldersCapability.entries.toSet(), page = upload.copy(work = uploadConfirmation.copy(
                    state = SharedUploadState.Ended, canConfirm = false, cleanupSettled = true, canDismiss = true)))
            frame("fixture original cleanup settled") { nodes().any { has(it, "Back to shared folders") } }
            tabToUploadControl("shared:upload-dismiss")
            pressUploadKey(android.view.KeyEvent.KEYCODE_ENTER)
            frame("original Check file additions focus restored") { current.page is SharedFoldersPage.Overview && focused(checkAdditionsId) }
            assertEquals(SharedFoldersIntent.DismissUpload(context, export, "upload-original"), actions.last())
            assertNull(shadowOf(controller.get()).peekNextStartedActivity())
            assertNull(shadowOf(controller.get()).lastRequestedPermission)
        } finally {
            if (ui != null) workspace.close()
            ui?.close()
            controller.pause().stop().destroy()
            shadowOf(Looper.getMainLooper()).idle()
            RuntimeEnvironment.setFontScale(previousScale)
            instrumentation.setInTouchMode(previousTouch)
            ShadowChoreographer.setPaused(previousPause); ShadowChoreographer.setFrameDelay(previousDelay)
        }
    }
}
