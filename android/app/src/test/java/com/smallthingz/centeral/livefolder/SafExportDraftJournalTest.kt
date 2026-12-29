package com.smallthingz.centeral.livefolder

import android.content.ContextWrapper
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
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
@Config(manifest=Config.NONE,sdk=[33],
    shadows=[DirectoryChannelShadowLinux::class,DirectoryChannelShadowBlockGuardOs::class])
class SafExportDraftJournalTest {
    private val owner=SafExportOwner("a".repeat(64),3,"b".repeat(64),SHARED_FOLDERS_APP,"c".repeat(64),"d".repeat(32))
    private fun fixture(test: (SafExportDraftJournal,File,android.content.Context)->Unit) {
        val directory=Files.createTempDirectory("owned-folder-draft").toFile()
        val context=object: ContextWrapper(RuntimeEnvironment.getApplication()) {override fun getNoBackupFilesDir()=directory}
        try {test(SafExportDraftJournal(context,owner),directory,context)} finally {check(directory.deleteRecursively())}
    }
    @Test fun originalPickerAndResourceIntentAreActuallyDurableBeforeDispatch()=fixture {journal,root,_->
        journal.initialize("e".repeat(32),"f".repeat(32))
        journal.record("picker_launch_entered")
        val file=File(root,"shared-folders-drafts-v1/${owner.nonce}/receipt.json")
        assertEquals("picker_launch_entered",JSONObject(file.readText()).getString("phase"))
        journal.record("tree_result_entered") {it.put("tree","content://owned.example/tree/root").put("offered_flags",65)}
        journal.record("resource_registration_entered")
        val actual=JSONObject(file.readText())
        assertEquals(owner.nonce,actual.getJSONObject("owner").getString("nonce"))
        assertEquals("resource_registration_entered",actual.getString("phase"))
        assertEquals("content://owned.example/tree/root",actual.getString("tree"))
        assertTrue(actual.isNull("resource"))
    }
    @Test fun retainedTreeNeverInventsPickerResultOrWriteAuthority()=fixture {journal,root,_->
        val id="e".repeat(32)
        val selected=LegacySharedFolderMigration.Candidate("1".repeat(32),"content://owned.example/tree/root","Root�",true,true,true,"Root\n")
        journal.initialize(id,"f".repeat(32),selected)
        val file=File(root,"shared-folders-drafts-v1/${owner.nonce}/receipt.json")
        val initial=JSONObject(file.readText())
        assertEquals("legacy_tree_ready",initial.getString("phase"))
        assertEquals(id,initial.getString("id"))
        assertEquals(selected.id,initial.getJSONObject("legacy_origin").getString("id"))
        assertNotEquals(id,selected.id)
        assertEquals(selected.tree,initial.getString("tree"))
        assertTrue(initial.getJSONObject("legacy_origin").getBoolean("previously_writable"))
        assertTrue(initial.getJSONObject("legacy_origin").getBoolean("retained_write"))
        assertEquals(selected.originalLabel,initial.getJSONObject("legacy_origin").getString("original_label"))
        assertEquals(selected.label,initial.getJSONObject("legacy_origin").getString("label"))
        assertFalse(initial.has("offered_flags"))
        journal.record("legacy_tree_result_entered")
        // Stop intent remains durable even at the crash cut before cleanup.
        journal.record("legacy_tree_result_entered") {it.put("legacy_user_stopped",true)}
        val interrupted=JSONObject(file.readText())
        assertEquals("legacy_tree_result_entered",interrupted.getString("phase"))
        assertTrue(interrupted.getBoolean("legacy_user_stopped"))
        journal.record("fully_settled")
        val final=JSONObject(file.readText())
        assertTrue(final.getBoolean("legacy_user_stopped"))
        assertFalse(final.has("offered_flags"))
        assertEquals(selected.tree,final.getString("tree"))
    }
    @Test fun actualFailedWritePoisonsOriginalDraftWithoutReadbackReset()=fixture {journal,root,_->
        journal.initialize("e".repeat(32),"f".repeat(32))
        val directory=File(root,"shared-folders-drafts-v1/${owner.nonce}")
        val blocker=File(directory,"receipt.next");assertTrue(blocker.mkdir())
        assertTrue(runCatching {journal.record("read_grant_take_entered")}.isFailure)
        assertFalse(journal.healthy());assertTrue(journal.snapshot()!!.getBoolean("receipt_uncertain"))
        assertEquals("picker_ready",JSONObject(File(directory,"receipt.json").readText()).getString("phase"))
        assertTrue(blocker.delete())
        assertTrue(runCatching {journal.record("retry_not_selected")}.isFailure)
    }
    @Test fun duplicateOriginalNonceCannotOverwriteExistingPickerOrResourceHistory()=fixture {journal,root,context->
        journal.initialize("e".repeat(32),"f".repeat(32));journal.record("resource_registration_entered")
        val file=File(root,"shared-folders-drafts-v1/${owner.nonce}/receipt.json");val old=file.readBytes()
        assertTrue(runCatching {SafExportDraftJournal(context,owner).initialize("1".repeat(32),"2".repeat(32))}.isFailure)
        assertArrayEquals(old,file.readBytes())
    }
    @Test fun audienceKeepsActualRolesAndRejectsResourceRetarget() {
        val resource=SafExportResource(SHARED_FOLDERS_APP,"shared-folder-${owner.nonce}","e".repeat(64))
        val identity=JSONObject().put("account",owner.account).put("resource",JSONObject().put("app_id",resource.appId).put("resource_id",resource.resourceId)).put("public_key",resource.publicKey)
        val key=identity.getJSONObject("resource")
        val group=JSONObject().put("id","group-1").put("name","Reviewed group").put("created_at",1)
            .put("resources",org.json.JSONArray().put(key))
            .put("members",org.json.JSONArray().put(JSONObject().put("public_key",owner.account).put("role","admin"))
                .put(JSONObject().put("public_key","f".repeat(64)).put("role","member")))
        val value=JSONObject().put("account",owner.account).put("resource",key).put("public_key",resource.publicKey)
            .put("linked_devices",org.json.JSONArray()).put("groups",org.json.JSONArray().put(group))
            .put("connected_accounts",org.json.JSONArray().put("f".repeat(64)))
            .put("accounts",org.json.JSONArray().put(JSONObject().put("account",owner.account).put("display_name",JSONObject.NULL)
                .put("status",JSONObject.NULL).put("is_local",true)).put(JSONObject().put("account","f".repeat(64))
                .put("display_name","Reviewed person").put("status","connected").put("is_local",false)))
            .put("policy",JSONObject.NULL).put("policy_current",false).put("policy_prospective",false)
        val actual=FolderExportAudience.parse(identity,value)
        assertEquals("member",actual.resourceGroups.single().members.last().role)
        assertFalse(actual.remoteDeviceInventoryComplete)
        assertEquals("Reviewed person",actual.accounts.single { !it.isLocal }.displayName)
        assertFalse(actual.policyCurrent)
        value.put("public_key","0".repeat(64))
        assertTrue(runCatching {FolderExportAudience.parse(identity,value)}.isFailure)
    }
}
