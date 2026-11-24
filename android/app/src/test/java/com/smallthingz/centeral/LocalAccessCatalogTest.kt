package com.smallthingz.centeral

import org.junit.Assert.*
import org.junit.Test

class LocalAccessCatalogTest {
    private val account = "a".repeat(64)
    private val foreign = "b".repeat(64)
    private fun principal(name: String) = LocalPackagePrincipal(name, 20001, setOf("c".repeat(64)))
    private fun binding(vararg ids: String, owner: String = account, generation: Long = 1) =
        LocalAccessCatalogBinding(owner, generation, ids.distinct().sorted())
    private fun entry(name: String, pending: Boolean = false, revoked: Boolean = false, owner: String = account) =
        LocalGrantEntry(LocalIntegrationGrant(principal(name), owner, 1, revoked, emptySet(), emptyList()),
            pending, if (pending) null else "d".repeat(64))
    private fun catalog(binding: LocalAccessCatalogBinding) =
        LocalAccessCatalog(binding, LocalPermissionState(), binding.registeredIds.toSet())

    @Test fun savedPoliciesAndRequestsRemainEvenWhenPackagesCannotBeResolved() {
        val saved = LocalPermissionState(2,
            listOf(entry("org.pending", pending = true), entry("org.revoked", revoked = true), entry("org.removed")),
            listOf(LocalAccessRequest(principal("org.request"), account, "register_app")))
        val loaded = loadLocalAccessCatalog(binding("org.internal"), { saved }, { null })
        assertEquals(listOf("org.pending", "org.removed", "org.request", "org.revoked"), loaded.packageNames(emptyList()))
        assertTrue(loaded.installedPackages.isEmpty())
    }

    @Test fun proactiveRowsRequireBothResolutionAndCurrentRegistration() {
        val loaded = loadLocalAccessCatalog(binding("org.present", "org.absent"), { LocalPermissionState() }) {
            if (it == "org.present") principal(it) else null
        }
        assertEquals(listOf("org.present"), loaded.packageNames(listOf("org.absent", "org.present")))
        assertEquals(emptyList<String>(), loaded.packageNames(listOf("org.absent")))
    }

    @Test fun foreignAccountRecordsAreNotResolvedOrShownAndCandidatesResolveOnce() {
        val saved = LocalPermissionState(2, listOf(entry("org.shared"), entry("org.foreign", owner = foreign)),
            listOf(LocalAccessRequest(principal("org.shared"), account, "register_app"),
                LocalAccessRequest(principal("org.foreign.request"), foreign, "register_app")))
        val calls = mutableListOf<String>()
        val loaded = loadLocalAccessCatalog(binding("org.shared", "org.new"), { saved }) {
            calls += it
            principal(it)
        }
        assertEquals(listOf("org.new", "org.shared"), calls)
        assertEquals(listOf("org.new", "org.shared"), loaded.packageNames(listOf("org.new", "org.shared")))
    }

    @Test fun readbackPermissionsCanAddSavedRowsWithoutAnotherPackageLookup() {
        val loaded = catalog(binding("org.present"))
        val readback = LocalPermissionState(2, listOf(entry("org.new.policy", pending = true)))
        assertEquals(listOf("org.new.policy", "org.present"),
            loaded.copy(permissions = readback).packageNames(listOf("org.present")))
    }

    @Test fun transientLookupFailureRetainsSameAccountCatalogThenRetryReplacesIt() {
        val gate = LocalAccessCatalogRefresh()
        val before = catalog(binding("org.before"))
        gate.complete(gate.begin(before.binding), Result.success(before))
        val after = binding("org.after")
        val failed = runCatching { loadLocalAccessCatalog(after, { LocalPermissionState() }) { error("Package lookup failed") } }
        val update = gate.complete(gate.begin(after), failed)!!
        assertSame(before, update.catalog)
        assertEquals("Package lookup failed", update.error)
        assertTrue(update.catalog!!.packageNames(after.registeredIds).isEmpty())
        val retry = catalog(after)
        assertEquals(LocalAccessCatalogRefresh.Update(retry, null),
            gate.complete(gate.begin(after), Result.success(retry)))
    }

