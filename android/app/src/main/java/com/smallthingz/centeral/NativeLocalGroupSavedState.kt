package com.smallthingz.centeral

import android.os.Bundle
import androidx.lifecycle.ViewModel
import org.json.JSONArray
import org.json.JSONObject

/** This ViewModel owns only review state and never retains an Activity, View or action callback. */
internal class NativeLocalGroupSavedState : ViewModel() {
    data class Access(
        val token: String,
        val identity: Triple<String, Long, String>,
        val controller: GroupPermissionReviewController,
    )
    data class Creation(
        val token: String,
        val identity: Pair<String, Long>,
        val controller: GroupCreationController,
    )

    var access: Access? = null
    var creation: Creation? = null

    override fun onCleared() {
        access?.controller?.invalidate()
        creation?.controller?.invalidate()
    }
}

/** A process can be restarted without its ViewModel. Restore only the actual scope reviewed. */
internal fun PermissionReviewState.nativeLocalSaveReview(): Bundle = Bundle().apply {
    putBoolean("submitted", submittedAtRevision != null)
    putString("error", error)
    val group = command.group
    val change = command.change
    val encoded = JSONObject().apply {
        put("id", group.id)
        put("name", group.name)
        put("members", JSONArray(group.members.map {
            JSONObject().put("public_key", it.publicKey).put("role", it.role.wire)
        }))
        put("resources", JSONArray(group.resources.map {
            JSONObject().put("app_id", it.appId).put("resource_id", it.resourceId)
        }))
    }.toString()

    // Large groups stay in the ViewModel for configuration changes. Bound the parcel size.
    if (encoded.length > 16_384) {
        putBoolean("scopeOmitted", true)
        return@apply
    }
    putString("group", encoded)
    when (change) {
        is PermissionChange.SetRole -> {
            putString("action", "role")
            putString("target", change.publicKey)
            putString("role", change.role.wire)
        }
        is PermissionChange.AddPerson -> {
            putString("action", "add")
            putString("target", change.publicKey)
            putString("role", change.role.wire)
        }
        is PermissionChange.RemovePerson -> {
            putString("action", "remove")
            putString("target", change.publicKey)
        }
        is PermissionChange.ShareResource -> {
            putString("action", if (change.shared) "share" else "unshare")
            putString("app", change.resource.appId)
            putString("resource", change.resource.resourceId)
            change.reviewedResource?.let {
                putString("name", it.name)
                putString("kind", it.kind)
                putString("key", it.publicKey)
            }
        }
    }
}

internal fun Bundle.nativeLocalRestoreReview(groupId: String): Pair<PermissionGroup, PermissionChange>? {
    val encoded = getString("group") ?: return null
    val group = JSONObject().put("groups", JSONArray().put(JSONObject(encoded))).permissionGroup(groupId) ?: return null
    val change = when (getString("action")) {
        "role", "add" -> {
            val target = getString("target") ?: return null
            val role = getString("role")?.let(PermissionRole::fromWire) ?: return null
            if (getString("action") == "role") PermissionChange.SetRole(target, role)
            else PermissionChange.AddPerson(target, role)
        }
        "remove" -> PermissionChange.RemovePerson(getString("target") ?: return null)
        "share", "unshare" -> {
            val key = PermissionResourceKey(getString("app") ?: return null, getString("resource") ?: return null)
            val resource = getString("key")?.let {
                PermissionResource(key, getString("name") ?: return null, getString("kind") ?: return null, it)
            }
            PermissionChange.ShareResource(key, getString("action") == "share", resource)
        }
        else -> return null
    }
    return group to change
}
