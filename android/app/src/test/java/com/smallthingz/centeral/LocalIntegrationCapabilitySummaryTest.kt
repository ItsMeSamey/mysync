package com.smallthingz.centeral

import android.app.Application
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import org.robolectric.annotation.LooperMode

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
        val value = summary(grant().copy(scopes = LocalIntegrationScope.entries.toSet()))
        for (font in listOf(1f, 2f)) NativeLocalUiFixture(360, 480, font).use { fixture ->
            val content = NativeLocalContent(fixture.ui)
            content.render { section("fixture", grouped = true) { nativeLocalSavedCapabilities(value) } }
            fixture.mount(content.view)
            val originalParagraphs = content.view.nativeLocalParagraphs()
            for (night in listOf(false, true)) {
                fixture.ui.setDark(night)
                val decor = fixture.activity.window.decorView
                fixture.layout(decor)
                val labels = content.view.nativeLocalParagraphs()
                assertEquals(originalParagraphs, labels)
                val expected = listOf("Saved capabilities") + value.visibleItems +
                    "${value.remainingItems} more saved items · Review permissions"
                assertEquals(expected, labels.map { it.getText() })
                assertTrue(content.view.nativeLocalDescendants().none { it.isClickable })
                assertTrue(labels.all { it.nativeLocalFullyVisibleIn(content.view) })
                labels.zip(expected).forEach { (label, text) -> assertNativeLocalCompleteText(label, text) }
                fixture.capture(decor, "local-saved-capabilities-${if (night) "dark" else "light"}-360x480-${font.toInt()}x")
            }
            content.render { section("fixture", grouped = true) {
                nativeLocalSavedCapabilities(summary(grant()))
            } }
            fixture.layout(fixture.activity.window.decorView)
            assertEquals(listOf("Saved capabilities", "No capabilities saved"),
                content.view.nativeLocalParagraphs().map { it.getText() })
            content.close()
        }
    }
}
