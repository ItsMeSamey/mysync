package com.smallthingz.centeral

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
class PeopleDetailNavigationTest {
    private val account = "11".repeat(32)
    private val first = "22".repeat(32)
    private val second = "33".repeat(32)

    private fun snapshot(vararg keys: String, owner: String = account): JSONObject =
        JSONObject().put("local_public_key", owner).put("people", JSONArray().apply {
            keys.forEach { put(JSONObject().put("public_key", it).put("display_name", "Shared name")) }
        })

    @Test fun detailReturnKeepsExactPersonAcrossRefreshAndDismissDoesNotMutateSnapshot() {
        val navigation = PeopleDetailNavigation(account, 7)
        val original = snapshot(first, second)
        val before = original.toString()
        assertTrue(navigation.open(original, 7, first))
        assertEquals(first, navigation.reconcile(snapshot(second, first), 7))
        // Access/removal reviews keep the selection; refreshed display data never substitutes another person.
        val refreshed = snapshot(second, first).put("groups", JSONArray())
        assertEquals(first, navigation.reconcile(refreshed, 7))
        navigation.dismiss()
        assertNull(navigation.reconcile(refreshed, 7))
        assertEquals(before, original.toString())
    }

    @Test fun removedOrAmbiguousSelectionCannotReappearWithoutAnotherExplicitOpen() {
        for (unavailable in listOf(snapshot(second), snapshot(first, first))) {
            val navigation = PeopleDetailNavigation(account, 7)
            assertTrue(navigation.open(snapshot(first, second), 7, first))
            assertNull(navigation.reconcile(unavailable, 7))
            assertNull(navigation.reconcile(snapshot(first), 7))
            assertTrue(navigation.open(snapshot(first), 7, first))
            assertEquals(first, navigation.reconcile(snapshot(first), 7))
        }
    }

    @Test fun accountOrGenerationReplacementInvalidatesDetailAndRejectsStaleOpen() {
        for ((replacement, generation) in listOf(snapshot(first, owner = second) to 7L, snapshot(first) to 8L)) {
            val navigation = PeopleDetailNavigation(account, 7)
            assertTrue(navigation.open(snapshot(first), 7, first))
            assertNull(navigation.reconcile(replacement, generation))
            assertFalse(navigation.open(replacement, generation, first))
            assertNull(navigation.reconcile(snapshot(first), 7))
        }
        val navigation = PeopleDetailNavigation(account, 7)
        assertFalse(navigation.open(snapshot("", "short"), 7, ""))
        assertFalse(navigation.open(snapshot("", "short"), 7, "short"))
        assertNull(navigation.reconcile(snapshot(first), 7))
    }
}
