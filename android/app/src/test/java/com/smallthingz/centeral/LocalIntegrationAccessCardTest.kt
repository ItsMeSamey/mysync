package com.smallthingz.centeral

import android.app.Application
import android.graphics.Rect
import android.view.View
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
class LocalIntegrationAccessCardTest {
    private val principal = LocalPackagePrincipal("test.summary", 12345, setOf("a".repeat(64)))
    private fun grant() = LocalIntegrationGrant(principal, "b".repeat(64), 1, false, emptySet(), emptyList())
    private fun entry(policy: LocalIntegrationGrant = grant()) = LocalGrantEntry(policy, false, "c".repeat(64))

    @Test
    fun installedIdentityWarningKeepsFullCardPrecedenceAndReviewReachable() {
        val replacement = principal.copy(signerSha256 = setOf("d".repeat(64)))
        fun catalog(saved: LocalGrantEntry? = entry(), installed: LocalPackagePrincipal? = replacement,
            request: LocalAccessRequest? = null, labelAvailable: Boolean = true): LocalAccessCatalog {
            val binding = LocalAccessCatalogBinding(grant().accountId, 1, listOf(principal.packageName))
            return loadLocalAccessCatalog(binding,
                { LocalPermissionState(2, listOfNotNull(saved), listOfNotNull(request)) }, { installed })
                .copy(installedLabels = if (installed != null && labelAvailable)
                    mapOf(principal.packageName to LocalInstalledAppLabel(installed, "Test application")) else emptyMap())
        }

        for (font in listOf(1f, 2f)) NativeLocalUiFixture(360, 480, font).use { fixture ->
            val ui = fixture.ui
            val card = NativeLocalContent(ui)
            val scroll = ui.scroll(card.view)
            fixture.mount(scroll)
            var reviews = 0
            var sharingReviews = 0
            val update: (LocalAccessCatalog, Boolean) -> Unit = { current, enabled ->
                val saved = current.permissions.entries.singleOrNull()
                val requested = current.permissions.requests.singleOrNull()
                val installed = principal.packageName in current.installedPackages
                card.render {
                    nativeLocalAccessCard("Test application", principal.packageName, saved, requested,
                        current.installedLabels[principal.packageName]?.principal?.takeIf { installed }, installed,
                        reviewEnabled = enabled && (saved != null || installed),
                        sharingEnabled = enabled && saved?.pending != true && installed,
                        onReview = { reviews++ }, onSharing = { sharingReviews++ })
                }
                fixture.layout(fixture.activity.window.decorView)
            }
            fun labels() = card.view.nativeLocalParagraphs().map { it.getText() }
            fun action(label: String) = card.view.nativeLocalActions().single { it.nativeLocalLabel() == label }
            fun reveal(view: View) {
                view.requestRectangleOnScreen(Rect(0, 0, view.width, view.height), true)
                fixture.advanceFrame()
                assertTrue("${view.nativeLocalLabel()} must be scroll-reachable", view.nativeLocalFullyVisibleIn(scroll.viewport))
            }
            fun click(label: String) {
                val button = action(label)
                reveal(button)
                assertTrue(button.isEnabled)
                assertTrue(button.width >= 48 && button.height >= 48)
                assertTrue(button.performClick())
            }

            val warning = "Installed package identity needs review"
            val replaced = catalog()
            assertTrue(replaced.permissions.requests.isEmpty())
            assertTrue(principal.packageName in replaced.installedPackages)
            update(replaced, true)
            val originalWarning = card.view.nativeLocalParagraphs().single { it.getText() == warning }
            val originalReview = action("Review permissions")
            for (night in listOf(false, true)) {
                ui.setDark(night)
                fixture.layout(fixture.activity.window.decorView)
                assertSame("Theme rebinding retains the warning view", originalWarning,
                    card.view.nativeLocalParagraphs().single { it.getText() == warning })
                assertSame(originalReview, action("Review permissions"))
                assertFalse(labels().contains("Local permissions saved"))
                assertFalse(labels().contains("Saved capabilities"))
                assertTrue(labels().contains("Application ID: ${principal.packageName}"))
                reveal(originalWarning)
                assertNativeLocalCompleteText(originalWarning, warning)
                fixture.capture(fixture.activity.window.decorView,
                    "local-identity-warning-${if (night) "dark" else "light"}-360x480-${font.toInt()}x")
                val beforeReview = reviews
                click("Review permissions")
                assertEquals(beforeReview + 1, reviews)
                val beforeShare = sharingReviews
                click("Approve one sharing change")
                assertEquals(beforeShare + 1, sharingReviews)
            }

            update(catalog(entry().copy(pending = true)), true)
            assertTrue("Permission change needs reconciliation" in labels())
            assertFalse(warning in labels())
            assertFalse("Saved capabilities" in labels())
            assertFalse("Approve one sharing change" in labels())
            val beforeReconciliationReview = reviews
            click("Review permissions")
            assertEquals(beforeReconciliationReview + 1, reviews)

            update(catalog(entry(grant().copy(revoked = true)), installed = principal), true)
            assertTrue("App access revoked" in labels())
            assertFalse(warning in labels())
            assertFalse("Saved capabilities" in labels())
            assertTrue(action("Approve one sharing change").isEnabled)

            update(catalog(installed = principal), true)
            assertTrue("Saved capabilities" in labels())
            assertTrue("No capabilities saved" in labels())
            assertFalse(warning in labels())

            val catalogWarning = "Centeral could not verify this app at the last refresh. Use Refresh to check again. Saved permissions can still be reviewed."
            update(catalog(installed = null), true)
            assertFalse(warning in labels())
            assertFalse("Saved capabilities" in labels())
            assertFalse("Approve one sharing change" in labels())
            val unverified = card.view.nativeLocalParagraphs().single { it.getText() == catalogWarning }
            reveal(unverified)
            assertNativeLocalCompleteText(unverified, catalogWarning)
            if (font == 2f) fixture.capture(fixture.activity.window.decorView, "local-catalog-unverified-dark-360x480-2x")
            val beforeUnavailableReview = reviews
            click("Review permissions")
            assertEquals(beforeUnavailableReview + 1, reviews)

            update(catalog(saved = null, installed = null,
                request = LocalAccessRequest(principal, grant().accountId, "list_resources")), true)
            assertTrue("This app is unavailable on this device. Refresh after it becomes available." in labels())
            assertTrue("Local access request needs review" in labels())
            assertFalse(action("Review permissions").isEnabled)
            assertFalse("Approve one sharing change" in labels())

            update(catalog(installed = principal, labelAvailable = false), true)
            assertFalse(catalogWarning in labels())
            assertTrue("Local permissions saved" in labels())
            assertFalse(warning in labels())
            assertFalse("Saved capabilities" in labels())
            assertTrue(action("Approve one sharing change").isEnabled)

            update(catalog(saved = null, installed = principal), true)
            assertTrue("No local permissions saved" in labels())
            assertFalse(warning in labels())
            val mismatch = catalog(installed = principal,
                request = LocalAccessRequest(replacement, grant().accountId, "list_resources"))
            update(mismatch, true)
            assertTrue(warning in labels())
            assertFalse("Saved capabilities" in labels())
            val sharing = action("Approve one sharing change")
            val size = sharing.width to sharing.height
            update(mismatch, false)
            assertFalse(action("Review permissions").isEnabled)
            assertFalse(action("Approve one sharing change").isEnabled)
            assertSame("Transient disablement retains the action", sharing, action("Approve one sharing change"))
            assertEquals("Transient disablement preserves the action size", size, sharing.width to sharing.height)
            card.close()
        }
    }
}
