package com.smallthingz.centeral

import android.app.Application
import android.graphics.Rect
import android.view.KeyEvent
import android.view.View
import android.widget.FrameLayout
import android.widget.ScrollView
import smallthingz.ui.text.NativeTypographyRole
import androidx.core.view.ViewCompat
import org.robolectric.shadows.ShadowDialog
import smallthingz.ui.components.NativeActionSheet
import smallthingz.ui.components.NativeToggleRow
import smallthingz.ui.scroll.NativeVerticalViewport
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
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
    @Config(qualifiers = "w480dp-h800dp-mdpi")
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    fun permissionReviewPrioritizesResourceRightsAndKeepsNetworkAccessReachable() =
        exercisePermissionReview(480, 800, 1f)

    @Test
    @Config(qualifiers = "w960dp-h480dp-land-mdpi")
    @org.robolectric.annotation.LooperMode(org.robolectric.annotation.LooperMode.Mode.PAUSED)
    @org.robolectric.annotation.GraphicsMode(org.robolectric.annotation.GraphicsMode.Mode.NATIVE)
    fun permissionReviewKeepsOriginalAppRulesAndFooterReachableAtLargeLandscapeText() =
        exercisePermissionReview(960, 480, 2f)

    private fun exercisePermissionReview(width: Int, height: Int, fontScale: Float) {
        val principal = LocalPackagePrincipal("test.app", 12345, setOf("e".repeat(64)))
        val owner = LocalProviderOwner(own, "f".repeat(64))
        var review = LocalPermissionReview(owner, principal, 0)
        var requested = emptyList<LocalConnectionRule>()
        var requestedPublications = emptyList<LocalPublicationRule>()
        var busy = false
        var saved: LocalGrantEntry? = null
        var allowGrant = true
        var verifiedName = "Folder helper"
        var open = true
        var mutations = 0
        var dismissals = 0
        val bundle = listOf("files", "manifest", "entries").map {
            LocalResourceGrant("sync/${"a".repeat(32)}/$it", "4".repeat(64), true, false, false)
        }
        val choices = listOf(LocalResourceChoice("Preferences folder", bundle))
        val dashboard = snapshot()
        val jumpLabel = "Go to connection permissions"
        val fixture = NativeLocalUiFixture(width, height, fontScale, dark = width > height)
        var editor: NativeLocalPermissionDialog? = null
        var boundReview: LocalPermissionReview? = null
        fun dialog() = ShadowDialog.getShownDialogs().last { it.isShowing }
        fun decor() = requireNotNull(dialog().window).decorView
        fun all(): List<View> = decor().nativeLocalDescendants().toList()
        fun hasText(view: View, text: String) = view.nativeLocalLabel() == text
        fun text(label: String) = all().first { hasText(it, label) }
        fun action(label: String): View = checkNotNull(decor().nativeLocalActions().firstOrNull { hasText(it, label) }) {
            "Missing $label. Actions: ${decor().nativeLocalActions().map { it.nativeLocalLabel() }.toList()}"
        }
        fun click(label: String) {
            assertTrue(label, action(label).isEnabled)
            assertTrue(label, action(label).performClick())
        }
        fun focus(view: View) {
            view.isFocusableInTouchMode = true
            assertTrue(view.requestFocus())
        }
        fun keyboardClick() {
            assertTrue(decor().dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, KeyEvent.KEYCODE_ENTER)))
            assertTrue(decor().dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_UP, KeyEvent.KEYCODE_ENTER)))
        }
        fun bind() {
            if (!open) return
            val issue = if (allowGrant) null else LocalPackageVerificationIssue.SigningIdentityUnavailable
            val name = if (allowGrant) verifiedName else null
            if (boundReview != review) {
                editor?.close()
                editor = NativeLocalPermissionDialog(fixture.ui, review, dashboard, choices, requested, requestedPublications,
                    saved, allowGrant, savedAppFolderCount = 0, appFolderCountError = null, displayName = name,
                    verificationIssue = issue, onConfirm = { _, _, _, _, _ -> mutations++ },
                    onRevoke = { mutations++ }, onReconcile = { mutations++ }, onManageAppFolders = { mutations++ },
                    onDismiss = { dismissals++; open = false })
                boundReview = review
            }
            requireNotNull(editor).bind(busy, null, requested, requestedPublications, saved, allowGrant, name, issue)
        }
        fun scrollNode(): View {
            val target = text("Resource access")
            return generateSequence(target.parent as? View) { it.parent as? View }
                .first { it is NativeVerticalViewport || it is ScrollView }
        }
        fun frame(description: String, ready: () -> Boolean) {
            bind()
            var previousBounds: Rect? = null
            var settledFrames = 0
            repeat(90) {
                val sheet = ShadowDialog.getShownDialogs().filterIsInstance<NativeActionSheet>().lastOrNull { it.isShowing }
                if (sheet != null) fixture.layout(decor())
                fixture.advanceFrame()
                if (!open && ready()) return
                if (sheet != null) {
                    val bounds = sheet.contentView.nativeLocalBounds()
                    val inWindow = !bounds.isEmpty && decor().nativeLocalBounds().contains(bounds)
                    settledFrames = if (inWindow && bounds == previousBounds) settledFrames + 1 else 0
                    previousBounds = bounds
                    if (settledFrames >= 2 && ready()) return
                }
            }
            fail("Native permission review did not settle: $description; " +
                "window=${runCatching { decor().nativeLocalBounds() }.getOrNull()}, sheet=$previousBounds, " +
                "viewport=${runCatching { scrollNode().nativeLocalBounds() }.getOrNull()}, " +
                "footer=${runCatching {
                    decor().nativeLocalActions().filter { it.nativeLocalLabel() in setOf("Cancel", "Save permissions", "Save removals") }
                        .map { "${it.nativeLocalLabel()} enabled=${it.isEnabled} bounds=${it.nativeLocalBounds()}" }.toList()
                }.getOrNull()}, views=${runCatching { all().mapNotNull { view -> view.nativeLocalLabel()?.let { it to view.nativeLocalBounds() } }.take(14) }.getOrNull()}")
        }
        fun visible(label: String) = text(label).nativeLocalFullyVisibleIn(scrollNode())
        fun reveal(label: String) {
            frame("$label is fully scroll-reachable") {
                val view = text(label)
                val viewport = scrollNode()
                if (view.nativeLocalFullyVisibleIn(viewport)) return@frame true
                val bounds = view.nativeLocalBounds()
                val visible = viewport.nativeLocalBounds()
                if (viewport is ScrollView) {
                    val top = visible.top + viewport.paddingTop
                    val bottom = visible.bottom - viewport.paddingBottom
                    val delta = when {
                        bounds.top < top -> bounds.top - top
                        bounds.bottom > bottom -> bounds.bottom - bottom
                        else -> 0
                    }
                    if (delta != 0) viewport.scrollBy(0, delta)
                } else view.requestRectangleOnScreen(Rect(0, 0, view.width, view.height), true)
                view.nativeLocalFullyVisibleIn(viewport)
            }
        }
        fun captureDialog(name: String) = fixture.capture(decor(), "$name-${width}x$height-${fontScale.toInt()}x")
        fun selectedToggles() = decor().nativeLocalActions().filterIsInstance<NativeToggleRow>()
            .map { it.nativeLocalLabel() to (it.createAccessibilityNodeInfo()?.isChecked == true) }.toList()
        fun assertPinnedAttribution(label: String) {
            val viewport = scrollNode().nativeLocalBounds()
            val attribution = text(label).nativeLocalBounds()
            val window = decor().nativeLocalBounds()
            assertFalse(attribution.isEmpty)
            assertTrue("Attribution $attribution must fit window $window", window.contains(attribution))
            assertTrue("Attribution $attribution must be above viewport $viewport", attribution.bottom <= viewport.top)
            for (button in listOf("Cancel", "Save permissions")) {
                val bounds = action(button).nativeLocalBounds()
                assertFalse(bounds.isEmpty)
                assertTrue("$button $bounds must fit window $window", window.contains(bounds))
                assertTrue("$button $bounds must be below viewport $viewport", bounds.top >= viewport.bottom)
            }
        }
        fun assertAttributionParagraph(label: String, wrapped: Boolean) {
            assertPinnedAttribution(label)
            val row = decor().nativeLocalParagraphs().single { it.getText() == label }
            assertTrue(row.isShown)
            assertFalse(requireNotNull(row.createAccessibilityNodeInfo()).isHeading)
            val p = requireNotNull(row.currentParagraph) // The paragraph actually used by onDraw.
            val expected = fixture.ui.environment.appearance.typography[NativeTypographyRole.BODY_MEDIUM]
            val actual = p.paragraphIntrinsics.style
            assertEquals(expected.fontSize, actual.fontSize)
            assertEquals(expected.lineHeight, actual.lineHeight)
            assertEquals(expected.fontWeight, actual.fontWeight)
            assertEquals(fontScale, row.resources.configuration.fontScale, 0f)
            assertFalse(p.didExceedMaxLines)
            if (wrapped) assertEquals("Long attribution must exercise the second line", 2, p.lineCount)
            assertEquals(label.length, p.getLineEnd(p.lineCount - 1, visibleEnd = true))

            val visible = Rect()
            assertTrue(row.getLocalVisibleRect(visible))
            // ParagraphView translates by padding; its content clip uses measuredContentSize.
            // getLocalVisibleRect is in scrolled local coordinates, not window coordinates.
            val content = row.originalAccessibilityBoundsInView()
            val left = maxOf(content.left, visible.left.toFloat())
            val right = minOf(content.right, visible.right.toFloat(), (row.width - row.paddingRight + row.scrollX).toFloat())
            val top = maxOf(content.top, visible.top.toFloat())
            val bottom = minOf(content.bottom, visible.bottom.toFloat(), (row.height - row.paddingBottom + row.scrollY).toFloat())
            repeat(p.lineCount) { i ->
                assertFalse(p.isLineEllipsized(i))
                assertTrue(row.paddingLeft + p.getLineLeft(i) >= left - 0.5f)
                assertTrue(row.paddingLeft + p.getLineRight(i) <= right + 0.5f)
                assertTrue(row.paddingTop + p.getLineTop(i) >= top - 0.5f)
                assertTrue(row.paddingTop + p.getLineBottom(i) <= bottom + 0.5f)
            }
        }
        fun jumpToCapability(targetLabel: String, keyboard: Boolean) {
            reveal(jumpLabel)
            val jump = action(jumpLabel)
            assertTrue(jump.isEnabled)
            val before = selectedToggles()
            focus(jump)
            if (keyboard) keyboardClick() else click(jumpLabel)
            frame("explicit navigation reveals and focuses $targetLabel") {
                visible(targetLabel) && action(targetLabel).hasFocus()
            }
            assertEquals("Navigation must not toggle any scope, resource or rule", before, selectedToggles())
            assertTrue(all().any { hasText(it, "Hide identity details") })
            assertTrue(all().any { hasText(it, "Application ID: ${principal.packageName}") })
            assertTrue(bundle.all { resource -> all().any { hasText(it, localPermissionDisplayId(resource.resourceId)) } })
            assertPinnedAttribution("Folder helper")
            assertEquals(0, mutations)
        }
        try {
            fixture.mount(FrameLayout(fixture.activity))
            frame("resource-only review") {
                ShadowDialog.getShownDialogs().any { it.isShowing } &&
                    all().any { hasText(it, "Read contents") }
            }
            val initialNameRow = decor().nativeLocalParagraphs().single { it.getText() == verifiedName }
            val available = initialNameRow.width - initialNameRow.paddingLeft - initialNameRow.paddingRight
            val wordWidth = requireNotNull(initialNameRow.currentParagraph).maxIntrinsicWidth
            check(wordWidth > 0 && available >= 2 * wordWidth)
            // Fill just beyond one measured line at this configuration, without a forced newline.
            verifiedName = List((available / wordWidth).toInt() + 1) { "Folder helper" }.joinToString(" ")
            frame("long verified attribution") { text(verifiedName).isShown }
            assertAttributionParagraph(verifiedName, wrapped = true)
            assertEquals(0, mutations)
            verifiedName = "Folder helper"
            frame("ordinary verified attribution") { text(verifiedName).isShown }
            assertFalse(all().any { hasText(it, jumpLabel) })
            assertTrue(text("Read contents").nativeLocalBounds().top < text("Account capabilities").nativeLocalBounds().top)
            assertTrue(bundle.all { resource -> all().none { hasText(it, localPermissionDisplayId(resource.resourceId)) || hasText(it, resource.expectedPublicKey) } })
            reveal("Show identity details")
            click("Show identity details")
            frame("expanded resource identities") {
                bundle.all { resource -> all().any { hasText(it, localPermissionDisplayId(resource.resourceId)) } &&
                    all().any { hasText(it, resource.expectedPublicKey) } }
            }
            assertTrue(text("Share with groups").nativeLocalBounds().top < text(localPermissionDisplayId(bundle.first().resourceId)).nativeLocalBounds().top)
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
            focus(disclosure)
            frame("disclosure focus") { action("Show connection permissions").hasFocus() }
            click("Show connection permissions")
            frame("expanded connection policy") { all().any { hasText(it, "Connection rules") } }
            assertSame(disclosure, action("Hide connection permissions"))
            assertTrue(action("Hide connection permissions").hasFocus())
            assertEquals("Expanded", ViewCompat.getStateDescription(action("Hide connection permissions")))
            reveal("Publish services: local endpoints")
            assertTrue(all().any { hasText(it, "No current or requested local endpoints.") })
            reveal("Hide connection permissions")
            click("Hide connection permissions")
            frame("collapsed policy with focus retained") {
                all().none { hasText(it, "Connection rules") } && action("Show connection permissions").hasFocus()
            }
            click("Show connection permissions")
            frame("expanded before new review") { all().any { hasText(it, "Connection rules") } }
            review = review.copy(expectedRevision = 1)
            frame("new review resets unrelated disclosure") { all().none { hasText(it, "Connection rules") } }
            requested = listOf(connection(protocol = "chat"))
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

            requested = listOf(connection(incoming = true, protocol = "chat"))
            frame("incoming request keeps explicit navigation") { all().any { hasText(it, jumpLabel) } }
            jumpToCapability("Publish services", keyboard = true)
            requested = emptyList()
            requestedPublications = listOf(publication())
            frame("publication request keeps explicit navigation") {
                all().any { hasText(it, "Requested local endpoint. Verify its address before approval.") }
            }
            jumpToCapability("Publish services", keyboard = false)
            requested = listOf(connection(protocol = "chat"))
            frame("mixed request keeps explicit navigation") { all().any { hasText(it, "Connect to other devices") } }
            jumpToCapability("Use connections", keyboard = true)
            requestedPublications = emptyList()
            frame("outgoing-only draft settles before disabled-state checks") {
                all().none { hasText(it, "Requested local endpoint. Verify its address before approval.") }
            }

            // Navigation is not an alternate path around disabled permission editing.
            val unchanged = selectedToggles()
            busy = true
            frame("busy permission review disables navigation") { !action(jumpLabel).isEnabled }
            assertEquals(unchanged, selectedToggles())
            busy = false
            frame("idle permission review restores navigation") { action(jumpLabel).isEnabled }
            allowGrant = false
            frame("unverified permission review disables navigation") { !action(jumpLabel).isEnabled }
            assertEquals(unchanged, selectedToggles())
            allowGrant = true
            frame("verified permission review restores navigation") { action(jumpLabel).isEnabled }
            saved = LocalGrantEntry(LocalIntegrationGrant(principal, own, 1, false, emptySet(), emptyList()),
                pending = true, appliedProviderGeneration = null)
            frame("pending permission change disables navigation") {
                !action(jumpLabel).isEnabled && all().any { hasText(it, "Reconcile change") }
            }
            assertEquals(unchanged, selectedToggles())
            saved = null
            frame("original uncommitted review returns without replacement grant") { action(jumpLabel).isEnabled }
            assertEquals(0, mutations)
            requested = emptyList()
            frame("removing the request removes its navigation link") { all().none { hasText(it, jumpLabel) } }
            saved = LocalGrantEntry(LocalIntegrationGrant(principal, own, 2, false,
                setOf(LocalIntegrationScope.UseConnections), emptyList(), connectionRules = listOf(connection(protocol = "chat"))), false, owner.providerGeneration)
            review = review.copy(expectedRevision = 2)
            frame("saved network access remains visible for a resource-only request") {
                all().any { hasText(it, "Connection rules") } && all().none { hasText(it, "Show connection permissions") }
            }
            assertTrue(all().any { hasText(it, "1 outgoing permission selected") })
            assertFalse("Saved access alone is not a current request", all().any { hasText(it, jumpLabel) })
            assertEquals(listOf(connection(protocol = "chat")), requireNotNull(saved).policy.connectionRules)
            reveal("Connect to other devices")
            assertTrue(visible("Connect to other devices"))
            val attribution = text("Folder helper")
            assertTrue(attribution.height > 0 && attribution.nativeLocalBounds().top >= 0)
            assertTrue(attribution.nativeLocalBounds().bottom <= scrollNode().nativeLocalBounds().top)
            assertTrue(action("Cancel").nativeLocalBounds().top >= scrollNode().nativeLocalBounds().bottom)
            allowGrant = false
            frame("unverified saved review keeps original attribution and disabled Save") {
                all().any { hasText(it, principal.packageName) } &&
                    !action("Save permissions").isEnabled
            }
            assertAttributionParagraph(principal.packageName, wrapped = false)
            reveal(LocalPackageVerificationIssue.SigningIdentityUnavailable.message)
            assertTrue(visible(LocalPackageVerificationIssue.SigningIdentityUnavailable.message))
            reveal("Connect to other devices")
            assertTrue(text(principal.packageName).nativeLocalBounds().bottom <= scrollNode().nativeLocalBounds().top)
            assertEquals(listOf(connection(protocol = "chat")), requireNotNull(saved).policy.connectionRules)
            assertEquals(0, mutations)
            val savedRuleLabel = "Account: Mira\nProtocol: \"chat\""
            reveal(savedRuleLabel)
            val fullRuleLabel = "Account: $peer\nProtocol: \"chat\""
            assertFalse(all().any { hasText(it, fullRuleLabel) })
            reveal("Target details")
            focus(action("Target details"))
            frame("target Details keyboard focus") { action("Target details").hasFocus() }
            keyboardClick()
            frame("target Details exposes exact identity without changing permission") { all().any { hasText(it, fullRuleLabel) } }
            reveal(fullRuleLabel)
            assertTrue(visible(fullRuleLabel))
            assertEquals(listOf(connection(protocol = "chat")), requireNotNull(saved).policy.connectionRules)
            assertEquals(0, mutations)
            reveal("Hide target details"); click("Hide target details")
            frame("collapsed target identity leaves named summary") { all().none { hasText(it, fullRuleLabel) } }
            click("Target details")
            frame("same review details reopened") { all().any { hasText(it, fullRuleLabel) } }
            review = review.copy(expectedRevision = 3)
            frame("new original review resets target disclosure") { all().none { hasText(it, fullRuleLabel) } }
            // A missing name remains an explicit exact-target fallback, never a guessed relationship.
            val unnamed = connection(protocol = "chat").copy(target = LocalConnectionTarget("account", publicKey = "9".repeat(64)))
            requested = listOf(unnamed)
            val fallback = "Account: 9999999999...999999\nProtocol: \"chat\""
            frame("unavailable unnamed request stays separate") { all().any { hasText(it, fallback) } }
            reveal(fallback); assertTrue(visible(fallback))
            requested = emptyList()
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
            saved = largeSaved
            requested = listOf(connection(protocol = "unselected-request"),
                LocalConnectionRule(target, emptySet(), setOf("service-1"), false, true))
            allowGrant = true
            review = review.copy(expectedRevision = 4)
            frame("new original review counts all distinct outgoing selections") {
                all().any { hasText(it, countSummary) } && all().any { hasText(it, "Show 20 more rules (2 remaining)") }
            }
            assertFalse(all().any { hasText(it, "Account: 8888888888...888888\nRemote service ID: \"retained-unavailable\"") })
            assertEquals(selectedRules, requireNotNull(saved).policy.connectionRules)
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
            assertEquals(selectedRules, requireNotNull(saved).policy.connectionRules)
            assertEquals(emptySet<LocalIntegrationScope>(), requireNotNull(saved).policy.scopes)
            assertEquals(0, mutations)
            // Removing and reselecting an atom can regroup the draft. Entering removal-only
            // review must still start from the saved rules until a removal is chosen here.
            allowGrant = false
            frame("unverified review keeps the original selection and offers removal only") {
                all().any { hasText(it, principal.packageName) } && all().any { hasText(it, countSummary) } &&
                    !action("Save removals").isEnabled
            }
            assertTrue(all().none { hasText(it, "Save permissions") })
            reveal("Target details")
            assertTrue(visible("Target details"))
            reveal(largeOutgoingLabel)
            var stableFrames = 0
            frame("original app, saved outgoing rule and disabled footer ready for capture") {
                val attribution = text(principal.packageName)
                val summary = text(countSummary)
                val viewport = scrollNode().nativeLocalBounds()
                val ready = visible(largeOutgoingLabel) && attribution.height > 0 && attribution.nativeLocalBounds().top >= 0 &&
                    attribution.nativeLocalBounds().bottom <= viewport.top &&
                    summary.width > 0 && summary.height > 0 && summary.nativeLocalBounds().left >= 0 &&
                    summary.nativeLocalBounds().right <= width && summary.nativeLocalBounds().top >= 0 &&
                    summary.nativeLocalBounds().bottom <= viewport.top &&
                    listOf("Cancel", "Save removals").all { label ->
                        val bounds = action(label).nativeLocalBounds()
                        !bounds.isEmpty && bounds.left >= 0 && bounds.right <= width &&
                            bounds.top >= viewport.bottom && bounds.bottom <= height
                    } && !action("Save removals").isEnabled
                if (ready) stableFrames++ else stableFrames = 0
                stableFrames >= 3
            }
            captureDialog("app-permissions-rules")
            assertEquals(0, mutations)
            reveal("Remove access")
            click("Remove access")
            frame("a deliberate removal enables the reduced draft only") {
                all().any { hasText(it, "20 outgoing permissions selected") } && action("Save removals").isEnabled
            }
            assertEquals(selectedRules, requireNotNull(saved).policy.connectionRules)
            assertEquals(0, mutations)
            click("Cancel")
            frame("normal cancellation") { ShadowDialog.getShownDialogs().none { it.isShowing } }
            assertEquals(1, dismissals)
            assertEquals(0, mutations)

            // A new original revision starts from the unchanged saved entry, not the canceled draft.
            val expected = largeSaved.copy(policy = largeSaved.policy.copy(revision = 5))
            saved = expected.copy()
            review = review.copy(expectedRevision = expected.policy.revision)
            open = true
            frame("fresh unverified revision retains the original rules without a save action") {
                all().any { hasText(it, principal.packageName) } && all().any { hasText(it, countSummary) } &&
                    !action("Save removals").isEnabled
            }
            assertFalse(all().any { hasText(it, "Save permissions") })
            assertEquals(selectedRules, requireNotNull(saved).policy.connectionRules)
            assertEquals(expected, saved)
            click("Cancel")
            frame("fresh review canceled") { ShadowDialog.getShownDialogs().none { it.isShowing } }
            assertEquals(2, dismissals)
            assertEquals(expected, saved)
            assertEquals(0, mutations)
        } finally {
            try {
                editor?.close()
            } finally {
                fixture.close()
            }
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
