package com.smallthingz.centeralsync

import android.content.Context
import android.content.ContextWrapper
import android.content.SharedPreferences
import android.net.Uri
import android.provider.DocumentsContract
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class PickerGrantRecoveryTest {
    private lateinit var context: Context
    private lateinit var prefs: SharedPreferences
    private lateinit var grants: PickerGrants
    private lateinit var repository: SyncRepository
    private lateinit var accountProvider: AccountTestProvider
    private val tree = DocumentsContract.buildTreeDocumentUri("test.documents", "root")
    private val alias = Uri.parse("content://test.documents/tree/%72oot")
    private val other = DocumentsContract.buildTreeDocumentUri("test.documents", "other")
    private val id = "a".repeat(32)
    private val operation = PendingFolderOperation("Original name", setOf("group-a"), AvailableSet(id, "Remote name", accountId = TEST_SYNC_ACCOUNT), accountId = TEST_SYNC_ACCOUNT)

    @Before fun prepare() {
        context = RuntimeEnvironment.getApplication()
        prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.edit().clear().commit())
        grants = PickerGrants()
        accountProvider = installAccountTestProvider(context)
        repository = SyncRepository(context, grants)
    }

    private fun picker() = PendingFolderPicker(prefs)
    private fun begin(selected: Uri = tree) {
        picker().begin(operation)
        runBlocking { repository.recordFolderSelection(selected) }
    }
    private fun recreated(preferences: SharedPreferences = prefs) = SyncRepository(object : ContextWrapper(context) {
        override fun getSharedPreferences(name: String, mode: Int) = preferences
    }, grants)
    private fun state() = JSONObject(prefs.getString("pending_folder_picker", null)!!)
        .getJSONObject("grant_journal").getString("state")
    private fun cancel() {
        picker().requestCancel()
        runBlocking { recreated().cancelPendingFolderSelection() }
    }

    @Test fun receivedResultQueuedAfterEarlierEmptyResumeStillAcquiresExactlyOnce() {
        picker().begin(operation)
        runBlocking {
            // This first result can still be awaiting its UI completion when the
            // ActivityResult callback queues another current-state resume.
            val earlier = repository.resumePendingFolderSelection()
            picker().receiveResult(tree)
            val later = launch { assertTrue(repository.resumePendingFolderSelection()) }
            assertFalse(earlier)
            later.join()
            assertTrue(repository.resumePendingFolderSelection())
        }
        assertEquals("ready", state())
        assertEquals(listOf(tree to 3), grants.taken)
        assertEquals(operation, picker().selection(grants)!!.operation)
        cancel()
    }

    @Test fun receivedResultSurvivesCancelledDispatchAndResumesLocallyWhileProviderDenied() {
        picker().begin(operation)
        picker().receiveResult(tree) // The ActivityResult callback's durable boundary.
        assertEquals("received", state())
        assertTrue(grants.taken.isEmpty())
        runBlocking {
            val dispatch = launch(start = CoroutineStart.LAZY) { repository.resumePendingFolderSelection() }
            dispatch.cancelAndJoin()
        }
        assertThrows(ProviderAccessException::class.java) { ProviderAccess.requireAllowed(context) }
        assertTrue(runBlocking { recreated().resumePendingFolderSelection() })
        assertEquals(operation, picker().selection(grants)!!.operation)
        assertEquals(tree, picker().selection(grants)!!.tree)
        assertEquals(listOf(tree to 3), grants.taken)
        assertEquals("ready", state())
        cancel()
        assertTrue(grants.held.isEmpty())
        assertEquals(listOf(tree to 3), grants.released)
        assertFalse(picker().hasPending())
    }

    @Test fun cancellingReceivedResultNeverReleasesPreexistingModesBeforeAcquisition() {
        grants.held[tree] = 3
        grants.held[alias] = 1
        grants.held[other] = 2
        val before = grants.held.toMap()
        picker().begin(operation)
        picker().receiveResult(tree)
        picker().requestCancel()
        assertEquals("cancelled", state())
        assertNull(runBlocking { recreated().consumePendingFolderSelection() })
        runBlocking { recreated().cancelPendingFolderSelection() }
        assertEquals(before, grants.held)
        assertTrue(grants.taken.isEmpty())
        assertTrue(grants.released.isEmpty())
        assertFalse(picker().hasPending())
    }

    @Test fun failedBaselineReservationNeverTakesGrantAndRetainsReceivedResultForRetry() {
        val failing = FailPickerWrite(prefs)
        repository = recreated(failing)
        picker().begin(operation)
        failing.failWhen = { it?.contains("\"state\":\"acquiring\"") == true }
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.recordFolderSelection(tree) } }
        assertEquals("received", state())
        assertTrue(grants.taken.isEmpty())
        assertTrue(runBlocking { recreated().resumePendingFolderSelection() })
        assertEquals(operation, picker().selection(grants)!!.operation)
        assertEquals(tree, picker().selection(grants)!!.tree)
        assertEquals(listOf(tree to 3), grants.taken)
        cancel()
        assertTrue(grants.held.isEmpty())
        assertEquals(listOf(tree to 3), grants.released)
        assertFalse(picker().hasPending())
    }

    @Test fun splitAliasModesCannotProveInterruptedAcquisitionCompleted() {
        grants.held[tree] = 1
        grants.held[alias] = 2
        val before = grants.held.toMap()
        picker().begin(operation)
        grants.beforeTake = { _, _ -> throw SecurityException("interrupted before take") }
        assertThrows(SecurityException::class.java) { runBlocking { repository.recordFolderSelection(tree) } }
        assertEquals("acquiring", state())
        grants.beforeTake = null
        assertThrows(IllegalStateException::class.java) { runBlocking { recreated().resumePendingFolderSelection() } }
        assertEquals("acquiring", state())
        assertEquals(before, grants.held)
        assertTrue(grants.taken.isEmpty())
        cancel()
        assertEquals(before, grants.held)
        assertTrue(grants.released.isEmpty())
    }

    @Test fun preexistingCompleteGrantNeedsNoNewTakeOrRelease() {
        grants.held[tree] = 3
        begin()
        assertTrue(grants.taken.isEmpty())
        cancel()
        assertEquals(mapOf(tree to 3), grants.held)
        assertTrue(grants.released.isEmpty())
    }

    @Test fun retryClearsOnlyPickerErrorAfterCleanupFinishedButErrorClearCommitFailed() {
        begin()
        val failing = FailPickerWrite(prefs)
        repository = recreated(failing)
        assertTrue(prefs.edit().putString(PICKER_ERROR_KEY, "Earlier picker cleanup failure")
            .putString("last_error", "Keep sync error").putString(DISCOVERY_ERROR_KEY, "Keep discovery error")
            .putString(ProviderAccess.ACCESS_ERROR_KEY, "Keep access error").commit())
        picker().requestCancel()
        failing.failErrorClear = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.cancelPendingFolderSelection() } }
        assertFalse(picker().hasPending())
        assertTrue(grants.held.isEmpty())
        assertNotNull(prefs.getString(PICKER_ERROR_KEY, null))
        assertNull(runBlocking { recreated().consumePendingFolderSelection() })
        assertNull(prefs.getString(PICKER_ERROR_KEY, null))
        assertEquals("Keep sync error", prefs.getString("last_error", null))
        assertEquals("Keep discovery error", prefs.getString(DISCOVERY_ERROR_KEY, null))
        assertEquals("Keep access error", prefs.getString(ProviderAccess.ACCESS_ERROR_KEY, null))
    }

    @Test fun rawErrorMessagesKeepMultilineFailuresAndDeduplicatePickerWarningBeforeJoining() {
        val multiline = "Sync failed\nOriginal bytes retained"
        val pickerFailure = "Picker cleanup unavailable"
        assertTrue(prefs.edit().putString("last_error", multiline)
            .putString(DISCOVERY_ERROR_KEY, "Discovery unavailable")
            .putString(PICKER_ERROR_KEY, pickerFailure).commit())
        val displayed = (repository.lastErrors("Unsaved current failure") + pickerFailure).distinct()
        assertEquals(listOf(multiline, "Discovery unavailable", pickerFailure, "Unsaved current failure"), displayed)
        assertEquals(listOf(multiline, "Discovery unavailable", pickerFailure), repository.lastErrors())
        assertEquals(listOf(multiline, "Discovery unavailable", pickerFailure).joinToString("\n"), repository.lastError())
    }

    @Test fun deniedProviderCancellationAfterRecreationReleasesOnlyPickerGrantAndPreservesErrors() {
        grants.held[other] = 1
        begin()
        assertThrows(ProviderAccessException::class.java) { ProviderAccess.requireAllowed(context) }
        val accessError = prefs.getString(ProviderAccess.ACCESS_ERROR_KEY, null)
        assertTrue(prefs.edit().putString("last_error", "Unrelated sync failure")
            .putString(DISCOVERY_ERROR_KEY, "Discovery unavailable").commit())
        cancel()
        assertEquals(mapOf(other to 1), grants.held)
        assertEquals(listOf(tree to 3), grants.released)
        assertFalse(picker().hasPending())
        assertTrue(repository.sets().isEmpty())
        assertEquals("Unrelated sync failure", prefs.getString("last_error", null))
        assertEquals("Discovery unavailable", prefs.getString(DISCOVERY_ERROR_KEY, null))
        assertEquals(accessError, prefs.getString(ProviderAccess.ACCESS_ERROR_KEY, null))
        assertNull(prefs.getString(PICKER_ERROR_KEY, null))
        assertFalse(repository.busy.value)
    }

    @Test fun cancellationPreservesExactPreexistingModesAcrossEquivalentUriRows() {
        for (selected in listOf(tree, alias)) {
            prepare()
            grants.held[tree] = 1
            begin(selected)
            cancel()
            assertEquals(mapOf(tree to 1), grants.held)
            assertEquals(listOf(selected to if (selected == tree) 2 else 3), grants.released)
            assertTrue(repository.sets().isEmpty())
        }
    }

    @Test fun failedCompletionCommitRetainsAcquisitionAndCancellationReconcilesActualModes() {
        val failing = FailPickerWrite(prefs)
        repository = recreated(failing)
        grants.held[tree] = 1
        picker().begin(operation)
        failing.failWhen = { it?.contains("\"state\":\"ready\"") == true }
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.recordFolderSelection(tree) } }
        assertEquals("acquiring", state())
        assertEquals(3, grants.held[tree])
        cancel()
        assertEquals(mapOf(tree to 1), grants.held)
        assertEquals(listOf(tree to 2), grants.released)
        assertFalse(picker().hasPending())
    }

    @Test fun interruptedAcquisitionRecoversExactAttachIntentFromActualPersistedAccess() {
        val failing = FailPickerWrite(prefs)
        repository = recreated(failing)
        picker().begin(operation)
        failing.failWhen = { it?.contains("\"state\":\"ready\"") == true }
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.recordFolderSelection(tree) } }
        assertEquals("acquiring", state())
        val outcome = runBlocking { recreated().consumePendingFolderSelection() }!!
        assertFalse(outcome.reused)
        val adopted = outcome.set
        assertEquals(id, adopted.id)
        assertEquals(operation.name, adopted.name)
        assertEquals(operation.groups, adopted.groupIds)
        assertEquals(tree.toString(), adopted.treeUri)
        assertEquals(3, grants.held[tree])
        assertTrue(grants.released.isEmpty())
        assertFalse(picker().hasPending())
        assertNull(prefs.getString(PICKER_ERROR_KEY, null))
    }

    @Test fun failedTakeAfterPartialMutationStillReleasesOnlyNewModes() {
        grants.held[tree] = 1
        picker().begin(operation)
        grants.beforeTake = { uri, _ ->
            grants.held[uri] = 3
            throw SecurityException("provider failed after changing access")
        }
        assertThrows(SecurityException::class.java) { runBlocking { repository.recordFolderSelection(tree) } }
        assertEquals("acquiring", state())
        cancel()
        assertEquals(mapOf(tree to 1), grants.held)
        assertEquals(listOf(tree to 2), grants.released)
    }

    @Test fun failedCancellationCommitNeverReleasesAndPreservesConsumableIntent() {
        begin()
        val failing = FailPickerWrite(prefs)
        failing.failWhen = { it?.contains("\"state\":\"cancelled\"") == true }
        assertThrows(IllegalStateException::class.java) { PendingFolderPicker(failing).requestCancel() }
        assertEquals("ready", state())
        assertEquals(3, grants.held[tree])
        assertTrue(grants.released.isEmpty())
        assertEquals(operation, picker().selection(grants)!!.operation)
    }

    @Test fun failedReleaseRetainsCancelledJournalThatRetryCannotAttach() {
        begin()
        grants.beforeRelease = { _, _ -> throw SecurityException("release denied") }
        picker().requestCancel()
        assertThrows(SecurityException::class.java) { runBlocking { repository.cancelPendingFolderSelection() } }
        assertEquals("cancelled", state())
        assertThrows(SecurityException::class.java) { runBlocking { recreated().consumePendingFolderSelection() } }
        assertTrue(repository.sets().isEmpty())
        assertEquals(3, grants.held[tree])
        assertNotNull(prefs.getString(PICKER_ERROR_KEY, null))
        grants.beforeRelease = null
        runBlocking { recreated().cancelPendingFolderSelection() }
        assertTrue(grants.held.isEmpty())
        assertFalse(picker().hasPending())
        assertNull(prefs.getString(PICKER_ERROR_KEY, null))
    }

    @Test fun failedReplyAfterReleaseAndFailedFinalClearBothRetryWithoutRevokingBaseline() {
        for (failClear in listOf(false, true)) {
            prepare()
            val failing = FailPickerWrite(prefs)
            repository = recreated(failing)
            grants.held[tree] = 1
            begin()
            picker().requestCancel()
            if (failClear) failing.failWhen = { it == null }
            else grants.afterRelease = { throw IllegalStateException("lost release reply") }
            assertThrows(IllegalStateException::class.java) { runBlocking { repository.cancelPendingFolderSelection() } }
            assertEquals("cancelled", state())
            assertEquals(mapOf(tree to 1), grants.held)
            grants.afterRelease = null
            runBlocking { recreated().cancelPendingFolderSelection() }
            assertEquals(mapOf(tree to 1), grants.held)
            assertEquals(listOf(tree to 2), grants.released)
            assertFalse(picker().hasPending())
        }
    }

    @Test fun durableCancelSurvivesMutexWaitCancellationAndRecreatedResumeFinishesLocalCleanup() {
        begin()
        picker().requestCancel()
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val workers = Executors.newSingleThreadExecutor()
        grants.beforeTake = { uri, _ ->
            if (uri == other) {
                entered.countDown()
                check(release.await(3, TimeUnit.SECONDS))
            }
        }
        try {
            val addingOther = workers.submit<SyncSet> { runBlocking { repository.add(other, "Unrelated", emptySet(), accountId = TEST_SYNC_ACCOUNT) } }
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            runBlocking {
                // UNDISPATCHED enters owned() immediately with the IO context;
                // the other operation already owns its mutex, so this suspends there.
                val cleanup = launch(Dispatchers.IO, start = CoroutineStart.UNDISPATCHED) {
                    repository.cancelPendingFolderSelection()
                }
                assertTrue(cleanup.isActive)
                cleanup.cancelAndJoin()
            }
            assertEquals("cancelled", state())
            assertTrue(grants.released.isEmpty())
            release.countDown()
            val unrelated = addingOther.get(3, TimeUnit.SECONDS)
            assertThrows(ProviderAccessException::class.java) { ProviderAccess.requireAllowed(context) }
            assertTrue(prefs.edit().putString("last_error", "Unrelated sync error").commit())
            assertFalse(runBlocking { recreated().resumePendingFolderSelection() })
            assertEquals(mapOf(other to 3), grants.held)
            assertEquals(listOf(tree to 3), grants.released)
            assertEquals(listOf(unrelated), repository.sets())
            assertFalse(picker().hasPending())
            assertEquals("Unrelated sync error", prefs.getString("last_error", null))
            assertNotNull(prefs.getString(ProviderAccess.ACCESS_ERROR_KEY, null))
        } finally {
            release.countDown()
            workers.shutdownNow()
            assertTrue(workers.awaitTermination(3, TimeUnit.SECONDS))
        }
    }

    @Test fun committedAttachmentSurvivesFailedAdoptionAndLaterCancellation() {
        begin()
        val failing = FailPickerWrite(prefs)
        failing.failWhen = { it?.contains("\"state\":\"cancelled\"") == true }
        assertThrows(IllegalStateException::class.java) { runBlocking { recreated(failing).consumePendingFolderSelection() } }
        assertEquals(id, repository.sets().single().id)
        val savedSets = prefs.getString("sets", null)
        assertEquals("ready", state())
        cancel()
        assertEquals(savedSets, prefs.getString("sets", null))
        assertEquals(3, grants.held[tree])
        assertTrue(grants.released.isEmpty())
        assertFalse(picker().hasPending())
    }

    @Test fun duplicateCreateReportsReuseAndPreservesOriginalNameGroupsAndGrant() {
        accountProvider.groups = JSONArray().put(JSONObject().put("id", "group-original").put("name", "Original")
            .put("members", JSONArray().put(JSONObject().put("public_key", TEST_SYNC_ACCOUNT).put("role", "admin"))))
        val existing = runBlocking { repository.add(tree, "Original", setOf("group-original"), accountId = TEST_SYNC_ACCOUNT) }
        val saved = prefs.getString("sets", null)
        val takes = grants.taken.toList()
        val draft = PendingFolderOperation("Different name", setOf("group-new"), null, TEST_SYNC_ACCOUNT)
        runBlocking { repository.beginFolderSelection(draft) }
        picker().receiveResult(tree)
        assertTrue(runBlocking { repository.resumePendingFolderSelection() })

        val outcome = runBlocking { recreated().consumePendingFolderSelection() }!!
        assertTrue(outcome.reused)
        assertEquals(existing, outcome.set)
        assertEquals(saved, prefs.getString("sets", null))
        assertEquals(listOf(existing), repository.sets())
        assertEquals(takes, grants.taken)
        assertEquals(mapOf(tree to 3), grants.held)
        assertTrue(grants.released.isEmpty())
        assertFalse(picker().hasPending())
        assertNull(runBlocking { recreated().consumePendingFolderSelection() })
        assertEquals(0, accountProvider.mutations)
    }

    @Test fun choosingSameFolderRestoresRevokedGrantWithoutReplacingItsConfigurationOrBaseline() {
        accountProvider.groups = JSONArray().put(JSONObject().put("id", "group-original").put("name", "Original")
            .put("members", JSONArray().put(JSONObject().put("public_key", TEST_SYNC_ACCOUNT).put("role", "admin"))))
        val existing = runBlocking { repository.add(tree, "Original", setOf("group-original"), accountId = TEST_SYNC_ACCOUNT) }
        val bytes = "Retained reconciliation baseline".toByteArray()
        val baseline = manifestJson(mapOf("kept.txt" to Entry(
            sha256(bytes), bytes.size.toLong(), 7L, false, "c".repeat(32), 1,
        ))).toString()
        assertEquals(setOf("kept.txt"), parseManifest(baseline).keys)
        assertTrue(prefs.edit().putString("manifest.${existing.id}", baseline).commit())
        val saved = prefs.getString("sets", null)
        val takes = grants.taken.toList()
        grants.held.clear()

        val draft = PendingFolderOperation("Different name", setOf("group-new"), null, TEST_SYNC_ACCOUNT)
        runBlocking { repository.beginFolderSelection(draft) }
        picker().receiveResult(tree)
        assertTrue(runBlocking { recreated().resumePendingFolderSelection() })
        val outcome = runBlocking { recreated().consumePendingFolderSelection() }!!

        assertTrue(outcome.reused)
        assertEquals(existing, outcome.set)
        assertEquals(saved, prefs.getString("sets", null))
        assertEquals(baseline, prefs.getString("manifest.${existing.id}", null))
        assertEquals(listOf(existing), repository.sets())
        assertEquals(takes + listOf(tree to 3), grants.taken)
        assertEquals(mapOf(tree to 3), grants.held)
        assertTrue(grants.released.isEmpty())
        assertFalse(picker().hasPending())
        assertNull(runBlocking { recreated().consumePendingFolderSelection() })
        assertEquals(0, accountProvider.mutations)
    }

    @Test fun existingAttachIdAtAnotherTreeDoesNotAbandonNewUnusedPickerGrant() {
        val existing = runBlocking { repository.add(other, "Existing", emptySet(), operation.attach, accountId = TEST_SYNC_ACCOUNT) }
        begin()
        val outcome = runBlocking { repository.consumePendingFolderSelection() }!!
        assertTrue(outcome.reused)
        assertEquals(existing, outcome.set)
        assertEquals(mapOf(other to 3), grants.held)
        assertEquals(listOf(tree to 3), grants.released)
        assertEquals(listOf(existing), repository.sets())
        assertFalse(picker().hasPending())
    }

    @Test fun equivalentActiveRecoveryAndPendingOwnersProtectTheirAccessDuringCancellation() {
        for (owner in listOf("sets", "replacement", "retained_backups", "directory_backups", "pending_folder_grant_releases")) {
            prepare()
            begin()
            val value = when (owner) {
                "sets" -> JSONArray().put(JSONObject().put("id", id).put("name", "Active")
                    .put("tree_uri", alias.toString()).put("group_ids", JSONArray()).put("last_sync_ms", 0)).toString()
                "replacement" -> JSONObject().put("tree", alias.toString()).toString()
                "pending_folder_grant_releases" -> JSONArray().put(alias.toString()).toString()
                else -> JSONArray().put(JSONObject().put("tree", alias.toString())).toString()
            }
            assertTrue(prefs.edit().putString(owner, value).commit())
            cancel()
            assertEquals(value, prefs.getString(owner, null))
            assertEquals(3, grants.held[tree])
            assertTrue(grants.released.isEmpty())
            assertFalse(picker().hasPending())
        }
    }

    @Test fun malformedOwnedJournalFailsClosedWhileLegacyUnknownAccessIsPreserved() {
        begin()
        val bad = JSONObject(prefs.getString("pending_folder_picker", null)!!)
        bad.getJSONObject("grant_journal").put("before", JSONArray().put(
            JSONObject().put("uri", other.toString()).put("modes", 3)))
        assertTrue(prefs.edit().putString("pending_folder_picker", bad.toString()).commit())
        assertThrows(IllegalArgumentException::class.java) { picker().requestCancel() }
        assertTrue(picker().hasPending())
        assertEquals(3, grants.held[tree])
        assertTrue(grants.released.isEmpty())
        val legacy = operation.json().put("uri", tree.toString())
        assertTrue(prefs.edit().putString("pending_folder_picker", legacy.toString()).commit())
        cancel()
        assertFalse(picker().hasPending())
        assertEquals(3, grants.held[tree])
        assertTrue(grants.released.isEmpty())
    }
    @Test fun staleGroupChoiceLeavesNoSavedSetAndRetainsCancelablePickerSelection() {
        fun group(role: String) = JSONObject().put("id", "chosen-group").put("name", "Chosen")
            .put("members", JSONArray().put(JSONObject().put("public_key", TEST_SYNC_ACCOUNT).put("role", role)))
        accountProvider.groups = JSONArray().put(group("admin"))
        val chosen = runBlocking { repository.discover() }.groups.single()
        assertTrue(chosen.canShareNewSpace)
        val create = PendingFolderOperation("Chosen folder", setOf(chosen.id), null, TEST_SYNC_ACCOUNT)
        runBlocking { repository.beginFolderSelection(create) }
        picker().receiveResult(tree)
        assertTrue(runBlocking { repository.resumePendingFolderSelection() })
        val journal = prefs.getString("pending_folder_picker", null)
        val takes = grants.taken.toList()
        val mutations = accountProvider.mutations
        val groupReads = accountProvider.groupReads
        accountProvider.groups = JSONArray().put(group("member"))

        repeat(2) { attempt ->
            val retry = recreated()
            val failure = assertThrows(IllegalStateException::class.java) {
                runBlocking { retry.consumePendingFolderSelection() }
            }
            assertTrue(failure.message.orEmpty().contains("requires group admin access"))
            assertEquals(failure.message, prefs.getString(PICKER_ERROR_KEY, null))
            assertTrue(retry.sets().isEmpty())
            assertFalse(retry.busy.value)
            assertEquals(journal, prefs.getString("pending_folder_picker", null))
            assertEquals("ready", state())
            assertEquals(takes, grants.taken)
            assertEquals(mapOf(tree to 3), grants.held)
            assertTrue(grants.released.isEmpty())
            assertEquals(mutations, accountProvider.mutations)
            assertEquals(groupReads + attempt + 1, accountProvider.groupReads)
        }
        cancel()
        assertFalse(picker().hasPending())
        assertTrue(repository.sets().isEmpty())
        assertTrue(grants.held.isEmpty())
        assertEquals(listOf(tree to 3), grants.released)
        assertNull(prefs.getString(PICKER_ERROR_KEY, null))
        assertEquals(mutations, accountProvider.mutations)
    }

    @Test fun currentAdminGroupChoiceCreatesAndAdoptsTheCapturedFolder() {
        accountProvider.groups = JSONArray().put(JSONObject().put("id", "chosen-group").put("name", "Chosen")
            .put("members", JSONArray().put(JSONObject().put("public_key", TEST_SYNC_ACCOUNT.uppercase()).put("role", "admin"))))
        val create = PendingFolderOperation("Chosen folder", setOf("chosen-group"), null, TEST_SYNC_ACCOUNT)
        runBlocking { repository.beginFolderSelection(create) }
        picker().receiveResult(tree)
        assertTrue(runBlocking { repository.resumePendingFolderSelection() })

        val outcome = runBlocking { recreated().consumePendingFolderSelection() }!!

        assertFalse(outcome.reused)
        assertEquals(create.name, outcome.set.name)
        assertEquals(create.groups, outcome.set.groupIds)
        assertEquals(TEST_SYNC_ACCOUNT, outcome.set.accountId)
        assertEquals(tree.toString(), outcome.set.treeUri)
        assertEquals(listOf(outcome.set), repository.sets())
        assertFalse(picker().hasPending())
        assertEquals(mapOf(tree to 3), grants.held)
        assertTrue(grants.released.isEmpty())
        assertEquals(1, accountProvider.groupReads)
        assertEquals(0, accountProvider.mutations)
        assertNull(runBlocking { recreated().consumePendingFolderSelection() })
        assertEquals(1, accountProvider.groupReads)
    }

    @Test fun accountBoundEmptyGroupCreateCannotAttachAfterProviderChanges() {
        val create = PendingFolderOperation("Account A folder", emptySet(), null, TEST_SYNC_ACCOUNT)
        runBlocking { repository.beginFolderSelection(create) }
        picker().receiveResult(tree)
        assertTrue(runBlocking { repository.resumePendingFolderSelection() })
        val journal = prefs.getString("pending_folder_picker", null)
        accountProvider.account = TEST_OTHER_ACCOUNT
        val failure = assertThrows(IllegalStateException::class.java) {
            runBlocking { recreated().consumePendingFolderSelection() }
        }
        assertTrue(failure.message.orEmpty().contains("account changed"))
        assertEquals(journal, prefs.getString("pending_folder_picker", null))
        assertTrue(repository.sets().isEmpty())
        assertEquals(3, grants.held[tree])
        assertEquals(0, accountProvider.mutations)
        assertTrue(accountProvider.scopedAccounts.all { it == TEST_SYNC_ACCOUNT })
    }

    @Test fun unavailableAccountThenOriginalAccountReturnsAdoptsOnceAfterRecreation() {
        val create = PendingFolderOperation("Retained create", emptySet(), null, TEST_SYNC_ACCOUNT)
        runBlocking { repository.beginFolderSelection(create) }
        picker().receiveResult(tree)
        accountProvider.account = null
        assertThrows(IllegalStateException::class.java) { runBlocking { recreated().consumePendingFolderSelection() } }
        assertTrue(picker().hasPending())
        assertTrue(repository.sets().isEmpty())
        accountProvider.account = TEST_SYNC_ACCOUNT
        val outcome = runBlocking { recreated().consumePendingFolderSelection() }!!
        assertFalse(outcome.reused)
        val adopted = outcome.set
        assertEquals(TEST_SYNC_ACCOUNT, adopted.accountId)
        assertEquals(tree.toString(), adopted.treeUri)
        assertEquals("Retained create", adopted.name)
        val takes = grants.taken.toList()
        assertNull(runBlocking { recreated().consumePendingFolderSelection() })
        assertEquals(takes, grants.taken)
        assertEquals(listOf(adopted), repository.sets())
        assertFalse(picker().hasPending())
        assertEquals(0, accountProvider.mutations)
    }

    @Test fun changedAccountCancellationReleasesOnlyPickerAcquiredModes() {
        grants.held[tree] = 1
        grants.held[other] = 3
        runBlocking { repository.beginFolderSelection(PendingFolderOperation("Create", emptySet(), null, TEST_SYNC_ACCOUNT)) }
        picker().receiveResult(tree)
        runBlocking { repository.resumePendingFolderSelection() }
        accountProvider.account = TEST_OTHER_ACCOUNT
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.consumePendingFolderSelection() } }
        cancel()
        assertFalse(picker().hasPending())
        assertTrue(repository.sets().isEmpty())
        assertEquals(mapOf(tree to 1, other to 3), grants.held)
        assertEquals(listOf(tree to 2), grants.released)
        assertEquals(0, accountProvider.mutations)
    }

    @Test fun turnoverAtScopedAdmissionCannotBeginOrConsumeUnderTheReplacementAccount() {
        accountProvider.beforeScoped = { accountProvider.account = TEST_OTHER_ACCOUNT }
        assertThrows(IllegalStateException::class.java) {
            runBlocking { repository.beginFolderSelection(PendingFolderOperation("Create", emptySet(), null, TEST_SYNC_ACCOUNT)) }
        }
        assertFalse(picker().hasPending())
        assertTrue(grants.taken.isEmpty())
        accountProvider.account = TEST_SYNC_ACCOUNT
        runBlocking { repository.beginFolderSelection(PendingFolderOperation("Create", emptySet(), null, TEST_SYNC_ACCOUNT)) }
        picker().receiveResult(tree)
        accountProvider.beforeScoped = { accountProvider.account = TEST_OTHER_ACCOUNT }
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.consumePendingFolderSelection() } }
        assertTrue(picker().hasPending())
        assertTrue(repository.sets().isEmpty())
        assertEquals(0, accountProvider.mutations)
        assertEquals(0, accountProvider.unscopedRequests)
    }

    @Test fun adoptedAccountIsRetainedAndLaterSyncRejectsDifferentAccountBeforeRemoteWrites() {
        runBlocking { repository.beginFolderSelection(PendingFolderOperation("Bound folder", emptySet(), null, TEST_SYNC_ACCOUNT)) }
        picker().receiveResult(tree)
        val adopted = runBlocking { repository.consumePendingFolderSelection() }!!.set
        val saved = prefs.getString("sets", null)
        accountProvider.account = TEST_OTHER_ACCOUNT
        assertThrows(IllegalStateException::class.java) { runBlocking { recreated().sync(adopted) } }
        assertEquals(saved, prefs.getString("sets", null))
        assertEquals(TEST_SYNC_ACCOUNT, recreated().sets().single().accountId)
        assertEquals(0, accountProvider.mutations)
        assertEquals(mapOf(tree to 3), grants.held)
        assertTrue(grants.released.isEmpty())
    }

    @Test fun legacyPendingIntentCannotAdoptCurrentAccountAndRemainsCancelable() {
        val legacy = JSONObject().put("operation", "create").put("name", "Legacy")
            .put("groups", JSONArray())
        assertTrue(prefs.edit().putString("pending_folder_picker", legacy.toString()).commit())
        picker().receiveResult(tree)
        val failure = assertThrows(IllegalStateException::class.java) {
            runBlocking { repository.resumePendingFolderSelection() }
        }
        assertTrue(failure.message.orEmpty().contains("Cancel folder selection"))
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.consumePendingFolderSelection() } }
        assertTrue(repository.sets().isEmpty())
        assertTrue(accountProvider.scopedAccounts.isEmpty())
        cancel()
        assertFalse(picker().hasPending())
        assertFalse(grants.held.containsKey(tree))
        assertEquals(listOf(tree to 3), grants.released)
    }

    @Test fun explicitLegacyConfirmationChangesOnlyItsAccountAndPreservesAllLocalEvidence() {
        val old = JSONObject().put("id", id).put("name", "Legacy folder").put("tree_uri", tree.toString())
            .put("group_ids", JSONArray().put("retained-group")).put("last_sync_ms", 123L)
        val sibling = JSONObject(old.toString()).put("id", "b".repeat(32)).put("tree_uri", other.toString())
        assertTrue(prefs.edit().putString("sets", JSONArray().put(old).put(sibling).toString())
            .putString("manifest.$id", "retained-manifest-bytes").putString("retained_backups", "retained-backup-bytes")
            .putString("replacement", "retained-recovery-bytes").commit())
        grants.held[tree] = 3; grants.held[other] = 1
        val expected = repository.sets().first()
        val before = prefs.all.filterKeys { it != "sets" }
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.sync(expected) } }
        assertTrue(accountProvider.scopedAccounts.isEmpty())
        val beforeConfirmation = prefs.all.filterKeys { it != "sets" }
        runBlocking { repository.confirmAccount(expected, TEST_SYNC_ACCOUNT) }
        assertEquals(beforeConfirmation, prefs.all.filterKeys { it != "sets" })
        assertEquals(before, beforeConfirmation.filterKeys { it != "last_error" })
        val updated = repository.sets()
        assertEquals(expected.copy(accountId = TEST_SYNC_ACCOUNT), updated.first())
        assertEquals(null, updated.last().accountId)
        assertEquals(mapOf(tree to 3, other to 1), grants.held)
        assertTrue(grants.taken.isEmpty()); assertTrue(grants.released.isEmpty())
        assertEquals(0, accountProvider.mutations)
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.confirmAccount(updated.first(), TEST_OTHER_ACCOUNT) } }
        assertEquals(TEST_SYNC_ACCOUNT, repository.sets().first().accountId)
    }

    @Test fun legacyConfirmationRejectsRootReplacementAndAccountTurnoverWithoutChangingTheSet() {
        val old = JSONObject().put("id", id).put("name", "Legacy").put("tree_uri", tree.toString())
            .put("group_ids", JSONArray()).put("last_sync_ms", 0)
        assertTrue(prefs.edit().putString("sets", JSONArray().put(old).toString()).commit())
        val expected = repository.sets().single()
        val changed = JSONObject(old.toString()).put("tree_uri", other.toString())
        assertTrue(prefs.edit().putString("sets", JSONArray().put(changed).toString()).commit())
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.confirmAccount(expected, TEST_SYNC_ACCOUNT) } }
        assertTrue(accountProvider.scopedAccounts.isEmpty())
        assertEquals(other.toString(), repository.sets().single().treeUri)
        assertTrue(prefs.edit().putString("sets", JSONArray().put(old).toString()).commit())
        accountProvider.beforeScoped = { accountProvider.account = TEST_OTHER_ACCOUNT }
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.confirmAccount(expected, TEST_SYNC_ACCOUNT) } }
        assertEquals(expected, repository.sets().single())
        assertEquals(0, accountProvider.mutations)
        accountProvider.account = TEST_SYNC_ACCOUNT
        val alreadyBound = JSONObject(old.toString()).put("account_id", TEST_OTHER_ACCOUNT)
        assertTrue(prefs.edit().putString("sets", JSONArray().put(alreadyBound).toString()).commit())
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.confirmAccount(expected, TEST_SYNC_ACCOUNT) } }
        assertEquals(TEST_OTHER_ACCOUNT, repository.sets().single().accountId)
    }

    @Test fun canceledPreparationCleansOnlyItsExactJournalEvenAfterAnIdenticalNewAttempt() {
        val create = PendingFolderOperation("Same draft", emptySet(), null, TEST_SYNC_ACCOUNT)
        // Cancel can arrive before an IO prepare has persisted its intent.
        runBlocking { repository.cancelPreparedFolderSelection("owner:1") }
        runBlocking { repository.beginFolderSelection(create, "owner:1") }
        assertTrue(picker().ownsPreparation("owner:1"))
        runBlocking { recreated().cancelPreparedFolderSelection("owner:1") }
        assertFalse(picker().hasPending())
        assertTrue(grants.taken.isEmpty()); assertTrue(grants.released.isEmpty())

        runBlocking { repository.beginFolderSelection(create, "owner:2") }
        picker().receiveResult(tree)
        runBlocking { repository.resumePendingFolderSelection() }
        val newer = prefs.getString("pending_folder_picker", null)
        accountProvider.account = null
        val requestsBeforeCancel = accountProvider.scopedAccounts.toList()
        runBlocking { recreated().cancelPreparedFolderSelection("owner:1") }
        assertEquals(newer, prefs.getString("pending_folder_picker", null))
        assertEquals(3, grants.held[tree]); assertTrue(grants.released.isEmpty())
        runBlocking { recreated().cancelPreparedFolderSelection("owner:2") }
        assertFalse(picker().hasPending())
        assertEquals(listOf(tree to 3), grants.released)
        assertEquals(requestsBeforeCancel, accountProvider.scopedAccounts)
        assertTrue(repository.sets().isEmpty())

        val legacy = create.json().toString() // No preparation ID in a historical intent.
        assertTrue(prefs.edit().putString("pending_folder_picker", legacy).commit())
        runBlocking { recreated().cancelPreparedFolderSelection("owner:2") }
        assertEquals(legacy, prefs.getString("pending_folder_picker", null))
        cancel()
        assertFalse(picker().hasPending())
    }

    @Test fun olderProviderCannotSilentlyDowngradeAccountBoundFolderSelection() {
        accountProvider.supportsScoped = false
        val failure = assertThrows(IllegalStateException::class.java) {
            runBlocking { repository.beginFolderSelection(PendingFolderOperation("Create", emptySet(), null, TEST_SYNC_ACCOUNT)) }
        }
        assertTrue(failure.message.orEmpty().contains("Update Centeral"))
        assertFalse(picker().hasPending())
        assertTrue(grants.taken.isEmpty())
        assertEquals(0, accountProvider.unscopedRequests)
        assertEquals(0, accountProvider.mutations)
    }

}

