package com.smallthingz.centeralsync

import android.content.Context
import org.json.JSONArray
import org.json.JSONObject

/** Existing fixtures model already provisioned spaces, including configured legacy folders. */
internal fun syncFixtureResources(context: Context, additional: Map<String, String> = emptyMap()): JSONArray {
    val saved = JSONArray(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("sets", "[]") ?: "[]")
    val spaces = linkedMapOf<String, String>()
    for (index in 0 until saved.length()) {
        val set = saved.getJSONObject(index)
        spaces[set.getString("id")] = set.getString("name")
    }
    spaces.putAll(additional)
    return JSONArray().apply {
        for ((id, name) in spaces) for ((resource, kind) in syncResourceKinds(id)) {
            put(JSONObject().put("key", JSONObject().put("app_id", CenteralClient.APP_ID).put("resource_id", resource))
                .put("kind", kind).put("public_key", sha256(resource.toByteArray()))
                .put("metadata", JSONObject().put("centeralsync.set_id", id).put("centeralsync.name", name)))
        }
    }
}

internal fun syncFixtureAccess(request: JSONObject, resources: JSONArray, canWrite: Boolean = true): JSONObject {
    val id = request.getString("resource_id")
    val resource = (0 until resources.length()).map(resources::getJSONObject)
        .single { it.getJSONObject("key").getString("resource_id") == id }
    check(resource.getString("public_key") == request.getString("expected_public_key"))
    return JSONObject().put("key", resource.getJSONObject("key")).put("public_key", resource.getString("public_key"))
        .put("can_read", true).put("can_write", canWrite).put("grants", JSONArray())
}

internal fun syncFixtureResult(operation: String, other: String = "ok") = when (operation) {
    "get_identity" -> "identity"
    "get_resource_access" -> "resource_access"
    "get_group_access_snapshot" -> "group_access_snapshot"
    "share_resources_if_current", "unshare_resources_if_current" -> "applied"
    else -> other
}
