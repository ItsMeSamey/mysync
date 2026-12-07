package com.smallthingz.centeral.livefolder

import org.json.JSONObject

/** Actual Provider values retained for an explicit recipient review. Group roles are inherited;
 * choosing a folder never edits membership or manufactures a per-resource read-only role. */
internal data class FolderRecipientMember(val account: String,val role: String)
internal class FolderRecipientGroup private constructor(val id: String,val name: String,
    val revision: String,private val originalMembers: List<FolderRecipientMember>) {
    val members: List<FolderRecipientMember> get()=originalMembers.toList()
    companion object {
        fun parse(owner: SafExportOwner,j: JSONObject): FolderRecipientGroup {
            j.exact("group","revision");val group=j.getJSONObject("group")
            group.exact("id","name","members","resources","created_at")
            val id=group.text("id");require(copyId(id))
            val name=group.text("name");require(name.isNotBlank() && name.length<=255 && name.none(Char::isISOControl))
            val revision=j.text("revision");require(revision.isNotBlank() && revision.length<=256)
            val rows=group.getJSONArray("members");require(rows.length() in 1..256)
            val members=List(rows.length()) { index ->
                val row=rows.getJSONObject(index);row.exact("public_key","role")
                val account=row.text("public_key");require(account.matches(Regex("[0-9a-f]{64}")))
                val role=row.text("role");require(role in setOf("admin","member","spectator"))
                FolderRecipientMember(account,role)
            }
            require(members.map { it.account }.distinct().size==members.size)
            require(members.singleOrNull { it.account==owner.account }?.role=="admin")
            group.getJSONArray("resources");require(group.integer("created_at")>=0)
            return FolderRecipientGroup(id,name,revision,members)
        }
    }
}
internal data class FolderRegisteredResource(val resource: SafExportResource,val label: String) {
    companion object {
        fun parse(owner: SafExportOwner,j: JSONObject): FolderRegisteredResource {
            j.exact("key","display_name","kind","public_key","metadata")
            val key=j.getJSONObject("key");key.exact("app_id","resource_id")
            val resource=SafExportResource(key.text("app_id"),key.text("resource_id"),j.text("public_key"))
            require(resource.appId==owner.app && resource.resourceId=="shared-folder-${owner.nonce}")
            val label=j.text("display_name");require(label.isNotBlank() && label.toByteArray().size<=255 && label.none(Char::isISOControl))
            require(j.text("kind")=="blob_store" && j.getJSONObject("metadata").length()==0)
            return FolderRegisteredResource(resource,label)
        }
    }
}
internal class FolderRecipientReview internal constructor(val owner: SafExportOwner,
    private val actual: List<FolderRecipientGroup>) {
    val groups: List<FolderRecipientGroup> get()=actual.toList()
    fun requireOriginal(group: FolderRecipientGroup) { require(actual.any { it===group }) }
}