private class FailPickerWrite(private val delegate: SharedPreferences) : SharedPreferences by delegate {
    var failWhen: ((String?) -> Boolean)? = null
    var failErrorClear = false
    override fun edit(): SharedPreferences.Editor {
        val editor = delegate.edit()
        var pickerChanged = false
        var pickerValue: String? = null
        var errorCleared = false
        return object : SharedPreferences.Editor by editor {
            override fun putString(key: String?, value: String?): SharedPreferences.Editor {
                if (key == "pending_folder_picker") { pickerChanged = true; pickerValue = value }
                editor.putString(key, value)
                return this
            }
            override fun remove(key: String?): SharedPreferences.Editor {
                if (key == PICKER_ERROR_KEY) errorCleared = true
                if (key == "pending_folder_picker") { pickerChanged = true; pickerValue = null }
                editor.remove(key)
                return this
            }
            override fun commit(): Boolean {
                val failPicker = pickerChanged && failWhen?.invoke(pickerValue) == true
                if (!failPicker && !(errorCleared && failErrorClear)) return editor.commit()
                if (failPicker) failWhen = null
                if (errorCleared) failErrorClear = false
                editor.apply() // Model the cache mutation before a failed disk write.
                return false
            }
        }
    }
}


internal const val TEST_SYNC_ACCOUNT = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
internal const val TEST_SYNC_PROVIDER_GENERATION = "fixture-sync-provider-v1"
internal const val TEST_OTHER_ACCOUNT = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"

