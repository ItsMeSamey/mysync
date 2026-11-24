package com.smallthingz.centeral.livefolder

import com.smallthingz.centeral.network.sameJson

import org.json.JSONObject

internal data class FolderAudienceDevice(val id: String,val name: String)
internal data class FolderAudienceGroup(val id: String,val name: String,val members: List<FolderRecipientMember>)
/** Display evidence only. Native retains its nonserializable original review; this projection
 * can never be submitted as replacement authority for approval or publication. */
internal class FolderExportAudience private constructor(val account: String,val resource: SafExportResource,
    private val devices: List<FolderAudienceDevice>,private val groups: List<FolderAudienceGroup>,
    private val connected: List<String>, val accounts: List<FolderPolicyAccount>, val policy: FolderPolicyState?,
    val policyCurrent: Boolean, val policyProspective: Boolean) {
    val linkedDevices get()=devices.toList()
    val resourceGroups get()=groups.map {it.copy(members=it.members.toList())}
    val currentlyConnectedAccounts get()=connected.toList()
    val remoteDeviceInventoryComplete=false
    companion object {
        fun parse(identity: JSONObject,value: JSONObject): FolderExportAudience {
            value.exact("account","resource","public_key","linked_devices","groups","connected_accounts",
                "accounts","policy","policy_current","policy_prospective")
            val key=value.getJSONObject("resource");key.exact("app_id","resource_id")
            val resource=SafExportResource(key.text("app_id"),key.text("resource_id"),value.text("public_key"))
            require(value.text("account")==identity.text("account") && key.sameJson(identity.getJSONObject("resource")) && resource.publicKey==identity.text("public_key"))
            val ds=value.getJSONArray("linked_devices");require(ds.length()<=256)
            val devices=List(ds.length()) {i-> val row=ds.getJSONObject(i);row.exact("id","name")
                val id=row.text("id");require(copyHash(id));val name=row.text("name");require(name.length<=255 && name.none(Char::isISOControl))
                FolderAudienceDevice(id,name)
            };require(devices.map {it.id}.distinct().size==devices.size)
            val gs=value.getJSONArray("groups");require(gs.length()<=128)
            val groups=List(gs.length()) {i->val row=gs.getJSONObject(i);row.exact("id","name","members","resources","created_at")
                val id=row.text("id");require(copyId(id));val name=row.text("name");require(name.length<=255 && name.none(Char::isISOControl))
                val ms=row.getJSONArray("members");require(ms.length() in 1..256)
                val members=List(ms.length()) {j->val member=ms.getJSONObject(j);member.exact("public_key","role")
                    val account=member.text("public_key");require(copyHash(account));val role=member.text("role");require(role in setOf("admin","member","spectator"))
                    FolderRecipientMember(account,role)
                };require(members.map {it.account}.distinct().size==members.size)
                require(members.any {it.account==value.text("account")})
                val rs=row.getJSONArray("resources");require(rs.length()<=1024)
                require((0 until rs.length()).any {rs.getJSONObject(it).sameJson(key)})
                require(row.integer("created_at")>=0);FolderAudienceGroup(id,name,members)
            };require(groups.map {it.id}.distinct().size==groups.size)
            val cs=value.getJSONArray("connected_accounts");require(cs.length()<=256)
            val connected=List(cs.length()) {i->cs.getString(i).also {require(copyHash(it))}}
            require(connected.distinct().size==connected.size && connected.all {account->groups.any {g->g.members.any {it.account==account}}})
            val accounts = parsePolicyAccounts(value.getJSONArray("accounts"))
            require(accounts.count { it.isLocal && it.account == value.text("account") } == 1 && accounts.count { it.isLocal } == 1)
            val policy = if (value.isNull("policy")) null else FolderPolicyState.parse(identity,value.getJSONObject("policy"))
            val current = value.strictBoolean("policy_current")
            val prospective = value.strictBoolean("policy_prospective")
            require(!current || policy != null)
            require(!prospective || current)
            return FolderExportAudience(value.text("account"),resource,devices,groups,connected,accounts,policy,current,prospective)
        }
    }
}
