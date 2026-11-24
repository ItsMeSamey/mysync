package com.smallthingz.centeral

import org.json.JSONObject
import java.util.Locale

internal enum class PermissionRole(val wire: String, val label: String, val description: String) {
    ReadOnly("spectator", "Read only", "Read the data shared with this group."),
    ReadWrite("member", "Read & write", "Read, create, change and remove the group's shared data."),
    Admin("admin", "Admin", "Read and write shared data, and manage this group's people and resources."),
    ;

    companion object {
        fun fromWire(value: String): PermissionRole? = entries.singleOrNull { it.wire == value }
    }
}

internal data class PermissionResourceKey(val appId: String, val resourceId: String)
internal data class PermissionMember(val publicKey: String, val role: PermissionRole)
internal data class PermissionGroup(
    val id: String,
    val name: String,
    val members: List<PermissionMember>,
    val resources: List<PermissionResourceKey>,
) {
    fun isAdmin(account: String): Boolean = members.singleOrNull { it.publicKey == account.permissionAccountKey() }?.role == PermissionRole.Admin
}
internal data class PermissionResource(val key: PermissionResourceKey, val name: String, val kind: String, val publicKey: String)
internal data class PermissionPerson(val publicKey: String, val name: String)

internal fun JSONObject.permissionObjects(name: String): List<JSONObject> =
    optJSONArray(name)?.let { array -> (0 until array.length()).mapNotNull { array.optJSONObject(it) } }.orEmpty()

private fun String.permissionAccountKey(): String = lowercase(Locale.ROOT)
private fun String.isPermissionAccount(): Boolean = length == 64 && all { it in '0'..'9' || it.lowercaseChar() in 'a'..'f' }

internal fun JSONObject.permissionGroup(groupId: String): PermissionGroup? {
    val raw = permissionObjects("groups").singleOrNull { it.optString("id") == groupId } ?: return null
    if (groupId.isBlank()) return null
    val memberArray = raw.optJSONArray("members") ?: return null
    val members = (0 until memberArray.length()).map { index ->
        val member = memberArray.optJSONObject(index) ?: return null
        val publicKey = member.optString("public_key").permissionAccountKey()
        val role = PermissionRole.fromWire(member.optString("role")) ?: return null
        if (!publicKey.isPermissionAccount()) return null
        PermissionMember(publicKey, role)
    }
    if (members.map { it.publicKey }.distinct().size != members.size) return null
    val resourceArray = raw.optJSONArray("resources") ?: return null
    val resources = (0 until resourceArray.length()).map { index ->
        val resource = resourceArray.optJSONObject(index) ?: return null
        PermissionResourceKey(resource.optString("app_id"), resource.optString("resource_id")).also {
            if (it.appId.isBlank() || it.resourceId.isBlank()) return null
        }
    }
    if (resources.distinct().size != resources.size) return null
    return PermissionGroup(groupId, raw.optString("name"), members.sortedBy { it.publicKey },
        resources.sortedWith(compareBy({ it.appId }, { it.resourceId })))
}

internal fun JSONObject.permissionResources(): List<PermissionResource> = permissionObjects("resources").mapNotNull { resource ->
    val key = resource.optJSONObject("key") ?: return@mapNotNull null
    val app = key.optString("app_id")
    val id = key.optString("resource_id")
    val publicKey = resource.optString("public_key")
    if (app.isBlank() || id.isBlank() || publicKey.isBlank() || publicKey == "null") return@mapNotNull null
    PermissionResource(PermissionResourceKey(app, id), resource.optString("display_name").takeUnless { it.isBlank() || it == "null" } ?: "Unnamed resource", resource.optString("kind"), publicKey)
}.groupBy { it.key }.values.mapNotNull { it.singleOrNull() }.sortedWith(compareBy({ it.name }, { it.key.appId }, { it.key.resourceId }))

internal fun JSONObject.permissionPeople(): List<PermissionPerson> = permissionObjects("people").mapNotNull { person ->
    val account = person.optString("public_key").permissionAccountKey()
    if (!account.isPermissionAccount() || person.optString("status") != "connected") return@mapNotNull null
    PermissionPerson(account, (person.opt("display_name") as? String)?.takeIf { it.isNotBlank() } ?: "Account ${account.take(8)}")
}.groupBy { it.publicKey }.values.mapNotNull { it.singleOrNull() }.sortedWith(compareBy({ it.name }, { it.publicKey }))

