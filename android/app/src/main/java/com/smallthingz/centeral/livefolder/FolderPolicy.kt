package com.smallthingz.centeral.livefolder

import org.json.JSONArray
import org.json.JSONObject

internal data class FolderPolicyRights(val read: Boolean, val write: Boolean) {
    init { require(!write || read) }
    fun json() = JSONObject().put("read", read).put("write", write)
    companion object {
        fun parse(value: JSONObject): FolderPolicyRights {
            value.exact("read", "write")
            return FolderPolicyRights(value.strictBoolean("read"), value.strictBoolean("write"))
        }
    }
}
internal sealed interface FolderPolicyPrincipal {
    data class Account(val account: String) : FolderPolicyPrincipal { init { require(copyHash(account)) } }
    data class Group(val groupId: String) : FolderPolicyPrincipal { init { require(copyId(groupId)) } }
    fun json(): JSONObject = when (this) {
        is Account -> JSONObject().put("kind", "account").put("account", account)
        is Group -> JSONObject().put("kind", "group").put("group_id", groupId)
    }
    companion object {
        fun parse(value: JSONObject): FolderPolicyPrincipal = when (value.text("kind")) {
            "account" -> { value.exact("kind", "account"); Account(value.text("account")) }
            "group" -> { value.exact("kind", "group_id"); Group(value.text("group_id")) }
            else -> error("Unknown folder policy principal")
        }
    }
}
internal data class FolderPolicyGrant(val principal: FolderPolicyPrincipal, val rights: FolderPolicyRights) {
    fun json() = JSONObject().put("principal", principal.json()).put("rights", rights.json())
    companion object {
        fun parse(value: JSONObject): FolderPolicyGrant {
            value.exact("principal", "rights")
            return FolderPolicyGrant(FolderPolicyPrincipal.parse(value.getJSONObject("principal")), FolderPolicyRights.parse(value.getJSONObject("rights")))
        }
    }
}
/** Requested policy only. Neither this object nor a preview grants SAF or native authority. */
internal class FolderPolicy(val ceiling: FolderPolicyRights, grants: List<FolderPolicyGrant>) {
    val grants: List<FolderPolicyGrant> = grants.toList()
    init { require(this.grants.size <= 128 && this.grants.map { it.principal }.distinct().size == this.grants.size) }
    fun json() = JSONObject().put("version", 1).put("ceiling", ceiling.json()).put("grants", JSONArray().also { out -> grants.forEach { out.put(it.json()) } })
    companion object {
        fun parse(value: JSONObject): FolderPolicy {
            value.exact("version", "ceiling", "grants"); require(value.integer("version") == 1L)
            val rows = value.getJSONArray("grants"); require(rows.length() <= 128)
            return FolderPolicy(FolderPolicyRights.parse(value.getJSONObject("ceiling")), List(rows.length()) { FolderPolicyGrant.parse(rows.getJSONObject(it)) })
        }
    }
}
internal data class FolderPolicyScope(val serviceInstance: String, val exportId: String, val exportRevision: Long,
    val account: String, val device: String, val resource: SafExportResource, val rootBinding: String) {
    fun requireOriginal(identity: JSONObject) {
        require(exportId == identity.text("id") && exportRevision == identity.integer("revision") &&
            account == identity.text("account") && device == identity.text("device") &&
            resource.appId == identity.getJSONObject("resource").text("app_id") &&
            resource.resourceId == identity.getJSONObject("resource").text("resource_id") && resource.publicKey == identity.text("public_key"))
        // serviceInstance is the SDK AppRegistrationBinding, not NativeLiveFolder.providerInstance.
    }
    companion object {
        fun parse(value: JSONObject): FolderPolicyScope {
            value.exact("target", "account", "device", "resource", "public_key", "root_binding")
            val target = value.getJSONObject("target"); target.exact("provider_instance", "export_id", "export_revision")
            val resource = value.getJSONObject("resource"); resource.exact("app_id", "resource_id")
            val result = FolderPolicyScope(target.text("provider_instance"), target.text("export_id"), target.integer("export_revision"),
                value.text("account"), value.text("device"), SafExportResource(resource.text("app_id"), resource.text("resource_id"), value.text("public_key")), value.text("root_binding"))
            require(copyId(result.serviceInstance) && copyId(result.exportId) && result.exportRevision > 0)
            require(copyHash(result.account) && copyHash(result.device) && copyHash(result.rootBinding))
            return result
        }
    }
}
internal data class FolderPolicyEffectiveAccount(val account: String, val resourceRights: FolderPolicyRights,
    val sources: List<FolderPolicyGrant>, val requested: FolderPolicyRights, val effective: FolderPolicyRights)