internal fun installAccountTestProvider(context: Context): AccountTestProvider = AccountTestProvider().also { provider ->
    provider.attachInfo(context, android.content.pm.ProviderInfo().apply {
        authority = ProviderAccess.AUTHORITY; exported = true
    })
    org.robolectric.shadows.ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, provider)
}

/** Real ContentResolver call boundary; native mutex/cancellation is tested in the bridge crate. */
internal class AccountTestProvider : android.content.ContentProvider() {
    var account: String? = TEST_SYNC_ACCOUNT
    var supportsScoped = true
    var beforeScoped: (() -> Unit)? = null
    val scopedAccounts = mutableListOf<String>()
    var unscopedRequests = 0
    private val mutationCalls = mutableListOf<Throwable>()
    val mutations: Int get() = synchronized(mutationCalls) { mutationCalls.size }
    fun mutationDiagnostics(): String = synchronized(mutationCalls) {
        mutationCalls.joinToString("\n") { it.stackTraceToString() }
    }
    var groups = JSONArray()
    @Volatile var beforeRead: (String) -> Unit = {}
    @Volatile var availableResources = JSONArray()
    @Volatile var canWrite = true
    var groupReads = 0
    override fun onCreate() = true
    override fun getType(uri: Uri): String? = null
    override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
        selectionArgs: Array<out String>?, sortOrder: String?): android.database.Cursor? = null
    override fun insert(uri: Uri, values: android.content.ContentValues?): Uri? = null
    override fun update(uri: Uri, values: android.content.ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0
    override fun call(method: String, arg: String?, extras: android.os.Bundle?): android.os.Bundle {
        check(extras?.getString("app_id") == CenteralClient.APP_ID)
        val operation = JSONObject(extras!!.getString("request")!!).getString("operation")
        if (method == "request_for_account" || method == "request_for_owner") {
            require(supportsScoped) { "unknown Centeral IPC method" }
            if (method == "request_for_account") check(operation == "get_identity")
            val expected = checkNotNull(extras.getString("expected_account"))
            scopedAccounts += expected
            val before = beforeScoped; beforeScoped = null; before?.invoke()
            if (account == null || expected != account) return response(JSONObject().put("result", "error")
                .put("data", JSONObject().put("code", "account_changed")
                    .put("message", "The Centeral account changed. Return to the intended account and retry.")))
            if (method == "request_for_owner" && extras.getString("expected_provider_generation") != TEST_SYNC_PROVIDER_GENERATION) {
                return response(JSONObject().put("result", "error").put("data", JSONObject()
                    .put("code", "provider_changed").put("message", "The Provider session changed. Retry this sync operation.")))
            }
        } else {
            check(method == "request" && operation == "get_identity")
            unscopedRequests++
        }
        val current = account ?: error("Centeral is not signed in")
        val data: Any = when (operation) {
            "get_identity" -> JSONObject().put("public_key", current)
            "register_app", "register_resource" -> {
                synchronized(mutationCalls) {
                    mutationCalls += Throwable("$operation via $method on ${Thread.currentThread().name}")
                }
                JSONObject.NULL
            }
            "list_groups" -> { beforeRead(operation); groupReads++; groups }
            "list_resources" -> { beforeRead(operation); availableResources }
            "get_resource_access" -> syncFixtureAccess(JSONObject(extras.getString("request")!!), availableResources, canWrite)
            "log_read" -> JSONArray()
            else -> error("Unexpected account test operation: $operation")
        }
        return response(JSONObject().put("result", when (operation) {
            "get_identity" -> "identity"
            "get_resource_access" -> "resource_access"
            else -> "ok"
        })
            .put("data", data).put("provider_generation", TEST_SYNC_PROVIDER_GENERATION))
    }
    private fun response(value: JSONObject) = android.os.Bundle().apply { putString("response", value.toString()) }
}
