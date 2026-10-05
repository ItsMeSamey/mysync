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
    private val id = "0123456789abcdef0123456789abcdef"
    private val tree = DocumentsContract.buildTreeDocumentUri("test.documents", "chosen-tree")

    @Before fun prepare() {
        prefs = RuntimeEnvironment.getApplication().getSharedPreferences("sync", Context.MODE_PRIVATE)
        prefs.edit().clear().commit()
    }

    @Test fun serializedAttachSurvivesRecreationWithExactIdentityNameAndGroups() {
        val operation = PendingFolderOperation("Display name", setOf("group-b", "group-a"), AvailableSet(id, "Remote name"))
        PendingFolderPicker(prefs).begin(operation)
        val restored = PendingFolderPicker(prefs)
        var grantCalls = 0
        restored.recordResult(tree) { assertEquals(tree, it); grantCalls++ }
        val selection = PendingFolderPicker(prefs).selection()!!
        assertEquals(operation, selection.operation)
        assertEquals(tree, selection.tree)
        assertEquals(1, grantCalls)
    }

    @Test fun serializedCreateRemainsCreateAfterRecreation() {
        val operation = PendingFolderOperation("New space", setOf("group-a"), null)
        PendingFolderPicker(prefs).begin(operation)
        PendingFolderPicker(prefs).recordResult(tree) { }
        assertEquals(operation, PendingFolderPicker(prefs).selection()!!.operation)
        assertNull(PendingFolderPicker(prefs).selection()!!.operation.attach)
    }

    @Test fun missingIntentRefusesResultBeforeTakingPermission() {
        var grantCalls = 0
        assertThrows(IllegalStateException::class.java) {
            PendingFolderPicker(prefs).recordResult(tree) { grantCalls++ }
        }
        assertEquals(0, grantCalls)
        assertFalse(PendingFolderPicker(prefs).hasPending())
    }

    @Test fun missingAttachIdentityCannotBecomeCreate() {
        val json = PendingFolderOperation("Remote", emptySet(), AvailableSet(id, "Remote")).json()
        json.remove("id")
        prefs.edit().putString("pending_folder_picker", json.toString()).commit()
        var grantCalls = 0
        assertThrows(Exception::class.java) { PendingFolderPicker(prefs).recordResult(tree) { grantCalls++ } }
        assertEquals(0, grantCalls)
    }

    @Test fun invalidResultAuthorityIsRejectedBeforePermissionAndConfigurationChanges() {
        val picker = PendingFolderPicker(prefs)
        picker.begin(PendingFolderOperation("New", emptySet(), null))
        var grantCalls = 0
        assertThrows(IllegalArgumentException::class.java) {
            picker.recordResult(Uri.parse("content:///tree/chosen")) { grantCalls++ }
        }
        assertEquals(0, grantCalls)
        assertNull(picker.selection())
        assertFalse(prefs.contains("sets"))
    }

    @Test fun grantIsTakenBeforeDurableResultAndFailureLeavesOnlyOriginalIntent() {
        val picker = PendingFolderPicker(prefs)
        picker.begin(PendingFolderOperation("New", emptySet(), null))
        assertThrows(SecurityException::class.java) {
            picker.recordResult(tree) {
                assertFalse(JSONObject(prefs.getString("pending_folder_picker", null)!!).has("uri"))
                throw SecurityException("provider revoked result")
            }
        }
        assertTrue(picker.hasPending())
        assertNull(PendingFolderPicker(prefs).selection())
        assertFalse(prefs.contains("sets"))
    }

    @Test fun normalCancellationClearsOnlyPendingIntent() {
        prefs.edit().putString("sets", "existing configuration").commit()
        val picker = PendingFolderPicker(prefs)
        picker.begin(PendingFolderOperation("Remote", emptySet(), AvailableSet(id, "Remote")))
        picker.recordResult(null) { fail("cancel must not take a grant") }
        assertFalse(picker.hasPending())
        assertEquals("existing configuration", prefs.getString("sets", null))
    }

    @Test fun explicitClearUnblocksAbandonedOrMalformedIntentWithoutChangingSavedSets() {
        prefs.edit().putString("sets", "existing configuration").putString("pending_folder_picker", "malformed").commit()
        val picker = PendingFolderPicker(prefs)
        picker.clear()
        picker.begin(PendingFolderOperation("New", emptySet(), null))
        assertNull(picker.selection())
        assertEquals("existing configuration", prefs.getString("sets", null))
    }

    @Test fun existingPendingAttachCannotBeOverwrittenByNewCreate() {
        val picker = PendingFolderPicker(prefs)
        val attach = PendingFolderOperation("Remote", setOf("group-a"), AvailableSet(id, "Remote"))
        picker.begin(attach)
        assertThrows(IllegalStateException::class.java) { picker.begin(PendingFolderOperation("New", emptySet(), null)) }
        picker.recordResult(tree) { }
        assertEquals(attach, picker.selection()!!.operation)
    }

    @Test fun restoredResultWithMalformedUriFailsClosed() {
        val json = PendingFolderOperation("New", emptySet(), null).json().put("uri", "file:///tmp/unsafe")
        prefs.edit().putString("pending_folder_picker", json.toString()).commit()
        assertThrows(IllegalArgumentException::class.java) { PendingFolderPicker(prefs).selection() }
        assertFalse(prefs.contains("sets"))
    }

    @Test fun failedResultAndClearCommitsRestoreExactIntentAfterCacheMutation() {
        val failing = FailOneStringCommit(prefs)
        val operation = PendingFolderOperation("Remote", setOf("group-a"), AvailableSet(id, "Remote"))
        val picker = PendingFolderPicker(failing)
        picker.begin(operation)
        val original = prefs.getString("pending_folder_picker", null)
        var grants = 0
        failing.failNext = true
        assertThrows(IllegalStateException::class.java) { picker.recordResult(tree) { grants++ } }
        assertEquals(1, grants)
        assertEquals(original, prefs.getString("pending_folder_picker", null))
        assertNull(PendingFolderPicker(prefs).selection())
        failing.failNext = true
        assertThrows(IllegalStateException::class.java) { picker.clear() }
        assertEquals(original, prefs.getString("pending_folder_picker", null))
        assertFalse(prefs.contains("sets"))
        picker.recordResult(tree) { grants++ }
        assertEquals(operation, PendingFolderPicker(prefs).selection()!!.operation)
    }

    @Test fun failedBeginCommitCannotLeaveGuessedOperationInCache() {
        val failing = FailOneStringCommit(prefs).apply { failNext = true }
        val picker = PendingFolderPicker(failing)
        assertThrows(IllegalStateException::class.java) {
            picker.begin(PendingFolderOperation("Remote", emptySet(), AvailableSet(id, "Remote")))
        }
        assertFalse(picker.hasPending())
        assertThrows(IllegalStateException::class.java) { picker.recordResult(tree) { fail("no intent means no grant") } }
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
