package com.smallthingz.centeral.livefolder

import android.content.Context
import android.system.Os
import com.smallthingz.centeral.transfer.syncPrivateDirectory
import java.io.File
import java.io.FileOutputStream
import java.nio.file.Files
import org.json.JSONObject

/** Durable intent precedes the picker result/grant, resource registration, ACL and Start effects.
 * A failed write poisons this original record; reading it back never clears uncertainty. */
internal class SafExportDraftJournal(context: Context,private val owner: SafExportOwner) {
    private val root=File(context.noBackupFilesDir,"shared-folders-drafts-v1")
    private val directory=File(root,owner.nonce)
    private var state: JSONObject?=null
    private var uncertain=false
    @Synchronized fun initialize(id: String,rootIdentity: String,legacy: LegacySharedFolderMigration.Candidate?=null) {
        check(state==null && !uncertain)
        require(id.matches(Regex("[0-9a-f]{32}")) && rootIdentity.matches(Regex("[0-9a-f]{32}")))
        if(!root.exists()) { check(root.mkdir());syncPrivateDirectory(root.parentFile!!) }
        check(root.isDirectory && !Files.isSymbolicLink(root.toPath()))
        check(!directory.exists()) { "Original folder draft already exists; no cold replay" }
        Files.createDirectory(directory.toPath());syncPrivateDirectory(root)
        val receipt=JSONObject().put("version",1).put("owner",owner.json()).put("id",id).put("root_identity",rootIdentity)
            .put("phase",if(legacy==null) "picker_ready" else "legacy_tree_ready")
            .put("tree",legacy?.tree ?: JSONObject.NULL).put("resource",JSONObject.NULL)
        if(legacy!=null) {
            require(legacy.id.matches(Regex("[0-9a-f]{32}")) && legacy.retainedRead)
            val origin=JSONObject().put("id",legacy.id).put("label",legacy.label)
                .put("previously_writable",legacy.previouslyWritable).put("retained_write",legacy.retainedWrite)
            if(legacy.originalLabel!=legacy.label)origin.put("original_label",legacy.originalLabel)
            receipt.put("legacy_origin",origin)
        }
        save(receipt)
    }
    private fun save(next: JSONObject) {
        check(!uncertain);val bytes=next.toString().toByteArray(Charsets.UTF_8);check(bytes.size<=131072)
        val file=File(directory,"receipt.next");check(!Files.isSymbolicLink(file.toPath()))
        uncertain=true
        FileOutputStream(file).use { it.write(bytes);it.fd.sync() }
        Os.rename(file.path,File(directory,"receipt.json").path);syncPrivateDirectory(directory)
        state=next;uncertain=false
    }
    @Synchronized fun record(phase: String,update: (JSONObject)->Unit={}) {
        val next=JSONObject(checkNotNull(state).toString()).put("phase",phase);update(next);save(next)
    }
    @Synchronized fun healthy()=state!=null && !uncertain
    @Synchronized fun snapshot(): JSONObject?=state?.let { JSONObject(it.toString()).put("receipt_uncertain",uncertain) }
}
