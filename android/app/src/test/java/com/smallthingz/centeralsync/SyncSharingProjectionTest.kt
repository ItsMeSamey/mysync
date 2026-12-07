package com.smallthingz.centeralsync

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SyncSharingProjectionTest {
    private val account = "a".repeat(64)
    private val folder = SyncSet("b".repeat(32), "Private folder", "content://documents/tree/root",
        emptySet(), accountId = account)
    private fun group(resources: JSONArray?) = JSONObject().put("id", "group").put("name", "Family")
        .put("members", JSONArray().put(JSONObject().put("public_key", account).put("role", "admin")))
        .apply { resources?.let { put("resources", it) } }
    private fun resource(app: String, id: String, nested: Boolean = false): JSONObject {
        val key = JSONObject().put("app_id", app).put("resource_id", id)
        return if (nested) JSONObject().put("key", key) else key
    }

    @Test fun remoteUnconfiguredBundleProjectsNonePartialCompleteWithoutChangingLocalIntent() {
        val ids = syncResourceKinds(folder.id).keys.toList()
        for (count in 0..3) {
            val rows = JSONArray().apply { ids.take(count).forEach { put(resource(CenteralClient.APP_ID, it, true)) } }
            val parsed = group(rows).syncGroup(account, CenteralClient.APP_ID)
            assertEquals(count, sharedFolderResourceCount(folder, parsed))
            assertTrue(parsed.canShareNewSpace)
            assertTrue(folder.groupIds.isEmpty())
            if (count == 3) assertEquals("Shared with 1 group", folderSharingSummary(folder, listOf(parsed), true))
            assertEquals(if (count == 3) "Shared with 1 group\nGroup: Family"
                else folderSharingSummary(folder, listOf(parsed), true), folderSharingOverview(folder, listOf(parsed), true))
            if (count in 1..2) assertEquals("Sharing needs attention", folderGroupAccessLabel(folder, parsed))
            val available = AvailableSet(folder.id, folder.name, account, canWrite = false)
            val display = availableFolderSharing(available, listOf(parsed), account, true, expanded = true)
            assertEquals(folderSharingOverview(folder, listOf(parsed), true),
                display.overview)
            assertEquals(folderSharingSummary(folder, listOf(parsed), true),
                display.summary)
            assertEquals(if (count == 0) emptyList() else listOf(parsed to if (count == 3) "Shared" else "Sharing needs attention"),
                display.details)
            // Group administration is not proof that every folder resource is writable.
            assertEquals("Folder access: Read only", availableFolderAccessLabel(available, account, true))
        }
        val complete = group(JSONArray().apply { ids.forEach { put(resource(CenteralClient.APP_ID, it)) } })
            .syncGroup(account, CenteralClient.APP_ID)
        val partial = group(JSONArray().put(resource(CenteralClient.APP_ID, ids.first())))
            .put("id", "other-group").syncGroup(account, CenteralClient.APP_ID)
        assertEquals("Shared with 1 group; sharing needs attention",
            folderSharingSummary(folder, listOf(complete, partial), true))
        assertEquals("Not shared with a group", folderSharingSummary(folder, emptyList(), true))
        val unknown = complete.copy(id = "unknown", name = "Unknown access name", grantedResourceIds = null)
        assertEquals("Shared with 1 group; sharing needs attention; other access unavailable\nGroup: Family",
            folderSharingOverview(folder, listOf(complete, partial, unknown), true))
        assertEquals("Not shared with a group", folderSharingOverview(folder, emptyList(), true))
        val many = (0 until 32).map { complete.copy(id = "group-$it", name = "Shared documents ".repeat(6)) }
        val bounded = folderSharingOverview(folder, many.reversed(), true)
        assertEquals("Shared with 32 groups\nGroups: Shared documents Shared …, Shared documents Shared … · +30 more", bounded)
        assertEquals(bounded, folderSharingOverview(folder, many, true))
        val display = availableFolderSharing(AvailableSet(folder.id, folder.name, account, true), many, account, true, expanded = true)
        assertEquals(bounded, display.overview)
        assertEquals(32, display.details.size)
        assertEquals("Shared with 1 group\nGroup: Unnamed group",
            folderSharingOverview(folder, listOf(complete.copy(name = " \n\t ")), true))
        assertEquals("Shared with 1 group\nGroup: Family research",
            folderSharingOverview(folder, listOf(complete.copy(name = " Family\n\t research ")), true))
        val unicode = "a".repeat(23) + "😀" + "extra"
        assertEquals("Shared with 1 group\nGroup: ${"a".repeat(23)}😀…",
            folderSharingOverview(folder, listOf(complete.copy(name = unicode)), true))
    }

    @Test fun foreignAppWithSameIdsCannotLookSharedAndMissingScopeIsNotEmpty() {
        val rows = JSONArray().apply { syncResourceKinds(folder.id).keys.forEach { put(resource("other.app", it)) } }
        val foreign = group(rows).syncGroup(account, CenteralClient.APP_ID)
        assertEquals(0, sharedFolderResourceCount(folder, foreign))
        val missing = group(null).syncGroup(account, CenteralClient.APP_ID)
        assertNull(sharedFolderResourceCount(folder, missing))
        assertEquals("Group sharing status unavailable", folderSharingSummary(folder, listOf(missing), true))
        assertEquals("Group sharing status unavailable", folderSharingSummary(folder, listOf(foreign), false))
        assertEquals("Not shared with a group", folderSharingOverview(folder, listOf(foreign), true))
        assertEquals("Group sharing status unavailable", folderSharingOverview(folder, listOf(missing), true))
        val complete = Group("current", "Must not appear while unknown", grantedResourceIds = syncResourceKinds(folder.id).keys)
        assertEquals("Group sharing status unavailable", folderSharingOverview(folder, listOf(complete), false))
        val available = AvailableSet(folder.id, folder.name, account, true)
        assertEquals("Folder access: Read and write", availableFolderAccessLabel(available, account, true))
        assertEquals("Folder access not confirmed", availableFolderAccessLabel(available.copy(canWrite = null), account, true))
        for ((currentAccount, known) in listOf(account to false, "c".repeat(64) to true, null to true)) {
            assertEquals("Folder access not confirmed", availableFolderAccessLabel(available, currentAccount, known))
            val display = availableFolderSharing(available, listOf(complete), currentAccount, known, expanded = true)
            assertEquals("Group sharing status unavailable", display.overview)
            assertTrue(display.details.isEmpty())
        }
        assertTrue(availableFolderSharing(available, listOf(foreign, missing), account, true, expanded = true).details.isEmpty())
    }

    @Test fun offerReadsEachScopeOnceAndKeepsStableExpandedOrder() {
        val offer = AvailableSet(folder.id, folder.name, account, canWrite = false)
        val keys = syncResourceKinds(folder.id).keys.toList()
        val probes = mutableListOf<String>()
        fun observed(values: Set<String>) = object : Set<String> by values {
            override fun contains(element: String): Boolean {
                probes.add(element)
                return element in values
            }
        }
        val full = observed(keys.toSet())
        val spaced = Group("z", " Zulu", grantedResourceIds = full) // raw name sorts before Alpha
        val partial = Group("b", "Alpha", grantedResourceIds = observed(setOf(keys[2])))
        val middle = partial.copy(grantedResourceIds = full)
        val equal = middle.copy()
        val early = middle.copy(id = "a")
        val absent = Group("x", "Absent", grantedResourceIds = observed(emptySet()))
        val missing = Group("y", "Unconfirmed", grantedResourceIds = null)
        val source = listOf(partial, middle, equal, absent, missing, early, spaced)
        var visits = 0
        val input = object : AbstractList<Group>() {
            override val size: Int get() = source.size
            override fun get(index: Int): Group {
                visits++
                return source[index]
            }
        }
        val summary = "Shared with 4 groups; sharing needs attention; other access unavailable"
        for (expanded in listOf(false, true)) {
            probes.clear()
            visits = 0
            val result = availableFolderSharing(offer, input, account, true, expanded)
            assertEquals(summary, result.summary)
            assertEquals("$summary\nGroups: Zulu, Alpha · +2 more", result.overview)
            if (expanded) {
                val expected = listOf(spaced, early, partial, middle, equal)
                assertEquals(expected.size, result.details.size)
                expected.forEachIndexed { i, group ->
                    assertSame(group, result.details[i].first) // stable (name,id) ties, including equal data
                    assertEquals(if (group === partial) "Sharing needs attention" else "Shared", result.details[i].second)
                }
            } else assertTrue(result.details.isEmpty())
            // Exactly the same three derived key objects, once per reported (non-null) scope.
            assertEquals(source.size, visits)
            assertEquals(6 * keys.size, probes.size)
            for (i in probes.indices) {
                assertEquals(keys[i % keys.size], probes[i])
                assertSame(probes[i % keys.size], probes[i])
            }
        }
    }

    @Test fun unknownOfferDoesNotReadGroupsAndKnownOffersDoNotShareVerdicts() {
        val offer = AvailableSet(folder.id, folder.name, account, canWrite = null)
        val unreadable = object : AbstractList<Group>() {
            override val size: Int get() = error("Unknown context read groups")
            override fun get(index: Int): Group = error("Unknown context read a group")
        }
        for ((owner, known) in listOf(account to false, "other" to true, null to true, " " to true)) {
            for (expanded in listOf(false, true)) {
                val display = availableFolderSharing(offer, unreadable, owner, known, expanded)
                assertEquals("Group sharing status unavailable", display.summary)
                assertEquals(display.summary, display.overview)
                assertTrue(display.details.isEmpty())
            }
        }
        val observed = syncResourceKinds(offer.id).keys.toMutableSet()
        val groups = listOf(Group("g", "First", grantedResourceIds = observed))
        fun display(item: AvailableSet) = availableFolderSharing(item, groups, account, true, expanded = true)
        val first = display(offer)
        assertEquals("Shared with 1 group\nGroup: First", first.overview)
        assertEquals("Not shared with a group", display(offer.copy(id = "c".repeat(32))).overview)
        observed.clear() // same offer and list objects on a new render; verdict must not be cached
        val later = display(offer)
        assertEquals("Not shared with a group", later.summary)
        assertTrue(later.details.isEmpty())
        assertEquals("Shared with 1 group", first.summary)
    }

    @Test fun compactConfiguredSummaryRequiresCompleteKnownSharing() {
        val resources = syncResourceKinds(folder.id).keys
        val full = Group("full", "Family and research documents", grantedResourceIds = resources)
        val absent = Group("absent", "Other group", grantedResourceIds = emptySet())
        val partial = Group("partial", "Partial group", grantedResourceIds = setOf(resources.first()))
        val unknown = Group("unknown", "Unconfirmed group", grantedResourceIds = null)
        assertEquals(emptyList<Group>(), completeConfiguredSharingGroups(folder, listOf(absent), true))
        assertEquals(listOf(full), completeConfiguredSharingGroups(folder, listOf(absent, full), true))
        assertNull(completeConfiguredSharingGroups(folder, listOf(full, partial), true))
        assertNull(completeConfiguredSharingGroups(folder, listOf(full, unknown), true))
        assertNull(completeConfiguredSharingGroups(folder, listOf(full), false))
        assertNull(completeConfiguredSharingGroups(folder.copy(groupIds = setOf(absent.id)), listOf(full, absent), true))
        assertNull(completeConfiguredSharingGroups(folder.copy(groupIds = setOf(full.id)), emptyList(), true))
    }

    @Test fun malformedDuplicateResourceScopeFailsWithoutInventingProjection() {
        val item = resource(CenteralClient.APP_ID, syncResourceKinds(folder.id).keys.first())
        assertThrows(IllegalStateException::class.java) {
            group(JSONArray().put(item).put(JSONObject(item.toString()))).syncGroup(account, CenteralClient.APP_ID)
        }
    }
}