internal sealed interface PermissionChange {
    data class SetRole(val publicKey: String, val role: PermissionRole) : PermissionChange
    data class AddPerson(val publicKey: String, val role: PermissionRole) : PermissionChange
    data class RemovePerson(val publicKey: String) : PermissionChange
    data class ShareResource(val resource: PermissionResourceKey, val shared: Boolean,
        val reviewedResource: PermissionResource? = null) : PermissionChange
}

/** An immutable review scope. Revalidate inside the serialized Provider operation. */
internal data class GroupPermissionCommand(
    val accountId: String,
    val group: PermissionGroup,
    val change: PermissionChange,
) {
    fun validationError(snapshot: JSONObject): String? {
        val actor = accountId.permissionAccountKey()
        if (!actor.isPermissionAccount() || snapshot.optString("local_public_key").permissionAccountKey() != actor)
            return "The account changed. Close this review and open it again."
        val current = snapshot.permissionGroup(group.id)
            ?: return "This group is unavailable or its membership is ambiguous. Refresh before changing access."
        if (current != group) return "This group's people or resources changed. Review the current group before applying."
        if (!current.isAdmin(actor)) return "Only a verified group admin can change this group's access."
        return when (val action = change) {
            is PermissionChange.SetRole -> {
                val target = current.members.singleOrNull { it.publicKey == action.publicKey }
                when {
                    target == null -> "This person is no longer a member."
                    action.publicKey == actor -> "Your own admin access cannot be changed here."
                    target.role == action.role -> "Choose a different access level."
                    else -> null
                }
            }
            is PermissionChange.AddPerson -> when {
                current.members.any { it.publicKey == action.publicKey } -> "This person is already a member."
                snapshot.permissionPeople().none { it.publicKey == action.publicKey } -> "This connected account is no longer available."
                else -> null
            }
            is PermissionChange.RemovePerson -> when {
                action.publicKey == actor -> "Your own admin membership cannot be removed here."
                current.members.none { it.publicKey == action.publicKey } -> "This person is no longer a member."
                else -> null
            }
            is PermissionChange.ShareResource -> when {
                current.resources.contains(action.resource) == action.shared -> "This sharing choice is already current."
                (action.shared || action.reviewedResource != null) && (action.reviewedResource?.key != action.resource ||
                    snapshot.permissionResources().singleOrNull { it.key == action.resource } != action.reviewedResource) ->
                    "This resource changed or is no longer available. Close this review and inspect the current resource."
                else -> null
            }
        }
    }

    fun request(): JSONObject = JSONObject().apply {
        put("group_id", group.id)
        when (val action = change) {
            is PermissionChange.SetRole -> {
                put("operation", "set_group_role"); put("public_key", action.publicKey); put("role", action.role.wire)
            }
            is PermissionChange.AddPerson -> {
                put("operation", "add_group_member"); put("public_key", action.publicKey); put("role", action.role.wire)
            }
            is PermissionChange.RemovePerson -> {
                put("operation", "remove_group_member"); put("public_key", action.publicKey)
            }
            is PermissionChange.ShareResource -> {
                val reviewed = action.reviewedResource
                val operation = when {
                    action.shared -> "share_resource_if_current"
                    reviewed != null -> "unshare_resource_if_current"
                    else -> "unshare_resource" // Explicit cleanup of an unavailable resource's group grant.
                }
                put("operation", operation)
                put("resource_id", action.resource.resourceId)
                if (action.shared || reviewed != null) {
                    put("expected_public_key", requireNotNull(reviewed).publicKey)
                }
            }
        }
    }

    fun appId(providerAppId: String): String = (change as? PermissionChange.ShareResource)?.resource?.appId ?: providerAppId
}

internal data class PermissionReviewState(
    val command: GroupPermissionCommand,
    val submittedAtRevision: Long? = null,
    val error: String? = null,
)

