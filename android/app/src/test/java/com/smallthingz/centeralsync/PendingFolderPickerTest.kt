package com.smallthingz.centeralsync

import android.content.Context
import android.content.SharedPreferences
import android.net.Uri
import android.provider.DocumentsContract
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class PendingFolderPickerTest {
    private lateinit var prefs: SharedPreferences
    private lateinit var grants: PickerGrants
    private val id = "0123456789abcdef0123456789abcdef"
    private val tree = DocumentsContract.buildTreeDocumentUri("test.documents", "chosen-tree")

    @Before fun prepare() {
        prefs = RuntimeEnvironment.getApplication().getSharedPreferences("sync", Context.MODE_PRIVATE)
        prefs.edit().clear().commit()
        grants = PickerGrants()
    }

    @Test fun pendingStatusDoesNotWaitForGrantAcquisition() {
        val picker = PendingFolderPicker(prefs)
        val operation = PendingFolderOperation(
            "Display name", setOf("group-b", "group-a"),
            AvailableSet(id, "Remote name", accountId = TEST_SYNC_ACCOUNT),
            accountId = TEST_SYNC_ACCOUNT,
        )
        val preparationId = "pending-status-under-grant-lock"
        assertFalse(picker.hasPending())
        picker.begin(operation, preparationId)
        val acquiring = java.util.concurrent.CountDownLatch(1)
        val allowGrant = java.util.concurrent.CountDownLatch(1)
        val workers = java.util.concurrent.Executors.newFixedThreadPool(2)
        grants.beforeTake = { uri, modes ->
            assertTrue(Thread.holdsLock(folderGrantLock))
            assertEquals(tree, uri)
            assertEquals(3, modes)
            acquiring.countDown()
            check(allowGrant.await(15, java.util.concurrent.TimeUnit.SECONDS)) {
                "Grant acquisition was not released"
            }
        }
        try {
            val acquisition = workers.submit { picker.recordResult(tree, grants) }
            assertTrue("Grant acquisition must hold the lock", acquiring.await(5, java.util.concurrent.TimeUnit.SECONDS))
            val savedBeforeStatus = prefs.getString("pending_folder_picker", null)!!
            val saved = JSONObject(savedBeforeStatus)
            assertEquals("acquiring", saved.getJSONObject("grant_journal").getString("state"))
            assertEquals(preparationId, saved.getString("preparation_id"))
            assertEquals(operation, PendingFolderOperation.parse(saved))
            assertEquals(tree.toString(), saved.getString("uri"))

            val status = workers.submit<Boolean> { PendingFolderPicker(prefs).hasPending() }
            assertTrue("Pending status must complete before grant acquisition is released",
                status.get(5, java.util.concurrent.TimeUnit.SECONDS))
            assertFalse("The grant acquisition must still be blocked", acquisition.isDone)
            assertEquals(savedBeforeStatus, prefs.getString("pending_folder_picker", null))

            allowGrant.countDown()
            acquisition.get(5, java.util.concurrent.TimeUnit.SECONDS)
            val selected = picker.selection(grants)!!
            assertEquals(operation, selected.operation)
            assertEquals(tree, selected.tree)
            assertTrue(picker.ownsPreparation(preparationId))
            assertEquals(listOf(tree to 3), grants.taken)
            picker.requestCancel()
            picker.cancel(grants) { false }
            assertFalse(picker.hasPending())
            assertEquals(listOf(tree to 3), grants.released)
            assertTrue(grants.held.isEmpty())
        } finally {
            allowGrant.countDown()
            workers.shutdownNow()
            assertTrue("All owned workers must terminate",
                workers.awaitTermination(5, java.util.concurrent.TimeUnit.SECONDS))
        }
    }

    @Test fun serializedAttachSurvivesRecreationWithExactIdentityNameAndGroups() {
        val operation = PendingFolderOperation("Display name", setOf("group-b", "group-a"), AvailableSet(id, "Remote name", accountId = TEST_SYNC_ACCOUNT), accountId = TEST_SYNC_ACCOUNT)
        PendingFolderPicker(prefs).begin(operation)
        val restored = PendingFolderPicker(prefs)
        grants.beforeTake = { uri, _ -> assertEquals(tree, uri) }
        restored.recordResult(tree, grants)
        val selection = PendingFolderPicker(prefs).selection(grants)!!
        assertEquals(operation, selection.operation)
        assertEquals(TEST_SYNC_ACCOUNT, selection.operation.accountId)
        assertEquals(tree, selection.tree)
        assertEquals(1, grants.taken.size)
    }

    @Test fun serializedCreateRemainsCreateAfterRecreation() {
        val operation = PendingFolderOperation("New space", setOf("group-a"), null, accountId = TEST_SYNC_ACCOUNT)
        PendingFolderPicker(prefs).begin(operation)
        PendingFolderPicker(prefs).recordResult(tree, grants)
        assertEquals(operation, PendingFolderPicker(prefs).selection(grants)!!.operation)
        assertNull(PendingFolderPicker(prefs).selection(grants)!!.operation.attach)
    }

    @Test fun freshPickerAccessIsJournaledAndPersistedBeforeRootValidation() {
        val operation = PendingFolderOperation("Receive", emptySet(),
            AvailableSet(id, "Remote", TEST_SYNC_ACCOUNT), TEST_SYNC_ACCOUNT, SyncMode.ReceiveOnly)
        val events = mutableListOf<String>()
        val validate: (Uri) -> Unit = { uri ->
            events += "validate"
            assertTrue(Thread.holdsLock(folderGrantLock))
            assertEquals(tree, uri)
            check(grants.held[uri] == 3) { "Saved folder access is missing" }
        }
        val picker = PendingFolderPicker(prefs, validateRoot = validate, prepareRoot = { events += "prepare" })
        picker.begin(operation)
        picker.receiveResult(tree)
        assertTrue(grants.held.isEmpty())
        grants.beforeTake = { _, _ ->
            events += "take"
            val journal = JSONObject(prefs.getString("pending_folder_picker", null)!!).getJSONObject("grant_journal")
            assertEquals("acquiring", journal.getString("state"))
            assertEquals(0, journal.getJSONArray("before").length())
            assertEquals(listOf("prepare", "take"), events)
        }
        picker.recordResult(tree, grants)
        assertEquals(listOf("prepare", "take", "validate"), events)
        assertEquals("ready", JSONObject(prefs.getString("pending_folder_picker", null)!!)
            .getJSONObject("grant_journal").getString("state"))
        val restored = PendingFolderPicker(prefs, validateRoot = validate)
        assertEquals(FolderSelection(operation, tree), restored.selection(grants))
        assertEquals(listOf(tree to 3), grants.taken)
        grants.held.clear() // A restored ready journal cannot substitute for current access.
        assertThrows(IllegalStateException::class.java) { restored.selection(grants) }
        assertEquals(listOf(tree to 3), grants.taken)
        restored.requestCancel()
        restored.cancel(grants) { false }
        assertTrue(grants.released.isEmpty())
        assertFalse(restored.hasPending())
        assertFalse(prefs.contains("sets"))
    }

    @Test fun rootRefusalRetainsAcquisitionProofAndCancelReleasesOnlyNewModes() {
        for (previousModes in listOf(0, 1, 3)) {
            assertTrue(prefs.edit().clear().putString("sets", "existing configuration").commit())
            val access = PickerGrants()
            if (previousModes != 0) access.held[tree] = previousModes
            val unrelated = DocumentsContract.buildTreeDocumentUri("test.documents", "other-tree")
            access.held[unrelated] = 3
            val before = access.held.toMap()
            val refusal = IllegalStateException("Provider cannot prove separate roots")
            var validations = 0
            val validate: (Uri) -> Unit = { uri ->
                validations++
                assertEquals(3, access.held[uri])
                assertEquals("acquiring", JSONObject(prefs.getString("pending_folder_picker", null)!!)
                    .getJSONObject("grant_journal").getString("state"))
                throw refusal
            }
            val picker = PendingFolderPicker(prefs, validateRoot = validate)
            picker.begin(PendingFolderOperation("New", emptySet(), null, TEST_SYNC_ACCOUNT))
            assertSame(refusal, assertThrows(IllegalStateException::class.java) { picker.recordResult(tree, access) })
            val retained = prefs.getString("pending_folder_picker", null)
            val restored = PendingFolderPicker(prefs, validateRoot = validate)
            assertSame(refusal, assertThrows(IllegalStateException::class.java) { restored.selection(access) })
            assertEquals(retained, prefs.getString("pending_folder_picker", null))
            assertEquals(2, validations)
            assertEquals(if (previousModes == 3) emptyList<Pair<Uri, Int>>() else listOf(tree to 3), access.taken)
            restored.requestCancel()
            assertNull(restored.selection(access))
            assertEquals(2, validations)
            if (previousModes != 3) {
                access.beforeRelease = { _, _ -> throw SecurityException("Release unavailable") }
                assertThrows(SecurityException::class.java) { restored.cancel(access) { false } }
                assertTrue(restored.hasPending())
                assertEquals("cancelled", JSONObject(prefs.getString("pending_folder_picker", null)!!)
                    .getJSONObject("grant_journal").getString("state"))
                access.beforeRelease = null
            }
            restored.cancel(access) { false }
            assertEquals(before, access.held)
            assertEquals(if (previousModes == 3) emptyList<Pair<Uri, Int>>() else listOf(tree to (3 and previousModes.inv())), access.released)
            assertFalse(restored.hasPending())
            assertEquals("existing configuration", prefs.getString("sets", null))
        }
    }

    @Test fun legacySelectionStillValidatesWithoutAcquiringOrInventingGrantOwnership() {
        val operation = PendingFolderOperation("Legacy", emptySet(), null, TEST_SYNC_ACCOUNT)
        val saved = operation.json().put("uri", tree.toString()).toString()
        assertTrue(prefs.edit().putString("pending_folder_picker", saved).commit())
        var validations = 0
        val picker = PendingFolderPicker(prefs, validateRoot = { uri ->
            validations++
            check(grants.held[uri] == 3) { "Saved folder access is missing" }
        })
        assertThrows(IllegalStateException::class.java) { picker.selection(grants) }
        assertEquals(saved, prefs.getString("pending_folder_picker", null))
        grants.held[tree] = 3
        assertEquals(FolderSelection(operation, tree), picker.selection(grants))
        assertEquals(2, validations)
        assertTrue(grants.taken.isEmpty())
        picker.cancel(grants) { false }
        assertEquals(mapOf(tree to 3), grants.held)
        assertTrue(grants.released.isEmpty())
        assertFalse(picker.hasPending())
    }

    @Test fun missingIntentRefusesResultBeforeTakingPermission() {
        assertThrows(IllegalStateException::class.java) {
            PendingFolderPicker(prefs).recordResult(tree, grants)
        }
        assertTrue(grants.taken.isEmpty())
        assertFalse(PendingFolderPicker(prefs).hasPending())
    }

    @Test fun missingAttachIdentityCannotBecomeCreate() {
        val json = PendingFolderOperation("Remote", emptySet(), AvailableSet(id, "Remote", accountId = TEST_SYNC_ACCOUNT), accountId = TEST_SYNC_ACCOUNT).json()
        json.remove("id")
        prefs.edit().putString("pending_folder_picker", json.toString()).commit()
        assertThrows(Exception::class.java) { PendingFolderPicker(prefs).recordResult(tree, grants) }
        assertTrue(grants.taken.isEmpty())
    }

    @Test fun invalidResultAuthorityIsRejectedBeforePermissionAndConfigurationChanges() {
        val picker = PendingFolderPicker(prefs)
        picker.begin(PendingFolderOperation("New", emptySet(), null, accountId = TEST_SYNC_ACCOUNT))
        assertThrows(IllegalArgumentException::class.java) {
            picker.recordResult(Uri.parse("content:///tree/chosen"), grants)
        }
        assertTrue(grants.taken.isEmpty())
        assertNull(picker.selection(grants))
        assertFalse(prefs.contains("sets"))
    }

    @Test fun reservationIsDurableBeforeTakingGrantAndFailureRetainsItsIdentity() {
        var validations = 0
        val picker = PendingFolderPicker(prefs, validateRoot = { validations++ })
        picker.begin(PendingFolderOperation("New", emptySet(), null, accountId = TEST_SYNC_ACCOUNT))
        grants.beforeTake = { _, _ ->
            val saved = JSONObject(prefs.getString("pending_folder_picker", null)!!)
            assertEquals(tree.toString(), saved.getString("uri"))
            assertEquals("acquiring", saved.getJSONObject("grant_journal").getString("state"))
            throw SecurityException("provider revoked result")
        }
        assertThrows(SecurityException::class.java) { picker.recordResult(tree, grants) }
        assertEquals(0, validations)
        assertTrue(picker.hasPending())
        assertThrows(IllegalStateException::class.java) { picker.selection(grants) }
        assertEquals(0, validations)
        picker.cancel(grants) { false }
        assertTrue(grants.released.isEmpty())
        assertFalse(picker.hasPending())
        assertFalse(prefs.contains("sets"))
    }

    @Test fun normalCancellationClearsOnlyPendingIntent() {
        prefs.edit().putString("sets", "existing configuration").commit()
        val picker = PendingFolderPicker(prefs)
        picker.begin(PendingFolderOperation("Remote", emptySet(), AvailableSet(id, "Remote", accountId = TEST_SYNC_ACCOUNT), accountId = TEST_SYNC_ACCOUNT))
        picker.requestCancel()
        picker.cancel(grants) { false }
        assertTrue(grants.taken.isEmpty())
        assertFalse(picker.hasPending())
        assertEquals("existing configuration", prefs.getString("sets", null))
    }

    @Test fun malformedIntentCannotDiscardUnknownGrantOwnership() {
        prefs.edit().putString("sets", "existing configuration").putString("pending_folder_picker", "malformed").commit()
        val picker = PendingFolderPicker(prefs)
        assertThrows(Exception::class.java) { picker.requestCancel() }
        assertTrue(picker.hasPending())
        assertEquals("existing configuration", prefs.getString("sets", null))
    }

    @Test fun existingPendingAttachCannotBeOverwrittenByNewCreate() {
        val picker = PendingFolderPicker(prefs)
        val attach = PendingFolderOperation("Remote", setOf("group-a"), AvailableSet(id, "Remote", accountId = TEST_SYNC_ACCOUNT), accountId = TEST_SYNC_ACCOUNT)
        picker.begin(attach)
        assertThrows(IllegalStateException::class.java) { picker.begin(PendingFolderOperation("New", emptySet(), null, accountId = TEST_SYNC_ACCOUNT)) }
        picker.recordResult(tree, grants)
        assertEquals(attach, picker.selection(grants)!!.operation)
    }

    @Test fun restoredResultWithMalformedUriFailsClosed() {
        val json = PendingFolderOperation("New", emptySet(), null, accountId = TEST_SYNC_ACCOUNT).json().put("uri", "file:///tmp/unsafe")
        prefs.edit().putString("pending_folder_picker", json.toString()).commit()
        assertThrows(IllegalArgumentException::class.java) { PendingFolderPicker(prefs).selection(grants) }
        assertFalse(prefs.contains("sets"))
    }

    @Test fun failedReservationAndCancelCommitsRestoreExactIntentWithoutTakingGrant() {
        val failing = FailOneStringCommit(prefs)
        val operation = PendingFolderOperation("Remote", setOf("group-a"), AvailableSet(id, "Remote", accountId = TEST_SYNC_ACCOUNT), accountId = TEST_SYNC_ACCOUNT)
        val picker = PendingFolderPicker(failing)
        picker.begin(operation)
        val original = prefs.getString("pending_folder_picker", null)
        failing.failNext = true
        assertThrows(IllegalStateException::class.java) { picker.recordResult(tree, grants) }
        assertTrue(grants.taken.isEmpty())
        assertEquals(original, prefs.getString("pending_folder_picker", null))
        assertNull(PendingFolderPicker(prefs).selection(grants))
        failing.failNext = true
        assertThrows(IllegalStateException::class.java) { picker.requestCancel() }
        assertEquals(original, prefs.getString("pending_folder_picker", null))
        assertFalse(prefs.contains("sets"))
        picker.recordResult(tree, grants)
        assertEquals(operation, PendingFolderPicker(prefs).selection(grants)!!.operation)
    }

    @Test fun failedBeginCommitCannotLeaveGuessedOperationInCache() {
        val failing = FailOneStringCommit(prefs).apply { failNext = true }
        val picker = PendingFolderPicker(failing)
        assertThrows(IllegalStateException::class.java) {
            picker.begin(PendingFolderOperation("Remote", emptySet(), AvailableSet(id, "Remote", accountId = TEST_SYNC_ACCOUNT), accountId = TEST_SYNC_ACCOUNT))
        }
        assertFalse(picker.hasPending())
        assertThrows(IllegalStateException::class.java) { picker.recordResult(tree, grants) }
        assertFalse(prefs.contains("sets"))
    }
}