class AvailableFolderAccessLifetimeTest {
    private val account = "a".repeat(64)

    @Test fun nonOwningDiscoveryRetainsConfirmationUntilSuccessfulPublication() = kotlinx.coroutines.runBlocking {
        val access = AvailableFolderAccessLifetime<String>()
        val current = "current publication"
        val next = "next publication"
        access.discover { current }
        val rejected = IllegalStateException("stale discovery rejected")
        val attempted = runCatching {
            access.discover(invalidateCurrent = false) {
                assertTrue(access.isCurrent(current))
                throw rejected
            }
        }
        assertSame(rejected, attempted.exceptionOrNull())
        assertTrue(access.isCurrent(current))
        assertFalse(access.isCurrent(next))

        assertEquals(next, access.discover(invalidateCurrent = false) {
            assertTrue(access.isCurrent(current))
            next
        })
        assertFalse(access.isCurrent(current))
        assertTrue(access.isCurrent(next))

        val currentFailure = IllegalStateException("current discovery failed")
        assertSame(currentFailure, runCatching {
            access.discover {
                assertFalse(access.isCurrent(next))
                throw currentFailure
            }
        }.exceptionOrNull())
        assertFalse(access.isCurrent(next))
        access.discover { next }
        assertTrue(access.isCurrent(next))
    }