/** Keeps a review tied to one account/UI generation and prevents duplicate dispatch. */
internal class GroupPermissionReviewController(private val accountId: String, private val generation: Long) {
    private var current: PermissionReviewState? = null
    private var closed = false
    fun snapshot(): PermissionReviewState? = current
    fun open(group: PermissionGroup, change: PermissionChange): Boolean {
        if (closed || current != null) return false
        current = PermissionReviewState(GroupPermissionCommand(accountId, group, change))
        return true
    }
    fun chooseRole(expected: PermissionReviewState, role: PermissionRole) {
        if (closed || current !== expected || expected.submittedAtRevision != null) return
        val changed = when (val action = expected.command.change) {
            is PermissionChange.SetRole -> action.copy(role = role)
            is PermissionChange.AddPerson -> action.copy(role = role)
            else -> return
        }
        current = expected.copy(command = expected.command.copy(change = changed), error = null)
    }
    fun dismiss(expected: PermissionReviewState): Boolean {
        if (current !== expected || expected.submittedAtRevision != null) return false
        current = null
        return true
    }
    fun invalidate() { closed = true; current = null }
    fun confirm(expected: PermissionReviewState, snapshot: JSONObject, currentAccount: String, currentGeneration: Long,
                revision: Long, operationsIdle: Boolean, submit: (GroupPermissionCommand) -> Boolean): Boolean {
        if (closed || currentAccount != accountId || currentGeneration != generation) { invalidate(); return false }
        if (current !== expected || expected.submittedAtRevision != null || !operationsIdle) return false
        expected.command.validationError(snapshot)?.let { current = expected.copy(error = it); return false }
        val accepted = submit(expected.command)
        current = if (accepted) expected.copy(submittedAtRevision = revision, error = null)
            else expected.copy(error = "Another operation started. Wait for it to finish, then retry.")
        return accepted
    }
    fun observe(currentAccount: String, currentGeneration: Long, revision: Long, running: Boolean, error: String?) {
        if (closed || currentAccount != accountId || currentGeneration != generation) { invalidate(); return }
        val expected = current ?: return
        val submitted = expected.submittedAtRevision ?: return
        // Fast requests may finish before Compose ever observes the running state.
        if (!running && revision > submitted) {
            current = if (error == null) null else expected.copy(submittedAtRevision = null, error = error)
        }
    }
}

internal data class GroupCreationState(
    val name: String = "",
    val submittedAtRevision: Long? = null,
    val error: String? = null,
    val outcomeUncertain: Boolean = false,
    val completed: Boolean = false,
) {
    val validName: Boolean get() = name.trim().isNotEmpty() && name.trim().toByteArray(Charsets.UTF_8).size <= 256
    val editable: Boolean get() = submittedAtRevision == null && !outcomeUncertain && !completed
}

/** CreateGroup is not idempotent; an unclassified post-dispatch error needs reconciliation. */
internal class GroupCreationController(private val accountId: String, private val generation: Long) {
    private var state = GroupCreationState()
    private var closed = false
    fun snapshot(): GroupCreationState = state
    fun edit(value: String) { if (!closed && state.editable) state = state.copy(name = value, error = null) }
    fun invalidate() { closed = true }
    fun submit(expected: GroupCreationState, currentAccount: String, currentGeneration: Long, revision: Long,
               operationsIdle: Boolean, create: (String) -> Boolean): Boolean {
        if (closed || currentAccount != accountId || currentGeneration != generation) { invalidate(); return false }
        if (state !== expected || !expected.editable || !expected.validName || !operationsIdle) return false
        val accepted = create(expected.name.trim())
        state = if (accepted) expected.copy(submittedAtRevision = revision, error = null)
            else expected.copy(error = "Another operation started. Wait for it to finish, then retry.")
        return accepted
    }
    fun observe(currentAccount: String, currentGeneration: Long, revision: Long, running: Boolean, error: String?) {
        if (closed || currentAccount != accountId || currentGeneration != generation) { invalidate(); return }
        val submitted = state.submittedAtRevision ?: return
        if (!running && revision > submitted) {
            state = if (error == null) state.copy(submittedAtRevision = null, completed = true)
                else state.copy(submittedAtRevision = null, error = error, outcomeUncertain = true)
        }
    }
}
