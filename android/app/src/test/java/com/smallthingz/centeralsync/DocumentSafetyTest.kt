package com.smallthingz.centeralsync

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.ContextWrapper
import android.content.SharedPreferences
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.database.sqlite.SQLiteDatabase
import android.database.sqlite.SQLiteException
import android.net.Uri
import android.os.Bundle
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.withContext
import kotlinx.coroutines.selects.select
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Before
import org.junit.After
import org.junit.Test
import org.junit.runner.RunWith
import org.json.JSONArray
import org.json.JSONObject
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.CountDownLatch

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class DocumentSafetyTest {
    private lateinit var context: Context
    private lateinit var provider: FakeDocumentsProvider
    private lateinit var repository: SyncRepository
    private val tree = DocumentsContract.buildTreeDocumentUri("test.documents", "root")
    private val original = "original bytes".toByteArray()
    private val incoming = "replacement bytes".toByteArray()
    private val origin = "0123456789abcdef0123456789abcdef"

    private val retryDatabaseDirectories = mutableListOf<File>()

    @After fun removeOwnedRetryDatabases() {
        retryDatabaseDirectories.forEach { assertTrue(it.deleteRecursively()) }
        retryDatabaseDirectories.clear()
    }

    @Before fun prepareProvider() {
        val application = RuntimeEnvironment.getApplication()
        val databaseDirectory = File.createTempFile("retry-database-", ".fixture", application.cacheDir).apply {
            check(delete()); check(mkdir())
        }
        retryDatabaseDirectories += databaseDirectory
        context = object : ContextWrapper(application) {
            override fun getDatabasePath(name: String) = File(databaseDirectory, name)
        }
        context.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().clear().commit()
        provider = FakeDocumentsProvider(File(context.cacheDir, "fake-documents").apply { mkdirs() })
        provider.attachInfo(context, ProviderInfo().apply {
            authority = "test.documents"
            exported = true
            grantUriPermissions = true
        })
        ShadowContentResolver.registerProviderInternal("test.documents", provider)
        repository = SyncRepository(context)
        provider.add("original.txt", original)
    }

    @Test fun scanRejectsDisplayNameThatInventsAnAncestor() {
        provider.add("injected/child.txt", incoming)
        assertThrows(IllegalArgumentException::class.java) { visiblePaths() }
        assertArrayEquals(incoming, provider.bytes("injected/child.txt"))
    }

    @Test fun scanRejectsDuplicateFoldersWithDisjointChildren() {
        val first = provider.addDirectory("docs")
        val second = provider.addDirectory("docs")
        provider.add("one.txt", original, first)
        provider.add("two.txt", incoming, second)
        assertThrows(IllegalStateException::class.java) { visiblePaths() }
        assertArrayEquals(original, provider.bytes("one.txt"))
        assertArrayEquals(incoming, provider.bytes("two.txt"))
    }

    @Test fun duplicateReservedNamesLeaveOrdinaryFileVisibleAndReportBothBackupIds() {
        provider.add(".centeralsync-cache", original)
        provider.add(".centeralsync-cache", incoming)
        val backupName = ".centeralsync-backup-retained"
        val first = provider.add(backupName, original)
        val second = provider.add(backupName, incoming)
        val reported = mutableListOf<String>()

        val documents = runBlocking {
            repository.scanTree(tree) { id, name, directory ->
                assertEquals(backupName, name)
                assertFalse(directory)
                reported.add(id)
            }
        }

        assertEquals(listOf("original.txt"), documents.map { it.path })
        assertEquals(listOf(first, second).sorted(), reported.sorted())
        assertArrayEquals(original, provider.bytes("original.txt"))
    }

    private fun entry(bytes: ByteArray) = Entry(sha256(bytes), bytes.size.toLong(), 123, false, origin,
        chunkCount(bytes.size.toLong(), CHUNK_SIZE), "${sha256(bytes)}-$CHUNK_SIZE")

    private fun replace(expected: Entry? = entry(original)) {
        val snapshot = File.createTempFile("incoming-", ".snapshot", context.cacheDir)
        try {
            snapshot.writeBytes(incoming)
            repository.writeDocument(tree, "original.txt", snapshot, entry(incoming), expected)
        } finally {
            snapshot.delete()
        }
    }

    private fun prepareCaseInsensitiveSync(base: Map<String, Entry>): Pair<SyncSet, FakeSyncProvider> {
        provider.remove("original.txt")
        provider.caseInsensitiveNames = true
        val remote = FakeSyncProvider()
        remote.attachInfo(context, ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            exported = true
        })
        ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, remote)
        val set = SyncSet("a".repeat(32), "Case rename", tree.toString(), emptySet(), accountId = TEST_SYNC_ACCOUNT)
        val saved = JSONObject().put("id", set.id).put("name", set.name)
            .put("tree_uri", set.treeUri).put("group_ids", JSONArray()).put("last_sync_ms", 0).put("account_id", TEST_SYNC_ACCOUNT)
        assertTrue(context.getSharedPreferences("sync", Context.MODE_PRIVATE).edit()
            .putString("sets", JSONArray().put(saved).toString())
            .putString("manifest.${set.id}", manifestJson(base).toString()).commit())
        return set to remote
    }

    private fun savedManifest(set: SyncSet): Map<String, Entry> = parseManifest(
        context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("manifest.${set.id}", null)!!)

    @Test fun savedFolderReviewKeepsOnlyActionableRowsAndFailsOpenDuringRecovery() {
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val currentAccount = TEST_SYNC_ACCOUNT
        fun row(id: Char, name: String, account: String?, enabled: Boolean = true) = JSONObject()
            .put("id", id.toString().repeat(32)).put("name", name)
            .put("tree_uri", DocumentsContract.buildTreeDocumentUri("test.documents", name).toString())
            .put("group_ids", JSONArray()).put("last_sync_ms", 0).put("enabled", enabled).apply {
                account?.let { put("account_id", it) }
            }
        val saved = JSONArray().put(row('a', "Paused", currentAccount, enabled = false))
            .put(row('b', "Unreadable", currentAccount)).put(row('c', "Confirm account", null))
            .put(row('d', "Another account", "b".repeat(64))).put(row('e', "Removal failed", currentAccount))
        val notice = FolderSyncNotice(null, listOf(
            FolderSyncIssue("a".repeat(32), "account_required", "Paused", "Earlier account warning"),
            FolderSyncIssue("b".repeat(32), "local_read", "Unreadable", "Read access was lost"),
        ))
        assertTrue(prefs.edit().putString("sets", saved.toString()).putString(FOLDER_SYNC_NOTICE_KEY, notice.json())
            .putString(FOLDER_REMOVAL_ERROR_KEY, JSONArray().put("e".repeat(32)).toString()).commit())
        fun snapshot(account: String? = currentAccount): SyncForegroundSnapshot {
            val before = prefs.all
            val feedback = repository.savedFolderFeedback()
            val result = SyncForegroundSnapshot(sets = repository.sets(), accountId = account,
                errors = feedback.errors, reviewIds = feedback.reviewIds)
            assertEquals(before, prefs.all)
            return result
        }
        val queries = provider.queryCalls
        assertEquals(listOf("Unreadable", "Confirm account", "Another account", "Removal failed"),
            snapshot().foldersNeedingReview()?.map { it.name })
        assertNull(snapshot(null).foldersNeedingReview())
        assertTrue(prefs.edit().putString(FOLDER_REPLACEMENT_KEY, "unresolved journal").commit())
        assertNull(snapshot().foldersNeedingReview())
        assertTrue(prefs.edit().remove(FOLDER_REPLACEMENT_KEY).putString(FOLDER_SYNC_NOTICE_KEY, "invalid").commit())
        val unknown = snapshot()
        assertNull(unknown.foldersNeedingReview())
        assertTrue(unknown.errors.any { it.contains("recovery information has been kept") })
        assertTrue(prefs.edit().putString(FOLDER_SYNC_NOTICE_KEY, notice.json())
            .putString("last_error", "Copy recovery needs attention").commit())
        assertNull(snapshot().foldersNeedingReview())
        assertEquals(queries, provider.queryCalls)
    }

    @Test fun receiveOnlyAppliesRemoteBytesWithReadOnlyAuthorityAndNeverPublishes() {
        val base = entry(original).copy(modifiedMs = 10)
        val target = entry(incoming).copy(modifiedMs = 20)
        val (set, remote) = prepareCaseInsensitiveSync(mapOf("original.txt" to base))
        provider.add("original.txt", original)
        remote.canWrite = false
        remote.publish("original.txt", target, incoming)
        val selected = runBlocking { repository.setMode(set, SyncMode.ReceiveOnly) }
        val report = runBlocking { repository.sync(selected) }
        assertEquals(1, report.downloaded)
        assertEquals(0, report.uploaded)
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        assertEquals(target, savedManifest(selected)["original.txt"])
        assertEquals(0, remote.fileWrites)
        assertTrue(remote.appendedPaths.isEmpty())
        assertTrue(remote.registeredResources.isEmpty())
        val completed = SyncRepository(context).sets().single()
        val result = SyncRepository(context).localResults().getValue(set.id) as SyncLocalResultView.Recorded
        assertEquals(completed.lastSyncMs, result.result.completedAtMs)
        assertEquals(0, result.result.outgoingChanges)
        assertEquals(1, result.result.incomingChanges)
        assertEquals(SyncMode.ReceiveOnly, result.result.mode)
        assertEquals(remote.providerGeneration, result.result.providerGeneration)
        runBlocking { repository.remove(set.id) }
        assertFalse(context.getSharedPreferences("sync", Context.MODE_PRIVATE).contains(LOCAL_RESULT_PREFIX + set.id))
        assertArrayEquals(incoming, provider.bytes("original.txt"))
    }

    @Test fun receiveOnlyLocalConflictPreservesDocumentsRemoteAndRetryObservation() {
        val base = entry(original).copy(modifiedMs = 10)
        val localBytes = "local unsent edit".toByteArray()
        val target = entry(incoming).copy(modifiedMs = 20)
        val (set, remote) = prepareCaseInsensitiveSync(mapOf("original.txt" to base))
        provider.add("original.txt", localBytes)
        remote.canWrite = false
        remote.publish("original.txt", target, incoming)
        val selected = runBlocking { repository.setMode(set, SyncMode.ReceiveOnly) }
        val mutations = provider.mutationCounts()
        assertThrows(SyncModeConflict::class.java) { runBlocking { repository.sync(selected) } }
        assertEquals(mutations, provider.mutationCounts())
        assertArrayEquals(localBytes, provider.bytes("original.txt"))
        assertEquals(base, savedManifest(selected)["original.txt"])
        assertEquals(target, remote.reduced()["original.txt"])
        assertEquals(0, remote.fileWrites)
        assertEquals(0, remote.fileReads)
        assertTrue(remote.appendedPaths.isEmpty())
        assertEquals(1, retryRows(selected, RetryProgressStore.REVISIONS_TABLE, "observed"))
    }

    @Test fun sendOnlyRemoteWinnerStopsBeforeAnyLocalOrRemoteMutation() {
        val base = entry(original).copy(modifiedMs = 10)
        val target = entry(incoming).copy(modifiedMs = 20)
        val (set, remote) = prepareCaseInsensitiveSync(mapOf("original.txt" to base))
        provider.add("original.txt", original)
        remote.publish("original.txt", target, incoming)
        val selected = runBlocking { repository.setMode(set, SyncMode.SendOnly) }
        val mutations = provider.mutationCounts()
        assertThrows(SyncModeConflict::class.java) { runBlocking { repository.sync(selected) } }
        assertEquals(mutations, provider.mutationCounts())
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(base, savedManifest(selected)["original.txt"])
        assertEquals(target, remote.reduced()["original.txt"])
        assertEquals(0, remote.fileReads)
        assertEquals(0, remote.fileWrites)
        assertTrue(remote.appendedPaths.isEmpty())
    }

    @Test fun sendOnlyPublishesLocalWinnerWithoutApplyingDocumentOperations() {
        val base = entry(original).copy(modifiedMs = 10)
        val (set, remote) = prepareCaseInsensitiveSync(mapOf("original.txt" to base))
        provider.add("original.txt", incoming)
        remote.publish("original.txt", base, original)
        val selected = runBlocking { repository.setMode(set, SyncMode.SendOnly) }
        val mutations = provider.mutationCounts()
        val report = runBlocking { repository.sync(selected) }
        assertEquals(1, report.uploaded)
        assertEquals(0, report.downloaded)
        assertEquals(mutations, provider.mutationCounts())
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        assertEquals(sha256(incoming), remote.reduced().getValue("original.txt").hash)
        assertEquals(0, remote.fileReads)
        assertEquals(listOf("original.txt"), remote.appendedPaths)
        val result = SyncRepository(context).localResults().getValue(set.id) as SyncLocalResultView.Recorded
        assertEquals(1, result.result.outgoingChanges)
        assertEquals(0, result.result.incomingChanges)
        assertEquals(SyncMode.SendOnly, result.result.mode)
        // A removal is still a change, not another uploaded file or byte count.
        provider.remove("original.txt")
        val removed = runBlocking { repository.sync(selected) }
        assertEquals(1, removed.uploaded)
        assertTrue(remote.reduced().getValue("original.txt").deleted)
        val removalResult = SyncRepository(context).localResults().getValue(set.id) as SyncLocalResultView.Recorded
        assertEquals(1, removalResult.result.outgoingChanges)
        assertEquals(0, removalResult.result.incomingChanges)
    }

    @Test fun modeChangeRequiresExactSavedFolderAndKeepsPendingRecoveryUntouched() {
        val (set, _) = prepareCaseInsensitiveSync(emptyMap())
        val selected = runBlocking { repository.setMode(set, SyncMode.ReceiveOnly) }
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.setMode(set, SyncMode.SendOnly) } }
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val pending = "retained recovery sentinel"
        assertTrue(prefs.edit().putString("replacement", pending).commit())
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.setMode(selected, SyncMode.SendOnly) } }
        assertEquals(pending, prefs.getString("replacement", null))
        assertEquals(SyncMode.ReceiveOnly, repository.sets().single().mode)
    }

    private fun visiblePaths() = runBlocking { repository.scanTree(tree) }.map { it.path }

    private fun configuredSharing(set: SyncSet, remote: FakeSyncProvider, granted: Boolean, role: String = "admin"): SyncSet {
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val saved = JSONArray(prefs.getString("sets", null)!!)
        saved.getJSONObject(0).put("group_ids", JSONArray().put("reviewed-group"))
        assertTrue(prefs.edit().putString("sets", saved.toString()).commit())
        remote.sharingGroup = JSONObject().put("id", "reviewed-group").put("name", "Reviewed group")
            .put("members", JSONArray().put(JSONObject().put("public_key", TEST_SYNC_ACCOUNT).put("role", role)))
            .put("resources", JSONArray().apply {
                if (granted) syncResourceKinds(set.id).keys.forEach {
                    put(JSONObject().put("app_id", CenteralClient.APP_ID).put("resource_id", it))
                }
            })
        return repository.sets().single()
    }

    @Test fun missingConfiguredGrantPausesBeforePublicationAndKeepsObservedLocalEdit() {
        val (initial, remote) = prepareCaseInsensitiveSync(emptyMap())
        val set = configuredSharing(initial, remote, granted = false)
        provider.add("local.txt", original)
        val mutations = provider.mutationCounts()
        assertThrows(SyncSharingReviewRequired::class.java) { runBlocking { repository.sync(set) } }
        assertEquals(mutations, provider.mutationCounts())
        assertEquals(0, remote.fileWrites)
        assertTrue(remote.appendedPaths.isEmpty())
        assertEquals(0, remote.groupSnapshotReads)
        assertTrue(remote.sharingCalls.isEmpty())
        assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
        assertEquals(set, repository.sets().single())
    }

    @Test fun fullyGrantedMemberCanPublishWithoutAdminSnapshot() {
        val (initial, remote) = prepareCaseInsensitiveSync(emptyMap())
        val set = configuredSharing(initial, remote, granted = true, role = "member")
        provider.add("local.txt", original)
        val report = runBlocking { repository.sync(set) }
        assertEquals(1, report.uploaded)
        assertEquals(0, remote.groupSnapshotReads)
        assertTrue(remote.sharingCalls.isEmpty())
    }

    @Test fun sharingUsesReviewedRevisionOnceAndDoesNotRefreshOnChangedGroup() {
        val (initial, remote) = prepareCaseInsensitiveSync(emptyMap())
        val set = configuredSharing(initial, remote, granted = false)
        val review = runBlocking { repository.reviewSharing(set, "reviewed-group") }
        remote.groupRevision = "changed-members"
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.applySharing(review) } }
        assertEquals(1, remote.groupSnapshotReads)
        assertEquals(1, remote.sharingCalls.size)
        assertEquals("reviewed-v1", remote.sharingCalls.single().getString("expected_group_revision"))
        assertEquals(0, remote.sharingGroup!!.getJSONArray("resources").length())
        assertEquals(set, repository.sets().single())
        assertEquals(0, remote.fileWrites)
    }

    private fun admitOwnedForegroundProvider() {
        shadowOf(context.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(RuntimeEnvironment.getApplication()).grantPermissions(ProviderAccess.PERMISSION)
        assertTrue(ProviderAccess.read(context).allowed)
    }

    @Test fun foregroundBackendConsumesUncertainSharingBeforeRetryCanDispatch() {
        admitOwnedForegroundProvider()
        val (initial, remote) = prepareCaseInsensitiveSync(emptyMap())
        val set = configuredSharing(initial, remote, granted = false)
        val backend = RepositorySyncForegroundBackend(context)
        val admission = SyncAccountAdmission(TEST_SYNC_ACCOUNT, null, TEST_SYNC_PROVIDER_GENERATION)
        runBlocking { backend.execute(SyncForegroundAction.ReviewSharing(set, "reviewed-group"), admission) }
        val review = checkNotNull(backend.snapshot().sharingReview)
        remote.failAfterSharingApplied = true
        assertThrows(IllegalStateException::class.java) {
            runBlocking { backend.execute(SyncForegroundAction.ApplySharing(review), admission) }
        }
        assertNull(backend.snapshot().sharingReview)
        assertEquals(1, remote.sharingCalls.size)
        assertEquals(3, remote.sharingGroup!!.getJSONArray("resources").length())
        assertThrows(IllegalStateException::class.java) {
            runBlocking { backend.execute(SyncForegroundAction.ApplySharing(review), admission) }
        }
        assertEquals(1, remote.sharingCalls.size)
        assertEquals(1, remote.groupSnapshotReads)
    }

    @Test fun confirmedSharingAppliesAllIdentitiesAndChangedModeRejectsOldReview() {
        val (initial, remote) = prepareCaseInsensitiveSync(emptyMap())
        val set = configuredSharing(initial, remote, granted = false)
        val review = runBlocking { repository.reviewSharing(set, "reviewed-group") }
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val originalSaved = JSONArray(prefs.getString("sets", null)!!).getJSONObject(0).toString()
        fun saveFixture(changed: SyncSet) {
            val saved = JSONObject(originalSaved).put("id", changed.id).put("name", changed.name)
                .put("tree_uri", changed.treeUri).put("group_ids", JSONArray(changed.groupIds.toList()))
                .put("account_id", changed.accountId).put("mode", changed.mode.wireName)
                .put("enabled", changed.enabled).put("resource_creation_pending", changed.resourceCreationPending)
                .put("last_sync_ms", changed.lastSyncMs).put("last_conflict_count", changed.lastConflictCount)
                .put("last_conflict_ms", changed.lastConflictMs)
            assertTrue(prefs.edit().putString("sets", JSONArray().put(saved).toString()).commit())
            assertEquals(changed, repository.sets().single())
        }
        val otherId = "b".repeat(32)
        val otherAccount = "ef".repeat(32)
        val otherGroup = "cd".repeat(32)
        assertNotEquals(set.id, otherId)
        assertNotEquals(set.accountId, otherAccount)
        assertFalse(otherGroup in set.groupIds)
        // Every configuration field remains part of review and application currentness.
        val changedConfigurations = listOf(
            set.copy(id = otherId), set.copy(name = "Changed folder"),
            set.copy(treeUri = DocumentsContract.buildTreeDocumentUri("test.documents", "other-root").toString()),
            set.copy(accountId = otherAccount), set.copy(groupIds = set.groupIds + otherGroup),
            set.copy(enabled = !set.enabled), set.copy(mode = SyncMode.ReceiveOnly),
            set.copy(resourceCreationPending = !set.resourceCreationPending),
        )
        val snapshotReads = remote.groupSnapshotReads
        for (changed in changedConfigurations) {
            saveFixture(changed)
            assertThrows(IllegalStateException::class.java) { runBlocking { repository.reviewSharing(set, "reviewed-group") } }
            assertThrows(IllegalStateException::class.java) { runBlocking { repository.applySharing(review) } }
            assertTrue(remote.sharingCalls.isEmpty())
        }
        saveFixture(set)
        assertEquals(snapshotReads, remote.groupSnapshotReads)
        for (changed in listOf(review.copy(appId = "other.app"),
            review.copy(accountGeneration = 123L), review.copy(providerGeneration = "different-provider"))) {
            assertThrows(IllegalStateException::class.java) { runBlocking { repository.applySharing(changed) } }
        }
        val originalProvider = remote.providerGeneration
        remote.providerGeneration = "replacement-provider"
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.applySharing(review) } }
        remote.providerGeneration = originalProvider
        val changedKey = "ab".repeat(32)
        assertNotEquals(review.bundle.first().publicKey, changedKey)
        val changedBundle = review.bundle.mapIndexed { index, identity ->
            if (index == 0) identity.copy(publicKey = changedKey) else identity
        }
        assertThrows(IllegalStateException::class.java) {
            runBlocking { repository.applySharing(review.copy(bundle = changedBundle)) }
        }
        assertTrue(remote.sharingCalls.isEmpty())
        // Exercise each reporting field independently through the real repository gate.
        val reportingOnly = listOf(
            "lastSyncMs" to set.copy(lastSyncMs = 123L),
            "lastConflictCount" to set.copy(lastConflictCount = 2),
            "lastConflictMs" to set.copy(lastConflictMs = 456L),
        )
        val reportingFailures = mutableListOf<String>()
        for ((field, changed) in reportingOnly) {
            saveFixture(changed)
            runCatching { runBlocking { repository.reviewSharing(set, "reviewed-group") } }
                .onFailure { reportingFailures += "$field: ${it.message}" }
            assertEquals(changed, repository.sets().single())
            assertTrue(remote.sharingCalls.isEmpty())
        }
        assertTrue("Reporting-only review changes refused: $reportingFailures", reportingFailures.isEmpty())
        val completed = set.copy(lastSyncMs = 123L, lastConflictCount = 2, lastConflictMs = 456L)
        saveFixture(completed)
        runBlocking { repository.applySharing(review) }
        assertEquals(completed, repository.sets().single())
        assertEquals(1, remote.sharingCalls.size)
        assertEquals(3, remote.sharingGroup!!.getJSONArray("resources").length())
        val sent = remote.sharingCalls.single().getJSONArray("resources")
        assertEquals(syncResourceKinds(set.id).keys, (0 until sent.length()).map {
            val resource = sent.getJSONObject(it)
            assertEquals(sha256(resource.getString("resource_id").toByteArray()), resource.getString("expected_public_key"))
            resource.getString("resource_id")
        }.toSet())
        runBlocking { repository.setMode(completed, SyncMode.ReceiveOnly) }
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.applySharing(review) } }
        assertEquals(1, remote.sharingCalls.size)
        assertEquals(0, remote.fileWrites)
    }

    private fun privateFolderWithRemoteGroup(set: SyncSet, remote: FakeSyncProvider): SyncSet {
        configuredSharing(set, remote, granted = false)
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val saved = JSONArray(prefs.getString("sets", null)!!)
        saved.getJSONObject(0).put("group_ids", JSONArray())
        assertTrue(prefs.edit().putString("sets", saved.toString()).commit())
        return repository.sets().single()
    }

    @Test fun privateFolderGroupGrantIsVisibleAfterReopenWithoutChangingSyncRequirements() {
        val (initial, remote) = prepareCaseInsensitiveSync(emptyMap())
        val set = privateFolderWithRemoteGroup(initial, remote)
        val mutations = provider.mutationCounts()
        val before = runBlocking { repository.discoverSharing() }
        assertEquals(0, sharedFolderResourceCount(set, before.groups.single()))
        val review = runBlocking { repository.reviewGroupSharing(set, "reviewed-group", false) }
        runBlocking { repository.applySharing(review) }
        val reopened = SyncRepository(context)
        val after = runBlocking { reopened.discoverSharing() }
        assertEquals(3, sharedFolderResourceCount(set, after.groups.single()))
        assertTrue(reopened.sets().single().groupIds.isEmpty())
        assertEquals(set, reopened.sets().single())
        assertEquals(mutations, provider.mutationCounts())
        assertEquals(0, remote.fileWrites)
        assertEquals(1, remote.sharingCalls.size)
    }

    @Test fun activeUnshareRemovesOnlyFolderBundleAndLeavesOtherResourceAndMembers() {
        val (initial, remote) = prepareCaseInsensitiveSync(emptyMap())
        val set = privateFolderWithRemoteGroup(initial, remote)
        val group = checkNotNull(remote.sharingGroup)
        group.getJSONArray("resources").put(JSONObject().put("app_id", "other.app").put("resource_id", "keep"))
        val members = group.getJSONArray("members").toString()
        runBlocking { repository.applySharing(repository.reviewGroupSharing(set, "reviewed-group", false)) }
        assertEquals(4, group.getJSONArray("resources").length())
        val receiveOnly = runBlocking { repository.setMode(set, SyncMode.ReceiveOnly) }
        runBlocking { repository.applySharing(repository.reviewGroupSharing(receiveOnly, "reviewed-group", true)) }
        assertEquals("unshare_resources_if_current", remote.sharingCalls.last().getString("operation"))
        assertEquals(3, remote.sharingCalls.last().getJSONArray("resources").length())
        assertEquals(1, group.getJSONArray("resources").length())
        assertEquals("other.app", group.getJSONArray("resources").getJSONObject(0).getString("app_id"))
        assertEquals(members, group.getJSONArray("members").toString())
        assertEquals(0, sharedFolderResourceCount(receiveOnly, runBlocking { repository.discoverSharing() }.groups.single()))
        assertEquals(receiveOnly, repository.sets().single())
    }

    @Test fun unknownActiveGrantClearsProjectionAndReopenedRefreshReadsWithoutReplay() {
        admitOwnedForegroundProvider()
        val (initial, remote) = prepareCaseInsensitiveSync(emptyMap())
        val set = privateFolderWithRemoteGroup(initial, remote)
        val admission = SyncAccountAdmission(TEST_SYNC_ACCOUNT, null, TEST_SYNC_PROVIDER_GENERATION)
        val backend = RepositorySyncForegroundBackend(context)
        runBlocking { backend.execute(SyncForegroundAction.RefreshSharing, admission) }
        assertTrue(backend.snapshot().sharingProjectionAvailable)
        runBlocking { backend.execute(SyncForegroundAction.ReviewGroupSharing(set, "reviewed-group", false), admission) }
        val review = checkNotNull(backend.snapshot().sharingReview)
        remote.failAfterSharingApplied = true
        assertThrows(IllegalStateException::class.java) {
            runBlocking { backend.execute(SyncForegroundAction.ApplySharing(review), admission) }
        }
        assertFalse(backend.snapshot().sharingProjectionAvailable)
        assertTrue(backend.snapshot().groups.isEmpty())
        assertNull(backend.snapshot().sharingReview)
        assertThrows(IllegalStateException::class.java) {
            runBlocking { backend.execute(SyncForegroundAction.ApplySharing(review), admission) }
        }
        val reopened = RepositorySyncForegroundBackend(context)
        runBlocking { reopened.execute(SyncForegroundAction.RefreshSharing, admission) }
        assertTrue(reopened.snapshot().sharingProjectionAvailable)
        assertEquals(3, sharedFolderResourceCount(set, reopened.snapshot().groups.single()))
        assertEquals(1, remote.sharingCalls.size)
        assertEquals(set, repository.sets().single())
        assertEquals(0, remote.fileWrites)
    }

    private fun renameVisible(oldName: String, newName: String) {
        val document = runBlocking { repository.scanTree(tree) }.single { it.path == oldName }
        assertNotNull(DocumentsContract.renameDocument(context.contentResolver, document.uri, newName))
        assertEquals(listOf(newName), visiblePaths())
    }

    private fun prepareInitialReadBatch(): Pair<SyncSet, SyncSet> {
        val blocked = SyncSet("a".repeat(32), "Unavailable folder", tree.toString(), emptySet(), accountId = TEST_SYNC_ACCOUNT)
        val healthy = SyncSet("b".repeat(32), "Healthy folder",
            DocumentsContract.buildTreeDocumentUri("test.documents", "other-root").toString(), emptySet(), accountId = TEST_SYNC_ACCOUNT)
        val saved = JSONArray(listOf(blocked, healthy).map { set ->
            JSONObject().put("id", set.id).put("name", set.name).put("tree_uri", set.treeUri)
                .put("group_ids", JSONArray()).put("last_sync_ms", 0).put("account_id", TEST_SYNC_ACCOUNT)
        })
        assertTrue(context.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().putString("sets", saved.toString()).commit())
        provider.scanFailureParent = "root"
        provider.scanFailureBoundary = "query"
        return blocked to healthy
    }

    private fun installBatchEndpoint(): EmptySyncEndpoint = EmptySyncEndpoint().also { endpoint ->
        endpoint.attachInfo(context, ProviderInfo().apply { authority = ProviderAccess.AUTHORITY; exported = true })
        ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, endpoint)
    }

    @Test fun initialRevokedFolderReadDoesNotStarveLaterFolderAndCanRetry() {
        for (boundary in listOf("query", "query-null", "open-null")) {
            prepareProvider()
            val (blocked, healthy) = prepareInitialReadBatch()
            val healthyBytes = "healthy folder payload".toByteArray()
            provider.add("healthy.txt", healthyBytes, parent = "other-root")
            val endpoint = installBatchEndpoint()
            provider.scanFailure = SecurityException("Grant revoked")
            provider.scanFailureBoundary = boundary
            val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.syncAll() } }
            assertTrue(failure.message.orEmpty().startsWith("Completed sync for 1 folder."))
            assertTrue(failure.message.orEmpty().contains("Space ID: ${blocked.id}"))
            assertTrue(failure.message.orEmpty().contains("could not be read"))
            val expectedContext = if (boundary == "open-null") "Cannot open document 'original.txt'"
                else "Cannot enumerate folder '.'"
            assertTrue(failure.message.orEmpty().contains(expectedContext))
            val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val after = repository.sets().associateBy { it.id }
            assertEquals(0L, after.getValue(blocked.id).lastSyncMs)
            assertTrue(after.getValue(healthy.id).lastSyncMs > 0)
            assertFalse(prefs.contains("manifest.${blocked.id}"))
            assertTrue(prefs.contains("manifest.${healthy.id}"))
            assertEquals(sha256(healthyBytes), savedManifest(healthy).getValue("healthy.txt").hash)
            assertArrayEquals(healthyBytes, endpoint.uploads.single())
            assertEquals("healthy.txt", endpoint.records.single().first)
            assertEquals(sha256(healthyBytes), endpoint.records.single().second.hash)
            assertArrayEquals(healthyBytes, provider.bytes("healthy.txt"))
            assertEquals(failure.message, repository.lastError())
            assertArrayEquals(original, provider.bytes("original.txt"))
            assertEquals(listOf(0, 0, 0, 0), provider.mutationCounts())
            provider.scanFailureBoundary = null
            runBlocking { repository.syncAll() }
            assertTrue(repository.sets().all { it.lastSyncMs > 0 })
            assertNull(repository.lastError())
        }
    }

    @Test fun retiredRemoteFolderDoesNotStarveLaterFolderAndRetrySettlesItsNotice() {
        val retiredMessage = "resource is not owned by or currently shared with this account"
        for (rejectedOperation in listOf("kv_get_snapshot_range", "log_read")) {
            prepareProvider()
            val (retired, healthy) = prepareInitialReadBatch()
            provider.scanFailureBoundary = null
            val healthyBytes = "healthy folder after ordinary unshare".toByteArray()
            provider.add("healthy.txt", healthyBytes, parent = "other-root")
            val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val originalManifest = manifestJson(mapOf("original.txt" to entry(original))).toString()
            assertTrue(prefs.edit().putString("manifest.${retired.id}", originalManifest).commit())
            val endpoint = installBatchEndpoint()
            val rejectedResource = "sync/${retired.id}/" +
                if (rejectedOperation == "kv_get_snapshot_range") "manifest" else "entries"
            endpoint.requestFailure = { request ->
                if (request.optString("operation") == rejectedOperation &&
                    request.optString("resource_id") == rejectedResource) "permission_denied" to retiredMessage
                else null
            }

            val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.syncAll() } }
            val notice = FolderSyncNotice.parse(prefs.getString(FOLDER_SYNC_NOTICE_KEY, null)!!)
            assertEquals(1, notice.completed ?: -1)
            assertEquals(listOf(retired.id), notice.issues.map { it.setId })
            assertEquals("remote_unavailable", notice.issues.single().kind)
            assertTrue(notice.text().contains("local files are kept"))
            assertEquals(notice.text(), failure.message)
            assertEquals(failure.message, repository.lastError())
            val after = repository.sets().associateBy { it.id }
            assertEquals(retired, after.getValue(retired.id))
            assertEquals(originalManifest, prefs.getString("manifest.${retired.id}", null))
            assertArrayEquals(original, provider.bytes("original.txt"))
            assertTrue(after.getValue(healthy.id).lastSyncMs > 0)
            assertEquals(sha256(healthyBytes), savedManifest(healthy).getValue("healthy.txt").hash)
            assertArrayEquals(healthyBytes, endpoint.uploads.single())
            assertEquals("healthy.txt", endpoint.records.single().first)
            assertFalse(endpoint.requests.any { request ->
                request.optString("operation") in listOf("file_put", "log_append") &&
                    request.optString("resource_id").startsWith("sync/${retired.id}/")
            })
            assertEquals(listOf(0, 0, 0, 0), provider.mutationCounts())
            assertFalse(repository.busy.value)

            // Restoring the normal share permits an explicit retry of this exact folder.
            endpoint.requestFailure = null
            runBlocking { repository.sync(retired) }
            assertFalse(prefs.contains(FOLDER_SYNC_NOTICE_KEY))
            assertNull(repository.lastError())
            assertTrue(repository.sets().all { it.lastSyncMs > 0 })
            assertArrayEquals(original, provider.bytes("original.txt"))
            assertArrayEquals(healthyBytes, provider.bytes("healthy.txt"))
        }
    }

    @Test fun unrelatedAndLaterProviderRejectionsStillAbortBeforeLaterFolder() {
        val retiredMessage = "resource is not owned by or currently shared with this account"
        val cases = listOf(
            Triple("permission_denied", "Application access is denied", "kv_get_snapshot_range"),
            Triple("account_changed", retiredMessage, "kv_get_snapshot_range"),
            Triple("permission_denied", retiredMessage, "get_resource_access"),
            Triple("permission_denied", retiredMessage, "file_put"),
            Triple("permission_denied", retiredMessage, "log_append"),
        )
        for ((code, message, rejectedOperation) in cases) {
            prepareProvider()
            val (first, healthy) = prepareInitialReadBatch()
            provider.scanFailureBoundary = null
            val healthyBytes = "unattempted healthy folder".toByteArray()
            provider.add("healthy.txt", healthyBytes, parent = "other-root")
            val endpoint = installBatchEndpoint()
            endpoint.requestFailure = { request ->
                val resource = request.optString(if (rejectedOperation == "register_resource") "id" else "resource_id")
                if (request.optString("operation") == rejectedOperation && resource.startsWith("sync/${first.id}/"))
                    code to message else null
            }
            val failure = assertThrows(CenteralRequestRejected::class.java) { runBlocking { repository.syncAll() } }
            assertEquals(code, failure.code)
            assertEquals(message, failure.message)
            assertEquals(rejectedOperation, failure.operation)
            assertEquals(when (rejectedOperation) {
                "kv_get_snapshot_range" -> "sync/${first.id}/manifest"
                "file_put", "get_resource_access" -> "sync/${first.id}/files"
                else -> "sync/${first.id}/entries"
            }, failure.resourceId)
            val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            assertFalse(prefs.contains(FOLDER_SYNC_NOTICE_KEY))
            assertFalse(prefs.contains("manifest.${healthy.id}"))
            assertTrue(repository.sets().all { it.lastSyncMs == 0L })
            assertFalse(endpoint.requests.any { it.optString("resource_id").startsWith("sync/${healthy.id}/") })
            assertEquals(message, repository.lastError())
            assertArrayEquals(original, provider.bytes("original.txt"))
            assertArrayEquals(healthyBytes, provider.bytes("healthy.txt"))
            assertFalse(repository.busy.value)
        }
    }

    @Test fun removedLastUnreadableFolderSettlesOnlyItsOwnedNotice() {
        for (replacement in listOf("none", "unrelated", "identical")) {
            prepareProvider()
            val (blocked, healthy) = prepareInitialReadBatch()
            val endpoint = installBatchEndpoint()
            runBlocking { repository.remove(healthy.id) }
            provider.scanFailure = IOException() // Even a missing provider message retains visible context.
            val failure = assertThrows(IOException::class.java) { runBlocking { repository.sync(blocked) } }
            val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            assertEquals(failure.message, repository.lastError())
            assertTrue(prefs.contains(FOLDER_SYNC_NOTICE_KEY))
            assertNull(prefs.getString("last_error", null))
            val rawReplacement = when (replacement) {
                "none" -> null
                "identical" -> failure.message!!
                else -> "Unrelated recovery failure"
            }
            val interleaved = FailingPreferences(prefs)
            interleaved.beforeNoticeSettlement = {
                rawReplacement?.let { assertTrue(prefs.edit().putString("last_error", it).commit()) }
            }
            repository = retryRepository(interleaved)
            runBlocking { repository.remove(blocked.id) }
            assertFalse(prefs.contains(FOLDER_SYNC_NOTICE_KEY))
            assertTrue(repository.sets().isEmpty())
            runBlocking { ProviderAccess.discoverThenSync({ repository.discover() }, { repository.syncAll() }) }
            assertEquals(rawReplacement, prefs.getString("last_error", null))
            assertEquals(rawReplacement, repository.lastError())
            assertTrue(endpoint.records.isEmpty())
            assertArrayEquals(original, provider.bytes("original.txt"))
        }
    }

    @Test fun failedSingleFolderRetryAndSuccessPreserveOtherFolderNotice() {
        val (first, second) = prepareInitialReadBatch()
        installBatchEndpoint()
        provider.nullEnumeration = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.syncAll() } }
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val retryFailure = assertThrows(IOException::class.java) { runBlocking { repository.sync(first) } }
        assertEquals(retryFailure.message, repository.lastError())
        assertEquals(setOf(first.id, second.id), FolderSyncNotice.parse(prefs.getString(FOLDER_SYNC_NOTICE_KEY, null)!!)
            .issues.map { it.setId }.toSet())
        provider.nullEnumeration = false
        provider.scanFailureBoundary = null
        runBlocking { repository.sync(first) }
        assertEquals(listOf(second.id), FolderSyncNotice.parse(prefs.getString(FOLDER_SYNC_NOTICE_KEY, null)!!)
            .issues.map { it.setId })
        assertNotNull(repository.lastError())
        runBlocking { repository.sync(second) }
        assertFalse(prefs.contains(FOLDER_SYNC_NOTICE_KEY))
        assertNull(repository.lastError())
    }

    @Test fun removingOneFailedFolderPreservesRemainingFolderNotice() {
        val (first, second) = prepareInitialReadBatch()
        installBatchEndpoint()
        provider.nullEnumeration = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.syncAll() } }
        runBlocking { repository.remove(first.id) }
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val notice = FolderSyncNotice.parse(prefs.getString(FOLDER_SYNC_NOTICE_KEY, null)!!)
        assertEquals(listOf(second.id), notice.issues.map { it.setId })
        assertFalse(repository.lastError()!!.contains(first.id))
        assertTrue(repository.lastError()!!.contains(second.id))
        runBlocking { repository.remove(second.id); repository.syncAll() }
        assertFalse(prefs.contains(FOLDER_SYNC_NOTICE_KEY))
        assertNull(repository.lastError())
    }

    @Test fun removingAccountSkippedFoldersSettlesOnlyTheirNotice() {
        val (unconfirmed, foreign) = prepareInitialReadBatch()
        installBatchEndpoint()
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val saved = JSONArray(prefs.getString("sets", null))
        saved.getJSONObject(0).remove("account_id")
        saved.getJSONObject(1).put("account_id", TEST_OTHER_ACCOUNT)
        assertTrue(prefs.edit().putString("sets", saved.toString()).commit())
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.syncAll() } }
        assertEquals(setOf("account_required", "other_account"),
            FolderSyncNotice.parse(prefs.getString(FOLDER_SYNC_NOTICE_KEY, null)!!).issues.map { it.kind }.toSet())
        runBlocking { repository.remove(unconfirmed.id) }
        assertFalse(repository.lastError()!!.contains(unconfirmed.id))
        assertTrue(repository.lastError()!!.contains(foreign.id))
        runBlocking { repository.remove(foreign.id); repository.syncAll() }
        assertNull(repository.lastError())
    }

    @Test fun failedRemovalRestoresExactScopedNoticeAndUnrelatedError() {
        val (blocked, healthy) = prepareInitialReadBatch()
        installBatchEndpoint()
        runBlocking { repository.remove(healthy.id) }
        provider.nullEnumeration = true
        assertThrows(IOException::class.java) { runBlocking { repository.sync(blocked) } }
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val beforeSets = prefs.getString("sets", null)
        val beforeNotice = prefs.getString(FOLDER_SYNC_NOTICE_KEY, null)
        assertTrue(prefs.edit().putString("last_error", "Unrelated recovery failure").commit())
        val failing = FailingPreferences(prefs)
        repository = retryRepository(failing)
        failing.failNext = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.remove(blocked.id) } }
        assertEquals(beforeSets, prefs.getString("sets", null))
        assertEquals(beforeNotice, prefs.getString(FOLDER_SYNC_NOTICE_KEY, null))
        assertEquals("Unrelated recovery failure", prefs.getString("last_error", null))
        assertTrue(prefs.contains(FOLDER_REMOVAL_ERROR_KEY))
        runBlocking { repository.remove(blocked.id); repository.syncAll() }
        assertFalse(prefs.contains(FOLDER_SYNC_NOTICE_KEY))
        assertFalse(prefs.contains(FOLDER_REMOVAL_ERROR_KEY))
        assertEquals("Unrelated recovery failure", repository.lastError())
    }

    @Test fun malformedFolderNoticeRemainsVisibleAndUnmodified() {
        for (raw in listOf("{", "{\"version\":2}", "{\"version\":1,\"completed\":0,\"issues\":[]}")) {
            prepareProvider()
            val (first, second) = prepareInitialReadBatch()
            installBatchEndpoint()
            val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            assertTrue(prefs.edit().putString(FOLDER_SYNC_NOTICE_KEY, raw).commit())
            assertTrue(repository.lastError()!!.contains("status is unavailable"))
            runBlocking { repository.remove(first.id); repository.remove(second.id); repository.syncAll() }
            assertEquals(raw, prefs.getString(FOLDER_SYNC_NOTICE_KEY, null))
            assertTrue(repository.lastError()!!.contains("status is unavailable"))
        }
    }

    @Test fun missingOriginWriteFailureIsRetryableWithoutConstructorFailureOrPublication() {
        val (first, second) = prepareInitialReadBatch()
        val endpoint = installBatchEndpoint()
        runBlocking { repository.remove(second.id) }
        provider.scanFailureBoundary = null
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertFalse(prefs.contains("origin"))
        val failing = FailingPreferences(prefs)
        failing.failNext = true
        repository = retryRepository(failing)
        val recreated = retryRepository(failing)
        assertTrue(failing.failNext) // Neither constructor attempted durable initialization.
        assertTrue(repository.lastErrors().isEmpty())
        val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(first) } }
        assertEquals("Cannot save device identity", failure.message)
        assertEquals(failure.message, repository.lastError())
        assertFalse(prefs.contains("origin")) // Failed commit updated memory; rollback must undo it.
        assertTrue(endpoint.operations.all { it == "get_identity" })
        assertTrue(endpoint.records.isEmpty())
        assertTrue(endpoint.uploads.isEmpty())
        assertFalse(prefs.contains("manifest.${first.id}"))
        runBlocking { repository.sync(first) }
        val durableOrigin = prefs.getString("origin", null)!!
        assertTrue(endpoint.records.isNotEmpty())
        assertTrue(endpoint.records.all { it.second.origin == durableOrigin })
        val recreatedPayload = "another payload".toByteArray()
        provider.add("after-recreation.txt", recreatedPayload)
        runBlocking { recreated.sync(recreated.sets().single()) }
        assertEquals(durableOrigin, prefs.getString("origin", null))
        val recreatedEntry = endpoint.records.single { it.first == "after-recreation.txt" }.second
        assertEquals(durableOrigin, recreatedEntry.origin)
        assertEquals(sha256(recreatedPayload), recreatedEntry.hash)
        assertTrue(endpoint.records.all { it.second.origin == durableOrigin })
        assertEquals(2, failing.originWrites) // One rejected write, then one accepted write; no per-instance ID.
        assertNull(recreated.lastError())
    }

    @Test fun initialFolderReadCancellationStillAbortsBatch() {
        for (cancelled in listOf(CancellationException("Cancelled"), android.os.OperationCanceledException("Cancelled"))) {
            prepareProvider()
            val (blocked, healthy) = prepareInitialReadBatch()
            installBatchEndpoint()
            provider.scanFailure = cancelled
            assertThrows(CancellationException::class.java) { runBlocking { repository.syncAll() } }
            assertTrue(repository.sets().all { it.lastSyncMs == 0L })
            val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            assertFalse(prefs.contains("manifest.${blocked.id}"))
            assertFalse(prefs.contains("manifest.${healthy.id}"))
            assertNull(repository.lastError())
        }
    }

    @Test fun providerReadFailureStillAbortsBeforeLaterFolder() {
        val (_, healthy) = prepareInitialReadBatch()
        provider.scanFailure = SecurityException("Grant revoked")
        val endpoint = installBatchEndpoint()
        val globalFailure = IOException("Provider unavailable")
        endpoint.beforeOperation = { operation -> if (operation == "log_read") throw globalFailure }
        val failure = assertThrows(IOException::class.java) { runBlocking { repository.syncAll() } }
        assertEquals(IOException::class.java, failure.javaClass)
        assertEquals(globalFailure.message, failure.message)
        assertEquals(1, endpoint.operations.count { it == "register_app" })
        assertTrue(repository.sets().all { it.lastSyncMs == 0L })
        assertFalse(context.getSharedPreferences("sync", Context.MODE_PRIVATE).contains("manifest.${healthy.id}"))
        assertEquals(globalFailure.message, repository.lastError())
    }

    @Test fun mixedAccountAndLegacyFoldersDoNotBlockCurrentAccountSyncInEitherOrder() {
        for (currentFirst in listOf(false, true)) {
            prepareProvider()
            val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val current = SyncSet("a".repeat(32), "Current folder", tree.toString(), emptySet(),
                accountId = TEST_SYNC_ACCOUNT, lastConflictCount = 2, lastConflictMs = 100)
            val foreign = SyncSet("b".repeat(32), "Other account folder",
                DocumentsContract.buildTreeDocumentUri("test.documents", "foreign-root").toString(), emptySet(),
                accountId = TEST_OTHER_ACCOUNT, lastConflictCount = 3, lastConflictMs = 200)
            val legacy = SyncSet("c".repeat(32), "Unconfirmed folder",
                DocumentsContract.buildTreeDocumentUri("test.documents", "legacy-root").toString(), emptySet(),
                lastConflictCount = 4, lastConflictMs = 300)
            val ordered = if (currentFirst) listOf(current, foreign, legacy) else listOf(legacy, foreign, current)
            val saved = JSONArray(ordered.map { set ->
                JSONObject().put("id", set.id).put("name", set.name).put("tree_uri", set.treeUri)
                    .put("group_ids", JSONArray()).put("last_sync_ms", 0)
                    .put("last_conflict_count", set.lastConflictCount).put("last_conflict_ms", set.lastConflictMs).apply {
                        set.accountId?.let { put("account_id", it) }
                    }
            })
            assertTrue(prefs.edit().putString("sets", saved.toString()).commit())
            val remote = FakeSyncProvider()
            remote.attachInfo(context, ProviderInfo().apply { authority = ProviderAccess.AUTHORITY; exported = true })
            ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, remote)
            val held = ordered.associate { Uri.parse(it.treeUri) to 3 }
            val released = mutableListOf<Uri>()
            val grants = object : FolderGrantAccess {
                override fun persisted() = held.toList()
                override fun take(uri: Uri, modes: Int) = error("Existing attachments must retain their grants")
                override fun release(uri: Uri, modes: Int) { released += uri }
            }
            repository = SyncRepository(context, grants)
            val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.syncAll() } }
            assertTrue(failure.message.orEmpty().startsWith("Completed sync for 1 folder."))
            assertTrue(failure.message.orEmpty().contains("Space ID: ${legacy.id}"))
            assertTrue(failure.message.orEmpty().contains("Confirm account"))
            assertTrue(failure.message.orEmpty().contains("Space ID: ${foreign.id}"))
            assertTrue(failure.message.orEmpty().contains(TEST_OTHER_ACCOUNT))
            assertEquals(failure.message, repository.lastError())
            val after = repository.sets().associateBy { it.id }
            assertTrue(after.getValue(current.id).lastSyncMs > 0)
            assertEquals(current.copy(lastSyncMs = after.getValue(current.id).lastSyncMs), after.getValue(current.id))
            assertEquals(foreign, after.getValue(foreign.id))
            assertEquals(legacy, after.getValue(legacy.id))
            assertEquals(setOf("original.txt"), savedManifest(current).keys)
            assertEquals(sha256(original), remote.reduced().getValue("original.txt").hash)
            assertTrue(remote.registeredResources.isEmpty())
            assertEquals(listOf("sync/${current.id}/files", "sync/${current.id}/manifest", "sync/${current.id}/entries"), remote.accessedResources)
            assertFalse(prefs.contains("manifest.${foreign.id}")); assertFalse(prefs.contains("manifest.${legacy.id}"))
            assertArrayEquals(original, provider.bytes("original.txt"))
            assertEquals(listOf(0, 0, 0, 0), provider.mutationCounts())
            assertTrue(released.isEmpty())
            assertEquals(after, SyncRepository(context, grants).sets().associateBy { it.id })
            runBlocking { repository.confirmAccount(legacy, TEST_SYNC_ACCOUNT) }
            val confirmed = repository.sets().associateBy { it.id }
            assertEquals(legacy.copy(accountId = TEST_SYNC_ACCOUNT), confirmed.getValue(legacy.id))
            assertEquals(after.getValue(current.id), confirmed.getValue(current.id))
            assertEquals(foreign, confirmed.getValue(foreign.id))
            assertTrue(syncConflictHistory(confirmed.getValue(legacy.id), java.util.Locale.ROOT)!!
                .contains("4 conflicts resolved automatically."))
        }
    }

    @Config(sdk = [28, 35])
    @Test fun nullEnumerationFailsInsteadOfProducingAuthoritativeEmptyState() {
        provider.nullEnumeration = true
        val failure = assertThrows(IOException::class.java) { runBlocking { repository.scanTree(tree) } }
        assertEquals("Cannot enumerate folder '.'", failure.message)
        assertNull(failure.cause)
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(0, provider.deleteCalls)
    }

    @Config(sdk = [28, 35])
    @Test fun deepScanClosesListingsBeforeDescendingAndKeepsDepthFirstResults() {
        provider.remove("original.txt")
        val before = mutableListOf<String>()
        val after = mutableListOf<String>()
        val documentIds = mutableMapOf<String, String>()
        var parent = "root"
        var prefix = ""
        repeat(128) {
            documentIds["${prefix}before"] = provider.add("before", byteArrayOf(1), parent)
            before += "${prefix}before"
            val next = provider.addDirectory("d", parent)
            documentIds["${prefix}after"] = provider.add("after", byteArrayOf(2), parent)
            after += "${prefix}after"
            parent = next
            prefix += "d/"
        }
        val leaves = (0 until 4096).map { index ->
            documentIds["${prefix}leaf-$index"] = provider.add("leaf-$index", byteArrayOf(3), parent)
            "${prefix}leaf-$index"
        }
        val recoveryId = provider.add(".centeralsync-backup-owned", original, parent)
        val recovery = mutableListOf<Triple<String, String, Boolean>>()
        val scanned = runBlocking {
            repository.scanTree(tree) { id, name, directory -> recovery += Triple(id, name, directory) }
        }
        val expectedPaths = before + leaves + after.asReversed()
        assertEquals(expectedPaths.map { path ->
            path to DocumentsContract.buildDocumentUriUsingTree(tree, documentIds.getValue(path))
        }, scanned.map { it.path to it.uri })
        assertTrue(scanned.all { it.modifiedMs == 123L })
        assertEquals(scanned.size, scanned.map { it.uri }.toSet().size)
        assertEquals(listOf(Triple(recoveryId, ".centeralsync-backup-owned", false)), recovery)
        assertEquals(129, provider.queryCalls)
        assertEquals(provider.queryCalls, provider.childCursorCloses)
        assertEquals(0, provider.openChildCursors)
        assertEquals(listOf(0, 0, 0, 0), provider.mutationCounts())
        assertEquals("Traversal must not retain one provider cursor per ancestor", 1, provider.peakChildCursors)
    }

    @Config(sdk = [28, 35])
    @Test fun deepScanFailureClosesListingsAndCanRetryWithoutPartialResults() {
        provider.remove("original.txt")
        val outer = provider.addDirectory("outer")
        val inner = provider.addDirectory("inner", outer)
        provider.add("item", original, inner)
        provider.scanFailureParent = inner
        provider.scanFailureBoundary = "cursor"
        provider.scanFailure = IOException("Listing interrupted")
        assertThrows(IOException::class.java) { runBlocking { repository.scanTree(tree) } }
        assertEquals(0, provider.openChildCursors)
        assertEquals(provider.queryCalls, provider.childCursorCloses)
        provider.scanFailureBoundary = null
        assertEquals(listOf("outer/inner/item"), runBlocking { repository.scanTree(tree) }.map { it.path })
        assertEquals(0, provider.openChildCursors)
        assertArrayEquals(original, provider.bytes("item"))
    }

    @Config(sdk = [28, 35])
    @Test fun scanRejectsDuplicateFilePathsAcrossDifferentDirectoryDocuments() {
        provider.remove("original.txt")
        repeat(2) {
            val folder = provider.addDirectory("same")
            provider.add("item", original, folder)
        }
        val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.scanTree(tree) } }
        assertEquals("Folder contains duplicate document names", failure.message)
        assertEquals(0, provider.openChildCursors)
        assertEquals(provider.queryCalls, provider.childCursorCloses)
    }

    @Config(sdk = [28, 35])
    @Test fun scanKeepsCycleAndDepthBoundsWithoutRetainingCursors() {
        provider.remove("original.txt")
        val loop = provider.addDirectory("loop")
        provider.listedDocumentIds[loop] = "root"
        val cycle = assertThrows(IllegalStateException::class.java) { runBlocking { repository.scanTree(tree) } }
        assertEquals("Provider returned a cyclic or excessively deep folder", cycle.message)
        assertEquals(1, provider.queryCalls)
        assertEquals(0, provider.openChildCursors)
        provider.remove("loop")
        provider.listedDocumentIds.clear()
        var parent = "root"
        repeat(255) { parent = provider.addDirectory("d", parent) }
        provider.add("leaf", original, parent)
        assertEquals(listOf("d/".repeat(255) + "leaf"), runBlocking { repository.scanTree(tree) }.map { it.path })
        provider.addDirectory("too-deep", parent)
        val depth = assertThrows(IllegalStateException::class.java) { runBlocking { repository.scanTree(tree) } }
        assertEquals(cycle.message, depth.message)
        assertEquals(0, provider.openChildCursors)
        assertEquals(provider.queryCalls, provider.childCursorCloses)
        assertEquals(1, provider.peakChildCursors)
        assertArrayEquals(original, provider.bytes("leaf"))
    }

    @Config(sdk = [28, 35])
    @Test fun scanAccessFailuresKeepRelativeContextAndCauseAcrossRetry() {
        for ((boundary, message) in listOf(
            "query" to "Cannot enumerate folder 'nested'",
            "cursor" to "Cannot read folder listing 'nested'",
            "columns" to "Cannot read folder entry 'nested'",
            "mime" to "Cannot read folder entry 'nested/item.txt'",
            "modified" to "Cannot read folder entry 'nested/item.txt'",
            "status" to "Cannot read folder status 'nested'",
            "close" to "Cannot close folder listing 'nested'",
            "open" to "Cannot open document 'nested/item.txt'",
            "read" to "Cannot read document 'nested/item.txt'",
        )) {
            checkScanAccessFailure(boundary, message)
        }
    }

    @Config(sdk = [28, 35])
    @Test fun cancelledScanKeepsCancellationAndPriorErrorAcrossRetry() {
        for (boundary in listOf("query", "cursor", "columns", "mime", "modified", "status", "close", "open", "read")) {
            checkScanAccessFailure(boundary, null, CancellationException("Stop this scan"))
            checkScanAccessFailure(boundary, null,
                android.os.OperationCanceledException("content://private.documents/opaque /private/root"))
        }
        // The ordinary worker must propagate cancellation, not report success or replace the prior error.
        for (cancelled in listOf(CancellationException("Stop this scan"),
            android.os.OperationCanceledException("content://private.documents/opaque /private/root"))) {
            checkScanAccessFailure("query", null, cancelled, throughWorker = true)
        }
    }

    @Config(sdk = [28, 35])
    @Test fun unchangedFinalVerificationUsesLinearProviderRows() {
        val rows = mutableListOf<Int>()
        for (count in listOf(8, 32)) {
            prepareProvider()
            val prior = entry(original)
            val base = (0 until count).associate { "file-$it.txt" to prior }
            val (set, remote) = prepareRetrySync(base)
            base.forEach { (path, value) ->
                provider.add(path, original)
                remote.publish(path, value, original)
            }
            provider.queryCalls = 0
            provider.childRowsRead = 0
            assertEquals(SyncReport(), runBlocking { repository.sync(set) })
            rows += provider.childRowsRead
            assertTrue("Complete rows were observed", provider.childRowsRead >= count)
            assertTrue("Final verification must not relist every sibling per file",
                provider.childRowsRead <= count * 4)
            assertTrue("A flat folder needs a bounded number of listings", provider.queryCalls <= 4)
            assertEquals(base, savedManifest(set))
            assertEquals(base, remote.reduced())
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(0, remote.fileWrites)
            assertEquals(listOf(0, 0, 0, 0), provider.mutationCounts())
            base.keys.forEach { assertArrayEquals(original, provider.bytes(it)) }
        }
        assertTrue("Four times as many files must not approach quadratic provider rows", rows[1] <= rows[0] * 5)
    }

    @Config(sdk = [28, 35])
    @Test fun sameLengthEditsWithUnchangedProviderMtimeUploadDownloadAndSettle() {
        val localEdit = "updated bytes!".toByteArray()
        val remoteEdit = "remote update!".toByteArray()
        assertEquals(original.size, localEdit.size)
        assertEquals(original.size, remoteEdit.size)
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        remote.publish("a.txt", prior, original)
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        val baselineDocument = runBlocking { repository.scanTree(tree) }.single()
        assertEquals(prior.modifiedMs, baselineDocument.modifiedMs)
        assertEquals(prior.size, provider.bytesFile("a.txt").length())

        // This provider retains its reported mtime even when document bytes change.
        provider.bytesFile("a.txt").writeBytes(localEdit)
        assertEquals(baselineDocument, runBlocking { repository.scanTree(tree) }.single())
        assertEquals(prior.size, provider.bytesFile("a.txt").length())
        assertEquals(SyncReport(uploaded = 1), runBlocking { repository.sync(set) })
        val uploaded = remote.reduced().getValue("a.txt")
        assertEquals(sha256(localEdit), uploaded.hash)
        assertEquals(prior.size, uploaded.size)
        assertArrayEquals(localEdit, provider.bytes("a.txt"))
        assertArrayEquals(localEdit, remote.bytes("a.txt", uploaded))
        assertEquals(mapOf("a.txt" to uploaded), savedManifest(set))
        assertEquals(listOf("a.txt"), remote.appendedPaths)

        val next = entry(remoteEdit).copy(modifiedMs = uploaded.modifiedMs + 1)
        remote.publish("a.txt", next, remoteEdit)
        assertEquals(SyncReport(downloaded = 1), runBlocking { repository.sync(set) })
        assertArrayEquals(remoteEdit, provider.bytes("a.txt"))
        assertArrayEquals(remoteEdit, remote.bytes("a.txt", next))
        assertEquals(prior.size, provider.bytesFile("a.txt").length())
        assertEquals(baselineDocument.modifiedMs,
            runBlocking { repository.scanTree(tree) }.single { it.path == "a.txt" }.modifiedMs)
        assertEquals(mapOf("a.txt" to next), savedManifest(set))
        assertEquals(savedManifest(set), remote.reduced())

        val mutations = provider.mutationCounts()
        val fileWrites = remote.fileWrites
        val appendedPaths = remote.appendedPaths.toList()
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        assertEquals(mutations, provider.mutationCounts())
        assertEquals(fileWrites, remote.fileWrites)
        assertEquals(appendedPaths, remote.appendedPaths)
        assertArrayEquals(remoteEdit, provider.bytes("a.txt"))
        assertArrayEquals(remoteEdit, remote.bytes("a.txt", next))
        assertEquals(mapOf("a.txt" to next), savedManifest(set))
        assertEquals(savedManifest(set), remote.reduced())
    }

    @Test fun finalFingerprintOwnerRetirementRejectsCheckpointAndFreshOwnerRetries() {
        val prior = entry(original)
        val base = mapOf("a.txt" to prior)
        val (set, remote) = prepareRetrySync(base)
        val documentId = provider.add("a.txt", original)
        remote.publish("a.txt", prior, original)
        val document = DocumentsContract.buildDocumentUriUsingTree(tree, documentId)
        val file = provider.bytesFile("a.txt")
        val opens = AtomicInteger()
        val oldGeneration = remote.providerGeneration
        val nextGeneration = "$oldGeneration-replacement"
        var acceptedAtRetirement = -1
        val savedSets = context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("sets", null)
        val mutations = provider.mutationCounts()
        shadowOf(context.contentResolver).registerInputStreamSupplier(document) {
            if (opens.incrementAndGet() == 2) {
                // Real bytes have passed the initial scan. Retire the bound owner
                // during final fingerprinting, after the first post-scan check.
                acceptedAtRetirement = remote.acceptedOwnerRequests
                remote.providerGeneration = nextGeneration
            }
            file.inputStream()
        }
        try {
            val failure = assertThrows(CenteralRequestRejected::class.java) {
                runBlocking { repository.sync(set) }
            }
            assertEquals("provider_changed", failure.code)
            assertEquals("get_identity", failure.operation)
        } finally {
            shadowOf(context.contentResolver).registerInputStreamSupplier(document) { file.inputStream() }
        }
        assertEquals(2, opens.get())
        assertTrue(acceptedAtRetirement > 0)
        assertEquals(acceptedAtRetirement, remote.acceptedOwnerRequests)
        assertEquals(listOf("get_identity" to oldGeneration), remote.rejectedOwnerRequests)
        assertEquals(listOf(oldGeneration), remote.capturedGenerations)
        assertEquals(base, savedManifest(set))
        assertNull(finishingManifest(set))
        assertEquals(savedSets, context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("sets", null))
        assertEquals(0L, repository.sets().single().lastSyncMs)
        assertEquals(mutations, provider.mutationCounts())
        assertArrayEquals(original, provider.bytes("a.txt"))
        assertEquals(base, remote.reduced())
        assertEquals(0, remote.fileWrites)
        assertTrue(remote.appendedPaths.isEmpty())
        assertFalse(repository.busy.value)
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())

        assertEquals(SyncLocalResultView.NotRecorded, repository.localResults().getValue(set.id))

        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        assertEquals(listOf(oldGeneration, nextGeneration), remote.capturedGenerations)
        assertEquals(listOf("get_identity" to oldGeneration), remote.rejectedOwnerRequests)
        assertTrue(repository.sets().single().lastSyncMs > 0)
        assertEquals(base, savedManifest(set))
        assertNull(finishingManifest(set))
        assertEquals(mutations, provider.mutationCounts())
        assertArrayEquals(original, provider.bytes("a.txt"))
        assertEquals(base, remote.reduced())
        assertEquals(0, remote.fileWrites)
        assertTrue(remote.appendedPaths.isEmpty())
        assertFalse(repository.busy.value)
        val result = SyncRepository(context).localResults().getValue(set.id) as SyncLocalResultView.Recorded
        assertEquals(nextGeneration, result.result.providerGeneration)
        assertEquals(0, result.result.outgoingChanges)
        assertEquals(0, result.result.incomingChanges)
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())
    }

    @Test fun finalVerificationRejectsLateBindingsChangesAndIncompleteListings() {
        for (kind in listOf("file-rebind", "ancestor-rebind", "duplicate-ancestor", "duplicate-file",
                "changed", "missing", "loading", "late-error")) {
            prepareProvider()
            val prior = entry(original)
            val base = mapOf("shared/a.txt" to prior, "shared/b.txt" to prior)
            val (set, remote) = prepareRetrySync(base)
            base.forEach { (path, value) -> remote.publish(path, value, original) }
            val parentId = provider.addDirectory("shared")
            val firstId = provider.add("a.txt", original, parentId)
            val secondId = provider.add("b.txt", original, parentId)
            val firstFile = provider.bytesFile("a.txt")
            val secondFile = provider.bytesFile("b.txt")
            val firstUri = DocumentsContract.buildDocumentUriUsingTree(tree, firstId)
            val secondUri = DocumentsContract.buildDocumentUriUsingTree(tree, secondId)
            val parentUri = DocumentsContract.buildDocumentUriUsingTree(tree, parentId)
            val opens = AtomicInteger()
            var duplicateId: String? = null
            var expectedMutations = provider.mutationCounts()
            shadowOf(context.contentResolver).registerInputStreamSupplier(firstUri) {
                if (opens.incrementAndGet() == 2) {
                    // The initial scan and first final listing have completed. A
                    // cached URI must not authorize a rebound path's checkpoint.
                    when (kind) {
                        "file-rebind" -> {
                            assertNotNull(DocumentsContract.renameDocument(context.contentResolver, secondUri, "kept-b.txt"))
                            provider.add("b.txt", original, parentId)
                        }
                        "ancestor-rebind" -> {
                            assertNotNull(DocumentsContract.renameDocument(context.contentResolver, parentUri, "kept"))
                            val replacement = provider.addDirectory("shared")
                            provider.add("a.txt", original, replacement)
                            provider.add("b.txt", original, replacement)
                        }
                        "duplicate-ancestor" -> duplicateId = provider.addDirectory("shared")
                        "duplicate-file" -> duplicateId = provider.add("b.txt", original, parentId)
                        "changed" -> secondFile.writeBytes(incoming)
                        "missing" -> provider.remove("b.txt")
                        "loading", "late-error" -> {
                            provider.enumerationIssue = if (kind == "loading") "loading" else "error"
                            provider.enumerationIssueAfterIteration = kind == "late-error"
                        }
                    }
                    expectedMutations = provider.mutationCounts()
                }
                firstFile.inputStream()
            }
            try {
                assertThrows("A late $kind must not advance the checkpoint", Exception::class.java) {
                    runBlocking { repository.sync(set) }
                }
            } finally {
                shadowOf(context.contentResolver).registerInputStreamSupplier(firstUri) { firstFile.inputStream() }
            }
            assertEquals(2, opens.get())
            assertEquals(base, savedManifest(set))
            assertEquals(0L, repository.sets().single().lastSyncMs)
            assertEquals(expectedMutations, provider.mutationCounts())
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(0, remote.fileWrites)
            assertArrayEquals(original, firstFile.readBytes())
            if (kind == "missing") assertFalse(secondFile.exists())
            else assertArrayEquals(if (kind == "changed") incoming else original, secondFile.readBytes())
            assertFalse(repository.busy.value)

            // Clear only the injected incomplete/duplicate view; real edits,
            // deletions and retained renamed files remain for the normal retry.
            provider.enumerationIssue = null
            duplicateId?.let { id ->
                assertTrue(DocumentsContract.deleteDocument(context.contentResolver,
                    DocumentsContract.buildDocumentUriUsingTree(tree, id)))
            }
            repository = retryRepository()
            runBlocking { withTimeout(10_000) { repository.sync(repository.sets().single()) } }
            assertEquals(savedManifest(set), remote.reduced())
            assertArrayEquals(original, firstFile.readBytes())
            if (kind == "missing") assertTrue(savedManifest(set).getValue("shared/b.txt").deleted)
            else assertEquals(sha256(if (kind == "changed") incoming else original),
                savedManifest(set).getValue("shared/b.txt").hash)
            assertFalse(repository.busy.value)
        }
    }

    @Test fun cancellingTheJobStopsScanAndUploadReadsClosesStreamsAndAllowsRetry() {
        for (cancelOnOpen in listOf(1, 2, 3)) {
            for (zeroRead in listOf(false, true)) {
                prepareProvider()
                val (set, remote) = prepareRetrySync(emptyMap())
                val path = "cancel.bin"
                val contents = ByteArray(CHUNK_SIZE * 3 + 7) { (it % 251).toByte() }
                val documentId = provider.add(path, contents)
                val documentUri = DocumentsContract.buildDocumentUriUsingTree(tree, documentId)
                val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
                val saved = preferences.getString("manifest.${set.id}", null)
                var observedActivity: SyncFolderActivity? = null
                assertTrue(preferences.edit().putString("last_error", "Earlier unresolved error").commit())
                fun snapshots() = context.cacheDir.listFiles().orEmpty()
                    .filter { it.name.startsWith("sync-upload-") && it.name.endsWith(".snapshot") }
                    .map { it.name }.toSet()
                val originalSnapshots = snapshots()
                val opens = AtomicInteger()
                val reads = AtomicInteger()
                val closes = AtomicInteger()
                lateinit var operation: Job
                shadowOf(context.contentResolver).registerInputStreamSupplier(documentUri) {
                    val selectedOpen = opens.incrementAndGet() == cancelOnOpen
                    if (selectedOpen) {
                        observedActivity = repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION)
                        assertEquals(set, checkNotNull(observedActivity).set)
                        val progress = checkNotNull(observedActivity).progress
                        assertEquals(when (cancelOnOpen) {
                            1 -> SyncLocalPhase.Scanning
                            2 -> SyncLocalPhase.Uploading
                            else -> SyncLocalPhase.Finalizing
                        }, progress.phase)
                        assertEquals(if (cancelOnOpen == 3) 1 else 0, progress.completedChanges)
                        assertEquals(if (cancelOnOpen == 1) null else 1, progress.plannedChanges)
                        // Even all planned payload work handled is not a committed
                        // sync result: final verification can still be cancelled.
                        assertEquals(0L, repository.sets().single().lastSyncMs)
                        assertEquals(SyncLocalResultView.NotRecorded, repository.localResults().getValue(set.id))
                    }
                    val input = provider.bytesFile(path).inputStream()
                    if (!selectedOpen) input
                    else object : InputStream() {
                        override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
                            if (reads.incrementAndGet() == 1) {
                                // Cancel the real owner, but keep returning bytes rather than throwing.
                                operation.cancel(CancellationException("Stop this sync"))
                                if (zeroRead) return 0
                            }
                            return input.read(buffer, offset, length)
                        }
                        override fun read(): Int {
                            if (reads.incrementAndGet() == 1) {
                                operation.cancel(CancellationException("Stop this sync"))
                            }
                            return input.read()
                        }
                        override fun close() {
                            closes.incrementAndGet()
                            input.close()
                        }
                    }
                }
                try {
                    runBlocking {
                        operation = launch(start = CoroutineStart.LAZY) { repository.sync(set) }
                        operation.start()
                        withTimeout(10_000) { operation.join() }
                    }
                } finally {
                    shadowOf(context.contentResolver).registerInputStreamSupplier(documentUri) {
                        provider.bytesFile(path).inputStream()
                    }
                }
                assertTrue(operation.isCancelled)
                assertNotNull(observedActivity)
                assertNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
                assertEquals("No next read after cancellation at open $cancelOnOpen", 1, reads.get())
                assertEquals(1, closes.get())
                assertEquals(originalSnapshots, snapshots())
                assertFalse(repository.busy.value)
                assertEquals(saved, preferences.getString("manifest.${set.id}", null))
                assertEquals("Earlier unresolved error", preferences.getString("last_error", null))
                if (cancelOnOpen == 3) {
                    // Publication already succeeded; final verification must still
                    // honor the cancelled owner without advancing its checkpoint.
                    assertEquals(listOf(path), remote.appendedPaths)
                    assertEquals(chunkCount(contents.size.toLong(), CHUNK_SIZE), remote.fileWrites)
                } else {
                    assertTrue(remote.appendedPaths.isEmpty())
                    assertEquals(0, remote.fileWrites)
                }
                assertEquals(0L, repository.sets().single().lastSyncMs)
                assertEquals(SyncLocalResultView.NotRecorded, repository.localResults().getValue(set.id))
                assertEquals(listOf(0, 0, 0, 0), provider.mutationCounts())
                assertArrayEquals(contents, provider.bytes(path))

                // A fresh repository must acquire the shared mutex and use the retained journal.
                repository = retryRepository()
                val report = runBlocking { withTimeout(10_000) { repository.sync(repository.sets().single()) } }
                assertEquals(if (cancelOnOpen == 3) 0 else 1, report.uploaded)
                assertEquals(0, report.downloaded)
                assertEquals(0, report.conflicts)
                val result = repository.localResults().getValue(set.id) as SyncLocalResultView.Recorded
                assertEquals(report.uploaded, result.result.outgoingChanges)
                assertEquals(report.downloaded, result.result.incomingChanges)
                assertEquals(repository.sets().single().lastSyncMs, result.result.completedAtMs)
                assertEquals(sha256(contents), savedManifest(set).getValue(path).hash)
                assertEquals(savedManifest(set), remote.reduced())
                assertNull(preferences.getString("last_error", null))
                assertFalse(repository.busy.value)
                assertEquals(originalSnapshots, snapshots())
                assertArrayEquals(contents, provider.bytes(path))
            }
        }
    }

    private fun checkScanAccessFailure(boundary: String, expectedMessage: String?,
        cancellation: Exception? = null, throughWorker: Boolean = false) {
        prepareProvider()
        val path = "nested/item.txt"
        val baseline = linkedMapOf(path to entry(original))
        val (set, remote) = prepareRetrySync(baseline)
        val parent = provider.addDirectory("nested")
        val documentId = provider.add("item.txt", original, parent)
        val documentUri = DocumentsContract.buildDocumentUriUsingTree(tree, documentId)
        remote.publish(path, baseline.getValue(path), original)
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val saved = preferences.getString("manifest.${set.id}", null)
        assertTrue(preferences.edit().putString("last_error", "Earlier unresolved error").commit())
        val injected = cancellation ?: if (boundary == "read") IOException("content://private.documents/opaque /private/root")
            else SecurityException("content://private.documents/opaque /private/root")
        provider.scanFailure = injected
        provider.scanFailureBoundary = boundary
        provider.scanFailureParent = parent
        var readClosed = false
        if (boundary == "read") {
            shadowOf(context.contentResolver).registerInputStream(documentUri, object : InputStream() {
                override fun read(): Int = throw injected
                override fun close() { readClosed = true }
            })
        }

        if (throughWorker) {
            shadowOf(context.packageManager).addOrUpdateProvider(ProviderInfo().apply {
                authority = ProviderAccess.AUTHORITY
                packageName = ProviderAccess.PACKAGE
                name = "TestCenteralProvider"
                exported = true
                readPermission = ProviderAccess.PERMISSION
            })
            shadowOf(RuntimeEnvironment.getApplication()).grantPermissions(ProviderAccess.PERMISSION)
        }
        val failure = assertThrows(Exception::class.java) {
            runBlocking {
                if (throughWorker) runSyncWork(context)
                else repository.sync(set)
            }
        }
        // withContext can add a stacktrace-recovery copy; the original cause must survive.
        assertTrue(generateSequence<Throwable>(failure) { it.cause }.take(16).any { it === injected })
        if (cancellation != null) {
            assertTrue(failure is CancellationException)
            if (cancellation is android.os.OperationCanceledException) {
                assertTrue(failure.message.orEmpty().contains("cancelled"))
                assertFalse(failure.message.orEmpty().contains("content://"))
                assertFalse(failure.message.orEmpty().contains("/private/root"))
            } else assertEquals(injected.message, failure.message)
            assertEquals("Earlier unresolved error", preferences.getString("last_error", null))
        } else {
            assertEquals(IOException::class.java, failure.javaClass)
            val scopedMessage = "${set.name} (Space ID: ${set.id}): $expectedMessage" +
                "\nCheck that this folder is available, then retry. If Android access was removed, " +
                "use Add folder and select the same folder again. Your files and saved sync space are kept."
            assertEquals(scopedMessage, failure.message)
            assertEquals("Earlier unresolved error", preferences.getString("last_error", null))
            assertEquals(setOf("Earlier unresolved error", scopedMessage), repository.lastErrors().toSet())
            val savedIssue = FolderSyncNotice.parse(checkNotNull(preferences.getString(FOLDER_SYNC_NOTICE_KEY, null)))
                .issues.single()
            assertEquals(set.id, savedIssue.setId)
            assertEquals("local_read", savedIssue.kind)
            assertEquals(set.name, savedIssue.name)
            assertEquals(expectedMessage, savedIssue.detail)
            assertEquals(repository.lastErrors(), retryRepository().lastErrors())
            assertFalse(failure.message.orEmpty().contains("content://"))
            assertFalse(failure.message.orEmpty().contains("/private/root"))
        }
        assertFalse(repository.busy.value)
        if (boundary == "read") assertTrue(readClosed)
        if (boundary != "query") assertEquals(1, provider.scanCursorCloses)
        assertEquals(saved, preferences.getString("manifest.${set.id}", null))
        assertEquals(set, repository.sets().single())
        assertEquals(baseline, remote.reduced())
        assertTrue(remote.appendedPaths.isEmpty())
        assertEquals(0, remote.fileWrites)
        assertEquals(listOf(0, 0, 0, 0), provider.mutationCounts())
        assertArrayEquals(original, provider.bytes("item.txt"))
        assertNull(preferences.getString("replacement", null))

        // Retry through the same ordinary sync entry point after reopening its real journal.
        provider.scanFailure = null
        provider.scanFailureBoundary = null
        if (boundary == "read") {
            shadowOf(context.contentResolver).registerInputStreamSupplier(documentUri) {
                provider.bytesFile("item.txt").inputStream()
            }
        }
        repository = retryRepository()
        val report = runBlocking { repository.sync(repository.sets().single()) }
        assertEquals(0, report.uploaded)
        assertEquals(0, report.downloaded)
        assertEquals(0, report.conflicts)
        assertEquals(baseline, savedManifest(set))
        assertEquals(baseline, remote.reduced())
        assertTrue(remote.appendedPaths.isEmpty())
        assertNull(preferences.getString("last_error", null))
        assertFalse(preferences.contains(FOLDER_SYNC_NOTICE_KEY))
        assertNull(repository.lastError())
        assertFalse(repository.busy.value)
        assertArrayEquals(original, provider.bytes("item.txt"))
    }

    @Config(sdk = [28, 35])
    @Test fun incompleteEnumerationCannotPublishDeletionAndCompleteRetryPreservesFiles() {
        for (issue in listOf("loading", "error")) {
            for (afterIteration in listOf(false, true)) {
                for (cachedChildren in listOf(0, 1)) {
                    prepareProvider()
                    val cached = "cached child bytes".toByteArray()
                    val baseline = linkedMapOf("cached.txt" to entry(cached), "original.txt" to entry(original))
                    val (set, remote) = prepareRetrySync(baseline)
                    provider.add("cached.txt", cached)
                    provider.add("original.txt", original)
                    remote.publish("cached.txt", baseline.getValue("cached.txt"), cached)
                    remote.publish("original.txt", baseline.getValue("original.txt"), original)
                    val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
                    val saved = preferences.getString("manifest." + set.id, null)
                    provider.enumerationIssue = issue
                    provider.enumerationIssueAfterIteration = afterIteration
                    provider.enumerationLimit = cachedChildren

                    val failure = assertThrows(IllegalStateException::class.java) {
                        runBlocking { repository.sync(set) }
                    }
                    val message = if (issue == "loading") "still loading" else "could not list"
                    assertTrue(failure.message.orEmpty().contains(message))
                    assertEquals(failure.message, preferences.getString("last_error", null))
                    assertEquals(saved, preferences.getString("manifest." + set.id, null))
                    assertEquals(set, repository.sets().single())
                    assertEquals(baseline, remote.reduced())
                    assertTrue(remote.appendedPaths.isEmpty())
                    assertEquals(0, remote.fileWrites)
                    assertArrayEquals(original, provider.bytes("original.txt"))
                    assertArrayEquals(cached, provider.bytes("cached.txt"))
                    assertEquals(listOf(0, 0, 0, 0), provider.mutationCounts())
                    assertNull(preferences.getString("replacement", null))

                    // A complete listing after reopening keeps both files and the old base.
                    provider.enumerationIssue = null
                    repository = retryRepository()
                    val report = runBlocking { repository.sync(repository.sets().single()) }
                    assertEquals(0, report.uploaded)
                    assertEquals(0, report.downloaded)
                    assertEquals(0, report.conflicts)
                    assertEquals(baseline, savedManifest(set))
                    assertEquals(baseline, remote.reduced())
                    assertTrue(remote.appendedPaths.isEmpty())
                    assertNull(preferences.getString("last_error", null))
                    assertTrue(repository.sets().single().lastSyncMs > 0)
                    assertArrayEquals(original, provider.bytes("original.txt"))
                    assertArrayEquals(cached, provider.bytes("cached.txt"))

                    // Real absence in a later complete listing remains a normal deletion.
                    provider.remove("original.txt")
                    runBlocking { repository.sync(repository.sets().single()) }
                    assertTrue(remote.reduced().getValue("original.txt").deleted)
                    assertEquals(listOf("original.txt"), remote.appendedPaths)
                    assertArrayEquals(cached, provider.bytes("cached.txt"))
                }
            }
        }
    }

    @Config(sdk = [28, 35])
    @Test fun prematureCursorEndCannotPublishDeletionAndReopenedRetryKeepsFiles() {
        for (stopAfter in listOf(0, 1)) {
            prepareProvider()
            val contents = linkedMapOf("a.txt" to original, "b.txt" to incoming)
            val baseline = contents.mapValues { (_, bytes) -> entry(bytes) }
            val (set, remote) = prepareRetrySync(baseline)
            contents.forEach { (name, bytes) ->
                provider.add(name, bytes)
                remote.publish(name, baseline.getValue(name), bytes)
            }
            val grants = CursorReviewGrants(tree)
            repository = retryRepository(grants = grants)
            assertEquals(SyncReport(), runBlocking { repository.sync(set) })
            val selected = repository.sets().single()
            val raw = cursorReviewRawState()
            val names = provider.names().toList()
            val mutations = provider.mutationCounts()
            provider.prematureEnumerationAfter = stopAfter

            val failure = assertThrows(Exception::class.java) {
                runBlocking { repository.sync(selected) }
            }
            assertFalse(failure is CancellationException)
            assertEquals(listOf(stopAfter to 2), provider.prematureStops)
            assertEquals(raw, cursorReviewRawState())
            assertEquals(selected, repository.sets().single())
            assertEquals(baseline, savedManifest(selected))
            assertEquals(baseline, remote.reduced())
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(0, remote.fileWrites)
            assertEquals(0, remote.fileReads)
            assertEquals(0, retryRows(selected, RetryProgressStore.REVISIONS_TABLE, "observed"))
            assertEquals(0, retryRows(selected, RetryProgressStore.REVISIONS_TABLE, "applied"))
            assertNull(finishingManifest(selected))
            assertEquals(names, provider.names())
            assertEquals(mutations, provider.mutationCounts())
            contents.forEach { (name, bytes) -> assertArrayEquals(bytes, provider.bytes(name)) }
            assertEquals(mapOf(tree to 3), grants.held)
            assertTrue(grants.taken.isEmpty())
            assertTrue(grants.released.isEmpty())
            assertEquals(0, provider.openChildCursors)
            assertFalse(repository.busy.value)

            // Reopen the actual repository/journal after normal provider movement resumes.
            provider.prematureEnumerationAfter = null
            repository = retryRepository(grants = grants)
            assertEquals(SyncReport(), runBlocking { repository.sync(repository.sets().single()) })
            assertEquals(baseline, savedManifest(selected))
            assertEquals(baseline, remote.reduced())
            assertTrue(remote.appendedPaths.isEmpty())
            assertNull(repository.lastError())
            contents.forEach { (name, bytes) -> assertArrayEquals(bytes, provider.bytes(name)) }
            assertEquals(mapOf(tree to 3), grants.held)
            assertTrue(grants.taken.isEmpty())
            assertTrue(grants.released.isEmpty())

            // A genuinely empty, complete cursor still authorizes the ordinary deletion.
            contents.keys.forEach(provider::remove)
            remote.appendedPaths.clear()
            val removed = runBlocking { repository.sync(repository.sets().single()) }
            assertEquals(2, removed.uploaded)
            assertEquals(0, removed.downloaded)
            assertEquals(0, removed.conflicts)
            assertEquals(contents.keys, remote.appendedPaths.toSet())
            assertEquals(2, remote.appendedPaths.size)
            assertTrue(remote.reduced().values.all { it.deleted })
            assertEquals(remote.reduced(), savedManifest(selected))
            assertTrue(provider.names().isEmpty())
            assertEquals(mapOf(tree to 3), grants.held)
            assertTrue(grants.taken.isEmpty())
            assertTrue(grants.released.isEmpty())
        }
    }

    @Config(sdk = [28, 35])
    @Test fun prematureCursorEndCannotAuthorizeReplacementLookupIdentityOrDirectoryEmptiness() {
        for (boundary in listOf("target", "identities", "directory")) {
            for (stopAfter in listOf(0, 1)) {
                prepareProvider()
                prepareRetrySync(emptyMap())
                val target = if (boundary == "directory") {
                    val folder = provider.addDirectory("folder")
                    provider.addDirectory("empty", folder)
                    provider.add("inside.txt", original, folder)
                    provider.prematureEnumerationParent = folder
                    "folder"
                } else {
                    provider.add("original.txt", original)
                    provider.add("neighbor.txt", incoming)
                    provider.prematureEnumerationAtQuery = if (boundary == "target") 1 else 2
                    "original.txt"
                }
                val grants = CursorReviewGrants(tree)
                repository = retryRepository(grants = grants)
                val raw = cursorReviewRawState()
                val contents = provider.names().associateWith(provider::bytes)
                val mutations = provider.mutationCounts()
                provider.prematureEnumerationAfter = stopAfter
                provider.queryCalls = 0
                val snapshot = File.createTempFile("cursor-review-", ".snapshot", context.cacheDir)
                try {
                    snapshot.writeBytes(incoming)
                    val failure = assertThrows(Exception::class.java) {
                        repository.writeDocument(tree, target, snapshot, entry(incoming),
                            if (boundary == "directory") null else entry(original))
                    }
                    assertFalse(failure is CancellationException)
                } finally { snapshot.delete() }
                assertEquals(listOf(stopAfter to 2), provider.prematureStops)
                assertEquals(raw, cursorReviewRawState())
                assertEquals(contents.keys, provider.names().toSet())
                contents.forEach { (name, bytes) -> assertArrayEquals(bytes, provider.bytes(name)) }
                assertEquals(mutations, provider.mutationCounts())
                assertEquals(mapOf(tree to 3), grants.held)
                assertTrue(grants.taken.isEmpty())
                assertTrue(grants.released.isEmpty())
                assertEquals(0, provider.openChildCursors)
            }
        }
    }

    @Config(sdk = [28, 35])
    @Test fun prematureFinalCursorEndCannotCheckpointEvenAfterTheRequiredFileWasFound() {
        for (query in listOf(2, 3)) {
            prepareProvider()
            val baseline = linkedMapOf("a.txt" to entry(original))
            val (set, remote) = prepareRetrySync(baseline)
            provider.add("a.txt", original)
            remote.publish("a.txt", baseline.getValue("a.txt"), original)
            val grants = CursorReviewGrants(tree)
            repository = retryRepository(grants = grants)
            assertEquals(SyncReport(), runBlocking { repository.sync(set) })
            val selected = repository.sets().single()
            val retained = ".centeralsync-stage-cursor-review"
            provider.add(retained, incoming)
            val raw = cursorReviewRawState()
            val mutations = provider.mutationCounts()
            provider.queryCalls = 0
            provider.prematureEnumerationAfter = 1
            provider.prematureEnumerationAtQuery = query

            // The scan is complete. Only the before/after final path-binding listing
            // stops after a.txt, while the cursor still advertises the skipped metadata row.
            val failure = assertThrows(Exception::class.java) {
                runBlocking { repository.sync(selected) }
            }
            assertFalse(failure is CancellationException)
            assertEquals(listOf(1 to 2), provider.prematureStops)
            assertEquals(raw, cursorReviewRawState())
            assertEquals(selected, repository.sets().single())
            assertEquals(baseline, savedManifest(selected))
            assertEquals(baseline, remote.reduced())
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(0, remote.fileWrites)
            assertEquals(0, remote.fileReads)
            assertNull(finishingManifest(selected))
            assertEquals(mutations, provider.mutationCounts())
            assertArrayEquals(original, provider.bytes("a.txt"))
            assertArrayEquals(incoming, provider.bytes(retained))
            assertEquals(mapOf(tree to 3), grants.held)
            assertTrue(grants.taken.isEmpty())
            assertTrue(grants.released.isEmpty())
            assertEquals(0, provider.openChildCursors)

            provider.prematureEnumerationAfter = null
            repository = retryRepository(grants = grants)
            assertEquals(SyncReport(), runBlocking { repository.sync(repository.sets().single()) })
            assertEquals(baseline, savedManifest(selected))
            assertEquals(baseline, remote.reduced())
            assertTrue(remote.appendedPaths.isEmpty())
            assertArrayEquals(original, provider.bytes("a.txt"))
            assertArrayEquals(incoming, provider.bytes(retained))
            assertNull(repository.lastError())
        }
    }

    @Config(sdk = [28, 35])
    @Test fun unnamedChildCannotPublishDeletionAfterAnEmptyScanAndReopenedRetryKeepsRestoredBytes() {
        val baseline = linkedMapOf("keep.txt" to entry(original))
        val (set, remote) = prepareRetrySync(baseline)
        provider.add("keep.txt", original)
        remote.publish("keep.txt", baseline.getValue("keep.txt"), original)
        val grants = CursorReviewGrants(tree)
        repository = retryRepository(grants = grants)
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        val selected = repository.sets().single()
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val savedSets = preferences.getString("sets", null)
        val saved = preferences.getString("manifest.${set.id}", null)
        val mutations = provider.mutationCounts()
        provider.remove("keep.txt")
        provider.queryCalls = 0
        var restoredId: String? = null
        provider.afterChildQuery = { parent, identitiesOnly ->
            if (parent == "root" && !identitiesOnly) {
                // The first cursor is already a genuine empty snapshot. Restore
                // bytes before the deletion's ordinary prepublication lookup.
                provider.afterChildQuery = null
                restoredId = provider.add("keep.txt", original)
                provider.unnamedChildIds += checkNotNull(restoredId)
            }
        }
        val failure = try {
            runCatching { runBlocking { repository.sync(selected) } }.exceptionOrNull()
        } finally {
            provider.afterChildQuery = null
        }
        assertNotNull(restoredId)
        // The old implementation appends a false tombstone here. A legitimate
        // durable observation from the initial empty snapshot is allowed below.
        assertTrue(remote.appendedPaths.isEmpty())
        assertEquals(baseline, remote.reduced())
        assertNotNull(failure)
        assertEquals("Provider returned an unnamed document", failure?.message)
        assertEquals(listOf(checkNotNull(restoredId)), provider.unnamedChildNameReads)
        assertEquals(2, provider.queryCalls)
        assertEquals(saved, preferences.getString("manifest.${set.id}", null))
        assertEquals(savedSets, preferences.getString("sets", null))
        assertEquals(selected, repository.sets().single())
        assertNull(finishingManifest(selected))
        assertEquals(1, retryRows(selected, RetryProgressStore.REVISIONS_TABLE, "observed"))
        assertEquals(0, retryRows(selected, RetryProgressStore.REVISIONS_TABLE, "applied"))
        val observation = unnamedChildReviewObservation(selected, "keep.txt")
        assertEquals(baseline, parseManifest(checkNotNull(observation.first)))
        assertTrue(parseManifest(observation.second).getValue("keep.txt").deleted)
        assertEquals(0, remote.fileWrites)
        assertEquals(0, remote.fileReads)
        assertEquals(mutations, provider.mutationCounts())
        assertEquals(listOf("keep.txt"), provider.names())
        assertArrayEquals(original, provider.bytes("keep.txt"))
        assertEquals(mapOf(tree to 3), grants.held)
        assertTrue(grants.taken.isEmpty())
        assertTrue(grants.released.isEmpty())
        assertEquals(0, provider.openChildCursors)
        assertFalse(repository.busy.value)

        provider.unnamedChildIds.clear()
        retryTimeMs = 2_000L
        repository = retryRepository(grants = grants)
        assertEquals(observation, unnamedChildReviewObservation(selected, "keep.txt"))
        val report = runBlocking { repository.sync(repository.sets().single()) }
        assertEquals(1, report.uploaded)
        assertEquals(0, report.downloaded)
        assertEquals(0, report.conflicts)
        assertEquals(listOf("keep.txt"), remote.appendedPaths)
        val recovered = remote.reduced().getValue("keep.txt")
        assertFalse(recovered.deleted)
        assertEquals(sha256(original), recovered.hash)
        assertEquals(remote.reduced(), savedManifest(selected))
        assertEquals(0, retryRows(selected, RetryProgressStore.REVISIONS_TABLE, "observed"))
        assertNull(finishingManifest(selected))
        assertNull(repository.lastError())
        assertArrayEquals(original, provider.bytes("keep.txt"))
        assertEquals(mutations, provider.mutationCounts())
        assertEquals(mapOf(tree to 3), grants.held)
        assertTrue(grants.taken.isEmpty())
        assertTrue(grants.released.isEmpty())
    }

    @Config(sdk = [28, 35])
    @Test fun unnamedFinalChildCannotCheckpointAfterRequiredRowAndPreservesPublishedUploadForRetry() {
        for (query in listOf(2, 3)) {
            prepareProvider()
            val (set, remote) = prepareRetrySync(emptyMap())
            provider.add("a.txt", original)
            val retained = ".centeralsync-stage-unnamed-review"
            val retainedId = provider.add(retained, incoming)
            val grants = CursorReviewGrants(tree)
            repository = retryRepository(grants = grants)
            val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val savedSets = preferences.getString("sets", null)
            val saved = preferences.getString("manifest.${set.id}", null)
            val mutations = provider.mutationCounts()
            provider.queryCalls = 0
            provider.childRowsRead = 0
            provider.unnamedChildIds += retainedId
            provider.unnamedChildNamesAtQuery = query

            // Scan names and counts are complete. The before/after final binding
            // cursor has a.txt first, then a valid ID whose name is unknown.
            val failure = runCatching { runBlocking { repository.sync(set) } }.exceptionOrNull()
            assertEquals(saved, preferences.getString("manifest.${set.id}", null))
            assertEquals(savedSets, preferences.getString("sets", null))
            assertNotNull(failure)
            assertEquals("Provider returned an unnamed document", failure?.message)
            assertEquals(query, provider.queryCalls)
            assertEquals(2 * query, provider.childRowsRead)
            assertEquals(listOf(retainedId), provider.unnamedChildNameReads)
            assertEquals(listOf("a.txt"), remote.appendedPaths)
            val published = remote.reduced()
            assertEquals(setOf("a.txt"), published.keys)
            assertFalse(published.getValue("a.txt").deleted)
            assertEquals(sha256(original), published.getValue("a.txt").hash)
            assertEquals(1, remote.fileWrites)
            assertEquals(0, remote.fileReads)
            assertEquals(emptyMap<String, Entry>(), savedManifest(set))
            assertEquals(0L, repository.sets().single().lastSyncMs)
            assertNull(finishingManifest(set))
            assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
            assertEquals(0, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))
            val observation = unnamedChildReviewObservation(set, "a.txt")
            assertNull(observation.first)
            assertEquals(published, parseManifest(observation.second))
            assertEquals(mutations, provider.mutationCounts())
            assertEquals(listOf("a.txt", retained), provider.names())
            assertArrayEquals(original, provider.bytes("a.txt"))
            assertArrayEquals(incoming, provider.bytes(retained))
            assertEquals(mapOf(tree to 3), grants.held)
            assertTrue(grants.taken.isEmpty())
            assertTrue(grants.released.isEmpty())
            assertEquals(0, provider.openChildCursors)
            assertFalse(repository.busy.value)

            provider.unnamedChildIds.clear()
            provider.unnamedChildNamesAtQuery = null
            repository = retryRepository(grants = grants)
            assertEquals(observation, unnamedChildReviewObservation(set, "a.txt"))
            assertEquals(SyncReport(), runBlocking { repository.sync(repository.sets().single()) })
            assertEquals(published, savedManifest(set))
            assertEquals(published, remote.reduced())
            assertEquals(listOf("a.txt"), remote.appendedPaths)
            assertEquals(1, remote.fileWrites)
            assertEquals(0, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
            assertNull(finishingManifest(set))
            assertTrue(repository.sets().single().lastSyncMs > 0)
            assertNull(repository.lastError())
            assertEquals(mutations, provider.mutationCounts())
            assertArrayEquals(original, provider.bytes("a.txt"))
            assertArrayEquals(incoming, provider.bytes(retained))
            assertEquals(mapOf(tree to 3), grants.held)
            assertTrue(grants.taken.isEmpty())
            assertTrue(grants.released.isEmpty())
        }
    }

    private fun unnamedChildReviewObservation(set: SyncSet, path: String): Pair<String?, String> =
        SQLiteDatabase.openDatabase(context.getDatabasePath(RetryProgressStore.DATABASE_NAME).absolutePath,
            null, SQLiteDatabase.OPEN_READONLY or SQLiteDatabase.NO_LOCALIZED_COLLATORS).use { database ->
            database.rawQuery("SELECT before_json,entry_json FROM retry_revisions WHERE set_id=? AND kind='observed' AND path=?",
                arrayOf(set.id, path)).use { cursor ->
                assertTrue(cursor.moveToFirst())
                val saved = (if (cursor.isNull(0)) null else cursor.getString(0)) to cursor.getString(1)
                assertFalse(cursor.moveToNext())
                saved
            }
        }

    private fun cursorReviewRawState() = context.getSharedPreferences("sync", Context.MODE_PRIVATE).all
        .filterKeys { it != "last_error" && it != FOLDER_SYNC_NOTICE_KEY }

    private class CursorReviewGrants(tree: Uri) : FolderGrantAccess {
        val held = linkedMapOf(tree to 3)
        val taken = mutableListOf<Pair<Uri, Int>>()
        val released = mutableListOf<Pair<Uri, Int>>()
        override fun persisted() = held.toList()
        override fun take(uri: Uri, modes: Int) {
            taken += uri to modes
            held[uri] = (held[uri] ?: 0) or modes
        }
        override fun release(uri: Uri, modes: Int) {
            released += uri to modes
            val remaining = (held[uri] ?: 0) and modes.inv()
            if (remaining == 0) held.remove(uri) else held[uri] = remaining
        }
    }

    @Test fun incompleteReplacementListingsCannotAuthorizeFilesystemMutation() {
        for (issue in listOf("loading", "error")) {
            for (afterIteration in listOf(false, true)) {
                for (boundary in listOf("target", "identities", "directory")) {
                    prepareProvider()
                    val target = if (boundary == "directory") "folder" else "original.txt"
                    if (boundary == "directory") {
                        val folder = provider.addDirectory("folder")
                        provider.add("inside.txt", original, folder)
                    }
                    // Existing-target lookup is query 1; identity/emptiness checks are query 2.
                    provider.enumerationIssue = issue
                    provider.enumerationIssueAfterIteration = afterIteration
                    provider.enumerationIssueAtQuery = if (boundary == "target") 1 else 2
                    provider.enumerationLimit = if (boundary == "directory") 0 else 1
                    val snapshot = File.createTempFile("incoming-", ".snapshot", context.cacheDir)
                    try {
                        snapshot.writeBytes(incoming)
                        val failure = assertThrows(IllegalStateException::class.java) {
                            repository.writeDocument(tree, target, snapshot, entry(incoming),
                                if (boundary == "directory") null else entry(original))
                        }
                        val message = if (issue == "loading") "still loading" else "could not list"
                        assertTrue(failure.message.orEmpty().contains(message))
                    } finally {
                        snapshot.delete()
                    }
                    assertArrayEquals(original, provider.bytes("original.txt"))
                    if (boundary == "directory") {
                        assertTrue(provider.isDirectory("folder"))
                        assertArrayEquals(original, provider.bytes("inside.txt"))
                    }
                    assertEquals(listOf(0, 0, 0, 0), provider.mutationCounts())
                    assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE)
                        .getString("replacement", null))
                }
            }
        }
    }

    @Test fun truncatedStagingLeavesOriginalBytesUntouched() {
        provider.discardStageWrites = true
        assertThrows(IllegalStateException::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-") })
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun nonemptyShortWriteIsRetainedAndNormalReplacementCanRetry() {
        provider.shortStageWriteBytes = 4
        assertThrows(IllegalStateException::class.java) { replace() }
        val stage = provider.names().single { it.startsWith(".centeralsync-stage-") }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertArrayEquals(incoming.copyOf(4), provider.bytes(stage))
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertFalse(prefs.contains("replacement"))
        assertTrue(repository.lastInfo()!!.contains(stage))
        assertEquals(listOf("original.txt"), runBlocking { repository.scanTree(tree) }.map { it.path })
        replace()
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        assertArrayEquals(original, provider.bytes(provider.names().single { it.startsWith(".centeralsync-backup-") }))
        assertArrayEquals(incoming.copyOf(4), provider.bytes(stage))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun crashedPartialWriteDoesNotBlockOtherFolderSyncOrRemoval() {
        provider.shortStageWriteBytes = 4
        provider.crashAfterShortStageWrite = true
        assertThrows(SimulatedStageCrash::class.java) { replace() }
        val stage = provider.names().single { it.startsWith(".centeralsync-stage-") }
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.contains("replacement"))
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertArrayEquals(incoming.copyOf(4), provider.bytes(stage))
        val first = SyncSet("1".repeat(32), "First", tree.toString(), emptySet(), accountId = TEST_SYNC_ACCOUNT)
        val second = SyncSet("2".repeat(32), "Second",
            DocumentsContract.buildTreeDocumentUri("test.documents", "other-root").toString(), emptySet(), accountId = TEST_SYNC_ACCOUNT)
        val savedSets = JSONArray(listOf(first, second).map { set ->
            JSONObject().put("id", set.id).put("name", set.name).put("tree_uri", set.treeUri)
                .put("group_ids", JSONArray()).put("last_sync_ms", 0).put("account_id", TEST_SYNC_ACCOUNT)
        })
        assertTrue(prefs.edit().putString("sets", savedSets.toString()).commit())
        val endpoint = EmptySyncEndpoint()
        endpoint.attachInfo(context, ProviderInfo().apply { authority = ProviderAccess.AUTHORITY; exported = true })
        ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, endpoint)
        val released = mutableListOf<Uri>()
        val grants = object : FolderGrantAccess {
            override fun persisted() = listOf(tree to 3)
            override fun take(uri: Uri, modes: Int) = Unit
            override fun release(uri: Uri, modes: Int) { released += uri }
        }
        repository = SyncRepository(context, grants) // Replays the durable interrupted write.
        runBlocking {
            assertEquals(SyncReport(), repository.sync(second))
            repository.syncAll()
            repository.remove(second.id)
            repository.sync(first)
            repository.remove(first.id)
            repository.remove(second.id)
        }
        assertTrue(repository.sets().isEmpty())
        assertTrue("recovery-created backups still own their folder grant", released.isEmpty())
        val pendingGrantCleanup = JSONArray(prefs.getString("pending_folder_grant_releases", "[]"))
        assertEquals(1, pendingGrantCleanup.length())
        assertEquals(tree.toString(), pendingGrantCleanup.getString(0))
        assertFalse(prefs.contains("replacement"))
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertArrayEquals(incoming.copyOf(4), provider.bytes(stage))
        assertEquals(0, provider.deleteCalls)
        assertTrue(endpoint.uploads.isNotEmpty())
        endpoint.uploads.forEach { assertArrayEquals(original, it) }
        assertTrue(endpoint.records.isNotEmpty())
        assertTrue(endpoint.records.all { it.first == "original.txt" && it.second.hash == sha256(original) })
        assertEquals(listOf("original.txt"), runBlocking { repository.scanTree(tree) }.map { it.path })
        val retained = repository.retainedBackupRecords()
        assertEquals(1, retained.length())
        assertEquals(stage, retained.getJSONObject(0).getString("name"))
        assertEquals("interrupted staging", retained.getJSONObject(0).getString("reason"))
    }

    @Test fun failedRetentionBookkeepingKeepsJournalAndRetryPreservesEvenUnreadableStage() {
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        rejectBackupInserts()
        provider.shortStageWriteBytes = 4
        assertThrows(IllegalStateException::class.java) { replace() }
        val stage = provider.names().single { it.startsWith(".centeralsync-stage-") }
        assertTrue(JSONObject(prefs.getString("replacement", null)!!).getBoolean("stage_preserved"))
        assertEquals(0, repository.retainedBackupRecords().length())
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertArrayEquals(incoming.copyOf(4), provider.bytes(stage))
        provider.denyStageReads = true
        retrySql("DROP TRIGGER reject_backup")
        repository = SyncRepository(context)
        repository.recoverReplacement()
        repository.recoverReplacement()
        assertFalse(prefs.contains("replacement"))
        assertEquals(1, repository.retainedBackupRecords().length())
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertArrayEquals(incoming.copyOf(4), provider.bytes(stage))
        assertEquals(0, provider.deleteCalls)
    }

    @Test fun retainedStageCannotBecomeDeletableWhenLaterBytesMatchIncomingOrEmpty() {
        for (laterBytes in listOf(incoming, ByteArray(0))) {
            val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val failing = FailingPreferences(prefs)
            repository = repositoryWithPreferences(failing)
            failing.failClearCount = 1
            provider.shortStageWriteBytes = 4
            assertThrows(IllegalStateException::class.java) { replace() }
            val journal = JSONObject(prefs.getString("replacement", null)!!)
            val stage = journal.getString("stage")
            assertTrue(journal.getBoolean("stage_preserved"))
            assertArrayEquals(incoming.copyOf(4), provider.bytes(stage))
            provider.bytesFile(stage).writeBytes(laterBytes)
            repository = SyncRepository(context)
            repository.recoverReplacement()
            repository.recoverReplacement()
            assertFalse(prefs.contains("replacement"))
            assertArrayEquals(laterBytes, provider.bytes(stage))
            assertArrayEquals(original, provider.bytes("original.txt"))
            assertEquals(0, provider.deleteCalls)
        }
    }

    @Test fun differentDocumentReusingCrashedStageNameIsNeverClaimedOrDeleted() {
        provider.shortStageWriteBytes = 4
        provider.crashAfterShortStageWrite = true
        assertThrows(SimulatedStageCrash::class.java) { replace() }
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val stage = JSONObject(prefs.getString("replacement", null)!!).getString("stage")
        provider.remove(stage)
        val replacementBytes = "external replacement document".toByteArray()
        provider.add(stage, replacementBytes)
        repository = SyncRepository(context)
        assertThrows(IllegalStateException::class.java) { repository.recoverReplacement() }
        assertTrue(prefs.contains("replacement"))
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertArrayEquals(replacementBytes, provider.bytes(stage))
        assertEquals(0, provider.deleteCalls)
        assertEquals(0, repository.retainedBackupRecords().length())
    }

    @Test fun cancelledReplacementRestoresOriginalAndCanRetry() {
        checkCancelledMutationRecovery(deleting = false)
    }

    @Test fun cancelledDeletionRestoresOriginalAndCanRetry() {
        checkCancelledMutationRecovery(deleting = true)
    }

    @Test fun cancelledDownloadStagingStopsBeforeClaimAndPostClaimCancellationStillRecovers() {
        for (boundary in listOf("staging", "stage-hash", "original-hash", "original-ancestors", "after-claim")) {
            prepareProvider()
            val before = entry(original)
            val path = if (boundary == "original-ancestors") "first/second/third/original.txt" else "original.txt"
            val (set, remote) = prepareRetrySync(mapOf(path to before))
            val ancestorIds = linkedMapOf<String, String>()
            var parent = "root"
            if (boundary == "original-ancestors") {
                for (name in listOf("first", "second", "third")) {
                    parent = provider.addDirectory(name, parent)
                    ancestorIds[name] = parent
                }
            }
            val originalId = provider.add("original.txt", original, parent)
            val sentinelName = ".centeralsync-recovery-sentinel"
            val sentinelBytes = "retained recovery bytes".toByteArray()
            val sentinelId = if (boundary == "original-ancestors")
                provider.add(sentinelName, sentinelBytes, ancestorIds.getValue("second")) else null
            val originalUri = DocumentsContract.buildDocumentUriUsingTree(tree, originalId)
            val contents = ByteArray(CHUNK_SIZE * 3 + 7) { (it % 251).toByte() }
            val next = entry(contents).copy(modifiedMs = 200)
            remote.publish(path, next, contents)
            assertArrayEquals(contents, remote.bytes(path, next))
            val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val saved = preferences.getString("manifest.${set.id}", null)
            assertTrue(preferences.edit().putString("last_error", "Earlier unresolved error").commit())
            fun snapshots() = context.cacheDir.listFiles().orEmpty()
                .filter { it.name.startsWith("sync-download-") && it.name.endsWith(".snapshot") }
                .map { it.name }.toSet()
            val originalSnapshots = snapshots()
            val reads = AtomicInteger()
            val writes = AtomicInteger()
            val closes = AtomicInteger()
            val claims = AtomicInteger()
            var injected = false
            var returnedNormally = false
            var caught: CancellationException? = null
            var stageHashComplete = false
            var stageHashBytes = 0
            var stageHashReachedEnd = false
            val queriesAfterCancellation = mutableListOf<String>()
            lateinit var operation: Job
            val registeredReads = mutableListOf<Uri>()
            val registeredWrites = mutableListOf<Uri>()
            fun input(uri: Uri): InputStream =
                ParcelFileDescriptor.AutoCloseInputStream(checkNotNull(provider.openFile(uri, "r")))
            fun output(uri: Uri): OutputStream =
                ParcelFileDescriptor.AutoCloseOutputStream(checkNotNull(provider.openFile(uri, "wt")))
            fun cancelOnFirstRead(raw: InputStream) = object : InputStream() {
                override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
                    val count = raw.read(buffer, offset, length)
                    if (reads.incrementAndGet() == 1) operation.cancel(CancellationException("Stop this download"))
                    return count
                }
                override fun read(): Int {
                    val value = raw.read()
                    if (reads.incrementAndGet() == 1) operation.cancel(CancellationException("Stop this download"))
                    return value
                }
                override fun close() { closes.incrementAndGet(); raw.close() }
            }
            provider.afterStageCreate = { stageUri ->
                if (boundary == "staging") {
                    registeredWrites += stageUri
                    shadowOf(context.contentResolver).registerOutputStreamSupplier(stageUri) {
                        val raw = output(stageUri)
                        object : OutputStream() {
                            override fun write(buffer: ByteArray, offset: Int, length: Int) {
                                raw.write(buffer, offset, length)
                                if (writes.incrementAndGet() == 1) {
                                    injected = true
                                    operation.cancel(CancellationException("Stop this download"))
                                }
                            }
                            override fun write(value: Int) {
                                raw.write(value)
                                if (writes.incrementAndGet() == 1) {
                                    injected = true
                                    operation.cancel(CancellationException("Stop this download"))
                                }
                            }
                            override fun close() { closes.incrementAndGet(); raw.close() }
                        }
                    }
                } else if (boundary == "stage-hash" || boundary == "original-ancestors") {
                    registeredReads += stageUri
                    shadowOf(context.contentResolver).registerInputStreamSupplier(stageUri) {
                        val raw = input(stageUri)
                        // The initial empty-stage admission must not be cancelled
                        // before its identity is saved. Recovery reads stay ordinary.
                        if (!injected && provider.stageWriteCalls > 0) {
                            if (boundary == "stage-hash") {
                                injected = true
                                cancelOnFirstRead(raw)
                            } else object : java.io.FilterInputStream(raw) {
                                override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
                                    val count = super.read(buffer, offset, length)
                                    if (count < 0) stageHashReachedEnd = true else stageHashBytes += count
                                    return count
                                }
                                override fun read(): Int {
                                    val value = super.read()
                                    if (value < 0) stageHashReachedEnd = true else stageHashBytes++
                                    return value
                                }
                                override fun close() {
                                    super.close()
                                    closes.incrementAndGet()
                                    val journal = JSONObject(preferences.getString("replacement", null)!!)
                                    assertEquals(DocumentsContract.getDocumentId(stageUri), journal.getString("stage_id"))
                                    assertEquals(journal.getString("stage_id"), journal.getString("destination_id"))
                                    assertFalse(journal.getBoolean("committed"))
                                    stageHashComplete = true
                                }
                            }
                        } else raw
                    }
                }
            }
            if (boundary == "original-hash") {
                registeredReads += originalUri
                shadowOf(context.contentResolver).registerInputStreamSupplier(originalUri) {
                    val raw = input(originalUri)
                    if (!injected && provider.stageWriteCalls > 0) {
                        injected = true
                        cancelOnFirstRead(raw)
                    } else raw
                }
            }
            if (boundary == "original-ancestors") {
                provider.afterChildQuery = { queriedParent, _ ->
                    if (stageHashComplete) {
                        if (injected) queriesAfterCancellation += queriedParent
                        else {
                            // Only the post-hash revalidation starts at the tree root.
                            assertEquals("root", queriedParent)
                            assertTrue(stageHashReachedEnd)
                            assertEquals(contents.size, stageHashBytes)
                            injected = true
                            operation.cancel(CancellationException("Stop revalidating this download"))
                        }
                    }
                }
            }
            provider.afterOriginalClaim = {
                claims.incrementAndGet()
                if (boundary == "after-claim") {
                    injected = true
                    operation.cancel(CancellationException("Finish the claimed transaction"))
                }
            }
            try {
                runBlocking {
                    operation = launch(start = CoroutineStart.LAZY) {
                        try {
                            repository.sync(set)
                            returnedNormally = true
                        } catch (cancelled: CancellationException) {
                            caught = cancelled
                            throw cancelled
                        }
                    }
                    operation.start()
                    withTimeout(10_000) { operation.join() }
                }
            } finally {
                provider.afterStageCreate = null
                provider.afterOriginalClaim = null
                provider.afterChildQuery = null
                // Delegate future opens normally, including fixtures that reuse IDs.
                registeredReads.forEach { uri ->
                    shadowOf(context.contentResolver).registerInputStreamSupplier(uri) { input(uri) }
                }
                registeredWrites.forEach { uri ->
                    shadowOf(context.contentResolver).registerOutputStreamSupplier(uri) { output(uri) }
                }
            }
            assertTrue("The $boundary cancellation boundary was reached", injected)
            assertTrue(operation.isCancelled)
            assertNotNull("The sync call must propagate cancellation at $boundary", caught)
            assertFalse("The sync call must not return normally at $boundary", returnedNormally)
            if (boundary == "original-ancestors") {
                // Recovery must still inspect the durable stage's known parent.
                assertTrue(queriesAfterCancellation.isNotEmpty())
                assertTrue(queriesAfterCancellation.all { it == ancestorIds.getValue("third") })
                assertEquals(1, provider.stageWriteCalls)
                assertEquals(1, provider.deleteCalls)
                assertEquals(originalId, provider.id("original.txt"))
                assertEquals(checkNotNull(sentinelId), provider.id(sentinelName))
                assertArrayEquals(sentinelBytes, provider.bytes(sentinelName))
                ancestorIds.forEach { (name, id) -> assertEquals(id, provider.id(name)) }
            }
            assertEquals(if (boundary == "after-claim") 1 else 0, claims.get())
            assertEquals(if (boundary == "staging") 1 else 0, writes.get())
            assertEquals(if (boundary.endsWith("-hash")) 1 else 0, reads.get())
            assertEquals(if (boundary == "after-claim") 0 else 1, closes.get())
            assertArrayEquals(if (boundary == "after-claim") contents else original, provider.bytes("original.txt"))
            assertEquals(saved, preferences.getString("manifest.${set.id}", null))
            assertEquals("Earlier unresolved error", preferences.getString("last_error", null))
            assertEquals(0L, repository.sets().single().lastSyncMs)
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(0, remote.fileWrites)
            assertEquals(0, provider.originalDeleteCalls)
            assertEquals(if (boundary == "after-claim") 1 else 0, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
            assertFalse(preferences.contains("replacement"))
            assertFalse(repository.busy.value)
            assertEquals(originalSnapshots, snapshots())
            val stages = provider.names().filter { it.startsWith(".centeralsync-stage-") }
            if (boundary == "staging") {
                assertEquals(1, stages.size)
                assertArrayEquals(contents.copyOf(CHUNK_SIZE), provider.bytes(stages.single()))
                assertEquals(1, repository.retainedBackupRecords().length())
            } else {
                assertTrue(stages.isEmpty())
                assertEquals(if (boundary == "after-claim") 1 else 0, repository.retainedBackupRecords().length())
            }

            repository = retryRepository()
            val report = runBlocking { withTimeout(10_000) { repository.sync(repository.sets().single()) } }
            assertEquals(if (boundary == "after-claim") 0 else 1, report.downloaded)
            assertEquals(0, report.uploaded)
            assertEquals(0, report.conflicts)
            assertArrayEquals(contents, provider.bytes("original.txt"))
            assertEquals(mapOf(path to next), savedManifest(set))
            assertEquals(savedManifest(set), remote.reduced())
            assertEquals(0, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
            assertFalse(preferences.contains("replacement"))
            assertNull(repository.lastError())
            assertFalse(repository.busy.value)
            assertTrue(repository.sets().single().lastSyncMs > 0)
            assertEquals(originalSnapshots, snapshots())
            assertEquals(0, provider.originalDeleteCalls)
            val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
            assertArrayEquals(original, provider.bytes(backup))
            if (boundary == "original-ancestors") {
                assertEquals(originalId, provider.id(backup))
                assertNotEquals(originalId, provider.id("original.txt"))
                assertEquals(checkNotNull(sentinelId), provider.id(sentinelName))
                assertArrayEquals(sentinelBytes, provider.bytes(sentinelName))
                ancestorIds.forEach { (name, id) -> assertEquals(id, provider.id(name)) }
                assertArrayEquals(contents, remote.bytes(path, next))
            }
            if (boundary == "staging") {
                assertArrayEquals(contents.copyOf(CHUNK_SIZE), provider.bytes(stages.single()))
            }
        }
    }

    @Test fun cancelledAncestorPreparationStopsBeforeMoreMutationAndAllowsRetry() {
        for (boundary in listOf("ancestor-lookup", "ancestor-identities", "directory-created", "stage-admission")) {
            prepareProvider()
            val keep = entry(original)
            val (set, remote) = prepareRetrySync(mapOf("keep.txt" to keep))
            val keepId = provider.add("keep.txt", original)
            remote.publish("keep.txt", keep, original)
            val target = "first/second/third/new.txt"
            val next = entry(incoming).copy(modifiedMs = 200)
            remote.publish(target, next, incoming)
            val remoteBefore = remote.reduced()
            val retainedIds = linkedMapOf<String, String>()
            if (boundary == "stage-admission") {
                var parent = "root"
                for (name in listOf("first", "second", "third")) {
                    parent = provider.addDirectory(name, parent)
                    retainedIds[name] = parent
                }
            }
            val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val saved = preferences.getString("manifest.${set.id}", null)
            assertTrue(preferences.edit().putString("last_error", "Earlier unresolved error").commit())
            fun snapshots() = context.cacheDir.listFiles().orEmpty()
                .filter { it.name.startsWith("sync-download-") && it.name.endsWith(".snapshot") }
                .map { it.name }.toSet()
            val originalSnapshots = snapshots()
            var armed = false
            var injected = false
            var returnedNormally = false
            var caught: CancellationException? = null
            lateinit var operation: Job
            fun cancelOwner() {
                assertFalse(injected)
                injected = true
                // Cancel the real owner and still return normal provider data.
                operation.cancel(CancellationException("Stop preparing this download"))
            }
            remote.beforeFileRead = { armed = true }
            provider.afterChildQuery = { parent, identitiesOnly ->
                if (armed && !injected) {
                    val stop = when (boundary) {
                        "ancestor-lookup" -> parent == "root" && !identitiesOnly
                        "ancestor-identities" -> parent == "root" && identitiesOnly
                        "stage-admission" -> parent == retainedIds.getValue("third") && identitiesOnly
                        else -> false
                    }
                    if (stop) cancelOwner()
                }
            }
            provider.afterDirectoryCreate = { name, uri ->
                if (armed && boundary == "directory-created" && !injected) {
                    assertEquals("first", name)
                    retainedIds[name] = DocumentsContract.getDocumentId(uri)
                    cancelOwner()
                }
            }
            try {
                runBlocking {
                    operation = launch(start = CoroutineStart.LAZY) {
                        try {
                            repository.sync(set)
                            returnedNormally = true
                        } catch (cancelled: CancellationException) {
                            caught = cancelled
                            throw cancelled
                        }
                    }
                    operation.start()
                    withTimeout(10_000) { operation.join() }
                }
            } finally {
                remote.beforeFileRead = null
                provider.afterChildQuery = null
                provider.afterDirectoryCreate = null
            }
            assertTrue("The $boundary cancellation boundary was reached", injected)
            assertTrue(operation.isCancelled)
            assertNotNull("The sync call must propagate cancellation at $boundary", caught)
            assertFalse("The sync call must not return normally at $boundary", returnedNormally)
            assertEquals(setOf("keep.txt") + retainedIds.keys, provider.names().toSet())
            assertEquals(keepId, provider.id("keep.txt"))
            assertArrayEquals(original, provider.bytes("keep.txt"))
            retainedIds.forEach { (name, id) ->
                assertEquals(id, provider.id(name))
                assertTrue(provider.isDirectory(name))
            }
            assertEquals(if (boundary == "directory-created") 1 else 0, provider.createCalls)
            assertEquals(listOf(provider.createCalls, 0, 0, 0), provider.mutationCounts())
            assertEquals(saved, preferences.getString("manifest.${set.id}", null))
            assertEquals(mapOf("keep.txt" to keep), savedManifest(set))
            assertEquals(remoteBefore, remote.reduced())
            assertArrayEquals(original, remote.bytes("keep.txt", keep))
            assertArrayEquals(incoming, remote.bytes(target, next))
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(0, remote.fileWrites)
            assertEquals(0, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
            assertFalse(preferences.contains("replacement"))
            assertEquals(0, repository.retainedBackupRecords().length())
            assertEquals("Earlier unresolved error", repository.lastError())
            assertEquals(0L, repository.sets().single().lastSyncMs)
            assertFalse(repository.busy.value)
            assertEquals(originalSnapshots, snapshots())

            // A new owner must acquire the shared mutex and reuse confirmed directories.
            repository = retryRepository()
            val report = runBlocking { withTimeout(10_000) { repository.sync(repository.sets().single()) } }
            assertEquals(1, report.downloaded)
            assertEquals(0, report.uploaded)
            assertEquals(0, report.conflicts)
            assertEquals(setOf("keep.txt", "first", "second", "third", "new.txt"), provider.names().toSet())
            retainedIds.forEach { (name, id) -> assertEquals(id, provider.id(name)) }
            assertEquals(keepId, provider.id("keep.txt"))
            assertArrayEquals(original, provider.bytes("keep.txt"))
            assertArrayEquals(incoming, provider.bytes("new.txt"))
            assertEquals("third", provider.parentName("new.txt"))
            assertEquals("second", provider.parentName("third"))
            assertEquals("first", provider.parentName("second"))
            assertEquals(remoteBefore, savedManifest(set))
            assertEquals(remoteBefore, remote.reduced())
            assertArrayEquals(original, remote.bytes("keep.txt", keep))
            assertArrayEquals(incoming, remote.bytes(target, next))
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(0, remote.fileWrites)
            assertEquals(0, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
            assertFalse(preferences.contains("replacement"))
            assertEquals(0, repository.retainedBackupRecords().length())
            assertNull(repository.lastError())
            assertFalse(repository.busy.value)
            assertTrue(repository.sets().single().lastSyncMs > 0)
            assertEquals(originalSnapshots, snapshots())
        }
    }

    @Test fun cancellingEmptyDirectoryValidationStopsFurtherQueriesAndPreservesRecoveryTree() {
        val keep = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("keep.txt" to keep))
        val keepId = provider.add("keep.txt", original)
        remote.publish("keep.txt", keep, original)
        val next = entry(incoming).copy(modifiedMs = 200)
        remote.publish("target", next, incoming)
        val remoteBefore = remote.reduced()
        val targetId = provider.addDirectory("target")
        val originalIds = linkedMapOf("keep.txt" to keepId, "target" to targetId)
        var cancelParent = ""
        var sentinelParent = ""
        for (branch in 0 until 6) {
            var parent = targetId
            for (depth in 0 until 8) {
                val name = "branch-$branch-depth-$depth"
                parent = provider.addDirectory(name, parent)
                originalIds[name] = parent
                if (branch == 0 && depth == 1) cancelParent = parent
                if (branch == 5 && depth == 7) sentinelParent = parent
            }
        }
        val sentinelName = ".centeralsync-recovery-sentinel"
        val sentinelBytes = "retained recovery bytes".toByteArray()
        originalIds[sentinelName] = provider.add(sentinelName, sentinelBytes, sentinelParent)
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val saved = preferences.getString("manifest.${set.id}", null)
        assertTrue(preferences.edit().putString("last_error", "Earlier unresolved error").commit())
        fun snapshots() = context.cacheDir.listFiles().orEmpty()
            .filter { it.name.startsWith("sync-download-") && it.name.endsWith(".snapshot") }
            .map { it.name }.toSet()
        val originalSnapshots = snapshots()
        var armed = false
        var injected = false
        var queriesAtCancellation = -1
        val laterQueryParents = mutableListOf<String>()
        var returnedNormally = false
        var caught: CancellationException? = null
        lateinit var operation: Job
        remote.beforeFileRead = { armed = true }
        provider.afterChildQuery = { parent, _ ->
            if (armed) {
                if (injected) laterQueryParents += parent
                else if (parent == cancelParent) {
                    injected = true
                    queriesAtCancellation = provider.queryCalls
                    // The nested cursor is returned normally; the owner must close it.
                    operation.cancel(CancellationException("Stop checking the original folder"))
                }
            }
        }
        try {
            runBlocking {
                operation = launch(start = CoroutineStart.LAZY) {
                    try {
                        repository.sync(set)
                        returnedNormally = true
                    } catch (cancelled: CancellationException) {
                        caught = cancelled
                        throw cancelled
                    }
                }
                operation.start()
                withTimeout(10_000) { operation.join() }
            }
        } finally {
            remote.beforeFileRead = null
            provider.afterChildQuery = null
        }
        // Inspect counters before any further repository or provider observation.
        assertTrue(injected)
        assertEquals(queriesAtCancellation, provider.queryCalls)
        assertTrue(laterQueryParents.isEmpty())
        assertEquals(provider.queryCalls, provider.childCursorCloses)
        assertEquals(listOf(0, 0, 0, 0), provider.mutationCounts())
        assertTrue(operation.isCancelled)
        assertNotNull(caught)
        assertFalse(returnedNormally)
        assertEquals(originalIds.keys, provider.names().toSet())
        originalIds.forEach { (name, id) -> assertEquals(id, provider.id(name)) }
        assertTrue(provider.isDirectory("target"))
        assertArrayEquals(ByteArray(0), provider.bytes("target"))
        assertArrayEquals(original, provider.bytes("keep.txt"))
        assertArrayEquals(sentinelBytes, provider.bytes(sentinelName))
        assertEquals(saved, preferences.getString("manifest.${set.id}", null))
        assertEquals(mapOf("keep.txt" to keep), savedManifest(set))
        assertEquals(remoteBefore, remote.reduced())
        assertArrayEquals(original, remote.bytes("keep.txt", keep))
        assertArrayEquals(incoming, remote.bytes("target", next))
        assertTrue(remote.appendedPaths.isEmpty())
        assertEquals(0, remote.fileWrites)
        assertEquals(0, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
        assertFalse(preferences.contains("replacement"))
        assertEquals(0, repository.retainedBackupRecords().length())
        assertEquals("Earlier unresolved error", repository.lastError())
        assertEquals(0L, repository.sets().single().lastSyncMs)
        assertFalse(repository.busy.value)
        assertEquals(originalSnapshots, snapshots())

        repository = retryRepository()
        val report = runBlocking { withTimeout(10_000) { repository.sync(repository.sets().single()) } }
        assertEquals(1, report.downloaded)
        assertEquals(0, report.uploaded)
        assertEquals(0, report.conflicts)
        assertFalse(provider.isDirectory("target"))
        assertNotEquals(targetId, provider.id("target"))
        assertArrayEquals(incoming, provider.bytes("target"))
        val backups = repository.retainedBackupRecords()
        assertEquals(1, backups.length())
        val backup = backups.getJSONObject(0)
        assertEquals(targetId, backup.getString("id"))
        assertTrue(backup.getBoolean("directory"))
        assertEquals("target", backup.getString("path"))
        assertEquals(targetId, provider.id(backup.getString("name")))
        originalIds.filterKeys { it != "target" }.forEach { (name, id) -> assertEquals(id, provider.id(name)) }
        assertArrayEquals(original, provider.bytes("keep.txt"))
        assertArrayEquals(sentinelBytes, provider.bytes(sentinelName))
        assertEquals(0, provider.deleteCalls)
        assertEquals(remoteBefore, savedManifest(set))
        assertEquals(remoteBefore, remote.reduced())
        assertArrayEquals(original, remote.bytes("keep.txt", keep))
        assertArrayEquals(incoming, remote.bytes("target", next))
        assertTrue(remote.appendedPaths.isEmpty())
        assertEquals(0, remote.fileWrites)
        assertEquals(0, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
        assertFalse(preferences.contains("replacement"))
        assertNull(repository.lastError())
        assertFalse(repository.busy.value)
        assertTrue(repository.sets().single().lastSyncMs > 0)
        assertEquals(originalSnapshots, snapshots())
    }

    private fun checkCancelledMutationRecovery(deleting: Boolean) {
        for (platformCancellation in listOf(false, true)) for (failRollback in listOf(false, true)) {
            prepareProvider()
            val before = entry(original)
            val baseline = mapOf("original.txt" to before)
            val (set, remote) = prepareRetrySync(baseline)
            provider.add("original.txt", original)
            val next = if (deleting) Entry("", 0, 200, true, origin, 0)
                else entry(incoming).copy(modifiedMs = 200)
            remote.publish("original.txt", next, if (deleting) null else incoming)
            val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val rawManifest = preferences.getString("manifest.${set.id}", null)
            assertTrue(preferences.edit().putString("last_error", "Earlier unresolved error").commit())
            val cancelled: Exception = if (platformCancellation)
                android.os.OperationCanceledException("Fixture provider cancellation")
            else CancellationException("Fixture coroutine cancellation")
            var claims = 0
            provider.afterOriginalClaim = {
                provider.afterOriginalClaim = null
                claims++
                throw cancelled
            }
            provider.failRecovery = failRollback

            val failure = assertThrows(Exception::class.java) { runBlocking { repository.sync(set) } }
            assertEquals(1, claims)
            assertTrue(generateSequence<Throwable>(failure) { it.cause }.take(16).any { it === cancelled })
            assertFalse(repository.busy.value)
            assertEquals(rawManifest, preferences.getString("manifest.${set.id}", null))
            assertEquals(0L, repository.sets().single().lastSyncMs)
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(0, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
            assertEquals(0, provider.originalDeleteCalls)
            if (failRollback) {
                // Recovery failure stays actionable; it must not disappear as cancellation.
                assertFalse(failure is CancellationException)
                assertFalse(failure is android.os.OperationCanceledException)
                assertTrue(cancelled.suppressed.isNotEmpty())
                assertEquals(failure.message, preferences.getString("last_error", null))
                assertTrue(preferences.contains("replacement"))
                val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
                assertArrayEquals(original, provider.bytes(backup))
                assertFalse(provider.names().contains("original.txt"))
            } else {
                assertTrue(failure is CancellationException)
                assertEquals("Earlier unresolved error", preferences.getString("last_error", null))
                assertArrayEquals(original, provider.bytes("original.txt"))
                assertFalse(preferences.contains("replacement"))
                assertFalse(provider.names().any { it.startsWith(".centeralsync-") })
                assertEquals(0, repository.retainedBackupRecords().length())
            }

            provider.failRecovery = false
            repository = retryRepository()
            val report = runBlocking { repository.sync(set) }
            assertEquals(1, report.downloaded)
            assertEquals(0, report.uploaded)
            assertEquals(mapOf("original.txt" to next), savedManifest(set))
            if (deleting) assertFalse(provider.names().contains("original.txt"))
            else assertArrayEquals(incoming, provider.bytes("original.txt"))
            val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
            assertArrayEquals(original, provider.bytes(backup))
            assertFalse(preferences.contains("replacement"))
            assertNull(repository.lastError())
            assertFalse(repository.busy.value)
            assertTrue(repository.sets().single().lastSyncMs > 0L)
            assertEquals(0, provider.originalDeleteCalls)
        }
    }

    @Test fun failedPublishRestoresOriginalAndClearsRecoveryJournal() {
        provider.failPublish = true
        assertThrows(Exception::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-") })
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertNull(prefs.getString("replacement", null))
        assertEquals(0, repository.retainedBackupRecords().length())
        val expected = "Original restored at original.txt.\nRestored folder: root (test.documents)\n0 sync backup(s) retained.\n"
        assertEquals(expected, repository.lastInfo())
        // The removed owner record is not needed after the repository is recreated.
        assertEquals(SyncInfoNotice(expected), SyncRepository(context).lastInfoNotice())

        // Cut after the restore rename/journal identity save, before catalog removal.
        prepareProvider()
        prepareCatalog()
        provider.failPublish = true
        provider.changeIdentityOnRename = true
        retrySql("CREATE TRIGGER reject_backup_forget BEFORE DELETE ON backup_records BEGIN SELECT RAISE(ABORT, 'injected restored catalog removal failure'); END")
        assertThrows(IllegalStateException::class.java) { replace() }
        val pending = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val journal = JSONObject(pending.getString("replacement", null)!!)
        assertNotEquals(journal.getString("backup_id"), journal.getString("original_id"))
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(1, repository.retainedBackupRecords().length())
        val renames = provider.renameCalls
        retrySql("DROP TRIGGER reject_backup_forget")
        repository = SyncRepository(context)
        repository.recoverReplacement()
        assertEquals(renames, provider.renameCalls)
        assertEquals(0, provider.originalDeleteCalls)
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertFalse(pending.contains("replacement"))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-") })
        assertEquals(0, repository.retainedBackupRecords().length())
        assertEquals(expected, repository.lastInfo())
        assertEquals(SyncInfoNotice(expected), SyncRepository(context).lastInfoNotice())
        repository.recoverReplacement()
        assertEquals(expected, repository.lastInfo())
    }

    @Test fun failedPublishNoticesDistinguishTheSameRelativePathInTwoRoots() {
        provider.failPublish = true
        assertThrows(Exception::class.java) { replace() }
        val first = repository.lastInfo()!!
        assertArrayEquals(original, provider.bytes("original.txt"))
        val firstDocument = runBlocking { repository.scanTree(tree) }.single()
        val otherTree = DocumentsContract.buildTreeDocumentUri("test.documents", "other-root")
        val otherId = provider.add("original.txt", original, parent = "other-root")
        val snapshot = File.createTempFile("incoming-other-", ".snapshot", context.cacheDir)
        try {
            snapshot.writeBytes(incoming)
            assertThrows(Exception::class.java) {
                repository.writeDocument(otherTree, "original.txt", snapshot, entry(incoming), entry(original))
            }
        } finally {
            snapshot.delete()
        }
        val expected = "Original restored at original.txt.\nRestored folder: other-root (test.documents)\n0 sync backup(s) retained.\n"
        assertEquals(expected, repository.lastInfo())
        assertNotEquals(first, expected)
        assertEquals(SyncInfoNotice(expected), SyncRepository(context).lastInfoNotice())
        val otherDocument = DocumentsContract.buildDocumentUriUsingTree(otherTree, otherId)
        for (uri in listOf(firstDocument.uri, otherDocument)) {
            assertArrayEquals(original, context.contentResolver.openInputStream(uri)!!.use { it.readBytes() })
        }
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertNull(prefs.getString("replacement", null))
        assertEquals(0, repository.retainedBackupRecords().length())
        assertFalse(provider.names().any { it.startsWith(".centeralsync-") })
    }

    @Test fun restoredNoticeFallsBackToRecordedRootWithoutBlockingRecordRemoval() {
        // Fault-inject only the completed recovery bookkeeping boundary: an unreadable
        // presentation label must not prevent its already restored record being removed.
        val recordedTree = "legacy-root-without-a-tree-uri"
        val journal = JSONObject().put("tree", recordedTree).put("path", "notes/original.txt")
        val record = JSONObject().put("tree", recordedTree).put("id", "restored-id")
            .put("path", "notes/original.txt").put("name", ".centeralsync-backup-restored")
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.edit().putString("retained_backups", JSONArray().put(record).toString()).commit())
        val mutations = provider.mutationCounts()
        val writer = SyncRepository::class.java.getDeclaredMethod("forgetRestoredBackup", JSONObject::class.java, String::class.java)
        writer.isAccessible = true
        writer.invoke(repository, journal, "restored-id")
        val expected = "Original restored at notes/original.txt.\nRestored folder: $recordedTree\n0 sync backup(s) retained.\n"
        assertEquals(expected, repository.lastInfo())
        assertEquals(SyncInfoNotice(expected), SyncRepository(context).lastInfoNotice())
        assertEquals(0, repository.retainedBackupRecords().length())
        assertEquals(mutations, provider.mutationCounts())
        assertArrayEquals(original, provider.bytes("original.txt"))
    }

    @Test fun failedRollbackRetainsOriginalBackupAndCanRecoverOnNextAttempt() {
        provider.failPublish = true
        provider.failRecovery = true
        assertThrows(IllegalStateException::class.java) { replace() }
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(original, provider.bytes(backup))
        assertNotNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
        provider.failRecovery = false
        repository.recoverReplacement()
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-") })
    }

    @Test fun successfulReplacementPublishesVerifiedBytesAndRetainsOriginalBackup() {
        replace()
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(original, provider.bytes(backup))
        assertTrue(repository.lastInfo()!!.contains(backup))
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun caseRenameKeepsOldBytesWhilePublishingNewSpelling() {
        provider.remove("original.txt")
        provider.add("Readme.txt", original)
        provider.changeIdentityOnRename = true
        val tombstone = Entry("", 0, 124, true, origin, 0)
        val incomingEntry = entry(original).copy(modifiedMs = 124)
        val merged = mapOf("Readme.txt" to tombstone, "README.txt" to incomingEntry)
        assertEquals(merged, parseManifest(manifestJson(merged).toString()))

        repository.deleteDocument(tree, "Readme.txt", entry(original))
        val snapshot = File.createTempFile("incoming-", ".snapshot", context.cacheDir)
        try {
            snapshot.writeBytes(original)
            repository.writeDocument(tree, "README.txt", snapshot, incomingEntry, null)
        } finally {
            snapshot.delete()
        }
        assertEquals(listOf("README.txt"), runBlocking { repository.scanTree(tree) }.map { it.path })
        assertArrayEquals(original, provider.bytes("README.txt"))
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(original, provider.bytes(backup))
        assertEquals(0, provider.originalDeleteCalls)
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun oldSpellingTombstoneDoesNotClaimAlreadyRenamedDocument() {
        provider.remove("original.txt")
        provider.add("README.txt", incoming)
        val tombstone = Entry("", 0, 124, true, origin, 0)
        validateManifest(mapOf("Readme.txt" to tombstone, "README.txt" to entry(incoming)))

        repository.deleteDocument(tree, "Readme.txt", null)
        repository.deleteDocument(tree, "Readme.txt", tombstone)
        assertThrows(IllegalStateException::class.java) {
            repository.deleteDocument(tree, "Readme.txt", entry(original))
        }
        assertEquals(listOf("README.txt"), provider.names())
        assertArrayEquals(incoming, provider.bytes("README.txt"))
        assertEquals(0, provider.deleteCalls)
        assertEquals(0, provider.stageWriteCalls)
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun caseInsensitiveSyncReceivesRenameRepeatsAndReceivesRenameBack() {
        val prior = entry(original)
        val (set, remote) = prepareCaseInsensitiveSync(mapOf("Readme.txt" to prior))
        provider.add("Readme.txt", original)
        provider.changeIdentityOnRename = true
        val tombstone = Entry("", 0, 124, true, origin, 0)
        val renamed = prior.copy(modifiedMs = 124)
        remote.publish("Readme.txt", tombstone)
        remote.publish("README.txt", renamed, original)

        assertEquals(2, runBlocking { repository.sync(set) }.downloaded)
        assertEquals(listOf("README.txt"), visiblePaths())
        assertArrayEquals(original, provider.bytes("README.txt"))
        assertEquals(mapOf("Readme.txt" to tombstone, "README.txt" to renamed), savedManifest(set))
        val afterFirst = provider.mutationCounts()
        val readsAfterFirst = remote.fileReads
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        assertEquals(afterFirst, provider.mutationCounts())
        assertEquals(readsAfterFirst, remote.fileReads)

        val renamedBack = prior.copy(modifiedMs = 126)
        remote.publish("README.txt", tombstone.copy(modifiedMs = 125))
        remote.publish("Readme.txt", renamedBack, original)
        assertEquals(2, runBlocking { repository.sync(set) }.downloaded)
        assertEquals(listOf("Readme.txt"), visiblePaths())
        assertArrayEquals(original, provider.bytes("Readme.txt"))
        val backups = provider.names().filter { it.startsWith(".centeralsync-backup-") }
        assertEquals(2, backups.size)
        backups.forEach { assertArrayEquals(original, provider.bytes(it)) }
        assertEquals(0, provider.originalDeleteCalls)
        val afterBack = provider.mutationCounts()
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        assertEquals(afterBack, provider.mutationCounts())
        assertTrue(savedManifest(set).getValue("README.txt").deleted)
        assertEquals(renamedBack, savedManifest(set)["Readme.txt"])
    }

    @Test fun caseInsensitiveSyncPreservesAlreadyRenamedDestination() {
        val prior = entry(original)
        val (set, remote) = prepareCaseInsensitiveSync(mapOf("Readme.txt" to prior))
        provider.add("README.txt", original)
        remote.publish("Readme.txt", Entry("", 0, 124, true, origin, 0))
        remote.publish("README.txt", prior.copy(modifiedMs = 124), original)
        val before = provider.mutationCounts()

        assertEquals(0, runBlocking { repository.sync(set) }.downloaded)
        assertEquals(before, provider.mutationCounts())
        assertEquals(0, remote.fileReads)
        assertEquals(listOf("README.txt"), visiblePaths())
        assertArrayEquals(original, provider.bytes("README.txt"))
        assertTrue(savedManifest(set).getValue("Readme.txt").deleted)
        assertFalse(savedManifest(set).getValue("README.txt").deleted)
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
    }

    @Test fun caseInsensitiveSyncMissingOldSpellingCannotClaimNewDestination() {
        val (set, remote) = prepareCaseInsensitiveSync(emptyMap())
        provider.add("README.txt", original)
        val tombstone = Entry("", 0, 124, true, origin, 0)
        remote.publish("Readme.txt", tombstone)
        remote.publish("README.txt", entry(original).copy(modifiedMs = 124), original)
        val before = provider.mutationCounts()

        runBlocking { repository.sync(set) }
        assertEquals(before, provider.mutationCounts())
        assertEquals(0, remote.fileReads)
        assertEquals(listOf("README.txt"), visiblePaths())
        assertArrayEquals(original, provider.bytes("README.txt"))
        assertThrows(IllegalStateException::class.java) {
            repository.deleteDocument(tree, "Readme.txt", entry(original))
        }
        assertEquals(before, provider.mutationCounts())
        assertArrayEquals(original, provider.bytes("README.txt"))
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
    }

    @Test fun caseInsensitiveSyncRejectsThirdLiveAliasBeforeDocumentMutations() {
        val independent = "independent local bytes".toByteArray()
        val baseline = mapOf("readme.txt" to entry(independent))
        val (set, remote) = prepareCaseInsensitiveSync(baseline)
        provider.add("readme.txt", independent)
        remote.publish("Readme.txt", Entry("", 0, 124, true, origin, 0))
        remote.publish("README.txt", entry(original).copy(modifiedMs = 124), original)
        val before = provider.mutationCounts()

        assertThrows(IllegalArgumentException::class.java) { runBlocking { repository.sync(set) } }
        assertEquals(before, provider.mutationCounts())
        assertEquals(listOf("readme.txt"), visiblePaths())
        assertArrayEquals(independent, provider.bytes("readme.txt"))
        assertEquals(baseline, savedManifest(set))
        assertEquals(0, remote.fileReads)
        assertEquals(0, remote.fileWrites)
        assertTrue(remote.appendedPaths.isEmpty())
    }

    @Test fun caseInsensitiveSyncPreservesLateDestinationAfterRetainingOldName() {
        assertLateCaseDestinationSurvives("README.txt")
    }

    @Test fun caseInsensitiveSyncPreservesLateThirdSpellingAfterRetainingOldName() {
        assertLateCaseDestinationSurvives("readme.txt")
    }

    private fun assertLateCaseDestinationSurvives(lateName: String) {
        val prior = entry(original)
        val baseline = mapOf("Readme.txt" to prior)
        val (set, remote) = prepareCaseInsensitiveSync(baseline)
        provider.add("Readme.txt", original)
        val late = "late destination bytes".toByteArray()
        provider.beforeStageCreate = {
            provider.beforeStageCreate = null
            val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
            assertArrayEquals(original, provider.bytes(backup))
            val retained = SyncRepository(context).retainedBackupRecords()
            assertEquals(1, retained.length())
            provider.add(lateName, late)
        }
        remote.publish("Readme.txt", Entry("", 0, 124, true, origin, 0))
        remote.publish("README.txt", prior.copy(modifiedMs = 124), original)

        assertThrows(Exception::class.java) { runBlocking { repository.sync(set) } }
        assertEquals(listOf(lateName), visiblePaths())
        assertArrayEquals(late, provider.bytes(lateName))
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(original, provider.bytes(backup))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-stage-") })
        assertEquals(baseline, savedManifest(set))
        assertEquals(0, provider.originalDeleteCalls)
        assertEquals(1, provider.stageWriteCalls)
        assertEquals(1, remote.fileReads)
        assertEquals(0, remote.fileWrites)
        assertTrue(remote.appendedPaths.isEmpty())
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun caseInsensitiveLocalRenameAndRenameBackPublishSafePrefixes() {
        val prior = entry(original)
        val (set, remote) = prepareCaseInsensitiveSync(mapOf("Readme.txt" to prior))
        provider.add("Readme.txt", original)
        provider.changeIdentityOnRename = true
        remote.publish("Readme.txt", prior, original)

        renameVisible("Readme.txt", "README.txt")
        val afterRename = provider.mutationCounts()
        runBlocking { repository.sync(set) }
        assertEquals(afterRename, provider.mutationCounts())
        assertEquals(listOf("Readme.txt", "README.txt"), remote.appendedPaths)
        assertEquals(remote.reduced(), savedManifest(set))

        renameVisible("README.txt", "Readme.txt")
        val afterRenameBack = provider.mutationCounts()
        runBlocking { repository.sync(set) }
        assertEquals(afterRenameBack, provider.mutationCounts())
        assertEquals(listOf("Readme.txt", "README.txt", "README.txt", "Readme.txt"), remote.appendedPaths)
        assertEquals(remote.reduced(), savedManifest(set))
        assertEquals(listOf("Readme.txt"), visiblePaths())
        assertArrayEquals(original, provider.bytes("Readme.txt"))
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        assertEquals(afterRenameBack, provider.mutationCounts())
        assertEquals(0, provider.originalDeleteCalls)

        // A newly selected long name must stop the entire payload phase, including an
        // otherwise valid download. The provider supports the name for legacy recovery.
        prepareProvider()
        val longName = "\u00e9".repeat(128)
        val (unpublishedSet, unpublishedRemote) = prepareRetrySync(emptyMap())
        provider.add(longName, original)
        unpublishedRemote.publish("a-download.txt", entry(incoming), incoming)
        val beforeRejectedSync = provider.mutationCounts()
        val failure = assertThrows(IllegalArgumentException::class.java) {
            runBlocking { repository.sync(unpublishedSet) }
        }
        assertTrue(failure.message.orEmpty().contains(longName))
        assertTrue(failure.message.orEmpty().contains("device where it was created"))
        assertEquals(beforeRejectedSync, provider.mutationCounts())
        assertEquals(0, unpublishedRemote.fileReads)
        assertEquals(0, unpublishedRemote.fileWrites)
        assertTrue(unpublishedRemote.appendedPaths.isEmpty())
        assertTrue(savedManifest(unpublishedSet).isEmpty())
        assertArrayEquals(original, provider.bytes(longName))

        // Existing history must remain repairable from either endpoint. In particular,
        // rejecting during scan would prevent the remote deletion case from progressing.
        for (repair in listOf("local-rename", "local-delete", "remote-delete")) {
            prepareProvider()
            val legacy = entry(original)
            val (legacySet, legacyRemote) = prepareRetrySync(mapOf(longName to legacy))
            provider.add(longName, original)
            legacyRemote.publish(longName, legacy, original)
            when (repair) {
                "local-rename" -> renameVisible(longName, "shortened.txt")
                "local-delete" -> provider.remove(longName)
                else -> legacyRemote.publish(longName, Entry("", 0, 2_000, true, origin, 0))
            }
            val beforeRepair = provider.mutationCounts()
            runBlocking { repository.sync(legacySet) }
            assertTrue(savedManifest(legacySet).getValue(longName).deleted)
            assertEquals(legacyRemote.reduced(), savedManifest(legacySet))
            if (repair == "local-rename") {
                assertEquals(listOf(longName, "shortened.txt"), legacyRemote.appendedPaths)
                assertEquals(listOf("shortened.txt"), visiblePaths())
                assertArrayEquals(original, provider.bytes("shortened.txt"))
            } else {
                assertTrue(visiblePaths().isEmpty())
                assertEquals(0, legacyRemote.fileWrites)
                if (repair == "remote-delete") {
                    assertTrue(legacyRemote.appendedPaths.isEmpty())
                    val backups = repository.retainedBackupRecords()
                    assertEquals(1, backups.length())
                    assertArrayEquals(original, provider.bytes(backups.getJSONObject(0).getString("name")))
                } else assertEquals(listOf(longName), legacyRemote.appendedPaths)
            }
            if (repair != "remote-delete") assertEquals(beforeRepair, provider.mutationCounts())
            val afterRepair = provider.mutationCounts()
            assertEquals(SyncReport(), runBlocking { repository.sync(legacySet) })
            assertEquals(afterRepair, provider.mutationCounts())
        }
    }

    @Test fun caseSensitiveParentRenameRepeatsAndRenamesBackWithOriginalBackups() {
        val prior = entry(original)
        val untouched = entry(incoming)
        val baseline = mapOf("Docs/a.txt" to prior, "untouched/keep.txt" to untouched)
        val (set, remote) = prepareCaseInsensitiveSync(baseline)
        provider.caseInsensitiveNames = false
        provider.changeIdentityOnRename = true
        provider.add("a.txt", original, provider.addDirectory("Docs"))
        provider.add("keep.txt", incoming, provider.addDirectory("untouched"))
        val tombstone = Entry("", 0, 124, true, origin, 0)
        val renamed = prior.copy(modifiedMs = 124)
        remote.publish("untouched/keep.txt", untouched, incoming)
        remote.publish("Docs/a.txt", tombstone)
        remote.publish("docs/a.txt", renamed, original)

        assertEquals(2, runBlocking { repository.sync(set) }.downloaded)
        assertEquals(listOf("docs/a.txt", "untouched/keep.txt"), visiblePaths().sorted())
        assertTrue(provider.isDirectory("Docs"))
        assertTrue(provider.isDirectory("docs"))
        assertArrayEquals(original, provider.bytes("a.txt"))
        assertArrayEquals(incoming, provider.bytes("keep.txt"))
        assertEquals(remote.reduced(), savedManifest(set))
        val firstBackup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(original, provider.bytes(firstBackup))
        val afterFirst = provider.mutationCounts()
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        assertEquals(afterFirst, provider.mutationCounts())

        remote.publish("docs/a.txt", tombstone.copy(modifiedMs = 125))
        remote.publish("Docs/a.txt", prior.copy(modifiedMs = 126), original)
        assertEquals(2, runBlocking { repository.sync(set) }.downloaded)
        assertEquals(listOf("Docs/a.txt", "untouched/keep.txt"), visiblePaths().sorted())
        assertArrayEquals(original, provider.bytes("a.txt"))
        assertArrayEquals(incoming, provider.bytes("keep.txt"))
        val backups = provider.names().filter { it.startsWith(".centeralsync-backup-") }
        assertEquals(2, backups.size)
        backups.forEach { assertArrayEquals(original, provider.bytes(it)) }
        assertEquals(remote.reduced(), savedManifest(set))
        val afterBack = provider.mutationCounts()
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        assertEquals(afterBack, provider.mutationCounts())
        assertEquals(0, provider.originalDeleteCalls)
        assertEquals(0, provider.directoryDeleteCalls)
    }

    @Test fun caseInsensitiveParentCreateRejectionPreservesBytesAndCommittedManifest() {
        assertParentCaseConflictBeforeStaging("reject")
    }

    @Test fun caseInsensitiveParentCreateSuffixIsRejectedBeforeStagingBytes() {
        assertParentCaseConflictBeforeStaging("suffix")
    }

    @Test fun caseInsensitiveParentCreateReuseIsRejectedBeforeStagingBytes() {
        assertParentCaseConflictBeforeStaging("reuse")
    }

    private fun assertParentCaseConflictBeforeStaging(mode: String) {
        val prior = entry(original)
        val baseline = mapOf("Docs/a.txt" to prior)
        val (set, remote) = prepareCaseInsensitiveSync(baseline)
        provider.collidingDirectoryCreate = mode
        val parent = provider.addDirectory("Docs")
        provider.add("a.txt", original, parent)
        remote.publish("Docs/a.txt", Entry("", 0, 124, true, origin, 0))
        remote.publish("docs/a.txt", prior.copy(modifiedMs = 124), original)

        // Refusal on an insensitive provider is not successful directory recasing.
        val failure = assertThrows(Exception::class.java) { runBlocking { repository.sync(set) } }
        assertTrue(failure.message!!.contains("file manager"))
        assertTrue(repository.lastError()!!.contains("docs"))
        assertEquals(baseline, savedManifest(set))
        assertTrue(visiblePaths().isEmpty())
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(original, provider.bytes(backup))
        assertEquals(0, provider.originalDeleteCalls)
        assertEquals(0, provider.directoryDeleteCalls)
        assertEquals(1, provider.createCalls)
        assertEquals(0, provider.stageWriteCalls)
        assertFalse(provider.names().contains("a.txt"))
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun createdParentWithWrongAuthorityIsRejectedBeforeAnyFileStaging() {
        assertInvalidCreatedParentPreservesExistingFile("wrong_authority")
    }

    @Test fun createdParentWithWrongReturnedIdIsRejectedBeforeAnyFileStaging() {
        assertInvalidCreatedParentPreservesExistingFile("wrong_id")
    }

    @Test fun createdParentWithReusedIdIsRejectedBeforeAnyFileStaging() {
        assertInvalidCreatedParentPreservesExistingFile("reused_id")
    }

    @Test fun createdParentWithFileTypeIsRejectedBeforeAnyFileStaging() {
        assertInvalidCreatedParentPreservesExistingFile("file")
    }

    private fun assertInvalidCreatedParentPreservesExistingFile(result: String) {
        val kept = entry(incoming)
        val baseline = mapOf("keep.txt" to kept)
        val (set, remote) = prepareCaseInsensitiveSync(baseline)
        provider.add("keep.txt", incoming)
        provider.directoryCreateResult = result
        remote.publish("keep.txt", kept, incoming)
        remote.publish("docs/a.txt", entry(original), original)

        val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        assertTrue(failure.message!!.contains("file manager"))
        assertArrayEquals(incoming, provider.bytes("keep.txt"))
        assertEquals(baseline, savedManifest(set))
        assertEquals(1, provider.createCalls)
        assertEquals(0, provider.stageWriteCalls)
        assertEquals(0, provider.renameCalls)
        assertEquals(0, provider.deleteCalls)
        assertFalse(provider.names().any { it.startsWith(".centeralsync-stage-") || it == "a.txt" })
        assertTrue(remote.appendedPaths.isEmpty())
        assertEquals(0, remote.fileWrites)
        if (result == "file") assertArrayEquals(ByteArray(0), provider.bytes("docs"))
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun concurrentLocalEditIsPreservedWhenDownloadWasBasedOnOlderScan() {
        provider.bytesFile("original.txt").writeBytes("new local edit".toByteArray())
        assertThrows(IllegalStateException::class.java) { replace() }
        assertArrayEquals("new local edit".toByteArray(), provider.bytes("original.txt"))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-") })
    }

    @Test fun committedDestinationChangedBytesCannotDiscardOriginalBackup() {
        leaveCommittedJournal()
        provider.bytesFile("original.txt").writeBytes("changed after publication".toByteArray())
        val deleteCalls = provider.deleteCalls
        assertThrows(IllegalStateException::class.java) { repository.recoverReplacement() }
        assertEquals(deleteCalls, provider.deleteCalls)
        assertArrayEquals(original, provider.bytes(provider.names().single { it.startsWith(".centeralsync-backup-") }))
    }

    @Test fun committedDestinationMissingCannotDiscardOriginalBackup() {
        leaveCommittedJournal()
        provider.remove("original.txt")
        assertThrows(IllegalStateException::class.java) { repository.recoverReplacement() }
        assertArrayEquals(original, provider.bytes(provider.names().single { it.startsWith(".centeralsync-backup-") }))
    }

    @Test fun committedDestinationWithReusedNameButDifferentIdentityKeepsBackup() {
        leaveCommittedJournal()
        provider.remove("original.txt")
        provider.add("original.txt", incoming)
        assertThrows(IllegalStateException::class.java) { repository.recoverReplacement() }
        assertArrayEquals(original, provider.bytes(provider.names().single { it.startsWith(".centeralsync-backup-") }))
    }

    @Test fun reusedStagingIdentityCannotTruncateOriginal() {
        provider.reuseOriginalForStage = true
        assertThrows(Exception::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(0, provider.stageWriteCalls)
    }

    @Test fun providerChangingStagingNameFailsBeforeOpeningForTruncation() {
        provider.changeStageName = true
        assertThrows(Exception::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(0, provider.stageWriteCalls)
    }

    @Test fun failedPreferenceCommitRestoresPreviousValueAndType() {
        val actual = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        actual.edit().putInt("typed", 42).commit()
        val failing = FailingPreferences(actual)
        val repositoryWithFailure = SyncRepository(object : ContextWrapper(context) {
            override fun getSharedPreferences(name: String, mode: Int) = failing
        })
        failing.failNext = true
        assertThrows(IllegalStateException::class.java) {
            repositoryWithFailure.commitChecked(failing.edit().putString("typed", "changed"), listOf("typed"), "Injected disk failure")
        }
        assertEquals(42, actual.getInt("typed", 0))
        failing.failNext = true
        assertThrows(IllegalStateException::class.java) {
            repositoryWithFailure.commitChecked(failing.edit().putString("replacement", "new journal"), listOf("replacement"), "Injected disk failure")
        }
        assertFalse(actual.contains("replacement"))
        val (set, _) = prepareCaseInsensitiveSync(emptyMap())
        provider.add("fresh.txt", incoming)
        val originalSets = actual.getString("sets", null)
        val key = LOCAL_RESULT_PREFIX + set.id
        actual.edit().putString("last_error", "Existing cleanup error").commit()
        failing.failResult = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repositoryWithFailure.sync(set) } }
        assertEquals(originalSets, actual.getString("sets", null))
        assertFalse(actual.contains(key))
        assertTrue(repositoryWithFailure.lastError().orEmpty().contains("Cannot save sync result"))
        runBlocking { repositoryWithFailure.sync(set) }
        val savedResult = actual.getString(key, null)
        val savedSets = actual.getString("sets", null)
        assertTrue(repositoryWithFailure.localResults().getValue(set.id) is SyncLocalResultView.Recorded)
        failing.failResult = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repositoryWithFailure.sync(set) } }
        assertEquals(savedResult, actual.getString(key, null))
        assertEquals(savedSets, actual.getString("sets", null))
    }

    @Test fun failedCommittedJournalWriteRollsBackInsteadOfDiscardingOriginal() {
        val actual = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val failing = FailingPreferences(actual)
        repository = SyncRepository(object : ContextWrapper(context) {
            override fun getSharedPreferences(name: String, mode: Int) = failing
        })
        failing.failCommitted = true
        assertThrows(Exception::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-backup-") })
        val recoveryName = provider.names().single { it.startsWith(".centeralsync-recovery-") }
        assertArrayEquals(incoming, provider.bytes(recoveryName))
        assertNull(actual.getString("replacement", null))
        val prefix = "Original restored at original.txt.\nRestored folder: root (test.documents)\n"
        val canonical = "1 sync backup(s) retained.\noriginal.txt -> $recoveryName"
        assertEquals(prefix + canonical, repository.lastInfo())
        val record = repository.retainedBackupRecords().getJSONObject(0)
        assertEquals(tree.toString(), record.getString("tree"))
        val notice = repository.lastInfoNotice()!!
        assertNull(notice.backupCount)
        assertTrue(notice.text.startsWith(prefix + "1 sync backup(s) retained.\n"))
        assertTrue(notice.text.contains("Folder: root (test.documents)\nOriginal location: original.txt\nRetained backup name: $recoveryName"))
        assertEquals(prefix + canonical, repository.lastInfo())
    }

    @Test fun providerChangingIdsOnRenameKeepsExactVerifiedJournalIdentities() {
        provider.changeIdentityOnRename = true
        replace()
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        assertArrayEquals(original, provider.bytes(provider.names().single { it.startsWith(".centeralsync-backup-") }))
    }

    @Test fun directoryToFileRetainsDirectoryBackupAndReportsItsPath() {
        provider.remove("original.txt")
        provider.addDirectory("original.txt")
        replace(expected = null)
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertTrue(provider.isDirectory(backup))
        assertTrue(repository.lastInfo()!!.contains(backup))
        assertEquals(0, provider.directoryDeleteCalls)
    }

    @Test fun lateExternalChildrenInRenamedDirectoryBackupAreNeverDeleted() {
        provider.remove("original.txt")
        provider.addDirectory("original.txt")
        provider.addLateChildToDirectoryBackup = true
        replace(expected = null)
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        assertArrayEquals("late external edit".toByteArray(), provider.bytes("late.txt"))
        assertEquals(0, provider.directoryDeleteCalls)
    }

    @Test fun deletedChildBackupDoesNotBlockDirectoryToFileAndKeepsLateEditorWrites() {
        provider.remove("original.txt")
        val directory = provider.addDirectory("original.txt")
        provider.add("child.txt", original, directory)
        java.io.FileOutputStream(provider.bytesFile("child.txt"), true).use { editor ->
            repository.deleteDocument(tree, "original.txt/child.txt", entry(original))
            val childBackup = provider.names().single { it.startsWith(".centeralsync-backup-") }
            assertArrayEquals(original, provider.bytes(childBackup))
            replace(expected = null)
            editor.write(" late child write".toByteArray())
            editor.flush()
            assertArrayEquals("original bytes late child write".toByteArray(), provider.bytes(childBackup))
        }
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        val directoryBackup = provider.names().single { it.startsWith(".centeralsync-backup-") && provider.isDirectory(it) }
        assertTrue(repository.lastInfo()!!.contains(directoryBackup))
        val childBackup = provider.names().single { it.startsWith(".centeralsync-backup-") && !provider.isDirectory(it) }
        assertEquals(directoryBackup, provider.parentName(childBackup))
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val records = repository.retainedBackupRecords()
        assertEquals(2, records.length())
        val childRecord = (0 until records.length()).map(records::getJSONObject)
            .single { it.getString("name") == childBackup }
        assertEquals("original.txt/child.txt", childRecord.getString("path"))
        val beforeNotice = prefs.all.toMap()
        val reopened = SyncRepository(context)
        val notice = reopened.lastInfoNotice()!!
        assertEquals(2, notice.backupCount)
        assertEquals("2 sync backups retained.", notice.text)
        val details = runBlocking { reopened.backupDetails() }
        assertEquals(2, details.count)
        assertEquals(notice.catalogRevision, details.revision)
        assertTrue(details.text.contains("Original location: original.txt/child.txt\nRetained backup name: $childBackup"))
        assertTrue(details.text.contains("Original location: original.txt\nRetained backup name: $directoryBackup"))
        assertFalse(details.text.contains("original.txt/$childBackup"))
        assertEquals(notice, reopened.lastInfoNotice())
        assertEquals(beforeNotice, prefs.all)
        assertEquals(listOf("original.txt"), runBlocking { repository.scanTree(tree) }.map { it.path })
        repository.recoverReplacement()
        assertEquals(0, provider.deleteCalls)
        assertEquals(0, provider.directoryDeleteCalls)
    }

    @Test fun nestedReservedPartialAndRecoveryDocumentsStayInRetainedDirectory() {
        provider.remove("original.txt")
        val directory = provider.addDirectory("original.txt")
        val nested = provider.addDirectory("nested", directory)
        val partial = incoming.copyOf(4)
        provider.add(".centeralsync-stage-interrupted", partial, nested)
        val internal = provider.addDirectory(".centeralsync", directory)
        provider.add("recoverable.bin", original, internal)
        replace(expected = null)
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        assertArrayEquals(partial, provider.bytes(".centeralsync-stage-interrupted"))
        assertArrayEquals(original, provider.bytes("recoverable.bin"))
        assertEquals(1, provider.names().count { it.startsWith(".centeralsync-backup-") && provider.isDirectory(it) })
        assertEquals(listOf("original.txt"), runBlocking { repository.scanTree(tree) }.map { it.path })
        assertEquals(0, provider.deleteCalls)
    }

    @Test fun ordinaryFileAlongsideReservedRecoveryStillBlocksDirectoryReplacement() {
        provider.remove("original.txt")
        val directory = provider.addDirectory("original.txt")
        val partial = incoming.copyOf(4)
        provider.add(".centeralsync-stage-interrupted", partial, directory)
        provider.add("keep.txt", original, directory)
        assertThrows(IllegalStateException::class.java) { replace(expected = null) }
        assertTrue(provider.isDirectory("original.txt"))
        assertArrayEquals(original, provider.bytes("keep.txt"))
        assertArrayEquals(partial, provider.bytes(".centeralsync-stage-interrupted"))
        assertFalse(context.getSharedPreferences("sync", Context.MODE_PRIVATE).contains("replacement"))
        assertEquals(0, provider.deleteCalls)
        assertEquals(0, provider.directoryDeleteCalls)
    }

    @Test fun nonemptyDirectoryCannotBeReplacedByAFile() {
        provider.remove("original.txt")
        val folder = provider.addDirectory("original.txt")
        provider.add("child.txt", original, folder)
        assertThrows(IllegalStateException::class.java) { replace(expected = null) }
        assertTrue(provider.isDirectory("original.txt"))
        assertArrayEquals(original, provider.bytes("child.txt"))
        assertEquals(0, provider.directoryDeleteCalls)
    }

    private fun repositoryWithPreferences(prefs: SharedPreferences): SyncRepository = SyncRepository(object : ContextWrapper(context) {
        override fun getSharedPreferences(name: String, mode: Int) = prefs
    })

    private fun leaveCommittedJournal() {
        val failing = FailingPreferences(context.getSharedPreferences("sync", Context.MODE_PRIVATE))
        repository = repositoryWithPreferences(failing)
        failing.failClearCount = 2
        assertThrows(Exception::class.java) { replace() }
        assertNotNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun openEditorLateWriteAfterReplacementRemainsInRetainedOriginal() {
        val file = provider.bytesFile("original.txt")
        val editor = java.io.FileOutputStream(file, true)
        editor.use {
            replace()
            it.write(" late editor write".toByteArray())
            it.flush()
        }
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(("original bytes late editor write").toByteArray(), provider.bytes(backup))
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun openEditorLateWriteAfterTombstoneClaimRemainsInRetainedOriginal() {
        java.io.FileOutputStream(provider.bytesFile("original.txt"), true).use { editor ->
            repository.deleteDocument(tree, "original.txt", entry(original))
            editor.write(" late editor write".toByteArray())
            editor.flush()
        }
        assertFalse(provider.names().contains("original.txt"))
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals("original bytes late editor write".toByteArray(), provider.bytes(backup))
        assertTrue(repository.lastInfo()!!.contains(backup))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun openEditorWriteDuringReplacementClaimRestoresLatestOriginalBytes() {
        java.io.FileOutputStream(provider.bytesFile("original.txt"), true).use { editor ->
            provider.afterOriginalClaim = { editor.write(" late claim write".toByteArray()); editor.flush() }
            assertThrows(IllegalStateException::class.java) { replace() }
        }
        assertArrayEquals("original bytes late claim write".toByteArray(), provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun openEditorWriteDuringTombstoneClaimRestoresLatestOriginalBytes() {
        java.io.FileOutputStream(provider.bytesFile("original.txt"), true).use { editor ->
            provider.afterOriginalClaim = { editor.write(" late claim write".toByteArray()); editor.flush() }
            assertThrows(IllegalStateException::class.java) { repository.deleteDocument(tree, "original.txt", entry(original)) }
        }
        assertArrayEquals("original bytes late claim write".toByteArray(), provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun editedBytesAfterReplacementClaimAreRestoredWithoutDeletingOriginal() {
        provider.editOriginalAfterClaim = true
        assertThrows(IllegalStateException::class.java) { replace() }
        assertArrayEquals("changed while claimed".toByteArray(), provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun editedBytesAfterTombstoneClaimAreRestoredWithoutDeletingOriginal() {
        provider.editOriginalAfterClaim = true
        assertThrows(IllegalStateException::class.java) { repository.deleteDocument(tree, "original.txt", entry(original)) }
        assertArrayEquals("changed while claimed".toByteArray(), provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun failedReplacementBackupBookkeepingRestoresAccessibleOriginal() {
        rejectBackupInserts()
        provider.changeIdentityOnRename = true
        assertThrows(IllegalStateException::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
        assertTrue(repository.lastInfo()!!.startsWith("Original restored at original.txt.\n"))
        assertEquals(0, repository.retainedBackupRecords().length())
    }

    @Test fun failedTombstoneBackupBookkeepingRestoresAccessibleOriginal() {
        rejectBackupInserts()
        provider.changeIdentityOnRename = true
        assertThrows(IllegalStateException::class.java) { repository.deleteDocument(tree, "original.txt", entry(original)) }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
        assertTrue(repository.lastInfo()!!.startsWith("Original restored at original.txt.\n"))
        assertEquals(0, repository.retainedBackupRecords().length())
    }

    private fun prepareCatalog() {
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        BackupCatalog.open(context, prefs) { keys ->
            val editor = prefs.edit(); keys.forEach(editor::remove)
            check(editor.commit())
        }.close()
    }

    private fun rejectBackupInserts() {
        prepareCatalog()
        retrySql("CREATE TRIGGER reject_backup BEFORE INSERT ON backup_records BEGIN SELECT RAISE(ABORT, 'injected backup catalog failure'); END")
    }

    private fun catalogScalar(sql: String): Long = SQLiteDatabase.openDatabase(
        context.getDatabasePath(RetryProgressStore.DATABASE_NAME).absolutePath, null,
        SQLiteDatabase.OPEN_READONLY or SQLiteDatabase.NO_LOCALIZED_COLLATORS).use { db ->
        db.rawQuery(sql, null).use { check(it.moveToFirst()); it.getLong(0) }
    }

    private var retryTimeMs = 1_000L

    private fun retryRepository(preferences: SharedPreferences? = null, grants: FolderGrantAccess? = null): SyncRepository {
        val selectedContext = if (preferences == null) context else object : ContextWrapper(context) {
            override fun getSharedPreferences(name: String, mode: Int) = preferences
        }
        return if (grants == null) SyncRepository(selectedContext, observationTimeMs = { retryTimeMs })
        else SyncRepository(selectedContext, grants, observationTimeMs = { retryTimeMs })
    }

    private class ReviewedRemovalGrants : FolderGrantAccess {
        val held = linkedMapOf<Uri, Int>()
        val released = mutableListOf<Pair<Uri, Int>>()
        var failRelease = false
        override fun persisted() = held.toList()
        override fun take(uri: Uri, modes: Int) { held[uri] = (held[uri] ?: 0) or modes }
        override fun release(uri: Uri, modes: Int) {
            check(!failRelease) { "owned release failure" }
            released += uri to modes
            val remaining = (held[uri] ?: 0) and modes.inv()
            if (remaining == 0) held.remove(uri) else held[uri] = remaining
        }
    }

    private fun reviewedRemovalBackend(grants: FolderGrantAccess): RepositorySyncForegroundBackend {
        val remote = FakeSyncProvider()
        remote.attachInfo(context, ProviderInfo().apply { authority = ProviderAccess.AUTHORITY; exported = true })
        ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, remote)
        val application = RuntimeEnvironment.getApplication()
        shadowOf(application.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "OwnedSyncProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(application).grantPermissions(ProviderAccess.PERMISSION)
        repository = retryRepository(grants = grants)
        return RepositorySyncForegroundBackend(context, repository)
    }

    // Inspect the real store without invoking open(), whose finishing recovery is
    // itself under test. Never share a database path with another fixture.
    private fun retryRows(set: SyncSet, table: String = RetryProgressStore.SETS_TABLE, kind: String? = null): Int {
        val file = context.getDatabasePath(RetryProgressStore.DATABASE_NAME)
        if (!file.exists()) return 0
        require(table in setOf(RetryProgressStore.SETS_TABLE, RetryProgressStore.REVISIONS_TABLE, RetryProgressStore.RECEIPTS_TABLE))
        return SQLiteDatabase.openDatabase(file.absolutePath, null,
            SQLiteDatabase.OPEN_READONLY or SQLiteDatabase.NO_LOCALIZED_COLLATORS).use { database ->
            val where = if (kind == null) "set_id=?" else "set_id=? AND kind=?"
            val arguments = if (kind == null) arrayOf(set.id) else arrayOf(set.id, kind)
            database.rawQuery("SELECT COUNT(*) FROM $table WHERE $where", arguments).use {
                check(it.moveToFirst()); it.getInt(0)
            }
        }
    }

    private fun finishingManifest(set: SyncSet): String? {
        val file = context.getDatabasePath(RetryProgressStore.DATABASE_NAME)
        if (!file.exists()) return null
        return SQLiteDatabase.openDatabase(file.absolutePath, null,
            SQLiteDatabase.OPEN_READONLY or SQLiteDatabase.NO_LOCALIZED_COLLATORS).use { database ->
            database.rawQuery("SELECT finishing_target FROM retry_sets WHERE set_id=?", arrayOf(set.id)).use {
                if (!it.moveToFirst() || it.isNull(0)) null else it.getString(0)
            }
        }
    }

    private fun retrySql(statement: String) {
        val file = context.getDatabasePath(RetryProgressStore.DATABASE_NAME)
        check(file.isFile)
        SQLiteDatabase.openDatabase(file.absolutePath, null,
            SQLiteDatabase.OPEN_READWRITE or SQLiteDatabase.NO_LOCALIZED_COLLATORS).use { it.execSQL(statement) }
    }

    private fun prepareRetrySync(base: Map<String, Entry>): Pair<SyncSet, FakeSyncProvider> {
        val result = prepareCaseInsensitiveSync(base)
        provider.caseInsensitiveNames = false
        retryTimeMs = 1_000L
        repository = retryRepository()
        return result
    }

    private fun blockLaterDownload(remote: FakeSyncProvider) {
        // Immutable chunk keys are content-addressed: B must not share A's object.
        val laterBytes = "distinct later transfer bytes".toByteArray()
        val later = entry(laterBytes).copy(modifiedMs = 300)
        remote.publish("b.txt", later, laterBytes)
        remote.unavailableObject = chunkPath("b.txt", later, 0)
    }

    private fun assertLaterDownloadFails(set: SyncSet) {
        val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        assertEquals("The folder lists b.txt, but its contents aren't available on this device. Sync again later.", failure.message)
    }

    private fun assertAppendInterrupted(set: SyncSet, remote: FakeSyncProvider, path: String,
        cancelled: Boolean, expectedManifest: String) {
        val message = "Injected interruption before append: $path"
        remote.beforeLogAppend = { current ->
            if (current == path) {
                if (cancelled) throw CancellationException(message)
                else throw IllegalStateException(message)
            }
        }
        val failure = assertThrows(Exception::class.java) { runBlocking { repository.sync(set) } }
        assertEquals(if (cancelled) CancellationException::class.java else IllegalStateException::class.java,
            failure.javaClass)
        assertEquals(message, failure.message)
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertEquals(expectedManifest, preferences.getString("manifest.${set.id}", null))
        assertEquals(0L, repository.sets().single().lastSyncMs)
        if (cancelled) assertNull(preferences.getString("last_error", null))
        else assertEquals(message, preferences.getString("last_error", null))
    }

    @Test fun newUploadDeletionSurvivesPartialAppendFailureAndCancellation() {
        for (cancelled in listOf(false, true)) for (stopAt in listOf("a.txt", "b.txt")) {
            prepareProvider()
            val (set, remote) = prepareRetrySync(emptyMap())
            provider.add("a.txt", original)
            provider.add("b.txt", incoming)
            val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val baseline = preferences.getString("manifest.${set.id}", null)!!
            assertAppendInterrupted(set, remote, stopAt, cancelled, baseline)
            assertEquals(if (stopAt == "a.txt") emptyList<String>() else listOf("a.txt"), remote.appendedPaths)
            assertEquals(if (stopAt == "a.txt") emptySet<String>() else setOf("a.txt"), remote.reduced().keys)
            val published = remote.reduced()["a.txt"]
            assertEquals(2, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
            assertEquals(0, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))

            // Reopen the actual SQL journal, just as a new worker/recreated owner does.
            // Even no remote A record must not hide its already-observed local deletion.
            provider.remove("a.txt")
            retryTimeMs = 2_000
            repository = retryRepository()
            remote.appendedPaths.clear()
            assertAppendInterrupted(set, remote, "b.txt", cancelled, baseline)
            assertEquals(listOf("a.txt"), remote.appendedPaths)
            val deleted = remote.reduced().getValue("a.txt")
            assertTrue(deleted.deleted)
            assertTrue(deleted.modifiedMs > (published?.modifiedMs ?: 123L))
            assertFalse(provider.names().contains("a.txt"))
            assertArrayEquals(incoming, provider.bytes("b.txt"))
            assertEquals(0, remote.fileReads)

            // A later retry keeps the witnessed deletion's revision, not a fresh timestamp.
            retryTimeMs = 5_000
            repository = retryRepository()
            remote.beforeLogAppend = null
            remote.appendedPaths.clear()
            runBlocking { repository.sync(set) }
            assertEquals(listOf("b.txt"), remote.appendedPaths)
            assertEquals(deleted, remote.reduced().getValue("a.txt"))
            assertEquals(sha256(incoming), remote.reduced().getValue("b.txt").hash)
            assertEquals(remote.reduced(), savedManifest(set))
            assertFalse(provider.names().contains("a.txt"))
            assertArrayEquals(incoming, provider.bytes("b.txt"))
            assertEquals(0, remote.fileReads)
            assertEquals(0, retryRows(set))
            assertTrue(repository.sets().single().lastSyncMs > 0)
            assertNull(preferences.getString("last_error", null))
        }
    }

    @Test fun uploadedEditRevertedToBaselineSurvivesPartialAppendFailureAndCancellation() {
        for (cancelled in listOf(false, true)) {
            prepareProvider()
            val prior = entry(original)
            val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
            remote.publish("a.txt", prior, original)
            provider.add("a.txt", incoming)
            val other = "independent second upload".toByteArray()
            provider.add("b.txt", other)
            val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val baseline = preferences.getString("manifest.${set.id}", null)!!
            assertAppendInterrupted(set, remote, "b.txt", cancelled, baseline)
            assertEquals(listOf("a.txt"), remote.appendedPaths)
            val edited = remote.reduced().getValue("a.txt")
            assertEquals(sha256(incoming), edited.hash)
            assertTrue(edited.modifiedMs > prior.modifiedMs)
            assertEquals(2, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
            assertEquals(0, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))

            // The document provider keeps its old mtime. Only durable intent distinguishes
            // this deliberate revert from unchanged baseline bytes after process recreation.
            provider.bytesFile("a.txt").writeBytes(original)
            repository = retryRepository()
            remote.appendedPaths.clear()
            assertAppendInterrupted(set, remote, "b.txt", cancelled, baseline)
            assertEquals(listOf("a.txt"), remote.appendedPaths)
            val reverted = remote.reduced().getValue("a.txt")
            assertEquals(sha256(original), reverted.hash)
            assertTrue(reverted.modifiedMs > edited.modifiedMs)
            assertArrayEquals(original, provider.bytes("a.txt"))
            assertEquals(0, remote.fileReads)

            repository = retryRepository()
            remote.beforeLogAppend = null
            remote.appendedPaths.clear()
            runBlocking { repository.sync(set) }
            assertEquals(listOf("b.txt"), remote.appendedPaths)
            assertEquals(reverted, remote.reduced().getValue("a.txt"))
            assertEquals(sha256(other), remote.reduced().getValue("b.txt").hash)
            assertEquals(remote.reduced(), savedManifest(set))
            assertArrayEquals(original, provider.bytes("a.txt"))
            assertArrayEquals(other, provider.bytes("b.txt"))
            assertEquals(0, remote.fileReads)
            assertEquals(0, retryRows(set))
            assertTrue(repository.sets().single().lastSyncMs > 0)
            assertNull(preferences.getString("last_error", null))
        }
    }

    @Test fun appliedRemoteDeletionSurvivesLaterFailureAndRemoteRecreation() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        remote.publish("a.txt", Entry("", 0, 200, true, origin, 0))
        blockLaterDownload(remote)
        assertLaterDownloadFails(set)
        assertFalse(provider.names().contains("a.txt"))
        assertEquals(mapOf("a.txt" to prior), savedManifest(set))
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(original, provider.bytes(backup))
        assertTrue(remote.appendedPaths.isEmpty())

        val recreated = entry("new remote bytes".toByteArray()).copy(modifiedMs = 400)
        remote.publish("a.txt", recreated, "new remote bytes".toByteArray())
        remote.unavailableObject = null
        retryTimeMs = 3_000
        repository = retryRepository()
        runBlocking { repository.sync(set) }
        assertArrayEquals("new remote bytes".toByteArray(), provider.bytes("a.txt"))
        assertEquals(recreated, remote.reduced()["a.txt"])
        assertEquals(recreated, savedManifest(set)["a.txt"])
        assertTrue(remote.appendedPaths.isEmpty())
        assertArrayEquals(original, provider.bytes(backup))
    }

    @Test fun genuineLocalDeletionKeepsItsFirstRevisionAcrossFailedRetries() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        // The user deleted a.txt; this absence is not an applied remote deletion.
        remote.publish("a.txt", prior, original)
        blockLaterDownload(remote)
        assertLaterDownloadFails(set)
        retryTimeMs = 1_500
        repository = retryRepository()
        assertLaterDownloadFails(set)
        assertEquals(mapOf("a.txt" to prior), savedManifest(set))
        assertTrue(remote.appendedPaths.isEmpty())

        val recreated = entry(incoming).copy(modifiedMs = 2_000)
        remote.publish("a.txt", recreated, incoming)
        remote.unavailableObject = null
        retryTimeMs = 3_000
        repository = retryRepository()
        runBlocking { repository.sync(set) }
        assertArrayEquals(incoming, provider.bytes("a.txt"))
        assertEquals(recreated, remote.reduced()["a.txt"])
        assertEquals(recreated, savedManifest(set)["a.txt"])
        assertTrue(remote.appendedPaths.isEmpty())
    }

    @Test fun committedDeletionSurvivesCrashBeforeProgressTransfer() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        remote.publish("a.txt", Entry("", 0, 200, true, origin, 0))
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val failing = FailingPreferences(preferences).apply { crashBeforeProgressTransfer = true }
        repository = retryRepository(failing)
        assertThrows(SimulatedSyncCrash::class.java) { runBlocking { repository.sync(set) } }
        assertTrue(JSONObject(preferences.getString("replacement", null)!!).getBoolean("committed"))
        assertEquals(0, retryRows(set))
        assertFalse(provider.names().contains("a.txt"))
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(original, provider.bytes(backup))

        val recreated = entry(incoming).copy(modifiedMs = 400)
        remote.publish("a.txt", recreated, incoming)
        retryTimeMs = 3_000
        repository = retryRepository()
        runBlocking { repository.sync(set) }
        assertArrayEquals(incoming, provider.bytes("a.txt"))
        assertEquals(recreated, savedManifest(set)["a.txt"])
        assertTrue(remote.appendedPaths.isEmpty())
        assertNull(preferences.getString("replacement", null))
        assertEquals(0, retryRows(set))
    }

    @Test fun realEditAndDeletionAfterAppliedDownloadRemainLocalChanges() {
        for (concurrentRemoteEdit in listOf(false, true)) {
            for (deleted in listOf(false, true)) {
                prepareProvider()
                val prior = entry(original)
                val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
                // The existing fixture writes legacy sets JSON with neither history field.
                val legacy = repository.sets().single()
                assertEquals(0, legacy.lastConflictCount)
                assertEquals(0L, legacy.lastConflictMs)
                assertNull(syncConflictHistory(legacy, java.util.Locale.ROOT))
                provider.add("a.txt", original)
                remote.publish("a.txt", entry(incoming).copy(modifiedMs = 200), incoming)
                blockLaterDownload(remote)
                assertLaterDownloadFails(set)
                assertArrayEquals(incoming, provider.bytes("a.txt"))
                val edited = "actual later editor bytes".toByteArray()
                if (deleted) provider.remove("a.txt") else provider.bytesFile("a.txt").writeBytes(edited)
                if (concurrentRemoteEdit) {
                    // The remote revision wins its old timestamp tie. The later local
                    // edit/deletion must still win the actual reconciliation.
                    val remoteEdit = "concurrent remote editor bytes".toByteArray()
                    remote.publish("a.txt", entry(remoteEdit).copy(modifiedMs = 200, origin = "f".repeat(32)), remoteEdit)
                }
                remote.unavailableObject = null
                repository = retryRepository()
                val recoveryInfo = repository.lastInfo()
                val report = runBlocking { repository.sync(set) }
                assertEquals(if (concurrentRemoteEdit) 1 else 0, report.conflicts)
                val published = remote.reduced().getValue("a.txt")
                assertEquals(deleted, published.deleted)
                assertTrue(published.modifiedMs > 200)
                assertNotEquals(origin, published.origin)
                if (!deleted) {
                    assertEquals(sha256(edited), published.hash)
                    assertArrayEquals(edited, provider.bytes("a.txt"))
                } else assertFalse(provider.names().contains("a.txt"))
                assertEquals(published, savedManifest(set)["a.txt"])
                assertTrue(remote.appendedPaths.contains("a.txt"))
                val completed = repository.sets().single()
                assertEquals(if (concurrentRemoteEdit) 1 else 0, completed.lastConflictCount)
                assertEquals(if (concurrentRemoteEdit) completed.lastSyncMs else 0L, completed.lastConflictMs)
                assertEquals(set.copy(lastSyncMs = completed.lastSyncMs,
                    lastConflictCount = completed.lastConflictCount, lastConflictMs = completed.lastConflictMs), completed)
                val history = syncConflictHistory(completed, java.util.Locale.ROOT)
                if (concurrentRemoteEdit) {
                    assertTrue(completed.lastConflictMs > 0)
                    val dateTime = java.text.DateFormat.getDateTimeInstance(
                        java.text.DateFormat.SHORT, java.text.DateFormat.SHORT, java.util.Locale.ROOT)
                        .format(java.util.Date(completed.lastConflictMs))
                    assertEquals("Last conflict resolution: $dateTime\n1 conflict resolved automatically.", history)
                } else assertNull(history)
                assertEquals(recoveryInfo, repository.lastInfo())

                // Reopening and a later clean sync preserve history and backup notices.
                repository = retryRepository()
                assertEquals(completed, repository.sets().single())
                assertEquals(SyncReport(), runBlocking { repository.sync(set) })
                val clean = repository.sets().single()
                assertEquals(completed.copy(lastSyncMs = clean.lastSyncMs), clean)
                assertEquals(history, syncConflictHistory(clean, java.util.Locale.ROOT))
                assertEquals(recoveryInfo, repository.lastInfo())
            }
        }
    }

    @Test fun committedDownloadRecoveryPreservesLaterEditAndDeletion() {
        for (deleted in listOf(false, true)) {
            prepareProvider()
            val prior = entry(original)
            val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
            provider.add("a.txt", original)
            remote.publish("a.txt", entry(incoming).copy(modifiedMs = 200), incoming)
            val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            repository = retryRepository(FailingPreferences(preferences).apply { crashBeforeProgressTransfer = true })
            assertThrows(SimulatedSyncCrash::class.java) { runBlocking { repository.sync(set) } }
            assertTrue(JSONObject(preferences.getString("replacement", null)!!).getBoolean("committed"))
            val edited = "edited after committed publication".toByteArray()
            if (deleted) provider.remove("a.txt") else provider.bytesFile("a.txt").writeBytes(edited)
            repository = retryRepository()
            runBlocking { repository.sync(set) }
            val published = remote.reduced().getValue("a.txt")
            assertEquals(deleted, published.deleted)
            assertTrue(published.modifiedMs > 200)
            assertNotEquals(origin, published.origin)
            if (!deleted) assertArrayEquals(edited, provider.bytes("a.txt"))
            val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
            assertArrayEquals(original, provider.bytes(backup))
            assertNull(preferences.getString("replacement", null))
            assertEquals(published, savedManifest(set)["a.txt"])
        }
    }

    @Test fun observedDeletionRecreationAndLaterDeletionSurviveRepeatedFailure() {
        for (deleteAgain in listOf(false, true)) {
            prepareProvider()
            val prior = entry(original)
            val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
            remote.publish("a.txt", prior, original)
            blockLaterDownload(remote)
            assertLaterDownloadFails(set) // Actual observed deletion at 1000.
            provider.add("a.txt", original) // New document ID, even though bytes equal the old base.
            retryTimeMs = 2_000
            repository = retryRepository()
            assertLaterDownloadFails(set)
            retryTimeMs = 3_000
            repository = retryRepository()
            assertLaterDownloadFails(set)
            if (deleteAgain) {
                provider.remove("a.txt")
                retryTimeMs = 4_000
                repository = retryRepository()
                assertLaterDownloadFails(set)
                remote.publish("a.txt", entry(incoming).copy(modifiedMs = 3_500), incoming)
            }
            remote.unavailableObject = null
            retryTimeMs = 5_000
            repository = retryRepository()
            runBlocking { repository.sync(set) }
            val published = remote.reduced().getValue("a.txt")
            assertEquals(deleteAgain, published.deleted)
            assertEquals(if (deleteAgain) 4_000L else 1_001L, published.modifiedMs)
            assertNotEquals(origin, published.origin)
            if (!deleteAgain) assertArrayEquals(original, provider.bytes("a.txt"))
            assertEquals(published, savedManifest(set)["a.txt"])
        }
    }

    @Test fun pendingNewDownloadRecoveryRequiresPersistedIdentity() {
        for (changedIdentity in listOf(false, true)) {
            prepareProvider()
            val (set, remote) = prepareRetrySync(emptyMap())
            remote.publish("a.txt", entry(incoming).copy(modifiedMs = 200), incoming)
            provider.changeIdentityOnRename = changedIdentity
            provider.crashAfterPublishRename = true
            assertThrows(SimulatedSyncCrash::class.java) { runBlocking { repository.sync(set) } }
            val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            assertFalse(JSONObject(preferences.getString("replacement", null)!!).getBoolean("committed"))
            val before = runBlocking { repository.scanTree(tree) }.single()
            assertArrayEquals(incoming, provider.bytes("a.txt"))
            val laterBytes = "newer remote version".toByteArray()
            val later = entry(laterBytes).copy(modifiedMs = 400)
            remote.publish("a.txt", later, laterBytes)
            val savedSets = preferences.getString("sets", null)!!
            val rebound = JSONArray(savedSets).apply {
                getJSONObject(0).put("tree_uri", DocumentsContract.buildTreeDocumentUri("test.documents", "other-root").toString())
            }
            assertTrue(preferences.edit().putString("sets", rebound.toString()).commit())
            repository = retryRepository()
            val mutationsBefore = provider.mutationCounts()
            val wrongRoot = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
            assertTrue(wrongRoot.message.orEmpty().contains("location changed"))
            assertEquals(mutationsBefore, provider.mutationCounts())
            assertEquals(before, runBlocking { repository.scanTree(tree) }.single())
            assertTrue(preferences.edit().putString("sets", savedSets).commit())
            repository = retryRepository()
            if (changedIdentity) {
                assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
                assertEquals(before, runBlocking { repository.scanTree(tree) }.single())
                assertArrayEquals(incoming, provider.bytes("a.txt"))
                assertNotNull(preferences.getString("replacement", null))
                assertEquals(emptyMap<String, Entry>(), savedManifest(set))
            } else {
                runBlocking { repository.sync(set) }
                assertArrayEquals(laterBytes, provider.bytes("a.txt"))
                assertEquals(later, savedManifest(set)["a.txt"])
                val backup = provider.names().single { it.startsWith(".centeralsync-recovery-") }
                assertArrayEquals(incoming, provider.bytes(backup))
                assertTrue(repository.lastInfo()!!.contains(backup))
                assertNull(preferences.getString("replacement", null))
            }
            assertEquals(later, remote.reduced()["a.txt"])
            assertTrue(remote.appendedPaths.isEmpty())
        }
    }

    @Test fun pendingPublicationFollowedByExternalDeletionRetainsAmbiguousJournal() {
        val (set, remote) = prepareRetrySync(emptyMap())
        remote.publish("a.txt", entry(incoming).copy(modifiedMs = 200), incoming)
        provider.crashAfterPublishRename = true
        assertThrows(SimulatedSyncCrash::class.java) { runBlocking { repository.sync(set) } }
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertFalse(JSONObject(preferences.getString("replacement", null)!!).getBoolean("committed"))
        provider.remove("a.txt")
        val later = entry(original).copy(modifiedMs = 400)
        remote.publish("a.txt", later, original)
        repository = retryRepository()
        val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        assertTrue(failure.message.orEmpty().contains("Interrupted new file disappeared before completion"))
        assertNotNull(preferences.getString("replacement", null))
        assertEquals(0, retryRows(set))
        assertEquals(emptyMap<String, Entry>(), savedManifest(set))
        assertTrue(visiblePaths().isEmpty())
        assertEquals(later, remote.reduced()["a.txt"])
        assertTrue(remote.appendedPaths.isEmpty())
    }

    @Test fun failedFinalCheckpointPreservesMultipleAppliedPathsAndLaterEdit() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior, "c.txt" to prior))
        provider.add("a.txt", original)
        provider.add("c.txt", original)
        remote.publish("a.txt", entry(incoming).copy(modifiedMs = 200), incoming)
        remote.publish("c.txt", entry(incoming).copy(modifiedMs = 300), incoming)
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        repository = retryRepository(FailingPreferences(preferences).apply { failManifest = true })
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        assertEquals(mapOf("a.txt" to prior, "c.txt" to prior), savedManifest(set))
        assertEquals(2, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))
        assertNull(preferences.getString("replacement", null))
        val edited = "local edit after failed checkpoint".toByteArray()
        provider.bytesFile("a.txt").writeBytes(edited)
        val later = entry(original).copy(modifiedMs = 400)
        remote.publish("c.txt", later, original)
        repository = retryRepository()
        runBlocking { repository.sync(set) }
        assertArrayEquals(edited, provider.bytes("a.txt"))
        assertArrayEquals(original, provider.bytes("c.txt"))
        assertEquals(sha256(edited), remote.reduced().getValue("a.txt").hash)
        assertEquals(later, savedManifest(set)["c.txt"])
        assertEquals(0, retryRows(set))
        assertEquals(remote.reduced(), savedManifest(set))
    }

    @Test @Config(sdk = [28, 35])
    fun storedBaselineReaderKeepsAppliedObservedAndExactFinishAcrossReopen() {
        for (legacyExtension in listOf(false, true)) {
            prepareProvider()
            val prior = entry(original)
            val base = linkedMapOf("a.txt" to prior, "c.txt" to prior)
            val (set, remote) = prepareRetrySync(base)
            provider.add("a.txt", original)
            provider.add("c.txt", original)
            val localBytes = "owned local upload".toByteArray()
            provider.add("local.txt", localBytes)
            val applied = entry(incoming).copy(modifiedMs = 200)
            remote.publish("a.txt", applied, incoming)
            remote.publish("c.txt", prior, original)
            val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val key = "manifest.${set.id}"
            val compact = manifestText(base)
            val raw = if (legacyExtension) "{\"legacy_extension\":true," + compact.drop(1)
                else " \n$compact\t "
            assertEquals(base, parseManifest(raw))
            assertNotEquals(compact, raw)
            assertTrue(preferences.edit().putString(key, raw).commit())
            repository = retryRepository(FailingPreferences(preferences).apply { failManifest = true })

            val checkpoint = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
            assertEquals("Cannot save manifest", checkpoint.message)
            assertEquals(raw, preferences.getString(key, null))
            assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))
            assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
            assertArrayEquals(incoming, provider.bytes("a.txt"))
            assertArrayEquals(localBytes, provider.bytes("local.txt"))
            val target = requireNotNull(finishingManifest(set))
            assertEquals(applied, parseManifest(target)["a.txt"])
            assertEquals(sha256(localBytes), parseManifest(target).getValue("local.txt").hash)
            SQLiteDatabase.openDatabase(context.getDatabasePath(RetryProgressStore.DATABASE_NAME).absolutePath,
                null, SQLiteDatabase.OPEN_READONLY or SQLiteDatabase.NO_LOCALIZED_COLLATORS).use { database ->
                database.rawQuery("SELECT finishing_before,finishing_target FROM retry_sets WHERE set_id=?",
                    arrayOf(set.id)).use { cursor ->
                    assertTrue(cursor.moveToFirst())
                    assertEquals(raw, cursor.getString(0))
                    assertEquals(target, cursor.getString(1))
                }
            }

            // Equal Maps do not make different raw preference text an accepted finish anchor.
            val mutations = provider.mutationCounts()
            val appended = remote.appendedPaths.toList()
            for (unmatched in listOf(compact, "{")) {
                assertTrue(preferences.edit().putString(key, unmatched).commit())
                repository = retryRepository()
                val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
                // Store-open recovery must win even over the malformed String's parser error.
                assertEquals("Sync manifest changed during retry checkpoint recovery", failure.message)
                assertEquals(unmatched, preferences.getString(key, null))
                assertEquals(target, finishingManifest(set))
                assertEquals(mutations, provider.mutationCounts())
                assertEquals(appended, remote.appendedPaths)
                assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))
                assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
            }

            assertTrue(preferences.edit().putString(key, raw).commit())
            repository = retryRepository()
            remote.appendedPaths.clear()
            assertEquals(SyncReport(), runBlocking { repository.sync(set) })
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(target, preferences.getString(key, null))
            assertEquals(remote.reduced(), savedManifest(set))
            assertArrayEquals(incoming, provider.bytes("a.txt"))
            assertArrayEquals(original, provider.bytes("c.txt"))
            assertArrayEquals(localBytes, provider.bytes("local.txt"))
            assertEquals(0, retryRows(set))
            assertEquals(0, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))
            assertEquals(0, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
            assertEquals(0, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
            assertNull(finishingManifest(set))
        }
    }

    @Test fun successfulManifestCheckpointAndProgressRetirementCannotSplit() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        val applied = entry(incoming).copy(modifiedMs = 200)
        remote.publish("a.txt", applied, incoming)
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        repository = retryRepository(FailingPreferences(preferences).apply { crashAfterManifestCommit = true })
        assertThrows(SimulatedSyncCrash::class.java) { runBlocking { repository.sync(set) } }
        assertEquals(applied, savedManifest(set)["a.txt"])
        assertEquals(preferences.getString("manifest.${set.id}", null), finishingManifest(set))
        assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))
        repository = retryRepository()
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        assertTrue(remote.appendedPaths.isEmpty())
        assertEquals(0, retryRows(set))
    }


    @Test fun foreignRecoveryArtifactsDoNotBecomeUnobservedDeletions() {
        for (prefix in listOf("backup", "stage", "recovery")) {
            prepareProvider()
            val prior = entry(original)
            val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
            remote.publish("a.txt", prior, original)
            val name = ".centeralsync-$prefix-00000000-0000-0000-0000-000000000001"
            provider.add(name, original)
            val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            val baseline = prefs.getString("manifest.${set.id}", null)
            val savedSets = prefs.getString("sets", null)
            assertTrue(runBlocking { repository.scanTree(tree) }.isEmpty())

            val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }

            assertTrue(failure.message.orEmpty().contains("Cannot confirm deletion"))
            assertTrue(failure.message.orEmpty().contains("different local folder"))
            assertEquals(baseline, prefs.getString("manifest.${set.id}", null))
            assertEquals(savedSets, prefs.getString("sets", null))
            assertEquals(0, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(0, remote.fileWrites)
            assertEquals(0, remote.fileReads)
            assertEquals(prior, remote.reduced()["a.txt"])
            assertArrayEquals(original, provider.bytes(name))
        }
    }

    @Test fun foreignRecoveryArtifactsStopPreviouslyObservedUncommittedDeletion() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        remote.publish("a.txt", prior, original)
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val baseline = prefs.getString("manifest.${set.id}", null)!!
        assertAppendInterrupted(set, remote, "a.txt", false, baseline)
        assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
        fun observed(): List<String?> = SQLiteDatabase.openDatabase(
            context.getDatabasePath(RetryProgressStore.DATABASE_NAME).absolutePath, null,
            SQLiteDatabase.OPEN_READONLY or SQLiteDatabase.NO_LOCALIZED_COLLATORS).use { db ->
            db.rawQuery("SELECT before_json,entry_json FROM retry_revisions WHERE set_id=? AND kind='observed' AND path='a.txt'",
                arrayOf(set.id)).use { cursor ->
                check(cursor.moveToFirst())
                listOf(if (cursor.isNull(0)) null else cursor.getString(0), cursor.getString(1))
            }
        }
        val savedObservation = observed()
        val name = ".centeralsync-stage-00000000-0000-0000-0000-000000000002"
        provider.add(name, incoming)
        remote.beforeLogAppend = null
        repository = retryRepository()

        val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }

        assertTrue(failure.message.orEmpty().contains("Cannot confirm deletion"))
        assertEquals(savedObservation, observed())
        assertEquals(baseline, prefs.getString("manifest.${set.id}", null))
        assertEquals(prior, remote.reduced()["a.txt"])
        assertTrue(remote.appendedPaths.isEmpty())
        assertArrayEquals(incoming, provider.bytes(name))
    }

    @Test fun completedOwnRecoveryBackupAllowsLaterUserDeletionThroughTreeAlias() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        val next = entry(incoming).copy(modifiedMs = 2_000)
        remote.publish("a.txt", next, incoming)
        assertEquals(SyncReport(downloaded = 1), runBlocking { repository.sync(set) })
        val retained = repository.retainedBackupRecords().getJSONObject(0)
        assertFalse(retained.getBoolean("directory"))
        val backupName = retained.getString("name")
        assertArrayEquals(original, provider.bytes(backupName))
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
        provider.remove("a.txt")
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val savedSets = JSONArray(prefs.getString("sets", null)!!)
        savedSets.getJSONObject(0).put("tree_uri", "content://test.documents/tree/%72oot")
        assertTrue(prefs.edit().putString("sets", savedSets.toString()).commit())
        retryTimeMs = 3_000
        repository = retryRepository()
        val aliased = repository.sets().single()

        assertEquals(SyncReport(uploaded = 1), runBlocking { repository.sync(aliased) })

        assertEquals(listOf("a.txt"), remote.appendedPaths)
        assertTrue(remote.reduced().getValue("a.txt").deleted)
        assertEquals(remote.reduced(), savedManifest(aliased))
        assertArrayEquals(original, provider.bytes(backupName))
        assertEquals(retained.toString(), repository.retainedBackupRecords().getJSONObject(0).toString())
    }

    @Test fun incompleteLegacyRecoveryOwnershipDoesNotAuthorizeDeletion() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        remote.publish("a.txt", prior, original)
        val name = ".centeralsync-backup-00000000-0000-0000-0000-000000000003"
        val id = provider.add(name, original)
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val legacy = JSONArray().put(JSONObject().put("tree", tree.toString()).put("id", id)
            .put("name", name).put("path", "a.txt")).toString()
        assertTrue(prefs.edit().putString("retained_backups", legacy).commit())

        val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }

        assertTrue(failure.message.orEmpty().contains("whose state this app cannot confirm"))
        assertEquals(legacy, prefs.getString("retained_backups", null))
        assertEquals(mapOf("a.txt" to prior), savedManifest(set))
        assertEquals(0, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
        assertTrue(remote.appendedPaths.isEmpty())
        assertEquals(prior, remote.reduced()["a.txt"])
        assertArrayEquals(original, provider.bytes(name))
    }

    @Test fun ordinaryLocalDeletionWithoutRecoveryArtifactsStillPublishes() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        remote.publish("a.txt", prior, original)

        assertEquals(SyncReport(uploaded = 1), runBlocking { repository.sync(set) })

        assertEquals(listOf("a.txt"), remote.appendedPaths)
        assertTrue(remote.reduced().getValue("a.txt").deleted)
        assertEquals(remote.reduced(), savedManifest(set))
    }

    @Test fun localFileRestoredDuringOtherDownloadIsCheckedBeforeTombstonePublication() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        remote.publish("a.txt", prior, original)
        remote.publish("b.txt", entry(incoming).copy(modifiedMs = 2_000), incoming)
        remote.beforeFileRead = {
            remote.beforeFileRead = null
            provider.add("a.txt", original)
        }
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val baseline = prefs.getString("manifest.${set.id}", null)

        val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }

        assertTrue(failure.message.orEmpty().contains("Local file appeared during sync: a.txt"))
        assertTrue(remote.appendedPaths.isEmpty())
        assertEquals(prior, remote.reduced()["a.txt"])
        assertEquals(baseline, prefs.getString("manifest.${set.id}", null))
        assertArrayEquals(original, provider.bytes("a.txt"))
        assertArrayEquals(incoming, provider.bytes("b.txt"))
    }

    @Test fun ownCatalogBeforeDeletionCommitDoesNotBypassFailedRecovery() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("original.txt" to prior))
        provider.add("original.txt", original)
        remote.publish("original.txt", prior, original)
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val baseline = prefs.getString("manifest.${set.id}", null)
        repository = retryRepository(FailingPreferences(prefs).apply { failCommitted = true })
        provider.failRecovery = true
        assertThrows(IllegalStateException::class.java) { repository.deleteDocument(tree, "original.txt", prior) }
        val retained = repository.retainedBackupRecords().getJSONObject(0)
        val backupName = retained.getString("name")
        assertFalse(JSONObject(prefs.getString("replacement", null)!!).getBoolean("committed"))
        assertArrayEquals(original, provider.bytes(backupName))
        repository = retryRepository()

        assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }

        assertTrue(remote.registeredResources.isEmpty())
        assertTrue(remote.appendedPaths.isEmpty())
        assertEquals(0, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
        assertEquals(baseline, prefs.getString("manifest.${set.id}", null))
        assertNotNull(prefs.getString("replacement", null))
        assertEquals(prior, remote.reduced()["original.txt"])
        assertArrayEquals(original, provider.bytes(backupName))
    }

    @Config(sdk = [28, 35])
    @Test fun disappearanceAfterDeletionFingerprintRetriesFromTheSavedRevision() {
        val path = "a.txt"
        val baseline = mapOf(path to entry(original))
        val (set, remote) = prepareRetrySync(baseline)
        val tombstone = Entry("", 0, 200, true, origin, 0)
        remote.publish(path, tombstone)
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val mutations = provider.mutationCounts()
        // A genuinely absent target is a no-op for either absent expectation.
        repository.deleteDocument(tree, path, null)
        repository.deleteDocument(tree, path, tombstone)
        assertEquals(mutations, provider.mutationCounts())
        assertFalse(prefs.contains("replacement"))

        val uri = DocumentsContract.buildDocumentUriUsingTree(tree, provider.add(path, original))
        fun openOriginal() = ParcelFileDescriptor.AutoCloseInputStream(checkNotNull(provider.openFile(uri, "r")))
        val resolver = shadowOf(context.contentResolver)
        var removed = false
        resolver.registerInputStreamSupplier(uri) {
            val input = openOriginal()
            val phase = repository.folderActivity(listOf(set), set.accountId, TEST_SYNC_PROVIDER_GENERATION)?.progress?.phase
            if (phase != SyncLocalPhase.Applying) input else object : java.io.FilterInputStream(input) {
                override fun close() {
                    super.close()
                    provider.remove(path)
                    removed = true
                }
            }
        }
        val failure = try {
            assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        } finally {
            resolver.registerInputStreamSupplier(uri) { openOriginal() }
        }
        assertTrue("Removed after reading the scanned bytes for deletion", removed)
        assertTrue(failure.message.orEmpty().contains(path))
        assertEquals(baseline, savedManifest(set))
        assertEquals(mutations, provider.mutationCounts())
        assertTrue(provider.names().isEmpty())
        assertFalse(prefs.contains("replacement"))
        assertEquals(0, repository.retainedBackupRecords().length())
        assertEquals(0, retryRows(set, RetryProgressStore.REVISIONS_TABLE))
        assertEquals(0, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
        assertTrue(remote.appendedPaths.isEmpty())

        remote.publish(path, entry(incoming).copy(modifiedMs = 400), incoming)
        repository = retryRepository()
        runBlocking { repository.sync(set) }
        val localDeletion = tombstone.copy(modifiedMs = 1_000, origin = checkNotNull(prefs.getString("origin", null)))
        assertEquals(mapOf(path to localDeletion), savedManifest(set))
        assertEquals(savedManifest(set), remote.reduced())
        assertEquals(listOf(path), remote.appendedPaths)
        assertTrue(provider.names().isEmpty())
        assertEquals(0, retryRows(set))
    }

    @Test fun pendingDeletionIntentCannotAttributeAnExternalDeletion() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        remote.publish("a.txt", Entry("", 0, 200, true, origin, 0))
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        repository = retryRepository(FailingPreferences(preferences).apply { crashAfterPreparedJournal = true })
        assertThrows(SimulatedSyncCrash::class.java) { runBlocking { repository.sync(set) } }
        assertArrayEquals(original, provider.bytes("a.txt"))
        val recreated = entry(incoming).copy(modifiedMs = 400)
        remote.publish("a.txt", recreated, incoming)
        provider.remove("a.txt") // An external deletion after the prepared-only journal.
        repository = retryRepository()
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        assertNotNull(preferences.getString("replacement", null))
        assertEquals(0, retryRows(set))
        assertEquals(prior, savedManifest(set)["a.txt"])
        assertEquals(recreated, remote.reduced()["a.txt"])
        assertTrue(remote.appendedPaths.isEmpty())
    }

    @Test fun currentFilePayloadSamplesIgnoreFailedUploadChunkAndRetryUsesFreshOwner() {
        val (set, remote) = prepareRetrySync(emptyMap())
        val path = "large.bin"
        val bytes = ByteArray(9 * CHUNK_SIZE + 17) { (it % 251).toByte() }
        provider.add(path, bytes)
        val attempts = mutableListOf<SyncFolderActivity>()
        remote.beforeFileWrite = {
            val active = checkNotNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
            attempts += active
            assertEquals(0, active.progress.completedChanges)
            assertEquals(SyncLocalPhase.Uploading, active.progress.phase)
            val file = checkNotNull(active.progress.currentFile)
            assertEquals(path, file.relativePath)
            assertEquals(bytes.size.toLong(), file.expectedSize)
            if (remote.fileWrites == 8) {
                assertEquals(256L * 1024, file.observedBytes)
                throw IOException("Injected next chunk failure before acceptance")
            }
        }
        assertThrows(IOException::class.java) { runBlocking { repository.sync(set) } }
        assertEquals(8, remote.fileWrites)
        assertTrue(remote.appendedPaths.isEmpty())
        assertNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
        val originalToken = attempts.first().token
        assertEquals(0L, attempts.first().progress.currentFile!!.observedBytes)
        assertEquals(256L * 1024, attempts.last().progress.currentFile!!.observedBytes)
        attempts.clear()
        remote.beforeFileWrite = {
            val active = checkNotNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
            attempts += active
            assertNotEquals(originalToken, active.token)
        }
        remote.beforeLogAppend = {
            val active = checkNotNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
            assertEquals(SyncLocalPhase.Finalizing, active.progress.phase)
            assertEquals(1, active.progress.completedChanges)
            assertNull(active.progress.currentFile)
            assertTrue(repository.busy.value)
        }
        try {
            assertEquals(SyncReport(uploaded = 1), runBlocking { repository.sync(set) })
        } finally { remote.beforeFileWrite = null; remote.beforeLogAppend = null }
        assertEquals(0L, attempts.first().progress.currentFile!!.observedBytes)
        assertNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
        assertArrayEquals(bytes, remote.bytes(path, remote.reduced().getValue(path)))
    }

    @Test fun legacyUnicodeDownloadUsesExactChunkRangesAndPreservesKeyedAndEmptyControls() {
        val path = "café-資料-🚀.bin"
        for (shape in listOf("legacy", "keyed", "empty")) {
            prepareProvider()
            val size = when (shape) { "legacy" -> 2 * 512 * 1024 + 17; "keyed" -> 32 * 1024 + 17; else -> 0 }
            val bytes = ByteArray(size) { (it % 251).toByte() }
            val hash = when (shape) {
                "legacy" -> "f4bf9b8dec6e3e28b2ec33266145d244fe97a6bce1ec054ace053bab67d2ef9a"
                "keyed" -> "7a2a211ee90ff953599f9990fbc893c1ec99e6513631ca131d6cfb0d7348e19d"
                else -> "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
            }
            val value = Entry(hash, size.toLong(), 12, false, origin,
                when (shape) { "legacy" -> 3; "keyed" -> 2; else -> 1 },
                if (shape == "legacy") null else "$hash-32768")
            validateManifest(mapOf(path to value))
            val expectedRanges = when (shape) {
                "legacy" -> listOf(
                    ".centeralsync/objects/68c80ddc6a00473444cfdc45a379e6b4209211902afa8730fe585f1e1634d8cb/00000000",
                    ".centeralsync/objects/68c80ddc6a00473444cfdc45a379e6b4209211902afa8730fe585f1e1634d8cb/00000001",
                ).flatMap { key -> (0 until 16).map { Triple(key, it * 32768, 32768) } } +
                    Triple(".centeralsync/objects/68c80ddc6a00473444cfdc45a379e6b4209211902afa8730fe585f1e1634d8cb/00000002", 0, 17)
                "keyed" -> listOf(
                    Triple(".centeralsync/objects/7a2a211ee90ff953599f9990fbc893c1ec99e6513631ca131d6cfb0d7348e19d-32768/00000000", 0, 32768),
                    Triple(".centeralsync/objects/7a2a211ee90ff953599f9990fbc893c1ec99e6513631ca131d6cfb0d7348e19d-32768/00000001", 0, 17),
                )
                else -> listOf(Triple(".centeralsync/objects/e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855-32768/00000000", 0, 1))
            }
            val (set, remote) = prepareRetrySync(emptyMap())
            remote.publish(path, value, bytes)
            fun snapshots() = context.cacheDir.listFiles().orEmpty().filter {
                it.name.startsWith("sync-download-") && it.name.endsWith(".snapshot")
            }.toSet()
            val beforeSnapshots = snapshots()
            val publishedBytes = mutableListOf<Long>()
            remote.beforeFileRead = {
                val delivered = remote.fileReads * 32768
                assertEquals(expectedRanges.take(remote.fileReads), remote.fileReadRanges)
                assertArrayEquals(bytes.copyOfRange(0, delivered), (snapshots() - beforeSnapshots).single().readBytes())
                val activity = checkNotNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
                assertEquals(SyncLocalPhase.Downloading, activity.progress.phase)
                val file = checkNotNull(activity.progress.currentFile)
                assertEquals(path, file.relativePath)
                assertEquals(size.toLong(), file.expectedSize)
                assertEquals(SyncFileDirection.Receiving, file.direction)
                assertEquals((delivered.toLong() / 262144) * 262144, file.observedBytes)
            }
            var staged = false
            provider.beforeStageCreate = {
                val activity = checkNotNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
                assertEquals(SyncLocalPhase.Applying, activity.progress.phase)
                assertNull(activity.progress.currentFile)
                assertArrayEquals(bytes, (snapshots() - beforeSnapshots).single().readBytes())
                staged = true
            }
            try {
                val report = runBlocking {
                    val observer = launch(kotlinx.coroutines.Dispatchers.Unconfined, start = CoroutineStart.UNDISPATCHED) {
                        repository.folderSyncChanges.collect {
                            val file = repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION)?.progress?.currentFile
                            if (file?.relativePath == path) {
                                if (publishedBytes.lastOrNull() != file.observedBytes) publishedBytes += file.observedBytes
                                if (file.observedBytes > 0) {
                                    assertArrayEquals(bytes.copyOf(file.observedBytes.toInt()), (snapshots() - beforeSnapshots).single().readBytes())
                                }
                            }
                        }
                    }
                    try { repository.sync(set) }
                    finally { observer.cancel(); observer.join() }
                }
                assertEquals(SyncReport(downloaded = 1), report)
            } finally { remote.beforeFileRead = null; provider.beforeStageCreate = null }
            assertTrue(staged)
            assertEquals(expectedRanges, remote.fileReadRanges)
            assertEquals(expectedRanges.size, remote.fileReads)
            assertEquals(when (shape) {
                "legacy" -> listOf(0L, 262144L, 524288L, 786432L, 1048576L, 1048593L)
                "keyed" -> listOf(0L, 32785L)
                else -> listOf(0L)
            }, publishedBytes)
            assertArrayEquals(bytes, provider.bytes(path))
            assertEquals(mapOf(path to value), savedManifest(set))
            assertEquals(mapOf(path to value), remote.reduced())
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(0, remote.fileWrites)
            assertEquals(beforeSnapshots, snapshots())
            assertNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
        }
    }

    @Test fun cancellingAfterFirstReturnedRangeStopsNextReadAndPreservesFinalRangeProgressOrder() {
        val path = "cancel.bin"
        val objectPath = ".centeralsync/objects/bcc43be2616bb0d19fafbe070a38b05451f537febc935428f2c1b908d6971748/00000000"
        // The second shape exposes the existing write -> payload -> staged ->
        // readback cancellation order without adding a production callback.
        for (size in listOf(32768 + 17, 32768)) {
            prepareProvider()
            val bytes = ByteArray(size) { (it % 251).toByte() }
            val hash = if (size == 32768)
                "09fed9cbfb98b6ab0f3e8ff63b7b1f9b0e07d58b225295c78fdc023cc4985a72"
                else "7a2a211ee90ff953599f9990fbc893c1ec99e6513631ca131d6cfb0d7348e19d"
            val value = Entry(hash, size.toLong(), 12, false, origin, 1)
            validateManifest(mapOf(path to value))
            val (set, remote) = prepareRetrySync(emptyMap())
            remote.publish(path, value, bytes)
            fun snapshots() = context.cacheDir.listFiles().orEmpty().filter {
                it.name.startsWith("sync-download-") && it.name.endsWith(".snapshot")
            }.toSet()
            val beforeSnapshots = snapshots()
            val reportedBytes = mutableListOf<Long>()
            var stagedAfterCancellation = false
            lateinit var operation: Job
            var caught: CancellationException? = null
            var returnedNormally = false
            remote.beforeFileRead = {
                assertEquals("No second provider read may start", 0, remote.fileReads)
                assertEquals(0L, (snapshots() - beforeSnapshots).single().length())
            }
            remote.transformFileRead = { read ->
                assertEquals(1, remote.fileReads)
                assertArrayEquals(bytes.copyOf(32768), read)
                operation.cancel(CancellationException("Stop after first returned range"))
                read
            }
            try {
                runBlocking {
                    // Only this non-suspending observer is Unconfined. The normal
                    // runBlocking/LAZY producer lets it observe publication inline;
                    // a dispatched collector could conflate these intermediate states.
                    val observer = launch(kotlinx.coroutines.Dispatchers.Unconfined, start = CoroutineStart.UNDISPATCHED) {
                        repository.folderSyncChanges.collect {
                            val progress = repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION)?.progress
                            val file = progress?.currentFile
                            if (file?.relativePath == path) {
                                if (reportedBytes.lastOrNull() != file.observedBytes) reportedBytes += file.observedBytes
                                if (file.observedBytes > 0) {
                                    assertTrue(operation.isCancelled)
                                    assertArrayEquals(bytes, (snapshots() - beforeSnapshots).single().readBytes())
                                }
                            }
                            if (progress?.phase == SyncLocalPhase.Applying && remote.fileReads > 0) {
                                assertTrue(operation.isCancelled)
                                stagedAfterCancellation = true
                            }
                        }
                    }
                    operation = launch(start = CoroutineStart.LAZY) {
                        try { repository.sync(set); returnedNormally = true }
                        catch (failure: CancellationException) { caught = failure; throw failure }
                    }
                    try { operation.start(); operation.join() }
                    finally { observer.cancel(); observer.join() }
                }
            } finally { remote.beforeFileRead = null; remote.transformFileRead = null }
            assertTrue(operation.isCancelled)
            assertFalse(returnedNormally)
            assertEquals("Stop after first returned range", checkNotNull(caught).message)
            assertEquals(1, remote.fileReads)
            assertEquals(listOf(Triple(objectPath, 0, 32768)), remote.fileReadRanges)
            assertEquals(if (size == 32768) listOf(0L, 32768L) else listOf(0L), reportedBytes)
            assertEquals(size == 32768, stagedAfterCancellation)
            assertEquals(beforeSnapshots, snapshots())
            assertTrue(savedManifest(set).isEmpty())
            assertFalse(provider.names().contains(path))
            assertEquals(0, provider.stageWriteCalls)
            assertEquals(0, remote.fileWrites)
            assertTrue(remote.appendedPaths.isEmpty())
            assertFalse(repository.busy.value)
            assertFalse(context.getSharedPreferences("sync", Context.MODE_PRIVATE).contains("replacement"))
            repository = retryRepository()
            remote.fileReads = 0; remote.fileReadRanges.clear()
            assertEquals(SyncReport(downloaded = 1), runBlocking { repository.sync(set) })
            assertEquals(listOf(Triple(objectPath, 0, 32768)) +
                if (size > 32768) listOf(Triple(objectPath, 32768, 17)) else emptyList(), remote.fileReadRanges)
            assertArrayEquals(bytes, provider.bytes(path))
            assertEquals(mapOf(path to value), savedManifest(set))
            assertEquals(beforeSnapshots, snapshots())
        }
    }

    @Test fun shortOrMissingSecondRangeCleansSnapshotAndRetriesFromOffsetZero() {
        val path = "range.bin"
        val objectPath = ".centeralsync/objects/59e4392a8eabe465e2a7e411aadc8a1e6a3bb8c6cf41dcfd9ac71471b4bfd75d/00000000"
        val bytes = ByteArray(2 * 32768 + 17) { (it % 251).toByte() }
        val value = Entry("db321256cd80da245f26f881e6b51650d0c95881f47d47e0e8c51a455b66af34",
            bytes.size.toLong(), 12, false, origin, 1)
        validateManifest(mapOf(path to value))
        for (fault in listOf("short", "missing")) {
            prepareProvider()
            val (set, remote) = prepareRetrySync(emptyMap())
            remote.publish(path, value, bytes)
            fun snapshots() = context.cacheDir.listFiles().orEmpty().filter {
                it.name.startsWith("sync-download-") && it.name.endsWith(".snapshot")
            }.toSet()
            val beforeSnapshots = snapshots()
            remote.beforeFileRead = {
                assertTrue("No read after the failed second range", remote.fileReads < 2)
                assertArrayEquals(bytes.copyOf(remote.fileReads * 32768), (snapshots() - beforeSnapshots).single().readBytes())
                val progress = checkNotNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION)).progress
                assertEquals(SyncLocalPhase.Downloading, progress.phase)
                assertEquals(0L, checkNotNull(progress.currentFile).observedBytes)
                if (fault == "missing" && remote.fileReads == 1) remote.unavailableObject = objectPath
            }
            remote.transformFileRead = { read ->
                if (fault == "short" && remote.fileReads == 2) read.copyOf(read.size - 1) else read
            }
            val failure = try {
                assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
            } finally { remote.beforeFileRead = null; remote.transformFileRead = null; remote.unavailableObject = null }
            assertEquals(if (fault == "short") "Remote file chunk size does not match manifest: $path"
                else "The folder lists $path, but its contents aren't available on this device. Sync again later.", failure.message)
            assertEquals(2, remote.fileReads)
            assertEquals(listOf(Triple(objectPath, 0, 32768)) +
                if (fault == "short") listOf(Triple(objectPath, 32768, 32768)) else emptyList(), remote.fileReadRanges)
            assertEquals(beforeSnapshots, snapshots())
            assertTrue(savedManifest(set).isEmpty())
            assertFalse(provider.names().contains(path))
            assertEquals(0, provider.stageWriteCalls)
            assertEquals(0, remote.fileWrites)
            assertTrue(remote.appendedPaths.isEmpty())
            assertFalse(repository.busy.value)
            assertFalse(context.getSharedPreferences("sync", Context.MODE_PRIVATE).contains("replacement"))
            repository = retryRepository()
            remote.fileReads = 0; remote.fileReadRanges.clear()
            assertEquals(SyncReport(downloaded = 1), runBlocking { repository.sync(set) })
            assertEquals(listOf(Triple(objectPath, 0, 32768), Triple(objectPath, 32768, 32768), Triple(objectPath, 65536, 17)), remote.fileReadRanges)
            assertEquals(3, remote.fileReads)
            assertArrayEquals(bytes, provider.bytes(path))
            assertEquals(mapOf(path to value), savedManifest(set))
            assertEquals(beforeSnapshots, snapshots())
        }
    }

    @Test fun desktopImmutableChunksDownloadInBoundedRangesAndLocalEditsUseAndroidLayout() {
        val path = "desktop.bin"
        val desktopChunkSize = 512 * 1024
        val bytes = ByteArray(desktopChunkSize + 17) { (it % 251).toByte() }
        val desktopEntry = entry(bytes).copy(modifiedMs = 12,
            chunks = chunkCount(bytes.size.toLong(), desktopChunkSize),
            objectKey = "${sha256(bytes)}-$desktopChunkSize")
        validateEntry(desktopEntry)
        val (set, remote) = prepareRetrySync(emptyMap())
        remote.publish(path, desktopEntry, bytes)
        val receiving = mutableListOf<SyncCurrentFile>()
        remote.beforeFileRead = {
            val active = checkNotNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
            assertEquals(SyncLocalPhase.Downloading, active.progress.phase)
            assertEquals(0, active.progress.completedChanges)
            val file = checkNotNull(active.progress.currentFile)
            assertEquals(path, file.relativePath)
            assertEquals(bytes.size.toLong(), file.expectedSize)
            assertEquals(SyncFileDirection.Receiving, file.direction)
            receiving += file
        }
        // Length-valid staged bytes still cannot commit when the final hash is wrong.
        remote.transformFileRead = { read -> read.copyOf().apply { if (isNotEmpty()) this[0] = (this[0].toInt() xor 1).toByte() } }
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        assertNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
        assertTrue(savedManifest(set).isEmpty())
        assertFalse(provider.names().contains(path))
        assertTrue(receiving.any { it.observedBytes == 256L * 1024 })
        assertTrue(receiving.zipWithNext().all { (a,b) -> a.observedBytes <= b.observedBytes })
        remote.transformFileRead = null
        remote.fileReadRanges.clear(); remote.fileReads = 0; receiving.clear()
        var applyingObserved = false
        provider.beforeStageCreate = {
            val active = checkNotNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
            assertEquals(SyncLocalPhase.Applying, active.progress.phase)
            assertEquals(0, active.progress.completedChanges)
            assertNull(active.progress.currentFile)
            applyingObserved = true
        }
        try {
            assertEquals(SyncReport(downloaded = 1), runBlocking { repository.sync(set) })
        } finally { provider.beforeStageCreate = null; remote.beforeFileRead = null }
        assertTrue(applyingObserved)
        assertEquals(0L, receiving.first().observedBytes)
        assertNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))
        assertArrayEquals(bytes, provider.bytes(path))
        assertEquals(mapOf(path to desktopEntry), savedManifest(set))
        assertEquals(mapOf(path to desktopEntry), remote.reduced())
        val expectedRanges = (0 until desktopChunkSize / CHUNK_SIZE).map { index ->
            Triple(chunkPath(path, desktopEntry, 0), index * CHUNK_SIZE, CHUNK_SIZE)
        } + Triple(chunkPath(path, desktopEntry, 1), 0, 17)
        assertEquals(expectedRanges, remote.fileReadRanges)
        assertEquals(expectedRanges.size, remote.fileReads)
        assertTrue(remote.fileWriteSizes.isEmpty())
        assertTrue(remote.appendedPaths.isEmpty())

        // Reopening with unchanged bytes must retain the remote layout, not
        // republish this device's preferred chunk size or download again.
        repository = retryRepository()
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        assertEquals(mapOf(path to desktopEntry), savedManifest(set))
        assertEquals(expectedRanges, remote.fileReadRanges)
        assertTrue(remote.fileWriteSizes.isEmpty())
        assertTrue(remote.appendedPaths.isEmpty())

        // A real same-length edit uses Android's bounded IPC upload layout.
        val edited = bytes.copyOf().apply { this[lastIndex] = (this[lastIndex].toInt() xor 1).toByte() }
        provider.bytesFile(path).writeBytes(edited)
        assertEquals(SyncReport(uploaded = 1), runBlocking { repository.sync(set) })
        val uploaded = remote.reduced().getValue(path)
        validateEntry(uploaded)
        assertEquals("${sha256(edited)}-$CHUNK_SIZE", uploaded.objectKey)
        assertEquals(chunkCount(edited.size.toLong(), CHUNK_SIZE), uploaded.chunks)
        assertEquals(List(desktopChunkSize / CHUNK_SIZE) { CHUNK_SIZE } + 17, remote.fileWriteSizes)
        assertEquals(uploaded.chunks, remote.fileWrites)
        assertEquals(listOf(path), remote.appendedPaths)
        assertEquals(remote.reduced(), savedManifest(set))
        assertArrayEquals(edited, remote.bytes(path, uploaded))
        assertArrayEquals(edited, provider.bytes(path))
        assertArrayEquals(bytes, remote.bytes(path, desktopEntry))
        assertEquals(expectedRanges, remote.fileReadRanges)
        assertEquals(0, retryRows(set))
    }

    @Test fun reattachingIdenticalFilesAdoptsRemoteRevisionsWithoutConflictOrPublication() {
        val contents = linkedMapOf("empty.txt" to ByteArray(0), "small.txt" to original,
            "legacy.bin" to ByteArray(CHUNK_SIZE + 7) { 41 })
        val remoteEntries = contents.mapValues { (path, bytes) ->
            val value = entry(bytes).copy(modifiedMs = 12)
            if (path == "legacy.bin") value.copy(chunks = 1, objectKey = null) else value
        }
        val (set, remote) = prepareRetrySync(remoteEntries)
        contents.forEach { (path, bytes) ->
            provider.add(path, bytes)
            remote.publish(path, remoteEntries.getValue(path), bytes)
        }
        var heldModes = 3
        var acquired = 0
        var released = 0
        val grants = object : FolderGrantAccess {
            override fun persisted() = if (heldModes == 0) emptyList() else listOf(tree to heldModes)
            override fun take(uri: Uri, modes: Int) { assertEquals(tree, uri); heldModes = heldModes or modes; acquired++ }
            override fun release(uri: Uri, modes: Int) { assertEquals(tree, uri); heldModes = heldModes and modes.inv(); released++ }
        }
        repository = retryRepository(grants = grants)
        assertEquals(SyncReport(), runBlocking { repository.sync(set) })
        val beforeDocuments = runBlocking { repository.scanTree(tree) }
        assertTrue(beforeDocuments.all { it.modifiedMs == 123L }) // Physical times differ from remote revisions.
        val beforeNames = provider.names()
        val beforeMutations = provider.mutationCounts()
        runBlocking { repository.remove(set.id) }
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(repository.sets().isEmpty())
        assertFalse(prefs.contains("manifest.${set.id}"))
        assertEquals(0, retryRows(set))
        val attached = runBlocking {
            repository.add(tree, set.name, emptySet(),
                AvailableSet(set.id, set.name, accountId = TEST_SYNC_ACCOUNT), accountId = TEST_SYNC_ACCOUNT)
        }
        assertEquals(set.id, attached.id)
        assertEquals(set.treeUri, attached.treeUri)
        assertEquals(1, acquired)
        assertEquals(1, released)
        // The first attachment and the next unchanged scan must both be no-ops,
        // even though SAF still reports its own timestamps for the same bytes.
        repeat(2) {
            repository = retryRepository(grants = grants)
            assertEquals(SyncReport(), runBlocking { repository.sync(attached) })
            assertEquals(remoteEntries, savedManifest(attached))
            assertEquals(remoteEntries, remote.reduced())
            assertEquals(0, remote.fileWrites)
            assertEquals(0, remote.fileReads)
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(beforeDocuments, runBlocking { repository.scanTree(tree) })
            assertEquals(beforeNames, provider.names())
            assertEquals(beforeMutations, provider.mutationCounts())
            contents.forEach { (path, bytes) -> assertArrayEquals(bytes, provider.bytes(path)) }
            val saved = repository.sets().single()
            assertEquals(0, saved.lastConflictCount)
            assertEquals(0L, saved.lastConflictMs)
            assertNull(syncConflictHistory(saved, java.util.Locale.ROOT))
            assertEquals(0, retryRows(attached))
        }
        // A real same-length edit remains detectable despite that unchanged SAF timestamp.
        val edited = original.copyOf().apply { this[0] = (this[0].toInt() xor 1).toByte() }
        provider.bytesFile("small.txt").writeBytes(edited)
        val report = runBlocking { repository.sync(attached) }
        assertEquals(SyncReport(uploaded = 1), report)
        assertEquals(listOf("small.txt"), remote.appendedPaths)
        assertEquals(1, remote.fileWrites)
        assertEquals(sha256(edited), remote.reduced().getValue("small.txt").hash)
        assertEquals(remote.reduced(), savedManifest(attached))
        assertEquals(remoteEntries.getValue("legacy.bin"), savedManifest(attached).getValue("legacy.bin"))
        assertArrayEquals(edited, provider.bytes("small.txt"))
    }

    @Test fun unbasedObservedEditRevertedToRemoteBytesKeepsItsCausalRevision() {
        val (set, remote) = prepareRetrySync(emptyMap())
        val remoteOriginal = entry(original).copy(modifiedMs = 12)
        remote.publish("a.txt", remoteOriginal, original)
        provider.add("a.txt", incoming)
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val baseline = prefs.getString("manifest.${set.id}", null)!!
        assertAppendInterrupted(set, remote, "a.txt", false, baseline)
        assertEquals(remoteOriginal, remote.reduced().getValue("a.txt"))
        assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "observed"))
        provider.bytesFile("a.txt").writeBytes(original)
        remote.beforeLogAppend = null
        repository = retryRepository()
        runBlocking { repository.sync(set) }
        val published = remote.reduced().getValue("a.txt")
        assertEquals(sha256(original), published.hash)
        assertTrue(published.modifiedMs > 123L)
        assertNotEquals(remoteOriginal.origin, published.origin)
        assertEquals(listOf("a.txt"), remote.appendedPaths)
        assertEquals(published, savedManifest(set).getValue("a.txt"))
        assertArrayEquals(original, provider.bytes("a.txt"))
        assertEquals(0, retryRows(set))
    }

    @Test fun unbasedLocalFileStillRecreatesAgainstRemoteTombstone() {
        val (set, remote) = prepareRetrySync(emptyMap())
        provider.add("a.txt", original)
        val tombstone = Entry("", 0, 12, true, origin, 0)
        remote.publish("a.txt", tombstone)
        val report = runBlocking { repository.sync(set) }
        assertEquals(SyncReport(uploaded = 1, conflicts = 1), report)
        val published = remote.reduced().getValue("a.txt")
        assertFalse(published.deleted)
        assertEquals(sha256(original), published.hash)
        assertTrue(published.modifiedMs > tombstone.modifiedMs)
        assertEquals(listOf("a.txt"), remote.appendedPaths)
        assertEquals(published, savedManifest(set).getValue("a.txt"))
        assertArrayEquals(original, provider.bytes("a.txt"))
    }

    @Test fun retryProgressCannotFollowReboundTreeAndIsRemovedWithSet() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        remote.publish("a.txt", Entry("", 0, 200, true, origin, 0))
        blockLaterDownload(remote)
        assertLaterDownloadFails(set)
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val savedSets = preferences.getString("sets", null)!!
        val rebound = JSONArray(savedSets).apply {
            getJSONObject(0).put("tree_uri", DocumentsContract.buildTreeDocumentUri("test.documents", "other-root").toString())
        }
        assertTrue(preferences.edit().putString("sets", rebound.toString()).commit())
        repository = retryRepository()
        val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        assertTrue(failure.message.orEmpty().contains("different folder"))
        assertTrue(remote.appendedPaths.isEmpty())
        assertTrue(preferences.edit().putString("sets", savedSets).commit())
        runBlocking { repository.remove(set.id) }
        assertNull(preferences.getString("manifest.${set.id}", null))
        assertEquals(0, retryRows(set))
        assertTrue(repository.sets().isEmpty())
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(original, provider.bytes(backup))
    }

    @Test fun appliedSqlReceiptClearsFailedPreferenceJournalWithoutSafReplay() {
        for (deleted in listOf(false, true)) {
            prepareProvider()
            val prior = entry(original)
            val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
            provider.add("a.txt", original)
            val applied = entry(incoming).copy(modifiedMs = 200)
            remote.publish("a.txt", applied, incoming)
            val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
            repository = retryRepository(FailingPreferences(preferences).apply { crashBeforeJournalClear = true })
            assertThrows(SimulatedSyncCrash::class.java) { runBlocking { repository.sync(set) } }
            assertTrue(JSONObject(preferences.getString("replacement", null)!!).getBoolean("committed"))
            assertEquals(1, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
            assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))
            val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
            assertArrayEquals(original, provider.bytes(backup))
            val edited = "edited after durable SQL receipt".toByteArray()
            if (deleted) provider.remove("a.txt") else provider.bytesFile("a.txt").writeBytes(edited)
            val mutationsBefore = provider.mutationCounts()
            repository = retryRepository()
            repository.recoverReplacement()
            assertEquals(mutationsBefore, provider.mutationCounts())
            assertNull(preferences.getString("replacement", null))
            if (!deleted) assertArrayEquals(edited, provider.bytes("a.txt"))
            else assertFalse(provider.names().contains("a.txt"))
            runBlocking { repository.sync(set) }
            val published = remote.reduced().getValue("a.txt")
            assertEquals(deleted, published.deleted)
            assertTrue(published.modifiedMs > applied.modifiedMs)
            assertNotEquals(origin, published.origin)
            if (!deleted) assertEquals(sha256(edited), published.hash)
            assertEquals(published, savedManifest(set)["a.txt"])
            assertArrayEquals(original, provider.bytes(backup))
            assertEquals(0, retryRows(set))
        }
    }

    @Test fun uncertainManifestCommitRecoversActualTargetWithoutOldProgressReplay() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        val applied = entry(incoming).copy(modifiedMs = 200)
        remote.publish("a.txt", applied, incoming)
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        repository = retryRepository(FailingPreferences(preferences).apply { failManifestKeepTarget = true })
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        // The first commit persisted despite reporting false; the restore also
        // reported failure without replacing it. Recovery must inspect reality.
        assertEquals(applied, savedManifest(set)["a.txt"])
        assertEquals(preferences.getString("manifest.${set.id}", null), finishingManifest(set))
        assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))
        val edited = "edit after uncertain target checkpoint".toByteArray()
        provider.bytesFile("a.txt").writeBytes(edited)
        repository = retryRepository()
        runBlocking { repository.sync(set) }
        assertArrayEquals(edited, provider.bytes("a.txt"))
        assertEquals(sha256(edited), savedManifest(set).getValue("a.txt").hash)
        assertEquals(savedManifest(set)["a.txt"], remote.reduced()["a.txt"])
        assertEquals(0, retryRows(set))
    }

    @Test fun successfulManifestSurvivesSqlRetirementFailureAndLaterLocalEdit() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        val applied = entry(incoming).copy(modifiedMs = 200)
        remote.publish("a.txt", applied, incoming)
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        repository = retryRepository(FailingPreferences(preferences).apply {
            afterManifestCommit = {
                retrySql("CREATE TRIGGER reject_retirement BEFORE DELETE ON retry_sets BEGIN SELECT RAISE(ABORT, 'owned retirement failure'); END")
            }
        })
        assertThrows(SQLiteException::class.java) { runBlocking { repository.sync(set) } }
        assertEquals(applied, savedManifest(set)["a.txt"])
        assertEquals(preferences.getString("manifest.${set.id}", null), finishingManifest(set))
        assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))
        assertNull(preferences.getString("replacement", null))
        retrySql("DROP TRIGGER reject_retirement")
        val edited = "later edit after retirement failure".toByteArray()
        provider.bytesFile("a.txt").writeBytes(edited)
        repository = retryRepository()
        runBlocking { repository.sync(set) }
        assertArrayEquals(edited, provider.bytes("a.txt"))
        assertEquals(sha256(edited), remote.reduced().getValue("a.txt").hash)
        assertEquals(remote.reduced(), savedManifest(set))
        assertEquals(0, retryRows(set))
    }

    @Test @Config(sdk = [28, 35])
    fun foregroundRemovalRejectsSameIdReattachmentAndPreservesOwnedFiles() {
        val grants = ReviewedRemovalGrants()
        val backend = reviewedRemovalBackend(grants)
        val reviewed = runBlocking {
            repository.add(tree, "Original", emptySet(), accountId = TEST_SYNC_ACCOUNT)
        }
        val queued = SyncForegroundAction.Remove(reviewed)
        val replacementTree = DocumentsContract.buildTreeDocumentUri("test.documents", "other-root")
        val healthyTree = DocumentsContract.buildTreeDocumentUri("test.documents", "healthy-root")
        val healthyBytes = "healthy folder bytes".toByteArray()
        provider.add("replacement.txt", incoming, parent = "other-root")
        provider.add("healthy.txt", healthyBytes, parent = "healthy-root")
        val writer = retryRepository(grants = grants)
        runBlocking { writer.removeChecked(reviewed.id, reviewed) }
        val replacement = runBlocking {
            writer.add(replacementTree, "Replacement", emptySet(),
                AvailableSet(reviewed.id, "Original", accountId = TEST_SYNC_ACCOUNT), accountId = TEST_SYNC_ACCOUNT)
        }
        val healthy = runBlocking {
            writer.add(healthyTree, "Healthy", emptySet(), accountId = TEST_SYNC_ACCOUNT)
        }
        assertEquals(reviewed.id, replacement.id)
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val saved = prefs.getString("sets", null)
        val manifest = prefs.getString("manifest.${reviewed.id}", null)
        val pending = prefs.getString(PENDING_FOLDER_RELEASE_KEY, null)
        val held = grants.held.toMap()
        val releases = grants.released.toList()
        val mutations = provider.mutationCounts()
        val failure = assertThrows(IllegalStateException::class.java) {
            runBlocking { backend.execute(queued) }
        }
        assertTrue(failure.message.orEmpty().contains("folder changed"))
        assertEquals(saved, prefs.getString("sets", null))
        assertEquals(manifest, prefs.getString("manifest.${reviewed.id}", null))
        assertEquals(pending, prefs.getString(PENDING_FOLDER_RELEASE_KEY, null))
        assertEquals(listOf(replacement, healthy), retryRepository(grants = grants).sets())
        assertEquals(held, grants.held)
        assertEquals(releases, grants.released)
        assertEquals(mutations, provider.mutationCounts())
        assertNull(backend.snapshot().detachedFolder)
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertArrayEquals(incoming, provider.bytes("replacement.txt"))
        assertArrayEquals(healthyBytes, provider.bytes("healthy.txt"))

        runBlocking { backend.execute(SyncForegroundAction.Remove(replacement)) }
        assertEquals(replacement, backend.snapshot().detachedFolder)
        assertEquals(listOf(healthy), retryRepository(grants = grants).sets())
        assertEquals(mapOf(healthyTree to 3), grants.held)
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertArrayEquals(incoming, provider.bytes("replacement.txt"))
        assertArrayEquals(healthyBytes, provider.bytes("healthy.txt"))
    }

    @Test @Config(sdk = [28, 35])
    fun foregroundRemovalAcceptsCompletedProgressAndRetriesCommittedCleanup() {
        val grants = ReviewedRemovalGrants()
        val backend = reviewedRemovalBackend(grants)
        val reviewed = runBlocking {
            repository.add(tree, "Progress", emptySet(), accountId = TEST_SYNC_ACCOUNT)
        }
        val queued = SyncForegroundAction.Remove(reviewed)
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val initializing = prefs.getString("sets", null)
        val reverse = SyncForegroundAction.Remove(reviewed.copy(resourceCreationPending = false))
        assertThrows(IllegalStateException::class.java) { runBlocking { backend.execute(reverse) } }
        assertEquals(initializing, prefs.getString("sets", null))
        val writer = retryRepository(grants = grants)
        runBlocking { writer.sync(reviewed) }
        val completed = writer.sets().single()
        assertTrue(completed.lastSyncMs > reviewed.lastSyncMs)
        assertTrue(reviewed.resourceCreationPending)
        assertFalse(completed.resourceCreationPending)
        assertFalse(completed.sameSharingConfiguration(reviewed))
        val saved = prefs.getString("sets", null)
        // Existing checked callers still require the exact row, including each
        // of these independently changed progress/initialization fields.
        for (strictReview in listOf(
            completed.copy(lastSyncMs = reviewed.lastSyncMs),
            completed.copy(resourceCreationPending = true),
        )) {
            assertThrows(IllegalStateException::class.java) {
                runBlocking { repository.removeChecked(strictReview.id, strictReview) }
            }
            assertEquals(saved, prefs.getString("sets", null))
        }
        assertTrue(prefs.contains("manifest.${reviewed.id}"))
        grants.failRelease = true
        assertThrows(IllegalStateException::class.java) { runBlocking { backend.execute(queued) } }
        assertTrue(retryRepository(grants = grants).sets().isEmpty())
        assertFalse(prefs.contains("manifest.${reviewed.id}"))
        assertEquals(1, JSONArray(prefs.getString(PENDING_FOLDER_RELEASE_KEY, "[]")).length())
        assertNull(backend.snapshot().detachedFolder)
        assertEquals(mapOf(tree to 3), grants.held)
        assertArrayEquals(original, provider.bytes("original.txt"))

        grants.failRelease = false
        repository = retryRepository(grants = grants)
        val reopened = RepositorySyncForegroundBackend(context, repository)
        repeat(2) { runBlocking { reopened.execute(queued) } }
        assertTrue(retryRepository(grants = grants).sets().isEmpty())
        assertEquals(0, JSONArray(prefs.getString(PENDING_FOLDER_RELEASE_KEY, "[]")).length())
        assertNull(reopened.snapshot().detachedFolder)
        assertTrue(grants.held.isEmpty())
        assertEquals(listOf(tree to 3), grants.released)
        assertArrayEquals(original, provider.bytes("original.txt"))
    }

    @Test @Config(sdk = [28, 35])
    fun foregroundRemovalReportsTheRowCompletedByAnEarlierWriter() = runBlocking {
        val grants = ReviewedRemovalGrants()
        val backend = reviewedRemovalBackend(grants)
        val reviewed = repository.add(tree, "Concurrent progress", emptySet(), accountId = TEST_SYNC_ACCOUNT)
        val queued = SyncForegroundAction.Remove(reviewed)
        val entered = CompletableDeferred<Unit>()
        val release = CountDownLatch(1)
        provider.afterChildQuery = { parent, _ ->
            if (parent == "root") {
                provider.afterChildQuery = null
                entered.complete(Unit)
                release.await()
            }
        }
        val writer = retryRepository(grants = grants)
        val active = async(Dispatchers.Default) { writer.sync(reviewed) }
        var removal: kotlinx.coroutines.Deferred<Unit>? = null
        try {
            select<Unit> {
                entered.onAwait { }
                active.onAwait {
                    error("Owned sync completed without entering its scan hook")
                }
            }
            // Enter Remove before releasing the writer, through its first IO
            // suspension. Its receipt must describe the later committed row.
            val pendingRemoval = async(start = CoroutineStart.UNDISPATCHED) { backend.execute(queued) }
            removal = pendingRemoval
            release.countDown()
            active.await()
            pendingRemoval.await()
            val removed = checkNotNull(backend.snapshot().detachedFolder)
            assertEquals(reviewed.id, removed.id)
            assertEquals(reviewed.treeUri, removed.treeUri)
            assertTrue(removed.lastSyncMs > reviewed.lastSyncMs)
            assertFalse(removed.resourceCreationPending)
            assertTrue(retryRepository(grants = grants).sets().isEmpty())
            assertEquals(listOf(tree to 3), grants.released)
            assertArrayEquals(original, provider.bytes("original.txt"))
        } finally {
            release.countDown()
            withContext(NonCancellable) {
                active.cancelAndJoin()
                removal?.cancelAndJoin()
            }
        }
    }

    @Test fun removedConfigurationCannotReattachUntilOrphanSqlCleanupSucceeds() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        remote.publish("a.txt", Entry("", 0, 200, true, origin, 0))
        blockLaterDownload(remote)
        assertLaterDownloadFails(set)
        assertEquals(1, retryRows(set, RetryProgressStore.REVISIONS_TABLE, "applied"))
        retrySql("CREATE TRIGGER reject_removal BEFORE DELETE ON retry_sets BEGIN SELECT RAISE(ABORT, 'owned removal failure'); END")
        assertThrows(SQLiteException::class.java) { runBlocking { repository.remove(set.id) } }
        assertTrue(repository.sets().isEmpty())
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("manifest.${set.id}", null))
        assertEquals(1, retryRows(set))
        var acquisitions = 0
        val grants = object : FolderGrantAccess {
            override fun persisted() = emptyList<Pair<Uri, Int>>()
            override fun take(uri: Uri, modes: Int) { acquisitions++ }
            override fun release(uri: Uri, modes: Int) = Unit
        }
        repository = retryRepository(grants = grants)
        assertThrows(SQLiteException::class.java) {
            runBlocking { repository.add(tree, set.name, emptySet(), AvailableSet(set.id, set.name, accountId = TEST_SYNC_ACCOUNT), accountId = TEST_SYNC_ACCOUNT) }
        }
        assertTrue(repository.sets().isEmpty())
        assertEquals(0, acquisitions)
        assertEquals(1, retryRows(set))
        retrySql("DROP TRIGGER reject_removal")
        val attached = runBlocking { repository.add(tree, set.name, emptySet(), AvailableSet(set.id, set.name, accountId = TEST_SYNC_ACCOUNT), accountId = TEST_SYNC_ACCOUNT) }
        assertEquals(set.id, attached.id)
        assertEquals(1, acquisitions)
        assertEquals(0, retryRows(set))
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("manifest.${set.id}", null))
    }

    @Test fun unsupportedJsonRetryStateIsRetainedBeforeAnySafMutation() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        remote.publish("a.txt", entry(incoming).copy(modifiedMs = 200), incoming)
        val preferences = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val legacy = "{\"version\":1,\"unselected_fixture\":true}"
        assertTrue(preferences.edit().putString("reconcile.${set.id}", legacy).commit())
        val before = provider.mutationCounts()
        val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        assertTrue(failure.message.orEmpty().contains("Unsupported sync retry state is retained"))
        assertEquals(legacy, preferences.getString("reconcile.${set.id}", null))
        assertEquals(before, provider.mutationCounts())
        assertArrayEquals(original, provider.bytes("a.txt"))
        assertEquals(mapOf("a.txt" to prior), savedManifest(set))
        assertTrue(remote.appendedPaths.isEmpty())
        assertFalse(context.getDatabasePath(RetryProgressStore.DATABASE_NAME).exists())
    }

    @Test fun backupHeavySyncRetainsCompleteCatalogWithLinearSubmittedListingText() {
        val payloads = mutableListOf<Long>()
        for (count in listOf(8, 32)) {
            prepareProvider()
            val paths = (0 until count).map { "file-${it.toString().padStart(4, '0')}.txt" }
            val baseline = paths.associateWith { entry(original) }
            val (set, remote) = prepareRetrySync(baseline)
            paths.forEach { path -> provider.add(path, original); remote.publish(path, baseline.getValue(path), original) }
            runBlocking { repository.sync(set) }
            val next = entry(incoming).copy(modifiedMs = 2_000)
            paths.forEach { remote.publish(it, next, incoming) }
            prepareCatalog()
            retrySql("CREATE TABLE catalog_payload (units INTEGER NOT NULL)")
            retrySql("CREATE TRIGGER catalog_insert_payload AFTER INSERT ON backup_records BEGIN INSERT INTO catalog_payload VALUES(length(NEW.record_json)); END")
            retrySql("CREATE TRIGGER catalog_update_payload AFTER UPDATE OF record_json ON backup_records BEGIN INSERT INTO catalog_payload VALUES(length(NEW.record_json)); END")
            val preferences = FailingPreferences(context.getSharedPreferences("sync", Context.MODE_PRIVATE))
            repository = retryRepository(preferences)
            val beforeMutations = provider.mutationCounts()
            val beforeQueries = provider.queryCalls
            val beforeReads = remote.fileReads
            val beforeWrites = remote.fileWrites
            // All fixture setup is outside this actual sync and its logical payload counters.
            runBlocking { repository.sync(set) }
            val mutations = provider.mutationCounts().zip(beforeMutations) { after, before -> after - before }
            assertEquals(listOf(count, 2 * count, 0, count), mutations)
            assertTrue(provider.queryCalls > beforeQueries)
            assertEquals(count, remote.fileReads - beforeReads)
            assertEquals(0, remote.fileWrites - beforeWrites)
            assertTrue(remote.appendedPaths.isEmpty())
            assertEquals(paths.associateWith { next }, savedManifest(set))
            assertEquals(savedManifest(set), remote.reduced())
            paths.forEach { assertArrayEquals(incoming, provider.bytes(it)) }
            val records = repository.retainedBackupRecords()
            assertEquals(count, records.length())
            for (index in 0 until records.length()) {
                val record = records.getJSONObject(index)
                assertTrue(record.getString("path") in paths)
                assertEquals(tree.toString(), record.getString("tree"))
                assertArrayEquals(original, provider.bytes(record.getString("name")))
            }
            val submitted = catalogScalar("SELECT sum(units) FROM catalog_payload")
            val retained = catalogScalar("SELECT sum(length(record_json)) FROM backup_records")
            assertEquals(retained, submitted)
            assertEquals(count.toLong(), catalogScalar("SELECT count(*) FROM catalog_payload"))
            assertEquals(0L, preferences.recoveryTextWrites)
            assertEquals(0, retryRows(set))
            repository = retryRepository()
            val notice = repository.lastInfoNotice()!!
            assertEquals(count, notice.backupCount)
            assertNotNull(notice.catalogRevision)
            assertFalse(notice.text.contains("file-"))
            val details = runBlocking { repository.backupDetails() }
            assertEquals(count, details.count)
            assertEquals(notice.catalogRevision, details.revision)
            paths.forEach { assertTrue(details.text.contains("Original location: $it")) }
            payloads += submitted
        }
        // Names have fixed width; only the fake provider's decimal IDs vary in length.
        assertTrue(payloads[1] >= 4 * payloads[0])
        assertTrue(payloads[1] <= 5 * payloads[0])
        // Logical submitted listing text only, not SQLite pages, physical I/O, or a timing claim.
    }

    @Test fun backupCatalogRemainsVisibleAfterLaterTransferFailureWithoutAnotherSync() {
        val paths = (0 until 4).map { "a-$it.txt" }
        val baseline = paths.associateWith { entry(original) }
        val (set, remote) = prepareRetrySync(baseline)
        val next = entry(incoming).copy(modifiedMs = 2_000)
        paths.forEach { provider.add(it, original); remote.publish(it, next, incoming) }
        val unavailable = "distinct unavailable bytes".toByteArray()
        val missing = entry(unavailable).copy(modifiedMs = 3_000)
        remote.publish("z.txt", missing, unavailable)
        remote.unavailableObject = chunkPath("z.txt", missing, 0)
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        assertEquals(baseline, savedManifest(set))
        assertTrue(repository.lastError()!!.contains("The folder lists z.txt, but its contents aren't available on this device. Sync again later."))
        repository = retryRepository()
        assertEquals(paths.size, repository.lastInfoNotice()!!.backupCount)
        val details = runBlocking { repository.backupDetails() }
        assertEquals(paths.size, details.count)
        paths.forEach { assertTrue(details.text.contains("Original location: $it")); assertArrayEquals(incoming, provider.bytes(it)) }
        val records = repository.retainedBackupRecords()
        for (index in 0 until records.length()) assertArrayEquals(original, provider.bytes(records.getJSONObject(index).getString("name")))
    }

    @Test fun backupCatalogRemainsVisibleAfterCancellationWithoutAnotherSync() {
        val paths = listOf("a.txt", "b.txt")
        val baseline = paths.associateWith { entry(original) }
        val (set, remote) = prepareRetrySync(baseline)
        val next = entry(incoming).copy(modifiedMs = 2_000)
        paths.forEach { provider.add(it, original); remote.publish(it, next, incoming) }
        remote.beforeFileRead = { if (remote.fileReads == 1) throw CancellationException("Injected cancellation after first backup") }
        assertThrows(CancellationException::class.java) { runBlocking { repository.sync(set) } }
        repository = retryRepository()
        assertEquals(1, repository.lastInfoNotice()!!.backupCount)
        val details = runBlocking { repository.backupDetails() }
        assertEquals(1, details.count)
        assertTrue(details.text.contains("Original location: a.txt"))
        assertArrayEquals(incoming, provider.bytes("a.txt"))
        assertArrayEquals(original, provider.bytes("b.txt"))
        assertArrayEquals(original, provider.bytes(repository.retainedBackupRecords().getJSONObject(0).getString("name")))
        assertEquals(baseline, savedManifest(set))
    }

    @Test fun failedCatalogWriteKeepsOwnedRecoveryJournalAndDoesNotRecordReceipt() {
        val prior = entry(original)
        val (set, remote) = prepareRetrySync(mapOf("a.txt" to prior))
        provider.add("a.txt", original)
        remote.publish("a.txt", entry(incoming).copy(modifiedMs = 2_000), incoming)
        rejectBackupInserts()
        val failure = assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(set) } }
        assertTrue(failure.message.orEmpty().contains("Cannot save original backup record"))
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.contains("replacement"))
        assertEquals(0, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
        assertEquals(0, repository.retainedBackupRecords().length())
        assertEquals(mapOf("a.txt" to prior), savedManifest(set))
        assertArrayEquals(original, provider.bytes("a.txt"))
        assertEquals(0, provider.originalDeleteCalls)
        val renames = provider.renameCalls
        retrySql("DROP TRIGGER reject_backup")
        repository = retryRepository()
        repository.recoverReplacement()
        assertEquals(renames, provider.renameCalls)
        assertFalse(prefs.contains("replacement"))
        assertEquals(0, retryRows(set, RetryProgressStore.RECEIPTS_TABLE))
        assertEquals(0, repository.retainedBackupRecords().length())
        assertTrue(repository.lastInfo()!!.startsWith("Original restored at a.txt.\n"))
        assertEquals(mapOf("a.txt" to prior), savedManifest(set))
        assertArrayEquals(original, provider.bytes("a.txt"))
    }

    private class FailingPreferences(private val actual: SharedPreferences) : SharedPreferences by actual {
        var failNext = false
        var originWrites = 0
        var beforeNoticeSettlement: (() -> Unit)? = null
        var recoveryTextWrites = 0L
        var failCommitted = false
        var failClearCount = 0
        var failManifest = false
        var failResult = false
        var crashBeforeProgressTransfer = false
        var crashBeforeJournalClear = false
        var failManifestKeepTarget = false
        private var rejectManifestRestore = false
        var afterManifestCommit: (() -> Unit)? = null
        var crashAfterManifestCommit = false
        var crashAfterPreparedJournal = false
        override fun edit(): SharedPreferences.Editor {
            val editor = actual.edit()
            var committedJournal = false
            var clearingJournal = false
            var durableSyncJournal = false
            var manifestRecord = false
            var localResult = false
            var preparedJournal = false
            var settlingNotice = false
            return object : SharedPreferences.Editor by editor {
                override fun putString(key: String, value: String?): SharedPreferences.Editor {
                    if (key == "origin" && value != null) originWrites++
                    if (key in setOf("retained_backups", "directory_backups", "last_info")) {
                        recoveryTextWrites += value?.toByteArray(Charsets.UTF_8)?.size ?: 0
                    }
                    if (failCommitted && key == "replacement" && value != null) committedJournal = JSONObject(value).optBoolean("committed")
                    if (crashBeforeProgressTransfer && key == "replacement" && value != null) {
                        durableSyncJournal = JSONObject(value).optBoolean("committed")
                    }
                    if (key.startsWith("manifest.")) manifestRecord = true
                    if (key.startsWith(LOCAL_RESULT_PREFIX)) localResult = true
                    if (crashAfterPreparedJournal && key == "replacement" && value != null) preparedJournal = !JSONObject(value).optBoolean("committed")
                    editor.putString(key, value); return this
                }
                override fun remove(key: String): SharedPreferences.Editor {
                    if (key == FOLDER_SYNC_NOTICE_KEY) settlingNotice = true
                    if (key == "replacement") clearingJournal = true
                    editor.remove(key); return this
                }
                override fun commit(): Boolean {
                    if (settlingNotice) beforeNoticeSettlement?.let { action ->
                        beforeNoticeSettlement = null
                        action()
                    }
                    if (crashBeforeProgressTransfer && durableSyncJournal) {
                        crashBeforeProgressTransfer = false
                        check(editor.commit())
                        throw SimulatedSyncCrash()
                    }
                    if (crashBeforeJournalClear && clearingJournal) {
                        crashBeforeJournalClear = false
                        throw SimulatedSyncCrash()
                    }
                    if (rejectManifestRestore && manifestRecord) {
                        rejectManifestRestore = false
                        return false
                    }
                    if (failManifestKeepTarget && manifestRecord) {
                        failManifestKeepTarget = false
                        check(editor.commit())
                        rejectManifestRestore = true
                        return false
                    }
                    if ((crashAfterManifestCommit && manifestRecord) || (crashAfterPreparedJournal && preparedJournal)) {
                        crashAfterManifestCommit = false
                        crashAfterPreparedJournal = false
                        check(editor.commit())
                        throw SimulatedSyncCrash()
                    }
                    if (!failNext && !(failCommitted && committedJournal) &&
                        !(failClearCount > 0 && clearingJournal) && !(failManifest && manifestRecord) && !(failResult && localResult)) {
                        val committed = editor.commit()
                        if (committed && manifestRecord) afterManifestCommit?.let { action ->
                            afterManifestCommit = null
                            action()
                        }
                        return committed
                    }
                    failNext = false
                    failManifest = false
                    failResult = false
                    failCommitted = false
                    if (clearingJournal && failClearCount > 0) failClearCount--
                    editor.apply() // Simulate Android updating cache before disk write reports failure.
                    return false
                }
            }
        }
    }

    private class FakeSyncProvider : ContentProvider() {
        var providerGeneration = TEST_SYNC_PROVIDER_GENERATION
        val capturedGenerations = mutableListOf<String>()
        var acceptedOwnerRequests = 0
        val rejectedOwnerRequests = mutableListOf<Pair<String, String?>>()
        private val records = mutableListOf<ByteArray>()
        private val objects = mutableMapOf<String, ByteArray>()
        val appendedPaths = mutableListOf<String>()
        val registeredResources = mutableListOf<String>()
        val accessedResources = mutableListOf<String>()
        var canWrite = true
        var sharingGroup: JSONObject? = null
        var groupRevision = "reviewed-v1"
        var groupSnapshotReads = 0
        var failAfterSharingApplied = false
        val sharingCalls = mutableListOf<JSONObject>()
        var fileReads = 0
        var fileWrites = 0
        val fileReadRanges = mutableListOf<Triple<String, Int, Int>>()
        val fileWriteSizes = mutableListOf<Int>()
        var unavailableObject: String? = null
        var beforeFileRead: (() -> Unit)? = null
        var beforeFileWrite: (() -> Unit)? = null
        var transformFileRead: ((ByteArray) -> ByteArray)? = null
        var beforeLogAppend: ((String) -> Unit)? = null

        fun publish(path: String, entry: Entry, bytes: ByteArray? = null) {
            records += logRecord(path, entry)
            if (!entry.deleted) {
                require(bytes != null && entry.hash == sha256(bytes) && entry.size == bytes.size.toLong())
                val chunkSize = objectChunkSize(entry.objectKey) ?: 512 * 1024
                require(entry.chunks == chunkCount(entry.size, chunkSize))
                for (index in 0 until entry.chunks) {
                    val offset = index.toLong() * chunkSize
                    val end = minOf(entry.size, offset + chunkSize).toInt()
                    objects[chunkPath(path, entry, index)] = bytes.copyOfRange(offset.toInt(), end)
                }
            }
        }

        fun bytes(path: String, entry: Entry) = java.io.ByteArrayOutputStream().apply {
            for (index in 0 until entry.chunks) write(objects.getValue(chunkPath(path, entry, index)))
        }.toByteArray()

        fun reduced(): Map<String, Entry> {
            val state = linkedMapOf<String, Entry>()
            for (record in records) {
                val (path, entry) = parseLogRecord(record)
                state[path] = newest(state[path], entry)!!
            }
            return state
        }

        override fun onCreate() = true
        override fun getType(uri: Uri): String? = null
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
        override fun insert(uri: Uri, values: ContentValues?): Uri? = null
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0

        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            val request = extras ?: error("Missing IPC request")
            assertEquals(CenteralClient.APP_ID, request.getString("app_id"))
            val operation = JSONObject(request.getString("request")!!)
            when (method) {
                "request" -> assertEquals("get_identity", operation.getString("operation"))
                "request_for_account" -> {
                    assertEquals("get_identity", operation.getString("operation"))
                    assertEquals(TEST_SYNC_ACCOUNT, request.getString("expected_account"))
                    capturedGenerations += providerGeneration
                }
                "request_for_owner" -> {
                    assertEquals(TEST_SYNC_ACCOUNT, request.getString("expected_account"))
                    val expected = request.getString("expected_provider_generation")
                    if (expected != providerGeneration) {
                        rejectedOwnerRequests += operation.getString("operation") to expected
                        return Bundle().apply {
                            putString("response", JSONObject().put("result", "error")
                                .put("data", JSONObject().put("code", "provider_changed")
                                    .put("message", "The Provider session changed; retry this sync operation.")).toString())
                        }
                    }
                    acceptedOwnerRequests++
                }
                else -> error("Unexpected IPC method: $method")
            }
            val data: Any = when (operation.getString("operation")) {
                "get_identity" -> JSONObject().put("public_key", TEST_SYNC_ACCOUNT)
                "register_app" -> JSONObject.NULL
                "register_resource" -> { registeredResources += operation.getString("id"); JSONObject.NULL }
                "list_resources" -> syncFixtureResources(context!!)
                "get_resource_access" -> {
                    accessedResources += operation.getString("resource_id")
                    syncFixtureAccess(operation, syncFixtureResources(context!!), canWrite)
                }
                "list_groups" -> JSONArray().apply { sharingGroup?.let { put(it) } }
                "get_group_access_snapshot" -> {
                    groupSnapshotReads++
                    val group = checkNotNull(sharingGroup)
                    check(group.getString("id") == operation.getString("group_id"))
                    check(group.getJSONArray("members").getJSONObject(0).getString("role") == "admin")
                    JSONObject().put("group", JSONObject(group.toString())).put("revision", groupRevision)
                }
                "share_resources_if_current", "unshare_resources_if_current" -> {
                    sharingCalls += JSONObject(operation.toString())
                    check(operation.getString("expected_group_revision") == groupRevision) { "group_changed" }
                    val group = checkNotNull(sharingGroup)
                    check(operation.getString("group_id") == group.getString("id"))
                    val expected = syncFixtureResources(context!!)
                    val rows = operation.getJSONArray("resources")
                    check(rows.length() == 3)
                    val selected = (0 until rows.length()).map { index ->
                        rows.getJSONObject(index).also { syncFixtureAccess(it, expected) }.getString("resource_id")
                    }.toSet()
                    val previous = group.getJSONArray("resources")
                    val changed = JSONArray()
                    for (index in 0 until previous.length()) {
                        val entry = previous.getJSONObject(index)
                        val key = entry.optJSONObject("key") ?: entry
                        if (key.getString("app_id") != CenteralClient.APP_ID || key.getString("resource_id") !in selected) {
                            changed.put(JSONObject(entry.toString()))
                        }
                    }
                    if (operation.getString("operation") == "share_resources_if_current") selected.forEach { id ->
                        changed.put(JSONObject().put("app_id", CenteralClient.APP_ID).put("resource_id", id))
                    }
                    group.put("resources", changed)
                    groupRevision = "applied-v${sharingCalls.size + 1}"
                    check(!failAfterSharingApplied) { "Lost reply after durable apply" }
                    JSONObject.NULL
                }
                "kv_get_snapshot_range" -> JSONObject().put("value", JSONObject.NULL)
                    .put("content_hash", JSONObject.NULL).put("total_size", 0)
                "log_read" -> JSONArray().apply {
                    val start = operation.getLong("start")
                    assertEquals(1, operation.getInt("limit"))
                    require(start in 0..records.size.toLong())
                    records.getOrNull(start.toInt())?.let { put(it.json()) }
                }
                "log_append" -> {
                    val record = operation.getJSONArray("block").bytes()
                    beforeLogAppend?.invoke(parseLogRecord(record).first)
                    records += record
                    appendedPaths += parseLogRecord(record).first
                    // Assert the real producer leaves a valid remote state after every append.
                    validateManifest(reduced())
                    JSONObject.NULL
                }
                "file_get_range" -> {
                    beforeFileRead?.invoke()
                    fileReads++
                    val path = operation.getString("path")
                    val bytes = if (path == unavailableObject) null else objects[path]
                    if (bytes == null) JSONObject.NULL else {
                        val offset = operation.getInt("offset")
                        val length = operation.getInt("length")
                        require(offset in 0..bytes.size)
                        require(length in 1..CHUNK_SIZE)
                        fileReadRanges += Triple(path, offset, length)
                        val result = bytes.copyOfRange(offset, minOf(bytes.size, offset + length))
                        (transformFileRead?.invoke(result) ?: result).json()
                    }
                }
                "file_put" -> {
                    beforeFileWrite?.invoke()
                    fileWrites++
                    val bytes = operation.getJSONArray("bytes").bytes()
                    fileWriteSizes += bytes.size
                    objects[operation.getString("path")] = bytes
                    JSONObject.NULL
                }
                else -> error("Unexpected IPC operation: ${operation.getString("operation")}")
            }
            return Bundle().apply {
                putString("response", JSONObject().put("result", syncFixtureResult(operation.getString("operation")))
                    .put("data", data).put("provider_generation", providerGeneration).toString())
            }
        }
    }

    @Config(sdk = [28, 35])
    @Test fun uploadsPreserveEachSerializedChunkAcrossFullTailExactAndEmptyFiles() {
        val chunk = 32768
        for (size in listOf(3 * chunk + 1, 3 * chunk, 0)) {
            prepareProvider()
            val (set, _) = prepareRetrySync(emptyMap())
            val endpoint = installBatchEndpoint()
            val path = "chunk-shapes.bin"
            val source = ByteArray(size) { i -> (i / chunk * 59 + (i % chunk) * 13 + 193).toByte() }
            provider.add(path, source)
            val hash = java.math.BigInteger(1, java.security.MessageDigest.getInstance("SHA-256")
                .digest(source)).toString(16).padStart(64, '0')
            val count = maxOf(1, (size + chunk - 1) / chunk)
            fun snapshots() = context.cacheDir.listFiles().orEmpty().filter {
                it.name.startsWith("sync-upload-") && it.name.endsWith(".snapshot")
            }.toSet()
            val before = snapshots()
            val progress = mutableListOf<Pair<Long, Int>>()
            val report = runBlocking {
                val observer = launch(kotlinx.coroutines.Dispatchers.Unconfined, start = CoroutineStart.UNDISPATCHED) {
                    repository.folderSyncChanges.collect {
                        val file = repository.folderActivity(repository.sets(), set.accountId,
                            TEST_SYNC_PROVIDER_GENERATION)?.progress?.currentFile
                        if (file?.relativePath == path && progress.lastOrNull()?.first != file.observedBytes) {
                            assertEquals(SyncFileDirection.Sending, file.direction)
                            assertEquals(size.toLong(), file.expectedSize)
                            progress += file.observedBytes to endpoint.uploads.size
                        }
                    }
                }
                try { repository.sync(set) } finally { observer.cancel(); observer.join() }
            }
            assertEquals(SyncReport(uploaded = 1), report)
            assertEquals(if (size == 0) listOf(0L to 0) else listOf(0L to 0, size.toLong() to count), progress)
            val puts = endpoint.requests.filter { it.getString("operation") == "file_put" }
            assertEquals(count, puts.size)
            assertEquals(count, endpoint.uploads.size)
            val reconstructed = java.io.ByteArrayOutputStream()
            for ((index, request) in puts.withIndex()) {
                val start = index * chunk
                val expected = source.copyOfRange(start, minOf(start + chunk, size))
                val suffix = ("00000000" + index).takeLast(8)
                assertEquals("sync/${set.id}/files", request.getString("resource_id"))
                assertEquals(".centeralsync/objects/$hash-32768/$suffix", request.getString("path"))
                val wire = request.getJSONArray("bytes")
                assertEquals(expected.size, wire.length())
                val actual = ByteArray(wire.length()) { i ->
                    val value = wire.getInt(i)
                    require(value in 0..255)
                    value.toByte()
                }
                assertArrayEquals(expected, actual)
                assertArrayEquals(actual, endpoint.uploads[index])
                reconstructed.write(actual)
            }
            assertArrayEquals(source, reconstructed.toByteArray())
            val (publishedPath, published) = endpoint.records.single()
            assertEquals(path, publishedPath)
            assertEquals(hash, published.hash)
            assertEquals(size.toLong(), published.size)
            assertEquals(count, published.chunks)
            assertEquals("$hash-32768", published.objectKey)
            assertEquals(mapOf(path to published), savedManifest(set))
            assertEquals(before, snapshots())
        }
    }

    @Config(sdk = [28, 35])
    @Test fun interruptedUploadsRetainOnlyAcceptedChunksAndRetryFromIndexZero() {
        val chunk = 32768
        for (interruption in listOf("reject", "cancel", "truncate")) {
            prepareProvider()
            val (set, _) = prepareRetrySync(emptyMap())
            val endpoint = installBatchEndpoint()
            val path = "interrupted.bin"
            val source = ByteArray(8 * chunk + 1) { i -> (i / chunk * 43 + (i % chunk) * 17 + 181).toByte() }
            provider.add(path, source)
            val hash = java.math.BigInteger(1, java.security.MessageDigest.getInstance("SHA-256")
                .digest(source)).toString(16).padStart(64, '0')
            fun puts() = endpoint.requests.filter { it.getString("operation") == "file_put" }
            fun snapshots() = context.cacheDir.listFiles().orEmpty().filter {
                it.name.startsWith("sync-upload-") && it.name.endsWith(".snapshot")
            }.toSet()
            val before = snapshots()
            fun checkWrites(writes: List<JSONObject>, accepted: List<ByteArray>, count: Int) {
                assertEquals(count, writes.size)
                for ((index, request) in writes.withIndex()) {
                    val start = index * chunk
                    val expected = source.copyOfRange(start, minOf(start + chunk, source.size))
                    assertEquals("sync/${set.id}/files", request.getString("resource_id"))
                    assertEquals(".centeralsync/objects/$hash-32768/" + ("00000000" + index).takeLast(8),
                        request.getString("path"))
                    val wire = request.getJSONArray("bytes")
                    assertEquals(expected.size, wire.length())
                    for (i in expected.indices) {
                        assertEquals(expected[i].toInt() and 255, wire.getInt(i))
                    }
                    if (index < accepted.size) assertArrayEquals(expected, accepted[index])
                }
            }
            val progress = mutableListOf<Pair<Long, Int>>()
            var caught: Throwable? = null
            var result: SyncReport? = null
            fun attempt(retry: Boolean) = runBlocking {
                val acceptedAtStart = endpoint.uploads.size
                lateinit var operation: Job
                val observer = launch(kotlinx.coroutines.Dispatchers.Unconfined, start = CoroutineStart.UNDISPATCHED) {
                    repository.folderSyncChanges.collect {
                        val file = repository.folderActivity(repository.sets(), set.accountId,
                            TEST_SYNC_PROVIDER_GENERATION)?.progress?.currentFile
                        if (file?.relativePath == path && progress.lastOrNull()?.first != file.observedBytes) {
                            progress += file.observedBytes to (endpoint.uploads.size - acceptedAtStart)
                            if (!retry && interruption == "cancel" && file.observedBytes == 262144L) {
                                operation.cancel(CancellationException("Stop before the tail chunk"))
                            }
                        }
                    }
                }
                operation = launch(start = CoroutineStart.LAZY) {
                    try { result = repository.sync(set) }
                    catch (failure: IOException) { caught = failure }
                    catch (failure: CancellationException) { caught = failure; throw failure }
                }
                try { operation.start(); operation.join() }
                finally { observer.cancel(); observer.join() }
            }
            endpoint.beforeOperation = { op ->
                if (op == "file_put") {
                    val snapshot = (snapshots() - before).single()
                    assertEquals(source.size.toLong(), snapshot.length())
                    if (interruption == "reject" && endpoint.uploads.size == 1) {
                        throw IOException("Reject second upload before acceptance")
                    }
                    if (interruption == "truncate") {
                        // Chunk zero is already serialized. Let this put succeed, leaving
                        // just three readable bytes for the next full-chunk readFully.
                        assertTrue(endpoint.uploads.isEmpty())
                        java.io.RandomAccessFile(snapshot, "rw").use { it.setLength(chunk.toLong() + 3) }
                        assertEquals(chunk.toLong() + 3, snapshot.length())
                    }
                }
            }
            try { attempt(retry = false) } finally { endpoint.beforeOperation = null }
            assertNull(result)
            val failure = checkNotNull(caught)
            val acceptedCount = if (interruption == "cancel") 8 else 1
            if (interruption == "cancel") {
                assertTrue(failure is CancellationException)
                assertEquals("Stop before the tail chunk", failure.message)
                assertEquals(listOf(0L to 0, 262144L to 8), progress)
            } else {
                if (interruption == "truncate") {
                    assertTrue("Expected EOF from the incomplete second chunk, got $failure",
                        failure is java.io.EOFException)
                } else {
                    assertTrue(failure is IOException)
                    assertEquals("Reject second upload before acceptance", failure.message)
                }
                assertEquals(listOf(0L to 0), progress)
            }
            val attemptedCount = if (interruption == "reject") acceptedCount + 1 else acceptedCount
            assertEquals(acceptedCount, endpoint.uploads.size)
            checkWrites(puts(), endpoint.uploads, attemptedCount)
            assertFalse(endpoint.operations.contains("log_append"))
            assertTrue(endpoint.records.isEmpty())
            assertTrue(savedManifest(set).isEmpty())
            assertArrayEquals(source, provider.bytes(path))
            assertEquals(before, snapshots())
            assertNull(repository.folderActivity(repository.sets(), set.accountId, TEST_SYNC_PROVIDER_GENERATION))

            repository = retryRepository()
            caught = null
            progress.clear()
            attempt(retry = true)
            assertNull(caught)
            assertEquals(SyncReport(uploaded = 1), result)
            assertEquals(listOf(0L to 0, 262144L to 8, source.size.toLong() to 9), progress)
            val acceptedRetry = endpoint.uploads.drop(acceptedCount)
            assertEquals(9, acceptedRetry.size)
            checkWrites(puts().drop(attemptedCount), acceptedRetry, 9)
            val reconstructed = java.io.ByteArrayOutputStream()
            acceptedRetry.forEach { reconstructed.write(it) }
            assertArrayEquals(source, reconstructed.toByteArray())
            val (publishedPath, published) = endpoint.records.single()
            assertEquals(path, publishedPath)
            assertEquals(hash, published.hash)
            assertEquals(source.size.toLong(), published.size)
            assertEquals(9, published.chunks)
            assertEquals("$hash-32768", published.objectKey)
            assertEquals(mapOf(path to published), savedManifest(set))
            assertEquals(before, snapshots())
        }
    }

    private class SimulatedSyncCrash : Error("Injected sync checkpoint interruption")

    private class SimulatedStageCrash : Error("Injected interruption after a nonempty partial write")

    /** Successful empty remote snapshots exercise the real multi-folder sync path. */
    private class EmptySyncEndpoint : ContentProvider() {
        val operations = mutableListOf<String>()
        val requests = mutableListOf<JSONObject>()
        var beforeOperation: ((String) -> Unit)? = null
        var requestFailure: ((JSONObject) -> Pair<String, String>?)? = null
        val uploads = mutableListOf<ByteArray>()
        val records = mutableListOf<Pair<String, Entry>>()
        override fun onCreate() = true
        override fun getType(uri: Uri): String? = null
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
        override fun insert(uri: Uri, values: ContentValues?): Uri? = null
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            assertEquals(CenteralClient.APP_ID, extras!!.getString("app_id"))
            val request = JSONObject(extras.getString("request")!!)
            when (method) {
                "request" -> assertEquals("get_identity", request.getString("operation"))
                "request_for_account" -> {
                    assertEquals("get_identity", request.getString("operation"))
                    assertEquals(TEST_SYNC_ACCOUNT, extras.getString("expected_account"))
                }
                "request_for_owner" -> {
                    assertEquals(TEST_SYNC_ACCOUNT, extras.getString("expected_account"))
                    assertEquals(TEST_SYNC_PROVIDER_GENERATION, extras.getString("expected_provider_generation"))
                }
                else -> error("Unexpected IPC method: $method")
            }
            val operation = request.getString("operation")
            operations += operation
            requests += request
            beforeOperation?.invoke(operation)
            requestFailure?.invoke(request)?.let { (code, message) ->
                return Bundle().apply {
                    putString("response", JSONObject().put("result", "error").put("data",
                        JSONObject().put("code", code).put("message", message)).toString())
                }
            }
            val data: Any = when (operation) {
                "get_identity" -> JSONObject().put("public_key", TEST_SYNC_ACCOUNT)
                "register_app", "register_resource" -> JSONObject.NULL
                "list_groups", "log_read" -> JSONArray()
                "list_resources" -> syncFixtureResources(context!!)
                "get_resource_access" -> syncFixtureAccess(request, syncFixtureResources(context!!))
                "kv_get_snapshot_range" -> JSONObject().put("value", JSONObject.NULL)
                    .put("content_hash", JSONObject.NULL).put("total_size", 0)
                "file_put" -> { uploads.add(request.getJSONArray("bytes").bytes()); JSONObject.NULL }
                "log_append" -> { records.add(parseLogRecord(request.getJSONArray("block").bytes())); JSONObject.NULL }
                else -> error("Unexpected sync operation: $operation")
            }
            return Bundle().apply {
                putString("response", JSONObject().put("result", syncFixtureResult(operation))
                    .put("data", data).put("provider_generation", TEST_SYNC_PROVIDER_GENERATION).toString())
            }
        }
    }

    private class FakeDocumentsProvider(private val storageDirectory: File) : ContentProvider() {
        private companion object {
            // DocumentsContract's public create/rename/delete methods use this wire key.
            // Its EXTRA_URI constant is hidden from the SDK, so keep the key in this fixture.
            const val EXTRA_DOCUMENT_URI = "uri"
        }

        private data class Node(val id: String, var name: String, val file: File, val parent: String, val directory: Boolean)
        private val nodes = linkedMapOf<String, Node>()
        private var nextId = 0
        var nullEnumeration = false
        var scanFailure: Exception? = null
        var scanFailureBoundary: String? = null
        var scanFailureParent: String? = null
        var scanCursorCloses = 0
        var enumerationIssue: String? = null
        var enumerationIssueAfterIteration = false
        var enumerationIssueAtQuery: Int? = null
        var enumerationLimit = 0
        var prematureEnumerationAfter: Int? = null
        var prematureEnumerationAtQuery: Int? = null
        var prematureEnumerationParent: String? = null
        val prematureStops = mutableListOf<Pair<Int, Int>>()
        val unnamedChildIds = mutableSetOf<String>()
        var unnamedChildNamesAtQuery: Int? = null
        val unnamedChildNameReads = mutableListOf<String>()
        var discardStageWrites = false
        var shortStageWriteBytes: Int? = null
        var crashAfterShortStageWrite = false
        var denyStageReads = false
        var failPublish = false
        var failRecovery = false
        var failBackupDelete = false
        var reuseOriginalForStage = false
        var changeStageName = false
        var changeIdentityOnRename = false
        var crashAfterPublishRename = false
        var caseInsensitiveNames = false
        var collidingDirectoryCreate = "reject"
        var directoryCreateResult = "normal"
        var createCalls = 0
        var queryCalls = 0
        var childRowsRead = 0
        var childCursorCloses = 0
        var openChildCursors = 0
        var peakChildCursors = 0
        val listedDocumentIds = mutableMapOf<String, String>()
        var renameCalls = 0
        var stageWriteCalls = 0
        var addLateChildToDirectoryBackup = false
        var directoryDeleteCalls = 0
        var deleteCalls = 0
        var originalDeleteCalls = 0
        var beforeStageCreate: (() -> Unit)? = null
        var afterStageCreate: ((Uri) -> Unit)? = null
        var afterChildQuery: ((String, Boolean) -> Unit)? = null
        var afterDirectoryCreate: ((String, Uri) -> Unit)? = null
        var editOriginalAfterClaim = false
        var afterOriginalClaim: (() -> Unit)? = null

        private fun collision(parent: String, name: String, exceptId: String? = null): Node? =
            nodes.values.firstOrNull {
                it.parent == parent && it.id != exceptId && it.name.equals(name, ignoreCase = true)
            }

        private fun requireAvailable(parent: String, name: String, exceptId: String? = null) {
            if (caseInsensitiveNames && collision(parent, name, exceptId) != null) {
                throw IOException("Case-insensitive document name already exists: $name")
            }
        }

        fun mutationCounts() = listOf(createCalls, renameCalls, deleteCalls, stageWriteCalls)

        fun add(name: String, bytes: ByteArray, parent: String = "root", directory: Boolean = false): String {
            requireAvailable(parent, name)
            val id = (++nextId).toString()
            val file = File.createTempFile("node-", ".bytes", storageDirectory)
            file.writeBytes(bytes)
            nodes[id] = Node(id, name, file, parent, directory)
            return id
        }
        fun names() = nodes.values.map { it.name }
        fun id(name: String) = nodes.values.single { it.name == name }.id
        fun parentName(name: String) = nodes[nodes.values.single { it.name == name }.parent]?.name
        fun bytesFile(name: String) = nodes.values.single { it.name == name }.file
        fun bytes(name: String) = bytesFile(name).readBytes()
        fun addDirectory(name: String, parent: String = "root") = add(name, ByteArray(0), parent, true)
        fun isDirectory(name: String) = nodes.values.single { it.name == name }.directory
        fun remove(name: String) { nodes.values.single { it.name == name }.let { nodes.remove(it.id); it.file.delete() } }
        override fun onCreate() = true
        override fun getType(uri: Uri) = "application/octet-stream"
        override fun insert(uri: Uri, values: ContentValues?): Uri? = throw UnsupportedOperationException()
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0

        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor? {
            queryCalls++
            if (nullEnumeration) return null
            val columns = projection ?: arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME, DocumentsContract.Document.COLUMN_MIME_TYPE)
            val childQuery = uri.lastPathSegment == "children"
            val failedScan = childQuery && DocumentsContract.getDocumentId(uri) == scanFailureParent
            if (failedScan && scanFailureBoundary == "query-null") return null
            if (failedScan && scanFailureBoundary == "query") throw checkNotNull(scanFailure)
            val issue = enumerationIssue?.takeIf {
                childQuery && (enumerationIssueAtQuery == null || enumerationIssueAtQuery == queryCalls)
            }
            val delayedIssue = enumerationIssueAfterIteration
            val prematureAfter = prematureEnumerationAfter?.takeIf {
                childQuery && (prematureEnumerationAtQuery == null || prematureEnumerationAtQuery == queryCalls) &&
                    (prematureEnumerationParent == null || prematureEnumerationParent == DocumentsContract.getDocumentId(uri))
            }
            val unnamedIds = unnamedChildIds.toSet().takeIf {
                childQuery && (unnamedChildNamesAtQuery == null || unnamedChildNamesAtQuery == queryCalls)
            }.orEmpty()
            if (childQuery) {
                openChildCursors++
                peakChildCursors = maxOf(peakChildCursors, openChildCursors)
            }
            val cursor = object : MatrixCursor(columns) {
                override fun onMove(oldPosition: Int, newPosition: Int): Boolean {
                    if (childQuery && newPosition in 0 until count) childRowsRead++
                    if (failedScan && scanFailureBoundary == "cursor") throw checkNotNull(scanFailure)
                    if (prematureAfter != null && newPosition >= prematureAfter) {
                        // AbstractCursor may fail movement without exhausting its advertised rows.
                        prematureStops += newPosition to count
                        return false
                    }
                    return super.onMove(oldPosition, newPosition)
                }
                override fun getString(column: Int): String? {
                    if (failedScan && (scanFailureBoundary == "columns" ||
                            (scanFailureBoundary == "mime" && column == 2))) throw checkNotNull(scanFailure)
                    val value = super.getString(column)
                    if (childQuery && columns[column] == DocumentsContract.Document.COLUMN_DISPLAY_NAME && value == null) {
                        unnamedChildNameReads += checkNotNull(super.getString(
                            getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_DOCUMENT_ID)))
                    }
                    return value
                }
                override fun getLong(column: Int): Long {
                    if (failedScan && scanFailureBoundary == "modified") throw checkNotNull(scanFailure)
                    return super.getLong(column)
                }
                override fun close() {
                    if (childQuery && !isClosed) openChildCursors--
                    super.close()
                    if (childQuery) childCursorCloses++
                    if (failedScan) {
                        scanCursorCloses++
                        if (scanFailureBoundary == "close") throw checkNotNull(scanFailure)
                    }
                }
                override fun getExtras(): Bundle = Bundle().apply {
                    if (failedScan && scanFailureBoundary == "status") throw checkNotNull(scanFailure)
                    if (issue != null && (!delayedIssue || position >= count)) {
                        if (issue == "loading") putBoolean(DocumentsContract.EXTRA_LOADING, true)
                        else putString(DocumentsContract.EXTRA_ERROR, "Provider is temporarily offline")
                    }
                }
            }
            val documents = if (childQuery) nodes.values.filter { it.parent == DocumentsContract.getDocumentId(uri) }
                else listOfNotNull(nodes[DocumentsContract.getDocumentId(uri)])
            val visible = if (issue != null) documents.take(enumerationLimit) else documents
            visible.forEach { node ->
                cursor.addRow(columns.map { column -> when (column) {
                    DocumentsContract.Document.COLUMN_DOCUMENT_ID -> listedDocumentIds[node.id] ?: node.id
                    DocumentsContract.Document.COLUMN_DISPLAY_NAME -> if (node.id in unnamedIds) null else node.name
                    DocumentsContract.Document.COLUMN_MIME_TYPE -> if (node.directory) DocumentsContract.Document.MIME_TYPE_DIR else "application/octet-stream"
                    DocumentsContract.Document.COLUMN_LAST_MODIFIED -> 123L
                    DocumentsContract.Document.COLUMN_SIZE -> node.file.length()
                    else -> null
                } })
            }
            if (childQuery) afterChildQuery?.invoke(DocumentsContract.getDocumentId(uri),
                columns.size == 1 && columns[0] == DocumentsContract.Document.COLUMN_DOCUMENT_ID)
            return cursor
        }

        override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor? {
            val node = nodes.getValue(DocumentsContract.getDocumentId(uri))
            if ('w' !in mode && node.parent == scanFailureParent && scanFailureBoundary == "open-null") {
                return null
            }
            if ('w' !in mode && node.parent == scanFailureParent && scanFailureBoundary == "open") {
                throw checkNotNull(scanFailure)
            }
            if ('w' !in mode && node.name.startsWith(".centeralsync-stage-")) {
                if (denyStageReads) throw IOException("Injected retained-stage read denial")
                shortStageWriteBytes?.takeIf { node.file.length() > it }?.let { length ->
                    // Simulate a provider persisting only a prefix before the verification read.
                    java.io.RandomAccessFile(node.file, "rw").use { it.setLength(length.toLong()) }
                    shortStageWriteBytes = null
                    if (crashAfterShortStageWrite) {
                        crashAfterShortStageWrite = false
                        throw SimulatedStageCrash()
                    }
                }
            }
            if ('w' in mode && node.name.startsWith(".centeralsync-stage-")) stageWriteCalls++
            val file = if (discardStageWrites && 'w' in mode && node.name.startsWith(".centeralsync-stage-"))
                File.createTempFile("discarded-", ".bytes", storageDirectory) else node.file
            return ParcelFileDescriptor.open(file, ParcelFileDescriptor.parseMode(mode))
        }

        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            val request = extras ?: error("Missing document request")
            val uri = request.getParcelable<Uri>(EXTRA_DOCUMENT_URI) ?: error("Missing document URI")
            val id = DocumentsContract.getDocumentId(uri)
            return when (method) {
                "android:createDocument" -> {
                    createCalls++
                    val name = request.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME)!!
                    if (name.startsWith(".centeralsync-stage-")) beforeStageCreate?.invoke()
                    val directory = request.getString(DocumentsContract.Document.COLUMN_MIME_TYPE) == DocumentsContract.Document.MIME_TYPE_DIR
                    val alias = if (caseInsensitiveNames) collision(id, name) else null
                    val created = when {
                        directory && alias?.directory == true && collidingDirectoryCreate == "reuse" -> alias.id
                        directory && alias != null && collidingDirectoryCreate == "suffix" -> add("$name (1)", ByteArray(0), id, true)
                        reuseOriginalForStage && name.startsWith(".centeralsync-stage-") ->
                            nodes.values.single { it.name == "original.txt" }.id
                        else -> add(if (changeStageName && name.startsWith(".centeralsync-stage-")) "$name.renamed" else name,
                            ByteArray(0), id, directory && directoryCreateResult != "file")
                    }
                    val returnedId = when {
                        directory && directoryCreateResult == "wrong_id" -> addDirectory(".centeralsync-unexpected-parent", id)
                        directory && directoryCreateResult == "reused_id" -> nodes.values.single { it.name == "keep.txt" }.id
                        else -> created
                    }
                    val returnedTree = if (directory && directoryCreateResult == "wrong_authority")
                        DocumentsContract.buildTreeDocumentUri("other.documents", "root") else treeUri()
                    val returnedUri = DocumentsContract.buildDocumentUriUsingTree(returnedTree, returnedId)
                    if (directory) afterDirectoryCreate?.invoke(name, returnedUri)
                    if (name.startsWith(".centeralsync-stage-")) afterStageCreate?.invoke(returnedUri)
                    Bundle().apply { putParcelable(EXTRA_DOCUMENT_URI, returnedUri) }
                }
                "android:renameDocument" -> {
                    renameCalls++
                    val node = nodes.getValue(id)
                    val publishingStage = node.name.startsWith(".centeralsync-stage-")
                    val name = request.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME)!!
                    requireAvailable(node.parent, name, node.id)
                    if (failPublish && node.name.startsWith(".centeralsync-stage-") && name == "original.txt")
                        throw IOException("Injected publication failure")
                    if (failRecovery && node.name.startsWith(".centeralsync-backup-") && name == "original.txt")
                        throw IOException("Injected recovery failure")
                    val renamedId = if (changeIdentityOnRename) {
                        nodes.remove(id)
                        val newId = (++nextId).toString()
                        nodes[newId] = Node(newId, name, node.file, node.parent, node.directory)
                        newId
                    } else { node.name = name; id }
                    if (addLateChildToDirectoryBackup && node.directory && name.startsWith(".centeralsync-backup-"))
                        add("late.txt", "late external edit".toByteArray(), renamedId)
                    if (editOriginalAfterClaim && !node.directory && name.startsWith(".centeralsync-backup-"))
                        node.file.writeBytes("changed while claimed".toByteArray())
                    if (!node.directory && name.startsWith(".centeralsync-backup-")) afterOriginalClaim?.invoke()
                    if (publishingStage && crashAfterPublishRename) {
                        crashAfterPublishRename = false
                        throw SimulatedSyncCrash()
                    }
                    Bundle().apply { putParcelable(EXTRA_DOCUMENT_URI,
                        DocumentsContract.buildDocumentUriUsingTree(treeUri(), renamedId)) }
                }
                "android:deleteDocument" -> {
                    deleteCalls++
                    if (nodes[id]?.name?.startsWith(".centeralsync-backup-") == true) originalDeleteCalls++
                    if (nodes[id]?.directory == true) directoryDeleteCalls++
                    if (failBackupDelete && nodes[id]?.name?.startsWith(".centeralsync-backup-") == true)
                        throw IOException("Injected backup cleanup failure")
                    nodes.remove(id)?.file?.delete()
                    Bundle()
                }
                else -> throw UnsupportedOperationException(method)
            }
        }
        private fun treeUri() = DocumentsContract.buildTreeDocumentUri("test.documents", "root")
    }
}