    @Test fun retainedAvailableFolderNeedsFreshAccessBeforeSetup() {
        val previouslyWritable = AvailableSet("b".repeat(32), "Private folder", account, true)
        val previouslyReadOnly = previouslyWritable.copy(canWrite = false)
        for (item in listOf(previouslyWritable, previouslyReadOnly)) {
            assertNull(confirmedAvailableFolderWriteAccess(item, account, false))
            assertNull(confirmedAvailableFolderWriteAccess(item, "c".repeat(64), true))
            assertNull(confirmedAvailableFolderWriteAccess(item, null, true))
            assertEquals("Folder access not confirmed", availableFolderAccessLabel(item, account, false))
        }
        assertNull(confirmedAvailableFolderWriteAccess(previouslyWritable.copy(canWrite = null), account, true))
        assertEquals(true, confirmedAvailableFolderWriteAccess(previouslyWritable, account, true))
        assertEquals(false, confirmedAvailableFolderWriteAccess(previouslyReadOnly, account, true))
        assertEquals("Folder access: Read only", availableFolderAccessLabel(previouslyReadOnly, account, true))

        val current = SyncForegroundSnapshot(accountId = account, providerGeneration = "initial",
            available = listOf(previouslyWritable), sharingProjectionAvailable = true, availableAccessCurrent = true)
        val sharingUnknown = current.copy(sharingProjectionAvailable = false, availableAccessCurrent = false)
        val groupsOnly = sharingUnknown.copy(sharingProjectionAvailable = true)
        assertEquals(listOf(previouslyWritable), groupsOnly.available)
        assertFalse(availableFolderSetupStillCurrent(previouslyWritable, SyncMode.SendReceive, "initial", sharingUnknown))
        assertFalse(availableFolderSetupStillCurrent(previouslyWritable, SyncMode.SendReceive, "initial", groupsOnly))
        assertTrue(availableFolderSetupStillCurrent(previouslyWritable, SyncMode.SendReceive, "initial", current))
        assertFalse(availableFolderSetupStillCurrent(previouslyWritable, SyncMode.SendReceive, "old", current))
        val readOnlyCurrent = current.copy(available = listOf(previouslyReadOnly))
        assertFalse(availableFolderSetupStillCurrent(previouslyWritable, SyncMode.SendReceive, "initial", readOnlyCurrent))
        assertFalse(availableFolderSetupStillCurrent(previouslyReadOnly, SyncMode.SendReceive, "initial", readOnlyCurrent))
        assertTrue(availableFolderSetupStillCurrent(previouslyReadOnly, SyncMode.ReceiveOnly, "initial", readOnlyCurrent))
    }

