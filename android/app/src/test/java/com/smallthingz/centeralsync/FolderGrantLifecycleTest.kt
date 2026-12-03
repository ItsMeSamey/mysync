package com.smallthingz.centeralsync

import android.app.Application
import android.content.Context
import android.content.pm.ProviderInfo
import android.content.ContextWrapper
import android.content.SharedPreferences
import android.net.Uri
import android.provider.DocumentsContract
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.io.IOException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class FolderGrantLifecycleTest {
    private lateinit var context: Context
    private lateinit var prefs: SharedPreferences
    private lateinit var grants: FakeGrants
    private lateinit var repository: SyncRepository
    private lateinit var accountProvider: AccountTestProvider
    private val tree = DocumentsContract.buildTreeDocumentUri("test.documents", "root")
    private val other = DocumentsContract.buildTreeDocumentUri("test.documents", "other")

    @Before fun prepare() {
        context = RuntimeEnvironment.getApplication()
        prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.edit().clear().commit())
        grants = FakeGrants()
        accountProvider = installAccountTestProvider(context)
        repository = SyncRepository(context, grants)
    }

    private fun add() = runBlocking { repository.add(tree, "Disposable", emptySet(), accountId = TEST_SYNC_ACCOUNT) }
    private fun foregroundBackend(): RepositorySyncForegroundBackend {
        shadowOf(context.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(context as Application).grantPermissions(ProviderAccess.PERMISSION)
        return RepositorySyncForegroundBackend(context, repository)
    }

    private fun pending() = JSONArray(prefs.getString("pending_folder_grant_releases", "[]")).length()
    private fun usingPreferences(value: SharedPreferences) = SyncRepository(object : ContextWrapper(context) {
        override fun getSharedPreferences(name: String, mode: Int) = value
    }, grants)

    private fun savedGroupRows(): Pair<SyncSet, SyncSet> {
        val selected = add()
        runBlocking { repository.add(other, "Retained", emptySet(), accountId = TEST_SYNC_ACCOUNT) }
        val rows = JSONArray(prefs.getString("sets", null)!!)
        rows.getJSONObject(1).put("group_ids", JSONArray().put("retained-group"))
        val siblingId = rows.getJSONObject(1).getString("id")
        val bytes = "retained".toByteArray()
        val manifest = manifestJson(mapOf("keep.txt" to
            Entry(sha256(bytes), bytes.size.toLong(), 123, false, TEST_SYNC_ACCOUNT, 1))).toString()
        val backup = JSONObject().put("tree", other.toString()).put("id", "saved-original")
            .put("path", "keep.txt").put("name", ".centeralsync-backup-original")
        assertTrue(prefs.edit().putString("sets", rows.toString())
            .putString("manifest.${selected.id}", manifest).putString("manifest.$siblingId", manifest)
            .putString("retained_backups", JSONArray().put(backup).toString())
            .putString("directory_backups", JSONArray().put(JSONObject(backup.toString())
                .put("path", "kept-folder").put("name", ".centeralsync-backup-folder")).toString())
            .putString("pending_folder_grant_releases", JSONArray().put(other.toString()).toString()).commit())
        return repository.sets().let { it[0] to it[1] }
    }

    private fun savedGroupEvidence() = prefs.all.filterKeys {
        it == "sets" || it.startsWith("manifest.") ||
            it in setOf("retained_backups", "directory_backups", "pending_folder_grant_releases")
    }

    private fun assertGroupGrantsUnchanged() {
        assertEquals(mapOf(tree to 3, other to 3), grants.held)
        assertEquals(listOf(tree to 3, other to 3), grants.taken)
        assertTrue(grants.released.isEmpty())
    }

    @Test @Config(sdk = [28, 35])
    fun malformedSavedGroupContainersRejectSiblingMutationAndSurviveReopen() {
        for (value in listOf<Any>(JSONObject.NULL, "[\"retained-group\"]",
            JSONObject().put("retained-group", true), true, 7)) for (badRowFirst in listOf(false, true)) {
            prepare()
            val (selected, sibling) = savedGroupRows()
            val validRows = prefs.getString("sets", null)!!
            val rows = JSONArray(validRows)
            rows.getJSONObject(1).put("group_ids", value)
            val malformed = if (badRowFirst) JSONArray().put(rows.getJSONObject(1)).put(rows.getJSONObject(0)) else rows
            assertTrue(prefs.edit().putString("sets", malformed.toString()).commit())
            val before = savedGroupEvidence()

            // The healthy row may precede the error, but no prefix may be saved.
            val failure = assertThrows(JSONException::class.java) {
                runBlocking { repository.setEnabled(selected, false) }
            }
            assertTrue(failure.message.orEmpty().contains("group_ids"))
            assertEquals(before, savedGroupEvidence())
            assertGroupGrantsUnchanged()
            val reopened = SyncRepository(context, grants)
            assertThrows(JSONException::class.java) { reopened.sets() }
            val retry = assertThrows(JSONException::class.java) {
                runBlocking { reopened.setEnabled(selected, false) }
            }
            assertEquals(failure.message, retry.message)
            assertEquals(before, savedGroupEvidence())
            assertGroupGrantsUnchanged()

            assertTrue(prefs.edit().putString("sets", validRows).commit())
            val recovered = SyncRepository(context, grants)
            val changed = runBlocking { recovered.setEnabled(selected, false) }
            assertEquals(selected.copy(enabled = false), changed)
            assertEquals(listOf(changed, sibling), SyncRepository(context, grants).sets())
            assertEquals(before.filterKeys { it != "sets" }, savedGroupEvidence().filterKeys { it != "sets" })
            assertGroupGrantsUnchanged()
        }
    }

    @Test @Config(sdk = [28, 35])
    fun savedGroupContainersKeepMissingEmptyAndPopulatedCompatibility() {
        for (kind in listOf("missing", "empty", "populated")) {
            prepare()
            val (selected, sibling) = savedGroupRows()
            val rows = JSONArray(prefs.getString("sets", null)!!)
            if (kind == "missing") rows.getJSONObject(1).remove("group_ids")
            if (kind == "empty") rows.getJSONObject(1).put("group_ids", JSONArray())
            assertTrue(prefs.edit().putString("sets", rows.toString()).commit())
            val expectedSibling = sibling.copy(groupIds = if (kind == "populated") setOf("retained-group") else emptySet())
            val before = savedGroupEvidence().filterKeys { it != "sets" }
            val reopened = SyncRepository(context, grants)
            assertEquals(listOf(selected, expectedSibling), reopened.sets())
            val changed = runBlocking { reopened.setEnabled(selected, false) }
            val retry = SyncRepository(context, grants)
            assertEquals(listOf(selected.copy(enabled = false), expectedSibling), retry.sets())
            assertEquals(selected, runBlocking { retry.setEnabled(changed, true) })
            assertEquals(listOf(selected, expectedSibling), SyncRepository(context, grants).sets())
            assertEquals(before, savedGroupEvidence().filterKeys { it != "sets" })
            assertGroupGrantsUnchanged()
        }
    }

    @Test @Config(sdk = [28, 35])
    fun savedGroupReadFailureIsNotAnEmptyConfigurationAndCanRetry() {
        val (selected, sibling) = savedGroupRows()
        val before = savedGroupEvidence()
        val unreadable = object : SharedPreferences by prefs {
            override fun getString(key: String?, defValue: String?): String? {
                if (key == "sets") throw IOException("Cannot read saved sync folders")
                return prefs.getString(key, defValue)
            }
        }
        val blocked = usingPreferences(unreadable)
        assertThrows(IOException::class.java) { blocked.sets() }
        val failure = assertThrows(IOException::class.java) {
            runBlocking { blocked.setEnabled(selected, false) }
        }
        assertEquals("Cannot read saved sync folders", failure.message)
        assertEquals(before, savedGroupEvidence())
        assertGroupGrantsUnchanged()
        val reopened = SyncRepository(context, grants)
        assertEquals(listOf(selected, sibling), reopened.sets())
        val changed = runBlocking { reopened.setEnabled(selected, false) }
        assertEquals(listOf(changed, sibling), SyncRepository(context, grants).sets())
        assertEquals(before.filterKeys { it != "sets" }, savedGroupEvidence().filterKeys { it != "sets" })
        assertGroupGrantsUnchanged()
    }

    @Test @Config(sdk = [28, 35])
    fun malformedSavedGroupElementsRejectSiblingMutationAndSurviveReopen() {
        for (kind in listOf("json-null", "number", "boolean", "object", "array")) {
            for (badRowFirst in listOf(false, true)) {
                prepare()
                val (selected, sibling) = savedGroupRows()
                val validRows = prefs.getString("sets", null)!!
                val badValue: Any = when (kind) {
                    "json-null" -> JSONObject.NULL
                    "number" -> 7
                    "boolean" -> true
                    "object" -> JSONObject().put("group", "retained-group")
                    "array" -> JSONArray().put("retained-group")
                    else -> error("Unknown owned group-element fixture")
                }
                val groups = JSONArray().put("retained-group").put(badValue)
                // Android getString coerces JSON null to this same literal string;
                // converting to a set must not erase the distinct malformed element.
                if (kind == "json-null") groups.put("null")
                val rows = JSONArray(validRows)
                rows.getJSONObject(1).put("group_ids", groups)
                val malformed = if (badRowFirst)
                    JSONArray().put(rows.getJSONObject(1)).put(rows.getJSONObject(0)) else rows
                assertTrue(prefs.edit().putString("sets", malformed.toString()).commit())
                val before = savedGroupEvidence()

                // Capture selected while the configuration is healthy, then exercise
                // a real sibling mutation without obtaining any coerced replacement row.
                val failure = assertThrows(JSONException::class.java) {
                    runBlocking { repository.setEnabled(selected, false) }
                }
                assertEquals("Invalid saved group_ids[1]: expected a string", failure.message)
                assertEquals(before, savedGroupEvidence())
                assertGroupGrantsUnchanged()

                val reopened = SyncRepository(context, grants)
                val readFailure = assertThrows(JSONException::class.java) { reopened.sets() }
                assertEquals(failure.message, readFailure.message)
                val retryFailure = assertThrows(JSONException::class.java) {
                    runBlocking { reopened.setEnabled(selected, false) }
                }
                assertEquals(failure.message, retryFailure.message)
                assertEquals(before, savedGroupEvidence())
                assertGroupGrantsUnchanged()

                // Repair only this owned fixture's raw row, then retry normally.
                assertTrue(prefs.edit().putString("sets", validRows).commit())
                val recovered = SyncRepository(context, grants)
                val changed = runBlocking { recovered.setEnabled(selected, false) }
                assertEquals(selected.copy(enabled = false), changed)
                assertEquals(listOf(changed, sibling), SyncRepository(context, grants).sets())
                assertEquals(before.filterKeys { it != "sets" }, savedGroupEvidence().filterKeys { it != "sets" })
                assertGroupGrantsUnchanged()
            }
        }
    }

    @Test @Config(sdk = [28, 35])
    fun savedGroupStringElementsKeepLiteralValuesDeduplicationAndOrder() {
        val (selected, sibling) = savedGroupRows()
        val literals = listOf("retained-group", "null", "true", "7", "1.25", "{}", "[]", "",
            " retained-group ", "retained-group", "null")
        val expected = listOf("retained-group", "null", "true", "7", "1.25", "{}", "[]", "",
            " retained-group ")
        val rows = JSONArray(prefs.getString("sets", null)!!)
        rows.getJSONObject(1).put("group_ids", JSONArray(literals))
        assertTrue(prefs.edit().putString("sets", rows.toString()).commit())
        val before = savedGroupEvidence().filterKeys { it != "sets" }
        val expectedSibling = sibling.copy(groupIds = expected.toSet())
        val reopened = SyncRepository(context, grants)
        assertEquals(listOf(selected, expectedSibling), reopened.sets())
        assertEquals(expected, reopened.sets().last().groupIds.toList())

        val changed = runBlocking { reopened.setEnabled(selected, false) }
        assertEquals(selected.copy(enabled = false), changed)
        val saved = JSONArray(prefs.getString("sets", null)!!).getJSONObject(1).getJSONArray("group_ids")
        // get(), not getString(), proves saved elements remain actual strings.
        assertEquals(expected, (0 until saved.length()).map { saved.get(it) })
        val retry = SyncRepository(context, grants)
        assertEquals(listOf(changed, expectedSibling), retry.sets())
        assertEquals(expected, retry.sets().last().groupIds.toList())
        assertEquals(selected, runBlocking { retry.setEnabled(changed, true) })
        assertEquals(listOf(selected, expectedSibling), SyncRepository(context, grants).sets())
        assertEquals(before, savedGroupEvidence().filterKeys { it != "sets" })
        assertGroupGrantsUnchanged()
    }

    @Test fun newSpaceNamesAcceptUtf8BoundaryAndTrimBeforeSaving() {
        for (name in listOf("a".repeat(240), "\u00e9".repeat(120), "\uD83D\uDE00".repeat(60), " \t" + "a".repeat(240) + "\t ")) {
            prepare()
            assertNull(syncSpaceNameError(name.trim()))
            val set = runBlocking { repository.add(tree, name, emptySet(), accountId = TEST_SYNC_ACCOUNT) }
            assertEquals(name.trim(), set.name)
            assertEquals(listOf(set), repository.sets())
            assertEquals(mapOf(tree to 3), grants.held)
        }
    }

    @Test fun oversizedNewSpaceNamesDoNotSaveOrAcquireAccess() {
        for (name in listOf("a".repeat(241), "a".repeat(248), "a".repeat(251), "\u00e9".repeat(121), "\uD83D\uDE00".repeat(61))) {
            prepare()
            grants.held[other] = 1
            val saved = prefs.getString("sets", null)
            assertEquals("Name is too long. Use a shorter name.", syncSpaceNameError(name))
            val failure = assertThrows(IllegalArgumentException::class.java) {
                runBlocking { repository.add(tree, name, emptySet(), accountId = TEST_SYNC_ACCOUNT) }
            }
            assertEquals(syncSpaceNameError(name), failure.message)
            assertEquals(saved, prefs.getString("sets", null))
            assertTrue(repository.sets().isEmpty())
            assertEquals(mapOf(other to 1), grants.held)
            assertTrue(grants.taken.isEmpty())
            assertTrue(grants.released.isEmpty())
            assertEquals(0, accountProvider.mutations)
        }
    }

    @Test fun blankNamesKeepDefaultAndAttachedFallbacks() {
        val generated = runBlocking { repository.add(tree, " \t ", emptySet(), accountId = TEST_SYNC_ACCOUNT) }
        assertTrue(Regex("Sync [0-9a-f]{6}").matches(generated.name))
        val available = AvailableSet("a".repeat(32), " Shared folder ", TEST_SYNC_ACCOUNT)
        val attached = runBlocking { repository.add(other, " \t ", emptySet(), available, TEST_SYNC_ACCOUNT) }
        assertEquals(available.name, attached.name)
        assertNull(syncSpaceNameError(" \t "))
    }

    @Test fun oversizedAttachedFallbackDoesNotSaveOrAcquireAccess() {
        for (fallback in listOf("a".repeat(241), "Shared folder" + " ".repeat(241))) {
            prepare()
            val available = AvailableSet("a".repeat(32), fallback, TEST_SYNC_ACCOUNT)
            val failure = assertThrows(IllegalArgumentException::class.java) {
                runBlocking { repository.add(tree, "", emptySet(), available, TEST_SYNC_ACCOUNT) }
            }
            assertEquals("This sync space's name is too long to attach. Cancel this folder selection and choose another sync space.", failure.message)
            assertTrue(repository.sets().isEmpty())
            assertTrue(grants.taken.isEmpty())
            assertTrue(grants.released.isEmpty())
            assertEquals(0, accountProvider.mutations)
        }
    }

    @Test fun existingSpaceIdentityIgnoresAnOversizedReplacementName() {
        val first = add()
        val saved = prefs.getString("sets", null)
        val taken = grants.taken.toList()
        val available = AvailableSet(first.id, "a".repeat(241), TEST_SYNC_ACCOUNT)
        val reused = runBlocking { repository.add(other, available.name, emptySet(), available, TEST_SYNC_ACCOUNT) }
        assertEquals(first, reused)
        assertEquals(saved, prefs.getString("sets", null))
        assertEquals(taken, grants.taken)
        assertEquals(mapOf(tree to 3), grants.held)
        assertTrue(grants.released.isEmpty())
    }

    @Test fun legacyOversizedPickerCanStillCancelWithoutLosingExistingGrants() {
        for (priorModes in listOf(0, 1, 3)) {
            prepare()
            if (priorModes != 0) grants.held[tree] = priorModes
            grants.held[other] = 1
            val before = grants.held.toMap()
            val operation = PendingFolderOperation("a".repeat(241), emptySet(), null, TEST_SYNC_ACCOUNT)
            runBlocking {
                repository.beginFolderSelection(operation)
                repository.recordFolderSelection(tree)
            }
            val picker = PendingFolderPicker(prefs)
            val taken = grants.taken.toList()
            assertEquals(3, grants.held[tree])
            assertThrows(IllegalArgumentException::class.java) {
                runBlocking { repository.consumePendingFolderSelection() }
            }
            assertTrue(repository.sets().isEmpty())
            assertEquals(taken, grants.taken)
            assertTrue(grants.released.isEmpty())
            assertTrue(picker.hasPending())
            assertEquals(0, accountProvider.mutations)
            runBlocking { repository.cancelPendingFolderSelection() }
            assertFalse(picker.hasPending())
            assertEquals(before, grants.held)
            assertEquals(if (priorModes == 3) emptyList() else listOf(tree to (3 and priorModes.inv())), grants.released)
            assertNull(repository.lastError())
        }
    }

    @Test fun repeatedCreateRemoveReleasesOnlyItsOwnGrantAndPreservesOtherAccess() {
        val unrelatedDocument = DocumentsContract.buildDocumentUri("test.documents", "unrelated")
        grants.held[other] = 1
        grants.held[unrelatedDocument] = 1
        repeat(12) {
            val set = add()
            assertEquals(3, grants.held[tree])
            assertTrue(prefs.edit().putString("manifest.${set.id}", "original manifest").commit())
            runBlocking { repository.remove(set.id) }
            assertTrue(repository.sets().isEmpty())
            assertFalse(prefs.contains("manifest.${set.id}"))
            assertEquals(mapOf(other to 1, unrelatedDocument to 1), grants.held)
            assertEquals(0, pending())
        }
        assertEquals(List(12) { tree to 3 }, grants.released)
    }

    @Test fun equivalentTreeSelectionDoesNotCreateAnotherSyncSpace() {
        val alias = Uri.parse("content://test.documents/tree/%72oot")
        for ((firstTree, selectedTree) in listOf(tree to alias, alias to tree)) {
            prepare()
            val first = runBlocking {
                repository.add(firstTree, "First", emptySet(), accountId = TEST_SYNC_ACCOUNT)
            }
            val saved = prefs.getString("sets", null)
            for (ignoredName in listOf("Another name", "a".repeat(241))) {
                val selected = runBlocking {
                    repository.add(selectedTree, ignoredName, emptySet(), accountId = TEST_SYNC_ACCOUNT)
                }
                assertEquals(first, selected)
                assertEquals(listOf(first), repository.sets())
                assertEquals(saved, prefs.getString("sets", null))
                assertEquals(mapOf(firstTree to 3), grants.held)
            }
        }
    }

    @Test fun pickerRejectsEquivalentTreeOwnedByAnotherSyncSpace() {
        val alias = Uri.parse("content://test.documents/tree/%72oot")
        val firstSpace = AvailableSet("a".repeat(32), "First", accountId = TEST_SYNC_ACCOUNT)
        val first = runBlocking {
            repository.add(tree, firstSpace.name, emptySet(), firstSpace, accountId = TEST_SYNC_ACCOUNT)
        }
        val saved = prefs.getString("sets", null)
        val otherSpace = AvailableSet("b".repeat(32), "Other", accountId = TEST_SYNC_ACCOUNT)
        val operation = PendingFolderOperation(otherSpace.name, emptySet(), otherSpace, TEST_SYNC_ACCOUNT)
        runBlocking {
            repository.beginFolderSelection(operation)
            repository.recordFolderSelection(alias)
        }
        val failure = assertThrows(IllegalArgumentException::class.java) {
            runBlocking { repository.consumePendingFolderSelection() }
        }
        assertTrue(failure.message.orEmpty().contains("another sync space"))
        assertEquals(saved, prefs.getString("sets", null))
        assertEquals(listOf(first), repository.sets())
        assertTrue(PendingFolderPicker(prefs).hasPending())

        runBlocking { repository.cancelPendingFolderSelection() }
        assertFalse(PendingFolderPicker(prefs).hasPending())
        assertEquals(3, grants.held[tree])
        assertTrue(grants.released.isEmpty())
        assertNull(repository.lastError())
    }

    @Test @Config(sdk = [28, 35]) fun equivalentSharedTreeIsKeptUntilItsLastAttachedOwnerIsRemoved() {
        val first = add()
        val alias = Uri.parse("content://test.documents/tree/%72oot")
        val secondId = "b".repeat(32)
        val values = JSONArray(prefs.getString("sets", "[]"))
        values.put(JSONObject().put("id", secondId).put("name", "Shared legacy owner")
            .put("tree_uri", alias.toString()).put("group_ids", JSONArray()).put("last_sync_ms", 0))
        assertTrue(prefs.edit().putString("sets", values.toString()).commit())
        val backend = foregroundBackend()
        runBlocking { backend.execute(SyncForegroundAction.Remove(first)) }
        assertEquals(first, backend.snapshot().detachedFolder)
        assertEquals(3, grants.held[tree])
        assertTrue(grants.released.isEmpty())
        runBlocking { backend.execute(SyncForegroundAction.Remove(first)) }
        assertNull("An already absent row must not replay the previous confirmation", backend.snapshot().detachedFolder)
        val second = repository.sets().single()
        // A subsequent discovery error does not turn the completed local removal into a failure.
        accountProvider.account = null
        assertThrows(IllegalStateException::class.java) {
            runBlocking { backend.execute(SyncForegroundAction.Remove(second)) }
        }
        assertEquals(second, backend.snapshot().detachedFolder)
        assertTrue(backend.snapshot().errors.isNotEmpty())
        assertTrue(repository.sets().isEmpty())
        assertFalse(grants.held.containsKey(tree))
        assertEquals(listOf(tree to 3), grants.released)
        accountProvider.account = TEST_SYNC_ACCOUNT
        runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }
        assertNull(backend.snapshot().detachedFolder)
    }

    @Test fun bothCurrentAndLegacyBackupOwnersRetainAccessUntilTheirRecordsAreResolved() {
        for (key in listOf("retained_backups", "directory_backups")) {
            val set = add()
            val record = JSONObject().put("tree", tree.toString()).put("id", "saved-original")
                .put("path", "note.txt").put("name", ".centeralsync-backup-original")
            val value = JSONArray().put(record).toString()
            assertTrue(prefs.edit().putString("retained_backups", "[]").putString(key, value).commit())
            runBlocking { repository.remove(set.id) }
            assertEquals(3, grants.held[tree])
            assertEquals(value, prefs.getString(key, null))
            assertEquals(1, pending())
            assertTrue(prefs.edit().remove(key).commit())
            runBlocking { repository.syncAll() }
            assertFalse(grants.held.containsKey(tree))
            assertEquals(0, pending())
        }
    }

    @Test fun pendingPickerIntentAndResultBothKeepTheGrantUntilSelectionSettles() {
        for (hasResult in listOf(false, true)) {
            val set = add()
            val picker = PendingFolderPicker(prefs)
            picker.begin(PendingFolderOperation("Next", emptySet(), null, accountId = TEST_SYNC_ACCOUNT))
            if (hasResult) picker.recordResult(tree, grants)
            runBlocking { repository.remove(set.id) }
            assertEquals(3, grants.held[tree])
            assertEquals(1, pending())
            assertTrue(picker.hasPending())
            runBlocking { repository.cancelPendingFolderSelection() }
            runBlocking { repository.syncAll() }
            assertFalse(grants.held.containsKey(tree))
            assertEquals(0, pending())
        }
    }

    @Test @Config(sdk = [28, 35]) fun failedAtomicRemovalRestoresSetManifestAndNeverReleasesAccess() {
        val set = add()
        assertTrue(prefs.edit().putString("manifest.${set.id}", "retained manifest").commit())
        val before = prefs.getString("sets", null)
        val failing = FailingPreferences(prefs)
        repository = usingPreferences(failing)
        val backend = foregroundBackend()
        failing.failNext = true
        assertThrows(IllegalStateException::class.java) { runBlocking { backend.execute(SyncForegroundAction.Remove(set)) } }
        assertNull(backend.snapshot().detachedFolder)
        assertEquals(before, prefs.getString("sets", null))
        assertEquals("retained manifest", prefs.getString("manifest.${set.id}", null))
        assertEquals(0, pending())
        assertEquals(3, grants.held[tree])
        assertTrue(grants.released.isEmpty())
    }

    @Test @Config(sdk = [28, 35]) fun failedReleaseRetainsDurableRetryAndOrdinarySyncFinishesAfterRecreation() {
        val set = add()
        val backend = foregroundBackend()
        grants.failBeforeRelease = true
        assertThrows(IllegalStateException::class.java) { runBlocking { backend.execute(SyncForegroundAction.Remove(set)) } }
        // A missing row alone is not a successful Remove: its cleanup still failed.
        assertNull(backend.snapshot().detachedFolder)
        assertTrue(repository.sets().isEmpty())
        assertEquals(1, pending())
        assertEquals(3, grants.held[tree])
        assertTrue(repository.lastError()!!.contains("Retry Sync"))
        grants.failBeforeRelease = false
        repository = SyncRepository(context, grants)
        runBlocking { repository.syncAll() }
        assertFalse(grants.held.containsKey(tree))
        assertEquals(0, pending())
        assertNull(repository.lastError())
    }

    @Test fun completedGrantCleanupPreservesDiscoveryFailure() {
        val set = add()
        grants.failBeforeRelease = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.remove(set.id) } }
        assertTrue(prefs.edit().putString(DISCOVERY_ERROR_KEY, "Discovery unavailable").commit())
        grants.failBeforeRelease = false
        runBlocking { repository.syncAll() }
        assertNull(prefs.getString("last_error", null))
        assertEquals("Discovery unavailable", repository.lastError())
        assertEquals(0, pending())
        assertFalse(grants.held.containsKey(tree))
    }

    @Test fun lateWorkerFailureCannotRestoreWarningClearedByNewerOwnedSuccess() {
        shadowOf(context.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "TestCenteralProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(context as Application).grantPermissions(ProviderAccess.PERMISSION)
        val set = add()
        grants.failBeforeRelease = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.remove(set.id) } }
        val result = runBlocking {
            runSyncWork(context, prepare = {
                suspend {
                    var oldFailure: Exception? = null
                    try { repository.syncAll() } catch (failure: Exception) { oldFailure = failure }
                    assertNotNull(oldFailure)
                    assertTrue(repository.lastError()!!.contains("Retry Sync"))
                    grants.failBeforeRelease = false
                    SyncRepository(context, grants).syncAll()
                    assertNull(prefs.getString("last_error", null))
                    throw checkNotNull(oldFailure)
                }
            })
        }
        assertEquals(androidx.work.ListenableWorker.Result.retry(), result)
        assertNull(repository.lastError())
        assertFalse(repository.busy.value)
        assertEquals(0, pending())
        assertFalse(grants.held.containsKey(tree))
    }

    @Test fun appliedReleaseWithFailedReplyIsRetriedWithoutReleasingAgain() {
        val set = add()
        grants.failAfterRelease = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.remove(set.id) } }
        assertEquals(1, pending())
        assertFalse(grants.held.containsKey(tree))
        grants.failAfterRelease = false
        runBlocking { SyncRepository(context, grants).syncAll() }
        assertEquals(1, grants.released.size)
        assertEquals(0, pending())
        assertNull(repository.lastError())
    }

    @Test fun failedCleanupCommitKeepsItsRetryRecordAfterGrantWasReleased() {
        val set = add()
        val failing = FailingPreferences(prefs)
        repository = usingPreferences(failing)
        failing.failClear = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.remove(set.id) } }
        assertTrue(repository.sets().isEmpty())
        assertFalse(grants.held.containsKey(tree))
        assertEquals(1, pending())
        runBlocking { SyncRepository(context, grants).syncAll() }
        assertEquals(1, grants.released.size)
        assertEquals(0, pending())
        assertNull(repository.lastError())
    }

    @Test fun malformedRecoveryOwnershipRetainsAccessAndDoesNotSweepUnrelatedGrants() {
        val set = add()
        grants.held[other] = 3
        val malformed = JSONArray().put(JSONObject().put("path", "missing owner")).toString()
        assertTrue(prefs.edit().putString("retained_backups", malformed).commit())
        // Unknown historical ownership blocks grant release, while detaching remains local.
        runBlocking { repository.remove(set.id) }
        assertTrue(repository.sets().isEmpty())
        assertEquals(mapOf(tree to 3, other to 3), grants.held)
        assertTrue(grants.released.isEmpty())
        assertEquals(1, pending())
        assertEquals(tree.toString(), JSONArray(prefs.getString("pending_folder_grant_releases", "[]")).getString(0))
        assertEquals(malformed, prefs.getString("retained_backups", null))
        val beforeNotice = prefs.all.toMap()
        val recreated = SyncRepository(context, grants)
        val notice = checkNotNull(recreated.lastInfoNotice())
        assertTrue(notice.text.contains("Saved backup information is unavailable"))
        assertTrue(notice.text.contains("Recovery data has been kept"))
        assertNull(notice.backupCount)
        assertEquals(beforeNotice, prefs.all)
        // An ordinary cleanup retry cannot reinterpret unknown ownership as permission to release.
        runBlocking { recreated.syncAll() }
        assertEquals(mapOf(tree to 3, other to 3), grants.held)
        assertTrue(grants.released.isEmpty())
        assertEquals(1, pending())
        assertEquals(malformed, prefs.getString("retained_backups", null))
    }

    @Test fun malformedReplacementStopsRemovalBeforeConfigurationOrGrantChanges() {
        val set = add()
        val savedSets = prefs.getString("sets", null)
        val malformed = JSONObject().put("path", "missing tree owner").toString()
        assertTrue(prefs.edit().putString("replacement", malformed).commit())
        assertThrows(Exception::class.java) { runBlocking { repository.remove(set.id) } }
        assertEquals(savedSets, prefs.getString("sets", null))
        assertEquals(malformed, prefs.getString("replacement", null))
        assertEquals(0, pending())
        assertEquals(3, grants.held[tree])
        assertTrue(grants.released.isEmpty())
    }

    @Test fun cleanupPreservesAnUnrelatedErrorAndUsesOnlyActuallyHeldModes() {
        val set = add()
        grants.held[tree] = 1
        assertTrue(prefs.edit().putString("last_error", "Unrelated remote failure").commit())
        runBlocking { repository.remove(set.id) }
        assertEquals(listOf(tree to 1), grants.released)
        assertEquals("Unrelated remote failure", repository.lastError())
    }

    @Test fun pickerCannotAcquireAndSaveAReplacementGrantInsideAnOlderRemoval() {
        val set = add()
        val enumerating = CountDownLatch(1)
        val allowRelease = CountDownLatch(1)
        val pickerStarted = CountDownLatch(1)
        val workers = Executors.newFixedThreadPool(2)
        grants.beforeEnumeration = {
            enumerating.countDown()
            check(allowRelease.await(3, TimeUnit.SECONDS))
        }
        try {
            val removal = workers.submit { runBlocking { repository.remove(set.id) } }
            assertTrue(enumerating.await(3, TimeUnit.SECONDS))
            val picker = PendingFolderPicker(prefs)
            val selection = workers.submit {
                pickerStarted.countDown()
                picker.begin(PendingFolderOperation("Reattach", emptySet(), null, accountId = TEST_SYNC_ACCOUNT))
                picker.recordResult(tree, grants)
            }
            assertTrue(pickerStarted.await(3, TimeUnit.SECONDS))
            assertThrows(TimeoutException::class.java) { selection.get(100, TimeUnit.MILLISECONDS) }
            allowRelease.countDown()
            removal.get(3, TimeUnit.SECONDS)
            selection.get(3, TimeUnit.SECONDS)
            assertEquals(tree, picker.selection(grants)!!.tree)
            assertEquals(3, grants.held[tree])
            assertEquals(listOf(tree to 3), grants.released)
            assertEquals(0, pending())
        } finally {
            allowRelease.countDown()
            workers.shutdownNow()
            assertTrue(workers.awaitTermination(3, TimeUnit.SECONDS))
        }
    }

    @Test fun failedRemovalRetryAfterRecreationClearsOnlyItsOwnWarning() {
        val set = add()
        val failing = FailingPreferences(prefs)
        repository = usingPreferences(failing)
        failing.failNext = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.remove(set.id) } }
        assertTrue(prefs.contains(FOLDER_REMOVAL_ERROR_KEY))
        assertNull(prefs.getString("last_error", null))
        val unrelated = linkedMapOf(
            "last_error" to "Unrelated remote failure",
            DISCOVERY_ERROR_KEY to "Discovery unavailable",
            ProviderAccess.ACCESS_ERROR_KEY to "Access unavailable",
            PICKER_ERROR_KEY to "Picker cleanup unavailable",
        )
        assertTrue(prefs.edit().apply { unrelated.forEach { (key, value) -> putString(key, value) } }.commit())
        repository = SyncRepository(context, grants)
        assertTrue(repository.lastError()!!.contains("Cannot remove sync folder"))
        runBlocking { repository.remove(set.id); repository.syncAll() }
        assertTrue(repository.sets().isEmpty())
        assertFalse(prefs.contains(FOLDER_REMOVAL_ERROR_KEY))
        assertEquals(unrelated.values.toSet(), repository.lastErrors().toSet())
        unrelated.forEach { (key, value) -> assertEquals(value, prefs.getString(key, null)) }
        assertEquals(0, pending())
        assertEquals(listOf(tree to 3), grants.released)
        assertFalse(repository.busy.value)
    }

    @Test fun removingAnotherFolderPreservesEachUnresolvedRemovalWarning() {
        val first = add()
        val second = runBlocking { repository.add(other, "Second", emptySet(), accountId = TEST_SYNC_ACCOUNT) }
        val failing = FailingPreferences(prefs)
        repository = usingPreferences(failing)
        for (set in listOf(first, second)) {
            failing.failNext = true
            assertThrows(IllegalStateException::class.java) { runBlocking { repository.remove(set.id) } }
        }
        repository = SyncRepository(context, grants)
        runBlocking { repository.remove(second.id) }
        assertEquals(listOf(first.id), repository.sets().map { it.id })
        val retained = JSONArray(prefs.getString(FOLDER_REMOVAL_ERROR_KEY, "[]"))
        assertEquals(1, retained.length())
        assertEquals(first.id, retained.getString(0))
        assertTrue(repository.lastError()!!.contains("Cannot remove sync folder"))
        // Repeating an already completed, different removal cannot clear the first warning.
        runBlocking { repository.remove(second.id) }
        assertTrue(prefs.contains(FOLDER_REMOVAL_ERROR_KEY))
        assertEquals(3, grants.held[tree])
        runBlocking { repository.remove(first.id) }
        assertNull(repository.lastError())
        assertFalse(prefs.contains(FOLDER_REMOVAL_ERROR_KEY))
        assertTrue(grants.held.isEmpty())
    }

    @Test fun failedRetryCommitRestoresWarningThenReleaseFailureKeepsItsOwnRetry() {
        val set = add()
        assertTrue(prefs.edit().putString("manifest.${set.id}", "retained manifest").commit())
        val failing = FailingPreferences(prefs)
        repository = usingPreferences(failing)
        repeat(2) {
            failing.failNext = true
            assertThrows(IllegalStateException::class.java) { runBlocking { repository.remove(set.id) } }
            assertEquals(listOf(set.id), repository.sets().map { it.id })
            assertEquals("retained manifest", prefs.getString("manifest.${set.id}", null))
            assertEquals(set.id, JSONArray(prefs.getString(FOLDER_REMOVAL_ERROR_KEY, "[]")).getString(0))
            assertTrue(grants.released.isEmpty())
            assertEquals(0, pending())
        }
        grants.failBeforeRelease = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.remove(set.id) } }
        assertTrue(repository.sets().isEmpty())
        assertFalse(prefs.contains(FOLDER_REMOVAL_ERROR_KEY))
        assertEquals(1, pending())
        assertTrue(repository.lastError()!!.contains("Retry Sync"))
        grants.failBeforeRelease = false
        runBlocking { SyncRepository(context, grants).syncAll() }
        assertNull(repository.lastError())
        assertEquals(0, pending())
        assertFalse(grants.held.containsKey(tree))
    }

    private class FakeGrants : FolderGrantAccess {
        val held = linkedMapOf<Uri, Int>()
        val taken = mutableListOf<Pair<Uri, Int>>()
        val released = mutableListOf<Pair<Uri, Int>>()
        var failBeforeRelease = false
        var failAfterRelease = false
        var beforeEnumeration: (() -> Unit)? = null
        override fun persisted(): List<Pair<Uri, Int>> {
            beforeEnumeration?.invoke()
            return held.toList()
        }
        override fun take(uri: Uri, modes: Int) {
            taken += uri to modes
            held[uri] = (held[uri] ?: 0) or modes
        }
        override fun release(uri: Uri, modes: Int) {
            if (failBeforeRelease) throw SecurityException("injected release failure")
            released += uri to modes
            val remaining = (held[uri] ?: 0) and modes.inv()
            if (remaining == 0) held.remove(uri) else held[uri] = remaining
            if (failAfterRelease) throw IllegalStateException("injected failed reply after release")
        }
    }

    private class FailingPreferences(private val actual: SharedPreferences) : SharedPreferences by actual {
        var failNext = false
        var failClear = false
        override fun edit(): SharedPreferences.Editor {
            val editor = actual.edit()
            var clearing = false
            return object : SharedPreferences.Editor by editor {
                override fun putString(key: String, value: String?): SharedPreferences.Editor {
                    editor.putString(key, value)
                    return this
                }
                override fun remove(key: String): SharedPreferences.Editor {
                    if (key == "pending_folder_grant_releases") clearing = true
                    editor.remove(key)
                    return this
                }
                override fun commit(): Boolean {
                    if (!failNext && !(failClear && clearing)) return editor.commit()
                    failNext = false
                    failClear = false
                    editor.apply() // Android may update memory before reporting a disk failure.
                    return false
                }
            }
        }
    }
}