internal class FailOneStringCommit(private val delegate: SharedPreferences) : SharedPreferences by delegate {
    var failNext = false
    override fun edit(): SharedPreferences.Editor {
        val editor = delegate.edit()
        return object : SharedPreferences.Editor by editor {
            override fun putString(key: String?, value: String?): SharedPreferences.Editor {
                editor.putString(key, value)
                return this
            }
            override fun remove(key: String?): SharedPreferences.Editor {
                editor.remove(key)
                return this
            }
            override fun commit(): Boolean {
                if (!failNext) return editor.commit()
                failNext = false
                editor.apply() // Android can mutate its cache before disk failure.
                return false
            }
        }
    }
}

internal class PickerGrants : FolderGrantAccess {
    val held = linkedMapOf<Uri, Int>()
    val taken = mutableListOf<Pair<Uri, Int>>()
    val released = mutableListOf<Pair<Uri, Int>>()
    var beforeTake: ((Uri, Int) -> Unit)? = null
    var afterTake: (() -> Unit)? = null
    var beforeRelease: ((Uri, Int) -> Unit)? = null
    var afterRelease: (() -> Unit)? = null
    override fun persisted() = held.toList()
    override fun take(uri: Uri, modes: Int) {
        beforeTake?.invoke(uri, modes)
        taken += uri to modes
        held[uri] = (held[uri] ?: 0) or modes
        afterTake?.invoke()
    }
    override fun release(uri: Uri, modes: Int) {
        beforeRelease?.invoke(uri, modes)
        released += uri to modes
        val remaining = (held[uri] ?: 0) and modes.inv()
        if (remaining == 0) held.remove(uri) else held[uri] = remaining
        afterRelease?.invoke()
    }
}
