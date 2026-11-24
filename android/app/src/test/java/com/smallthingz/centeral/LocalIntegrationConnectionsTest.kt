package com.smallthingz.centeral

import android.view.View
import android.view.ViewGroup
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.ViewRootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class LocalIntegrationConnectionsTest {
    private val own = "1".repeat(64)
    private val peer = "2".repeat(64)
    private val device = "3".repeat(64)
    private val target = LocalConnectionTarget("account", publicKey = peer)
    private fun snapshot(): JSONObject = JSONObject().put("local_public_key", own)
        .put("people", JSONArray().put(JSONObject().put("public_key", peer).put("status", "connected").put("display_name", "Mira")))
        .put("devices", JSONArray().put(JSONObject().put("id", device).put("current", false).put("revoked", false).put("name", "Home laptop")))
        .put("groups", JSONArray().put(JSONObject().put("id", "group-a").put("name", "Family")))
        .put("apps", JSONArray().put(JSONObject().put("id", "test.app").put("protocols", JSONArray().put("chat"))))
        .put("tunnels", JSONArray())
    private fun connection(incoming: Boolean = false, protocol: String = "ssh") =
        LocalConnectionRule(target, setOf(protocol), emptySet(), incoming, !incoming)
    private fun publication(id: String = "shell", host: String = "127.0.0.1", port: Int = 2222) =
        LocalPublicationRule(id, "tcp", host, port, listOf(target))

    @Test
    @Config(sdk = [35], manifest = Config.NONE, application = android.app.Application::class,
        qualifiers = "w480dp-h800dp-mdpi")
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    fun permissionReviewPrioritizesResourceRightsAndKeepsNetworkAccessReachable() =
        exercisePermissionReview(480, 800, 1f)

    @Test
    @Config(sdk = [35], manifest = Config.NONE, application = android.app.Application::class,
        qualifiers = "w960dp-h480dp-land-mdpi")
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    fun permissionReviewKeepsOriginalAppRulesAndFooterReachableAtLargeLandscapeText() =
        exercisePermissionReview(960, 480, 2f)

    private fun exercisePermissionReview(width: Int, height: Int, fontScale: Float) {
        val previousScale = org.robolectric.RuntimeEnvironment.getFontScale()
        val principal = LocalPackagePrincipal("test.app", 12345, setOf("e".repeat(64)))
        val owner = LocalProviderOwner(own, "f".repeat(64))
        val review = androidx.compose.runtime.mutableStateOf(LocalPermissionReview(owner, principal, 0))
        val requested = androidx.compose.runtime.mutableStateOf(emptyList<LocalConnectionRule>())
        val requestedPublications = androidx.compose.runtime.mutableStateOf(emptyList<LocalPublicationRule>())
        val busy = androidx.compose.runtime.mutableStateOf(false)
        val saved = androidx.compose.runtime.mutableStateOf<LocalGrantEntry?>(null)
        val open = androidx.compose.runtime.mutableStateOf(true)
        val allowGrant = androidx.compose.runtime.mutableStateOf(true)
        val bundle = listOf("files", "manifest", "entries").map {
            LocalResourceGrant("sync/${"a".repeat(32)}/$it", "4".repeat(64), true, false, false)
        }
        val choices = listOf(LocalResourceChoice("Preferences folder", bundle))
        val controller = org.robolectric.Robolectric.buildActivity(androidx.activity.ComponentActivity::class.java)
        val paused = org.robolectric.shadows.ShadowChoreographer.isPaused()
        val delay = org.robolectric.shadows.ShadowChoreographer.getFrameDelay()
        var host: ComposeView? = null
        val composition = OwnedComposeFixture(controller.get(), "PermissionReview")
        var primaryFailure: Throwable? = null
        var mutations = 0
        var dismissals = 0
        fun roots(view: View): List<ViewRootForTest> = buildList {
            fun visit(current: View) {
                if (current is ViewRootForTest) add(current)
                if (current is ViewGroup) repeat(current.childCount) { visit(current.getChildAt(it)) }
            }
            visit(view)
        }
        fun dialog() = org.robolectric.shadows.ShadowDialog.getShownDialogs().single { it.isShowing }
        fun all(): List<SemanticsNode> = buildList {
            fun visit(node: SemanticsNode) { add(node); node.children.forEach(::visit) }
            roots(requireNotNull(dialog().window).decorView).forEach { visit(it.semanticsOwner.rootSemanticsNode) }
        }
        fun hasText(node: SemanticsNode, text: String) = node.config.contains(SemanticsProperties.Text) &&
            node.config[SemanticsProperties.Text].any { it.text == text }
        fun text(label: String) = all().first { hasText(it, label) }
        fun action(label: String) = all().single { hasText(it, label) && it.config.contains(SemanticsActions.OnClick) }
        fun click(label: String) { assertTrue(requireNotNull(action(label).config[SemanticsActions.OnClick].action).invoke()) }
        fun frame(description: String, diagnostics: (() -> String)? = null, ready: () -> Boolean) {
            val deadline = System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(10)
            do {
                androidx.compose.runtime.snapshots.Snapshot.sendApplyNotifications()
                org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(16, java.util.concurrent.TimeUnit.MILLISECONDS)
                val views = listOf(controller.get().window.decorView) +
                    org.robolectric.shadows.ShadowDialog.getShownDialogs().filter { it.isShowing }.mapNotNull { it.window?.decorView }
                views.forEach { view ->
                    view.measure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY),
                        View.MeasureSpec.makeMeasureSpec(height, View.MeasureSpec.EXACTLY))
                    view.layout(0, 0, width, height)
                    roots(view).forEach { it.measureAndLayoutForTest() }
                }
                if (ready()) return
                Thread.sleep(2)
            } while (System.nanoTime() < deadline)
            fail("Permission review did not reach $description; no layout/focus pass established; " +
                "${composition.diagnostics()}; ${diagnostics?.invoke().orEmpty()}")
        }
        fun scrollNode() = all().single { it.config.contains(SemanticsActions.ScrollBy) &&
            it.config.contains(SemanticsProperties.VerticalScrollAxisRange) }
        fun visible(label: String): Boolean {
            val target = text(label)
            val viewport = scrollNode().boundsInRoot
            val top = target.positionInRoot.y
            val bottom = top + target.size.height
            return target.size.width > 0 && target.size.height > 0 && top >= viewport.top && bottom <= viewport.bottom
        }
        fun reveal(label: String) {
            val startedNs = System.nanoTime()
            val startedMs = android.os.SystemClock.uptimeMillis()
            val observations = ArrayList<String>(12)
            fun observe(stage: String): String = runCatching {
                val target = text(label)
                val scrolling = scrollNode()
                val range = scrolling.config[SemanticsProperties.VerticalScrollAxisRange]
                "$stage[elapsedNs=${System.nanoTime() - startedNs},clockAdvanceMs=${android.os.SystemClock.uptimeMillis() - startedMs}," +
                    "targetPosition=${target.positionInRoot},targetSize=${target.size},targetClipped=${target.boundsInRoot}," +
                    "viewport=${scrolling.boundsInRoot},scroll=${range.value()},maxScroll=${range.maxValue()}," +
                    "reverse=${range.reverseScrolling},fullyVisible=${visible(label)}]"
            }.getOrElse { "$stage[observationUnavailable=${it.javaClass.simpleName}]" }
            repeat(6) { attempt ->
                if (visible(label)) return
                val scroll = scrollNode()
                val range = scroll.config[SemanticsProperties.VerticalScrollAxisRange]
                val beforeScroll = range.value()
                val target = text(label)
                val delta = target.positionInRoot.y + target.size.height / 2f -
                    (scroll.boundsInRoot.top + scroll.boundsInRoot.height / 2f)
                // ScrollBy returns before its animation completes. Wait for this request's
                // bounded destination before starting another scroll or testing focus.
                val expectedScroll = java.lang.Math.round((beforeScroll + delta).coerceIn(0f, range.maxValue())).toFloat()
                observations += observe("before$attempt,requestedDelta=$delta,expectedScroll=$expectedScroll")
                assertTrue(requireNotNull(scroll.config[SemanticsActions.ScrollBy].action).invoke(0f, delta))
                frame("scroll to $label", diagnostics = {
                    (observations + observe("timeout$attempt,expectedScroll=$expectedScroll")).joinToString("; ")
                }) {
                    scrollNode().config[SemanticsProperties.VerticalScrollAxisRange].value() == expectedScroll
                }
                observations += observe("after$attempt")
            }
            val fullyVisible = visible(label)
            var evidenceFailure: Throwable? = null
            var diagnostic = ""
            if (!fullyVisible) {
                try {
                    diagnostic = "label=$label; requestedViewport=${width}x${height}; host=${host?.width}x${host?.height}; " +
                        "density=${controller.get().resources.displayMetrics.density}; fontScale=${controller.get().resources.configuration.fontScale}; " +
                        "samples=$observations"
                    println("Permission review scroll failure: $diagnostic")
                    val captureDirectory = System.getenv("CENTERAL_TEST_CAPTURE_DIR")
                    if (captureDirectory.isNullOrBlank()) {
                        println("Owned permission PNG not requested: CENTERAL_TEST_CAPTURE_DIR is unset")
                    } else {
                        // This is the test-owned dialog window, not the Activity behind it.
                        val view = requireNotNull(dialog().window).decorView
                        check(view.width in 1..width && view.height in 1..height)
                        val image = android.graphics.Bitmap.createBitmap(view.width, view.height, android.graphics.Bitmap.Config.ARGB_8888)
                        try {
                            view.draw(android.graphics.Canvas(image))
                            val directory = java.io.File(captureDirectory).toPath()
                            check(java.nio.file.Files.isDirectory(directory))
                            val output = directory.resolve("permission-scroll-failure-${width}x${height}-font${fontScale.toInt()}.png")
                            java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                                java.nio.file.StandardOpenOption.WRITE).use {
                                check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                            }
                            println("Owned permission PNG: $output (${view.width}x${view.height})")
                        } finally { image.recycle() }
                    }
                } catch (failure: Throwable) { evidenceFailure = failure }
            }
            try { assertTrue("$label remains reachable in the actual scroll viewport; $diagnostic", fullyVisible) }
            catch (failure: Throwable) { evidenceFailure?.let(failure::addSuppressed); throw failure }
        }
        fun captureDialog(name: String) {
            val captureDirectory = requireNotNull(System.getenv("CENTERAL_TEST_CAPTURE_DIR")?.takeIf { it.isNotBlank() }) {
                "CENTERAL_TEST_CAPTURE_DIR is required for permission-review renderer evidence"
            }
            val dialogView = requireNotNull(dialog().window).decorView
            check(dialogView.width in 1..width && dialogView.height in 1..height)
            val image = android.graphics.Bitmap.createBitmap(dialogView.width, dialogView.height, android.graphics.Bitmap.Config.ARGB_8888)
            try {
                // Capture only the owned dialog after its actual target/header/footer settled.
                dialogView.draw(android.graphics.Canvas(image))
                val directory = java.io.File(captureDirectory).toPath()
                check(java.nio.file.Files.isDirectory(directory))
                val output = directory.resolve("$name-${width}x${height}-font${fontScale.toInt()}.png")
                java.nio.file.Files.newOutputStream(output, java.nio.file.StandardOpenOption.CREATE_NEW,
                    java.nio.file.StandardOpenOption.WRITE).use {
                    check(image.compress(android.graphics.Bitmap.CompressFormat.PNG, 100, it))
                }
                println("Owned permission success PNG: $output (${dialogView.width}x${dialogView.height})")
            } finally { image.recycle() }
        }
        fun selectedToggles() = all().filter { it.config.contains(SemanticsProperties.ToggleableState) }
            .associate { it.id to it.config[SemanticsProperties.ToggleableState] }
        val jumpLabel = "Go to connection permissions"
        fun jumpToCapability(targetLabel: String, keyboard: Boolean) {
            reveal(jumpLabel)
            assertTrue(visible(jumpLabel))
            assertFalse(action(jumpLabel).config.contains(SemanticsProperties.Disabled))
            val before = selectedToggles()
            assertTrue(requireNotNull(action(jumpLabel).config[SemanticsActions.RequestFocus].action).invoke())
            frame("requested permission link focus") { action(jumpLabel).config[SemanticsProperties.Focused] }
            if (keyboard) {
                val decor = requireNotNull(dialog().window).decorView
                assertTrue(decor.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER)))
                assertTrue(decor.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER)))
            } else click(jumpLabel)
            var stableFrames = 0
            var previousScroll: Float? = null
            frame("explicit navigation reveals and focuses $targetLabel") {
                val position = scrollNode().config[SemanticsProperties.VerticalScrollAxisRange].value()
                val target = action(targetLabel)
                val viewport = scrollNode().boundsInRoot
                val positionInRoot = target.positionInRoot
                val ready = target.size.width > 0 && target.size.height > 0 &&
                    positionInRoot.x >= viewport.left && positionInRoot.x + target.size.width <= viewport.right &&
                    positionInRoot.y >= viewport.top && positionInRoot.y + target.size.height <= viewport.bottom &&
                    target.config[SemanticsProperties.Focused]
                if (ready && previousScroll == position) stableFrames++ else stableFrames = 0
                previousScroll = position
                stableFrames >= 3
            }
            assertEquals("Navigation must not toggle any scope, resource or rule", before, selectedToggles())
            assertTrue(all().any { hasText(it, "Hide identity details") })
            assertTrue(all().any { hasText(it, "Application ID: ${principal.packageName}") })
            assertTrue(bundle.all { resource -> all().any { hasText(it, localPermissionDisplayId(resource.resourceId)) } })
            val viewport = scrollNode().boundsInRoot
            val attribution = text("Folder helper")
            assertTrue(attribution.size.height > 0 && attribution.positionInRoot.y >= 0 &&
                attribution.positionInRoot.y + attribution.size.height <= viewport.top)
            for (label in listOf("Cancel", "Save permissions")) {
                val bounds = action(label).boundsInRoot
                assertTrue(bounds.width > 0 && bounds.height > 0 && bounds.left >= 0 && bounds.right <= width &&
                    bounds.top >= viewport.bottom && bounds.bottom <= height)
            }
            assertEquals(0, mutations)
        }
        try {
            org.robolectric.shadows.ShadowChoreographer.setPaused(true)
            org.robolectric.shadows.ShadowChoreographer.setFrameDelay(java.time.Duration.ofMillis(16))
            org.robolectric.RuntimeEnvironment.setFontScale(fontScale)
            val activity = controller.setup().visible().get()
            host = ComposeView(activity).also { view ->
                composition.install(view)
                activity.setContentView(view)
                view.setContent {
                    CenteralTheme(if (width > height) ThemeMode.Dark else ThemeMode.Light) {
                        if (open.value) LocalIntegrationPermissionDialog(
                            review = review.value, snapshot = snapshot(), choices = choices,
                            requestedConnections = requested.value, requestedPublications = requestedPublications.value, existing = saved.value,
                            allowGrant = allowGrant.value, savedAppFolderCount = 0, appFolderCountError = null, busy = busy.value, error = null,
                            displayName = if (allowGrant.value) "Folder helper" else null,
                            verificationIssue = if (allowGrant.value) null else LocalPackageVerificationIssue.SigningIdentityUnavailable,
                            onConfirm = { _, _, _, _, _ -> mutations++ },
                            onRevoke = { mutations++ }, onReconcile = { mutations++ }, onManageAppFolders = { mutations++ },
                            onDismiss = { dismissals++; open.value = false },
                        )
                    }
                }
            }
            frame("resource-only review") {
                org.robolectric.shadows.ShadowDialog.getShownDialogs().any { it.isShowing } &&
                    all().any { hasText(it, "Read contents") }
            }
            assertFalse(all().any { hasText(it, jumpLabel) })
            assertTrue(text("Read contents").positionInRoot.y < text("Account capabilities").positionInRoot.y)
            assertTrue(bundle.all { resource -> all().none { hasText(it, localPermissionDisplayId(resource.resourceId)) || hasText(it, resource.expectedPublicKey) } })
            reveal("Show identity details")
            click("Show identity details")
            frame("expanded resource identities") {
                bundle.all { resource -> all().any { hasText(it, localPermissionDisplayId(resource.resourceId)) } &&
                    all().any { hasText(it, resource.expectedPublicKey) } }
            }
            assertTrue(text("Share with groups").positionInRoot.y < text(localPermissionDisplayId(bundle.first().resourceId)).positionInRoot.y)
            for (resource in bundle) {
                reveal(localPermissionDisplayId(resource.resourceId))
                assertTrue(visible(localPermissionDisplayId(resource.resourceId)))
            }
            reveal(bundle.first().expectedPublicKey)
            assertTrue(visible(bundle.first().expectedPublicKey))
            reveal("Hide identity details")
            click("Hide identity details")
            frame("collapsed resource identities") {
                bundle.all { resource -> all().none { hasText(it, localPermissionDisplayId(resource.resourceId)) || hasText(it, resource.expectedPublicKey) } }
            }
            assertEquals(0, mutations)
            assertFalse(all().any { hasText(it, "Connection rules") || hasText(it, "Publish services: local endpoints") })
            reveal("Read contents")
            assertTrue(visible("Read contents"))
            reveal("Show connection permissions")
            val disclosure = action("Show connection permissions")
            val root = roots(requireNotNull(dialog().window).decorView).single()
            val input = org.robolectric.util.ReflectionHelpers.callInstanceMethod<androidx.compose.ui.input.InputModeManager>(root, "getInputModeManager")
            assertTrue(input.requestInputMode(androidx.compose.ui.input.InputMode.Keyboard))
            assertTrue(requireNotNull(disclosure.config[SemanticsActions.RequestFocus].action).invoke())
            frame("disclosure focus") { action("Show connection permissions").config[SemanticsProperties.Focused] }
            click("Show connection permissions")
            frame("expanded connection policy") { all().any { hasText(it, "Connection rules") } }
            assertEquals(disclosure.id, action("Hide connection permissions").id)
            assertTrue(action("Hide connection permissions").config[SemanticsProperties.Focused])
            assertEquals("Expanded", action("Hide connection permissions").config[SemanticsProperties.StateDescription])
            reveal("Publish services: local endpoints")
            assertTrue(all().any { hasText(it, "No current or requested local endpoints.") })
            reveal("Hide connection permissions")
            click("Hide connection permissions")
            frame("collapsed policy with focus retained") {
                all().none { hasText(it, "Connection rules") } && action("Show connection permissions").config[SemanticsProperties.Focused]
            }
            click("Show connection permissions")
            frame("expanded before new review") { all().any { hasText(it, "Connection rules") } }
            review.value = review.value.copy(expectedRevision = 1)
            frame("new review resets unrelated disclosure") { all().none { hasText(it, "Connection rules") } }
            requested.value = listOf(connection(protocol = "chat"))
            frame("requested network rule appears automatically") { all().any { hasText(it, "Connection rules") } }
            assertTrue(all().any { hasText(it, "No outgoing permissions selected") })
            assertFalse(all().any { hasText(it, "Show connection permissions") })
            assertTrue(all().any { hasText(it, jumpLabel) })
            reveal("Show identity details"); click("Show identity details")
            frame("requested review preserves expanded identity before navigation") {
                all().any { hasText(it, "Application ID: ${principal.packageName}") } &&
                    all().any { hasText(it, "Signing certificate: ${principal.signerSha256.single()}") }
            }
            reveal(jumpLabel)
            assertFalse("The explicit jump starts with its target outside the viewport", visible("Use connections"))
            jumpToCapability("Use connections", keyboard = false)
            jumpToCapability("Use connections", keyboard = true)
            captureDialog("app-permissions-request-jump")
            assertTrue(all().any { hasText(it, "No outgoing permissions selected") })

            requested.value = listOf(connection(incoming = true, protocol = "chat"))
            frame("incoming request keeps explicit navigation") { all().any { hasText(it, jumpLabel) } }
            jumpToCapability("Publish services", keyboard = true)
            requested.value = emptyList()
            requestedPublications.value = listOf(publication())
            frame("publication request keeps explicit navigation") {
                all().any { hasText(it, "Requested local endpoint. Verify its address before approval.") }
            }
            jumpToCapability("Publish services", keyboard = false)
            requested.value = listOf(connection(protocol = "chat"))
            frame("mixed request keeps explicit navigation") { all().any { hasText(it, "Connect to other devices") } }
            jumpToCapability("Use connections", keyboard = true)
            requestedPublications.value = emptyList()
            frame("outgoing-only draft settles before disabled-state checks") {
                all().none { hasText(it, "Requested local endpoint. Verify its address before approval.") }
            }

            // Navigation is not an alternate path around disabled permission editing.
            val unchanged = selectedToggles()
            busy.value = true
            frame("busy permission review disables navigation") { action(jumpLabel).config.contains(SemanticsProperties.Disabled) }
            assertEquals(unchanged, selectedToggles())
            busy.value = false
            frame("idle permission review restores navigation") { !action(jumpLabel).config.contains(SemanticsProperties.Disabled) }
            allowGrant.value = false
            frame("unverified permission review disables navigation") { action(jumpLabel).config.contains(SemanticsProperties.Disabled) }
            assertEquals(unchanged, selectedToggles())
            allowGrant.value = true
            frame("verified permission review restores navigation") { !action(jumpLabel).config.contains(SemanticsProperties.Disabled) }
            saved.value = LocalGrantEntry(LocalIntegrationGrant(principal, own, 1, false, emptySet(), emptyList()),
                pending = true, appliedProviderGeneration = null)
            frame("pending permission change disables navigation") {
                action(jumpLabel).config.contains(SemanticsProperties.Disabled) && all().any { hasText(it, "Reconcile change") }
            }
            assertEquals(unchanged, selectedToggles())
            saved.value = null
            frame("original uncommitted review returns without replacement grant") { !action(jumpLabel).config.contains(SemanticsProperties.Disabled) }
            assertEquals(0, mutations)
            requested.value = emptyList()
            frame("removing the request removes its navigation link") { all().none { hasText(it, jumpLabel) } }
            saved.value = LocalGrantEntry(LocalIntegrationGrant(principal, own, 2, false,
                setOf(LocalIntegrationScope.UseConnections), emptyList(), connectionRules = listOf(connection(protocol = "chat"))), false, owner.providerGeneration)
            review.value = review.value.copy(expectedRevision = 2)
            frame("saved network access remains visible for a resource-only request") {
                all().any { hasText(it, "Connection rules") } && all().none { hasText(it, "Show connection permissions") }
            }
            assertTrue(all().any { hasText(it, "1 outgoing permission selected") })
            assertFalse("Saved access alone is not a current request", all().any { hasText(it, jumpLabel) })
            assertEquals(listOf(connection(protocol = "chat")), requireNotNull(saved.value).policy.connectionRules)
            reveal("Connect to other devices")
            assertTrue(visible("Connect to other devices"))
            val attribution = text("Folder helper")
            assertTrue(attribution.size.height > 0 && attribution.positionInRoot.y >= 0)
            assertTrue(attribution.positionInRoot.y + attribution.size.height <= scrollNode().boundsInRoot.top)
            assertTrue(action("Cancel").boundsInRoot.top >= scrollNode().boundsInRoot.bottom)
            allowGrant.value = false
            frame("unverified saved review keeps original attribution and disabled Save") {
                all().any { hasText(it, principal.packageName) } &&
                    action("Save permissions").config.contains(SemanticsProperties.Disabled)
            }
            reveal(LocalPackageVerificationIssue.SigningIdentityUnavailable.message)
            assertTrue(visible(LocalPackageVerificationIssue.SigningIdentityUnavailable.message))
            reveal("Connect to other devices")
            assertTrue(text(principal.packageName).positionInRoot.y + text(principal.packageName).size.height <= scrollNode().boundsInRoot.top)
            assertEquals(listOf(connection(protocol = "chat")), requireNotNull(saved.value).policy.connectionRules)
            assertEquals(0, mutations)
            val savedRuleLabel = "Account: Mira\nProtocol: \"chat\""
            reveal(savedRuleLabel)
            val fullRuleLabel = "Account: $peer\nProtocol: \"chat\""
            assertFalse(all().any { hasText(it, fullRuleLabel) })
            reveal("Target details")
            assertTrue(requireNotNull(action("Target details").config[SemanticsActions.RequestFocus].action).invoke())
            frame("target Details keyboard focus") { action("Target details").config[SemanticsProperties.Focused] }
            val dialogDecor = requireNotNull(dialog().window).decorView
            assertTrue(dialogDecor.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_DOWN, android.view.KeyEvent.KEYCODE_ENTER)))
            assertTrue(dialogDecor.dispatchKeyEvent(android.view.KeyEvent(android.view.KeyEvent.ACTION_UP, android.view.KeyEvent.KEYCODE_ENTER)))
            frame("target Details exposes exact identity without changing permission") { all().any { hasText(it, fullRuleLabel) } }
            reveal(fullRuleLabel)
            assertTrue(visible(fullRuleLabel))
            assertEquals(listOf(connection(protocol = "chat")), requireNotNull(saved.value).policy.connectionRules)
            assertEquals(0, mutations)
            reveal("Hide target details"); click("Hide target details")
            frame("collapsed target identity leaves named summary") { all().none { hasText(it, fullRuleLabel) } }
            click("Target details")
            frame("same review details reopened") { all().any { hasText(it, fullRuleLabel) } }
            review.value = review.value.copy(expectedRevision = 3)
            frame("new original review resets target disclosure") { all().none { hasText(it, fullRuleLabel) } }
            // A missing name remains an explicit exact-target fallback, never a guessed relationship.
            val unnamed = connection(protocol = "chat").copy(target = LocalConnectionTarget("account", publicKey = "9".repeat(64)))
            requested.value = listOf(unnamed)
            val fallback = "Account: 9999999999...999999\nProtocol: \"chat\""
            frame("unavailable unnamed request stays separate") { all().any { hasText(it, fallback) } }
            reveal(fallback); assertTrue(visible(fallback))
            requested.value = emptyList()
            frame("original named saved rule remains") { all().none { hasText(it, fallback) } }
            reveal(savedRuleLabel)
            // Count the complete draft, including selected atoms outside the first20 choices.
            // An overlapping grouped rule is not a second permission; incoming/publication
            // and requested-only atoms must not inflate the outgoing selection.
            val grouped = connection(protocol = "chat").copy(tunnelIds = (1..19).map { "service-$it" }.toSet())
            val unavailableSelected = LocalConnectionRule(LocalConnectionTarget("account", publicKey = "8".repeat(64)),
                emptySet(), setOf("retained-unavailable"), false, true)
            val selectedRules = listOf(grouped, connection(protocol = "chat"), connection(incoming = true, protocol = "chat"), unavailableSelected)
            val largeSaved = LocalGrantEntry(LocalIntegrationGrant(principal, own, 4, false, emptySet(), emptyList(),
                connectionRules = selectedRules, publicationRules = listOf(publication())), false, owner.providerGeneration)
            val countSummary = "21 outgoing permissions selected"
            val largeOutgoingLabel = "Account: Mira\nRemote service ID: \"service-1\""
            val capabilityExplanation = "If saved, Use connections applies to all 21 selected outgoing permissions."
            saved.value = largeSaved
            requested.value = listOf(connection(protocol = "unselected-request"),
                LocalConnectionRule(target, emptySet(), setOf("service-1"), false, true))
            allowGrant.value = true
            review.value = review.value.copy(expectedRevision = 4)
            frame("new original review counts all distinct outgoing selections") {
                all().any { hasText(it, countSummary) } && all().any { hasText(it, "Show 20 more rules (2 remaining)") }
            }
            assertFalse(all().any { hasText(it, "Account: 8888888888...888888\nRemote service ID: \"retained-unavailable\"") })
            assertEquals(selectedRules, requireNotNull(saved.value).policy.connectionRules)
            reveal("Use connections"); click("Use connections")
            frame("capability enables the complete draft selection without selecting requests") {
                all().any { hasText(it, capabilityExplanation) } && all().any { hasText(it, countSummary) }
            }
            reveal("Use connections"); click("Use connections")
            frame("disabled capability retains its selected outgoing permissions") {
                all().none { hasText(it, capabilityExplanation) } && all().any { hasText(it, countSummary) }
            }
            reveal(largeOutgoingLabel); click(largeOutgoingLabel)
            frame("removing one selected outgoing atom updates the total") {
                all().any { hasText(it, "20 outgoing permissions selected") }
            }
            reveal(largeOutgoingLabel); click(largeOutgoingLabel)
            frame("reselecting restores one outgoing atom while incoming selection remains separate") {
                all().any { hasText(it, countSummary) }
            }
            assertEquals(selectedRules, requireNotNull(saved.value).policy.connectionRules)
            assertEquals(emptySet<LocalIntegrationScope>(), requireNotNull(saved.value).policy.scopes)
            assertEquals(0, mutations)
            // The toggle exercise normalizes overlapping rules in the unsaved draft.
            // A fresh review must start from the original saved rules to test an unchanged,
            // disabled removal-only footer rather than carrying that edited draft forward.
            val unchangedSavedReview = largeSaved.copy(policy = largeSaved.policy.copy(revision = 5))
            saved.value = unchangedSavedReview
            review.value = review.value.copy(expectedRevision = unchangedSavedReview.policy.revision)
            allowGrant.value = false
            frame("large original selection remains visible in unavailable saved review") {
                all().any { hasText(it, principal.packageName) } && all().any { hasText(it, countSummary) } &&
                    all().any { hasText(it, "Save removals") } &&
                    action("Save removals").config.contains(SemanticsProperties.Disabled)
            }
            assertFalse(all().any { hasText(it, "Save permissions") })
            assertEquals(selectedRules, requireNotNull(saved.value).policy.connectionRules)
            reveal("Target details")
            assertTrue(visible("Target details"))
            reveal(largeOutgoingLabel)
            var stableFrames = 0
            frame("original app, saved outgoing rule and disabled footer ready for capture") {
                val attribution = text(principal.packageName)
                val summary = text(countSummary)
                val viewport = scrollNode().boundsInRoot
                val ready = visible(largeOutgoingLabel) && attribution.size.height > 0 && attribution.positionInRoot.y >= 0 &&
                    attribution.positionInRoot.y + attribution.size.height <= viewport.top &&
                    summary.size.width > 0 && summary.size.height > 0 && summary.positionInRoot.x >= 0 &&
                    summary.positionInRoot.x + summary.size.width <= width && summary.positionInRoot.y >= 0 &&
                    summary.positionInRoot.y + summary.size.height <= viewport.top &&
                    listOf("Cancel", "Save removals").all { label ->
                        val bounds = action(label).boundsInRoot
                        bounds.width > 0 && bounds.height > 0 && bounds.left >= 0 && bounds.right <= width &&
                            bounds.top >= viewport.bottom && bounds.bottom <= height
                    } && action("Save removals").config.contains(SemanticsProperties.Disabled)
                if (ready) stableFrames++ else stableFrames = 0
                stableFrames >= 3
            }
            captureDialog("app-permissions-rules")
            assertEquals(unchangedSavedReview, saved.value)
            assertEquals(0, mutations)
            click("Cancel")
            frame("normal cancellation") { org.robolectric.shadows.ShadowDialog.getShownDialogs().none { it.isShowing } }
            assertEquals(1, dismissals)
            assertEquals(unchangedSavedReview, saved.value)
            assertEquals(0, mutations)
        } catch (failure: Throwable) {
            primaryFailure = failure
            throw failure
        } finally {
            var cleanupFailure: Throwable? = null
            for (cleanup in listOf<() -> Unit>(
                { host?.disposeComposition() }, { controller.close() },
                { composition.close() },
                { org.robolectric.Shadows.shadowOf(android.os.Looper.getMainLooper()).idleFor(16, java.util.concurrent.TimeUnit.MILLISECONDS) },
                { org.robolectric.shadows.ShadowChoreographer.setFrameDelay(delay) },
                { org.robolectric.shadows.ShadowChoreographer.setPaused(paused) },
                { org.robolectric.RuntimeEnvironment.setFontScale(previousScale) },
            )) {
                try { cleanup() } catch (failure: Throwable) {
                    val previous = cleanupFailure
                    if (previous == null) cleanupFailure = failure else previous.addSuppressed(failure)
                }
            }
            cleanupFailure?.let { failure -> primaryFailure?.addSuppressed(failure) ?: throw failure }
        }
    }

    @Test fun choices_do_not_invent_target_protocol_pairs_or_grants() {
        val result = localConnectionChoices(snapshot(), "test.app", emptyList(), emptyList(), emptyList(), emptyList())
        assertTrue(result.connections.isEmpty())
        assertTrue(result.publications.isEmpty())
        assertEquals(listOf("chat"), result.registeredProtocols)
        assertEquals(setOf(target, LocalConnectionTarget("device", deviceId = device), LocalConnectionTarget("group", groupId = "group-a")), result.incomingTargets.toSet())
        assertEquals("Account: Mira", localConnectionTargetTitle(snapshot(), target))
        assertEquals("Linked device: Home laptop", localConnectionTargetTitle(snapshot(), LocalConnectionTarget("device", deviceId = device)))
        assertEquals("Group: Family", localConnectionTargetTitle(snapshot(), LocalConnectionTarget("group", groupId = "group-a")))
        val duplicateName = snapshot().put("people", JSONArray()
            .put(JSONObject().put("public_key", peer).put("display_name", "Mira"))
            .put(JSONObject().put("public_key", "4".repeat(64)).put("display_name", "Mira")))
        assertEquals("Account: Mira (2222222222...222222)", localConnectionTargetTitle(duplicateName, target))
        assertEquals("Account: 9999999999...999999", localConnectionTargetTitle(snapshot(), LocalConnectionTarget("account", publicKey = "9".repeat(64))))
        assertEquals("Account: 2222222222...222222", localConnectionTargetTitle(snapshot().put("people", JSONArray()), target))
        val missingA = LocalConnectionTarget("account", publicKey = "9".repeat(10) + "a".repeat(48) + "9".repeat(6))
        val missingB = missingA.copy(publicKey = "9".repeat(10) + "b".repeat(48) + "9".repeat(6))
        val displayed = listOf(missingA, missingB)
        assertEquals("Account: ${missingA.publicKey}", localConnectionTargetTitle(snapshot(), missingA, displayed))
        assertEquals("Account: ${missingB.publicKey}", localConnectionTargetTitle(snapshot(), missingB, displayed))
        // Construction candidates are not connection rules and nothing is preselected.
    }

    @Test fun disconnected_hint_is_unavailable_but_saved_rule_remains_removable() {
        val request = connection()
        val state = snapshot().put("people", JSONArray().put(JSONObject().put("public_key", peer).put("status", "blocked")))
        val result = localConnectionChoices(state, "test.app", listOf(request), emptyList(), listOf(request), emptyList())
        assertEquals(1, result.connections.size)
        assertFalse(result.connections.single().available)
        assertTrue(localConnectionSelected(listOf(request), result.connections.single().rule))
        assertTrue(localChangeConnection(listOf(request), request, false).isEmpty())
    }

    @Test fun first_outgoing_protocol_rule_needs_no_denied_open_but_requires_explicit_current_choices() {
        val choices = localConnectionChoices(snapshot(), "test.app", emptyList(), emptyList(), emptyList(), emptyList())
        assertTrue(choices.connections.isEmpty())
        val selected = localConstructConnection(emptyList(), choices, target, "chat", incoming = false)
        assertEquals(listOf(connection(protocol = "chat")), selected)
        assertFalse(selected.single().allowIncoming)
        assertTrue(runCatching { localConstructConnection(emptyList(), choices, target, "unregistered", false) }.isFailure)
        assertTrue(runCatching { localConstructConnection(emptyList(), choices,
            LocalConnectionTarget("account", publicKey = "9".repeat(64)), "chat", false) }.isFailure)
    }

    @Test fun exact_remote_device_hint_stays_exact_and_never_adds_whole_account_rule() {
        val requested = LocalConnectionRule(LocalConnectionTarget("account_device", publicKey = peer, deviceId = "4".repeat(64)),
            setOf("chat"), emptySet(), false, true)
        val result = localConnectionChoices(snapshot(), "test.app", listOf(requested), emptyList(), emptyList(), emptyList())
        assertEquals(listOf(requested), result.connections.map { it.rule })
        assertTrue(result.connections.single().available)
        assertEquals("account_device", localChangeConnection(emptyList(), requested, true).single().target.type)
        val sameIdAsLocal = requested.target.copy(deviceId = device)
        assertEquals("Account: Mira\nExact device: 3333333333...333333", localConnectionTargetTitle(snapshot(), sameIdAsLocal))
        assertFalse(localConnectionTargetTitle(snapshot(), sameIdAsLocal).contains("Home laptop"))
        val exactA = sameIdAsLocal.copy(deviceId = "3".repeat(10) + "a".repeat(48) + "3".repeat(6))
        val exactB = sameIdAsLocal.copy(deviceId = "3".repeat(10) + "b".repeat(48) + "3".repeat(6))
        val exactTargets = listOf(exactA, exactB)
        assertEquals("Account: Mira\nExact device: ${exactA.deviceId}", localConnectionTargetTitle(snapshot(), exactA, exactTargets))
        assertEquals("Account: Mira\nExact device: ${exactB.deviceId}", localConnectionTargetTitle(snapshot(), exactB, exactTargets))
        assertEquals(sameIdAsLocal, localChangeConnection(emptyList(), requested.copy(target = sameIdAsLocal), true).single().target)
    }

    @Test fun group_choices_require_current_group_and_keep_unknown_saved_grant_removable() {
        val known = LocalConnectionRule(LocalConnectionTarget("group", groupId = "group-a"), setOf("chat"), emptySet(), true, false)
        val unknown = known.copy(target = LocalConnectionTarget("group", groupId = "missing-group"))
        val result = localConnectionChoices(snapshot(), "test.app", listOf(known, unknown), emptyList(), listOf(unknown), emptyList())
        assertTrue(result.connections.single { it.rule == known }.available)
        assertFalse(result.connections.single { it.rule == unknown }.available)
        assertFalse(unknown.target in result.incomingTargets)
        assertTrue(localChangeConnection(listOf(unknown), unknown, false).isEmpty())
    }

    @Test fun removing_outgoing_protocol_preserves_incoming_and_other_outgoing_permissions() {
        val both = LocalConnectionRule(target, setOf("chat", "ssh"), setOf("shell"), true, true)
        val result = localChangeConnection(listOf(both), connection(protocol = "ssh"), false)
        assertFalse(localConnectionSelected(result, connection(protocol = "ssh")))
        assertTrue(localConnectionSelected(result, connection(incoming = true, protocol = "ssh")))
        assertTrue(localConnectionSelected(result, connection(protocol = "chat")))
        assertTrue(localConnectionSelected(result, LocalConnectionRule(target, emptySet(), setOf("shell"), false, true)))
    }

    @Test fun different_directions_do_not_cross_multiply_protocol_rights() {
        val result = localChangeConnection(listOf(connection(protocol = "ssh")), connection(incoming = true, protocol = "chat"), true)
        assertTrue(localConnectionSelected(result, connection(protocol = "ssh")))
        assertTrue(localConnectionSelected(result, connection(incoming = true, protocol = "chat")))
        assertFalse(localConnectionSelected(result, connection(incoming = true, protocol = "ssh")))
        assertFalse(localConnectionSelected(result, connection(protocol = "chat")))
    }

    @Test fun publication_choices_filter_own_app_and_do_not_invent_additional_targets() {
        val state = snapshot()
        fun tunnel(app: String, id: String) = JSONObject().put("owner_app", app).put("id", id)
            .put("transport", "tcp").put("host", "127.0.0.1").put("port", 2222).put("allowed", JSONArray())
        state.put("tunnels", JSONArray().put(tunnel("test.app", "mine")).put(tunnel("other.app", "theirs")))
        val result = localConnectionChoices(state, "test.app", emptyList(), emptyList(), emptyList(), emptyList())
        assertEquals(listOf("mine"), result.publications.map { it.endpoint.tunnelId })
        assertTrue(result.publications.single().targets.isEmpty())
        assertTrue(result.connections.isEmpty())
    }

    @Test fun enabling_endpoint_does_not_implicitly_accept_requested_remote_targets() {
        val result = localChangePublication(emptyList(), publication(), true)
        assertTrue(result.single().allowedTargets.isEmpty())
        assertEquals("shell", result.single().tunnelId)
    }

    @Test fun first_extra_peer_requires_exact_endpoint_and_explicit_current_target() {
        val fresh = publication().copy(allowedTargets = emptyList())
        val other = publication(id = "another").copy(allowedTargets = listOf(LocalConnectionTarget("group", groupId = "group-a")))
        val choices = localConnectionChoices(snapshot(), "test.app", emptyList(), listOf(fresh, other), emptyList(), listOf(other))
        val enabled = localChangePublication(listOf(other), fresh, true)
        assertTrue(enabled.single { it.tunnelId == fresh.tunnelId }.allowedTargets.isEmpty())
        val changed = localAddPublicationTarget(enabled, fresh, target, choices)
        assertEquals(listOf(target), changed.single { it.tunnelId == fresh.tunnelId }.allowedTargets)
        assertEquals(other, changed.single { it.tunnelId == other.tunnelId })
        assertTrue(runCatching { localAddPublicationTarget(listOf(other), fresh, target, choices) }.isFailure)
        assertTrue(runCatching { localAddPublicationTarget(enabled, fresh,
            LocalConnectionTarget("account", publicKey = "9".repeat(64)), choices) }.isFailure)
    }

    @Test fun changed_endpoint_requires_explicit_old_rule_removal() {
        val original = publication()
        val changed = publication(port = 2223)
        assertTrue(runCatching { localChangePublication(listOf(original), changed, true) }.isFailure)
        val removed = localChangePublication(listOf(original), original, false)
        assertEquals(2223, localChangePublication(removed, changed, true).single().port)
    }

    @Test fun malformed_or_duplicate_inventory_is_not_treated_as_empty_success() {
        val malformed = snapshot().put("devices", JSONArray().put(JSONObject().put("id", device)))
        assertTrue(runCatching { localConnectionChoices(malformed, "test.app", emptyList(), emptyList(), emptyList(), emptyList()) }.isFailure)
        val duplicate = snapshot().put("people", JSONArray().put(JSONObject().put("public_key", peer).put("status", "connected"))
            .put(JSONObject().put("public_key", peer).put("status", "connected")))
        assertTrue(runCatching { localConnectionChoices(duplicate, "test.app", emptyList(), emptyList(), emptyList(), emptyList()) }.isFailure)
    }
}