internal data class FolderPolicyAccount(val account: String, val displayName: String?, val status: String?, val isLocal: Boolean)
internal enum class FolderPolicyMode { LegacyReadOnly, Explicit, LifecycleChanged, Retired }
internal class FolderPolicyState private constructor(val scope: FolderPolicyScope, val revision: Long,
    val mode: FolderPolicyMode, val policy: FolderPolicy?, val audience: List<FolderPolicyEffectiveAccount>, val accounts: List<FolderPolicyAccount>, val groups: List<FolderAudienceGroup>) {
    companion object {
        fun parse(identity: JSONObject, value: JSONObject): FolderPolicyState {
            value.exact("scope", "revision", "mode", "policy", "write_supported", "audience", "accounts", "groups")
            require(!value.strictBoolean("write_supported"))
            val scope = FolderPolicyScope.parse(value.getJSONObject("scope")); scope.requireOriginal(identity)
            val revision = value.integer("revision"); require(revision >= 0)
            val mode = when (value.text("mode")) {
                "legacy_read_only" -> FolderPolicyMode.LegacyReadOnly
                "explicit" -> FolderPolicyMode.Explicit
                "lifecycle_changed" -> FolderPolicyMode.LifecycleChanged
                "retired" -> FolderPolicyMode.Retired
                else -> error("Unknown folder policy state")
            }
            val policy = if (value.isNull("policy")) null else FolderPolicy.parse(value.getJSONObject("policy"))
            if (mode == FolderPolicyMode.LegacyReadOnly) require(revision == 0L && policy == null)
            if (mode == FolderPolicyMode.Explicit || mode == FolderPolicyMode.Retired) require(revision > 0 && policy != null)
            val audience = parsePolicyAudience(value.getJSONArray("audience"))
            val accounts = parsePolicyAccounts(value.getJSONArray("accounts"))
            require(accounts.map { it.account }.toSet() == audience.map { it.account }.toSet())
            require(accounts.all { it.isLocal == (it.account == scope.account) })
            return FolderPolicyState(scope, revision, mode, policy, audience, accounts, parsePolicyGroups(value.getJSONArray("groups"), scope.resource))
        }
    }
}
/** The exact checked update remains opaque to UI; serialized input cannot replace this preview. */
internal class FolderPolicyPreview private constructor(val scope: FolderPolicyScope, val expectedRevision: Long,
    val policy: FolderPolicy, val audience: List<FolderPolicyEffectiveAccount>, val accounts: List<FolderPolicyAccount>, val groups: List<FolderAudienceGroup>, private val originalUpdate: String) {
    internal fun updateJson() = JSONObject(originalUpdate)
    companion object {
        fun parse(identity: JSONObject, value: JSONObject): FolderPolicyPreview {
            value.exact("update", "audience", "write_supported", "accounts", "groups"); require(!value.strictBoolean("write_supported"))
            val update = value.getJSONObject("update"); update.exact("scope", "expected_revision", "audience_fingerprint", "policy")
            val scope = FolderPolicyScope.parse(update.getJSONObject("scope")); scope.requireOriginal(identity)
            val revision = update.integer("expected_revision"); require(revision >= 0 && copyHash(update.text("audience_fingerprint")))
            val audience = parsePolicyAudience(value.getJSONArray("audience"))
            val accounts = parsePolicyAccounts(value.getJSONArray("accounts"))
            require(accounts.map { it.account }.toSet() == audience.map { it.account }.toSet())
            require(accounts.all { it.isLocal == (it.account == scope.account) })
            return FolderPolicyPreview(scope, revision, FolderPolicy.parse(update.getJSONObject("policy")), audience, accounts, parsePolicyGroups(value.getJSONArray("groups"), scope.resource), update.toString())
        }
    }
}
private fun parsePolicyAudience(rows: JSONArray): List<FolderPolicyEffectiveAccount> {
    require(rows.length() <= 1024)
    val result = List(rows.length()) { index ->
        val row = rows.getJSONObject(index); row.exact("account", "resource_rights", "sources", "requested", "effective")
        val account = row.text("account"); require(copyHash(account))
        val resource = FolderPolicyRights.parse(row.getJSONObject("resource_rights"))
        val requested = FolderPolicyRights.parse(row.getJSONObject("requested"))
        val effective = FolderPolicyRights.parse(row.getJSONObject("effective"))
        require(!effective.write && (!effective.read || resource.read && requested.read))
        val sources = row.getJSONArray("sources"); require(sources.length() <= 128)
        FolderPolicyEffectiveAccount(account, resource, List(sources.length()) { FolderPolicyGrant.parse(sources.getJSONObject(it)) }, requested, effective)
    }
    require(result.map { it.account }.distinct().size == result.size)
    return result
}
internal fun JSONObject.strictBoolean(key: String): Boolean = get(key).also { require(it is Boolean) } as Boolean
internal fun parsePolicyAccounts(rows: JSONArray): List<FolderPolicyAccount> {
    require(rows.length() <= 1024)
    val result = List(rows.length()) { index ->
        val row = rows.getJSONObject(index); row.exact("account", "display_name", "status", "is_local")
        val account = row.text("account"); require(copyHash(account))
        val name = if (row.isNull("display_name")) null else row.text("display_name").also { require(it.toByteArray(Charsets.UTF_8).size <= 4096) }
        val status = if (row.isNull("status")) null else row.text("status").also { require(it in setOf("pending_outgoing", "pending_incoming", "connected", "blocked")) }
        FolderPolicyAccount(account, name, status, row.strictBoolean("is_local"))
    }
    require(result.map { it.account }.distinct().size == result.size)
    return result
}
private fun parsePolicyGroups(rows: JSONArray, resource: SafExportResource): List<FolderAudienceGroup> {
    require(rows.length() <= 1024)
    val result = List(rows.length()) { index ->
        val row = rows.getJSONObject(index); row.exact("id", "name", "members", "resources", "created_at")
        val id = row.text("id"); require(copyId(id))
        val resources = row.getJSONArray("resources"); require(resources.length() <= 1024)
        require((0 until resources.length()).any { i ->
            val key = resources.getJSONObject(i); key.exact("app_id", "resource_id")
            key.text("app_id") == resource.appId && key.text("resource_id") == resource.resourceId
        })
        val members = row.getJSONArray("members"); require(members.length() in 1..1024)
        val parsed = List(members.length()) { i ->
            val member = members.getJSONObject(i); member.exact("public_key", "role")
            val account = member.text("public_key"); val role = member.text("role")
            require(copyHash(account) && role in setOf("admin", "member", "spectator"))
            FolderRecipientMember(account, role)
        }
        require(parsed.map { it.account }.distinct().size == parsed.size && row.integer("created_at") >= 0)
        FolderAudienceGroup(id, row.text("name"), parsed)
    }
    require(result.map { it.id }.distinct().size == result.size)
    return result
}
