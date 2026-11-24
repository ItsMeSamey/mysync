package com.smallthingz.centeralsync

import android.content.Context
import android.content.ContextWrapper
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.io.File
import java.nio.file.Files

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SyncModeTest {
    private val setId = "a".repeat(32)
    private fun entry(text: String, time: Long, origin: String = "a".repeat(32)): Entry {
        val bytes = text.toByteArray()
        val hash = sha256(bytes)
        return Entry(hash, bytes.size.toLong(), time, false, origin, chunkCount(bytes.size.toLong(), CHUNK_SIZE), "$hash-$CHUNK_SIZE")
    }
    private fun deleted(time: Long) = Entry("", 0, time, true, "a".repeat(32), 0)

    @Test fun legacyModeDefaultsButUnknownOrNullPolicyCannotEnablePublishing() {
        assertEquals(SyncMode.SendReceive, SyncMode.fromJson(JSONObject()))
        for (mode in SyncMode.entries) assertEquals(mode, SyncMode.fromJson(JSONObject().put("mode", mode.wireName)))
        for (value in listOf("unknown", JSONObject.NULL, 1, true)) {
            assertThrows(Exception::class.java) { SyncMode.fromJson(JSONObject().put("mode", value)) }
        }
    }

    @Test fun receiveOnlyProtectsEditsNewFilesAndLocalDeletesRegardlessOfTimestamp() {
        val base = entry("base", 10)
        val remote = entry("remote", 1000, "f".repeat(32))
        val local = entry("local", 11)
        assertThrows(SyncModeConflict::class.java) { mergeEntryForMode(SyncMode.ReceiveOnly, "a.txt", base, local, remote) }
        assertThrows(SyncModeConflict::class.java) { mergeEntryForMode(SyncMode.ReceiveOnly, "new.txt", null, local, null) }
        assertThrows(SyncModeConflict::class.java) { mergeEntryForMode(SyncMode.ReceiveOnly, "a.txt", base, deleted(20), remote) }
        assertThrows(SyncModeConflict::class.java) { mergeEntryForMode(SyncMode.ReceiveOnly, "a.txt", base, local, deleted(2000)) }
    }

    @Test fun pickerKeepsDirectionAcrossRecreationWithoutTreatingCachedRightsAsAuthority() {
        val account = "b".repeat(64)
        val operation = PendingFolderOperation("Shared", emptySet(), AvailableSet(setId, "Shared", account, canWrite = false),
            account, SyncMode.ReceiveOnly)
        val restored = PendingFolderOperation.parse(operation.json())
        assertEquals(SyncMode.ReceiveOnly, restored.mode)
        assertEquals(operation.attach?.id, restored.attach?.id)
        assertEquals(account, restored.accountId)
        assertNull(restored.attach?.canWrite)
        val legacy = operation.json().apply { remove("mode") }
        assertEquals(SyncMode.SendReceive, PendingFolderOperation.parse(legacy).mode)
        assertThrows(IllegalArgumentException::class.java) {
            PendingFolderOperation.parse(PendingFolderOperation("New", emptySet(), null, account, SyncMode.ReceiveOnly).json())
        }
    }

    @Test fun receiveOnlyAdoptsMatchingBytesAndRejectsStaleRemoteRollback() {
        val base = entry("base", 10)
        val remote = entry("remote", 20, "b".repeat(32))
        assertEquals(remote to false, mergeEntryForMode(SyncMode.ReceiveOnly, "a.txt", base, base, remote))
        assertEquals(remote to false, mergeEntryForMode(SyncMode.ReceiveOnly, "a.txt", null, remote.copy(origin = "a".repeat(32)), remote))
        assertEquals(base to false, mergeEntryForMode(SyncMode.ReceiveOnly, "a.txt", base, base, entry("older", 2)))
        assertEquals(deleted(30) to false, mergeEntryForMode(SyncMode.ReceiveOnly, "a.txt", base, base, deleted(30)))
    }

    @Test fun observedReturnToBaselineIsStillALocalRevision() {
        val base = entry("base", 10)
        val restored = base.copy(modifiedMs = 30)
        val remote = entry("remote", 40)
        assertThrows(SyncModeConflict::class.java) {
            mergeEntryForMode(SyncMode.ReceiveOnly, "a.txt", base, restored, remote)
        }
    }

    @Test fun sendOnlyNeverAcceptsAPlanThatNeedsLocalReplacementOrDeletion() {
        val base = entry("base", 10)
        val remote = entry("remote", 30)
        for (target in listOf(remote, deleted(30))) {
            assertThrows(SyncModeConflict::class.java) { mergeEntryForMode(SyncMode.SendOnly, "a.txt", base, base, target) }
        }
        assertThrows(SyncModeConflict::class.java) { mergeEntryForMode(SyncMode.SendOnly, "remote.txt", null, null, remote) }
        val local = entry("local", 40)
        assertEquals(local to true, mergeEntryForMode(SyncMode.SendOnly, "a.txt", base, local, remote))
        assertEquals(remote to false, mergeEntryForMode(SyncMode.SendOnly, "a.txt", null, remote, remote))
    }

    @Test fun bidirectionalModeRetainsDeterministicConflictWinner() {
        val base = entry("base", 10)
        val local = entry("local", 20, "a".repeat(32))
        val remote = entry("remote", 20, "f".repeat(32))
        assertEquals(remote to true, mergeEntryForMode(SyncMode.SendReceive, "a.txt", base, local, remote))
    }

    @Test fun receiveOnlyConflictKeepsDurableObservationAcrossReopenAndModeChange() {
        val directory = Files.createTempDirectory("sync-mode-observed-").toFile()
        val context = object : ContextWrapper(RuntimeEnvironment.getApplication()) {
            override fun getDatabasePath(name: String): File = File(directory, name)
        }
        val identity = RetryProgressIdentity(setId, "test.documents", "root")
        val base = entry("base", 10)
        val local = entry("local", 30)
        val remote = entry("remote", 20)
        val raw = manifestJson(mapOf("a.txt" to base)).toString()
        try {
            RetryProgressStore.open(context, identity, raw).use { store ->
                store.saveObserved(mapOf("a.txt" to RetryRevision(base, local)))
                assertThrows(SyncModeConflict::class.java) {
                    mergeEntryForMode(SyncMode.ReceiveOnly, "a.txt", base, store.observed.getValue("a.txt").entry, remote)
                }
            }
            RetryProgressStore.open(context, identity, raw).use { store ->
                assertEquals(RetryRevision(base, local), store.observed["a.txt"])
                assertTrue(store.applied.isEmpty())
                assertEquals(local to true, mergeEntryForMode(SyncMode.SendReceive, "a.txt", base,
                    store.observed.getValue("a.txt").entry, remote))
            }
        } finally { assertTrue(directory.deleteRecursively()) }
    }

    @Test fun receiveOnlyUsesReadAccessWithoutCreatingResourcesEvenWithOldCreateIntent() {
        val gateway = Gateway(read = true, write = false).apply { installAll() }
        val selected = set(SyncMode.ReceiveOnly, creation = true)
        assertEquals(3, ensureSyncBundle(selected, gateway).size)
        assertTrue(gateway.registered.isEmpty())
        assertEquals(3, gateway.checked.size)
        gateway.records.remove("sync/$setId/files")
        assertThrows(IllegalStateException::class.java) { ensureSyncBundle(selected, gateway) }
        assertTrue(gateway.registered.isEmpty())
    }

    @Test fun publishingRequiresRealWriteAccessAndDoesNotProbeByRegistering() {
        for (mode in listOf(SyncMode.SendOnly, SyncMode.SendReceive)) {
            val gateway = Gateway(read = true, write = false).apply { install("sync/$setId/files", "hyperdrive") }
            assertThrows(IllegalStateException::class.java) { ensureSyncBundle(set(mode, creation = true), gateway) }
            assertTrue(gateway.registered.isEmpty())
        }
    }

    @Test fun onlyPersistedCreateIntentMayCompleteMissingBundleAndEachNewIdentityIsChecked() {
        val unavailable = Gateway(read = true, write = true)
        assertThrows(IllegalStateException::class.java) { ensureSyncBundle(set(SyncMode.SendOnly), unavailable) }
        assertTrue(unavailable.registered.isEmpty())
        val creating = Gateway(read = true, write = true)
        assertEquals(3, ensureSyncBundle(set(SyncMode.SendOnly, creation = true), creating).size)
        assertEquals(syncResourceKinds(setId).keys.toList(), creating.registered)
        assertEquals(syncResourceKinds(setId).keys.toSet(), creating.checked.map { it.id }.toSet())
    }

    @Test fun changedIdentityCannotPassCapabilityPreflight() {
        val gateway = Gateway(read = true, write = true).apply { installAll(); changeIdentity = true }
        assertThrows(IllegalStateException::class.java) { ensureSyncBundle(set(SyncMode.SendReceive), gateway) }
        assertTrue(gateway.registered.isEmpty())
    }

    @Test fun partialCreationKeepsExistingResourcesAndCompletesOnlyMissingOnRetry() {
        val gateway = Gateway(read = true, write = true)
        val ids = syncResourceKinds(setId).keys.toList()
        gateway.rejectRegistration = ids.last()
        val selected = set(SyncMode.SendOnly, creation = true)
        assertThrows(IllegalStateException::class.java) { ensureSyncBundle(selected, gateway) }
        assertEquals(ids.take(2), gateway.records.keys.toList())
        gateway.rejectRegistration = null
        ensureSyncBundle(selected, gateway)
        assertEquals(ids, gateway.registered)
    }

    @Test fun partialBundleCompletionCannotSilentlyAdoptAReplacementExistingResource() {
        val gateway = Gateway(read = true, write = true)
        val existing = "sync/$setId/files"
        gateway.install(existing, "hyperdrive")
        gateway.afterRegistration = { gateway.records.getValue(existing).put("public_key", "d".repeat(64)) }
        assertThrows(IllegalStateException::class.java) {
            ensureSyncBundle(set(SyncMode.SendOnly, creation = true), gateway)
        }
    }

    private fun set(mode: SyncMode, creation: Boolean = false) = SyncSet(setId, "Test", "content://test.documents/tree/root",
        emptySet(), accountId = "b".repeat(64), mode = mode, resourceCreationPending = creation)

    private inner class Gateway(val read: Boolean, val write: Boolean) : SyncBundleGateway {
        val records = linkedMapOf<String, JSONObject>()
        val registered = mutableListOf<String>()
        val checked = mutableListOf<SyncResourceIdentity>()
        var changeIdentity = false
        var rejectRegistration: String? = null
        var afterRegistration: () -> Unit = {}
        fun install(id: String, kind: String) {
            records[id] = JSONObject().put("key", JSONObject().put("app_id", CenteralClient.APP_ID).put("resource_id", id))
                .put("kind", kind).put("public_key", "c".repeat(64))
                .put("metadata", JSONObject().put("centeralsync.set_id", setId))
        }
        fun installAll() = syncResourceKinds(setId).forEach { (id, kind) -> install(id, kind) }
        override fun resources() = records.values.toList()
        override fun access(expected: SyncResourceIdentity): SyncResourceAccess {
            checked += expected
            return SyncResourceAccess(if (changeIdentity) expected.copy(publicKey = "d".repeat(64)) else expected, read, write)
        }
        override fun register(id: String, name: String, kind: String, metadata: JSONObject) {
            check(id != rejectRegistration) { "Synthetic registration failure" }
            registered += id
            install(id, kind)
            afterRegistration()
        }
    }
}