    @Test fun availableAccessRequiresFullDiscoveryAfterAnUnconfirmedSharingChange() = kotlinx.coroutines.runBlocking {
        val owner = "current account and Provider generation"
        val replacement = "same account and new Provider generation"
        val access = AvailableFolderAccessLifetime<String>()
        var shareCalls = 0
        assertEquals(owner, access.discover { owner })
        assertTrue(access.isCurrent(owner))
        val equalOwner = String(owner.toCharArray())
        assertEquals(owner, equalOwner)
        assertNotSame(owner, equalOwner)
        assertEquals(equalOwner, access.refreshGroups { equalOwner })
        assertTrue(access.isCurrent(owner))

        val unconfirmed = IllegalStateException("sharing result was lost")
        val attempted = runCatching {
            access.applySharing {
                shareCalls++
                assertFalse(access.isCurrent(owner))
                throw unconfirmed
            }
        }
        assertSame(unconfirmed, attempted.exceptionOrNull())
        assertEquals(owner, access.refreshGroups { owner })
        assertFalse(access.isCurrent(owner))
        assertEquals(1, shareCalls)
        assertEquals(owner, access.discover { owner })
        assertTrue(access.isCurrent(owner))

        access.applySharing { assertEquals(owner, access.refreshGroups { owner }) }
        assertFalse(access.isCurrent(owner))
        access.discover { owner }
        assertSame(unconfirmed, runCatching { access.discover { throw unconfirmed } }.exceptionOrNull())
        assertFalse(access.isCurrent(owner))
        access.discover { owner }
        access.refreshGroups { replacement }
        assertFalse(access.isCurrent(owner))
        assertFalse(access.isCurrent(replacement))
        access.discover { replacement }
        assertTrue(access.isCurrent(replacement))
    }
}