    @Test fun permissionReadFailureRetainsCatalogAndRetryLoadsNewSavedRecords() {
        val gate = LocalAccessCatalogRefresh()
        val binding = binding("org.present")
        val before = loadLocalAccessCatalog(binding, { LocalPermissionState() }, ::principal)
        gate.complete(gate.begin(binding), Result.success(before))
        var resolved = false
        val failed = runCatching {
            loadLocalAccessCatalog(binding, { error("Permission read failed") }) {
                resolved = true
                principal(it)
            }
        }
        val update = gate.complete(gate.begin(binding), failed)!!
        assertSame(before, update.catalog)
        assertEquals("Permission read failed", update.error)
        assertFalse(resolved)
        val saved = LocalPermissionState(2, listOf(entry("org.new.policy", pending = true)),
            listOf(LocalAccessRequest(principal("org.new.request"), account, "register_app")))
        val retry = loadLocalAccessCatalog(binding, { saved }, ::principal)
        val recovered = gate.complete(gate.begin(binding), Result.success(retry))!!
        assertSame(retry, recovered.catalog)
        val recoveredCatalog = requireNotNull(recovered.catalog)
        assertSame(saved, recoveredCatalog.permissions)
        assertNull(recovered.error)
        assertEquals(listOf("org.new.policy", "org.new.request", "org.present"),
            recoveredCatalog.packageNames(binding.registeredIds))
    }

    @Test fun lateOldListCompletionAndCancellationCannotReplaceNewerRefresh() {
        val gate = LocalAccessCatalogRefresh()
        val old = gate.begin(binding("org.old"))
        val newer = gate.begin(binding("org.new"))
        gate.cancel(old)
        assertNull(gate.complete(old, Result.success(catalog(old.binding))))
        val expected = catalog(newer.binding)
        assertEquals(LocalAccessCatalogRefresh.Update(expected, null), gate.complete(newer, Result.success(expected)))
        assertNull(gate.complete(newer, Result.success(expected)))
    }

    @Test fun accountSwitchRejectsOldCompletionAndDoesNotRetainOldPermissionsOnFailure() {
        val gate = LocalAccessCatalogRefresh()
        val initial = catalog(binding("org.old"))
        gate.complete(gate.begin(initial.binding), Result.success(initial))
        val old = gate.begin(initial.binding)
        val changed = gate.begin(binding(owner = foreign))
        assertNull(gate.complete(old, Result.success(initial)))
        val update = gate.complete(changed, Result.failure(IllegalStateException("Unavailable")))!!
        assertNull(update.catalog)
        assertEquals("Unavailable", update.error)
    }

    @Test fun providerGenerationChangeClearsRetainedCatalogAndCurrentCancellationRejectsCompletion() {
        val gate = LocalAccessCatalogRefresh()
        val initial = catalog(binding("org.old"))
        gate.complete(gate.begin(initial.binding), Result.success(initial))
        val changed = gate.begin(binding(generation = 2))
        assertNull(gate.complete(changed, Result.failure(IllegalStateException()))!!.catalog)
        val cancelled = gate.begin(binding(generation = 2))
        gate.cancel(cancelled)
        assertNull(gate.complete(cancelled, Result.success(catalog(cancelled.binding))))
    }

    @Test(expected = IllegalArgumentException::class)
    fun mismatchedResolvedPrincipalIsRejected() {
        loadLocalAccessCatalog(binding("org.expected"), { LocalPermissionState() }) { principal("org.wrong") }
    }

    @Test fun invalidSavedStateFailsBeforeAnyPackageLookup() {
        var resolved = false
        val result = runCatching {
            loadLocalAccessCatalog(binding("org.expected"), { LocalPermissionState(nextRevision = 0) }) {
                resolved = true
                principal(it)
            }
        }
        assertTrue(result.exceptionOrNull() is IllegalArgumentException)
        assertFalse(resolved)
    }
}
