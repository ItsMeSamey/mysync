package com.smallthingz.centeralsync

import org.json.JSONObject

internal data class SyncResourceIdentity(val id: String, val publicKey: String, val kind: String)
internal data class SyncResourceAccess(val identity: SyncResourceIdentity, val canRead: Boolean, val canWrite: Boolean)

internal interface SyncBundleGateway {
    val appId: String get() = CenteralClient.APP_ID
    val allowsCreation: Boolean get() = true
    fun resources(): List<JSONObject>
    fun access(expected: SyncResourceIdentity): SyncResourceAccess
    fun register(id: String, name: String, kind: String, metadata: JSONObject)
}

internal fun syncResourceKinds(id: String): Map<String, String> = linkedMapOf(
    "sync/$id/files" to "hyperdrive",
    "sync/$id/manifest" to "key_value",
    "sync/$id/entries" to "append_only_log",
)

// Identify candidate bundles by key; the identity check still validates each member.
internal fun syncBundleMemberId(resourceId: String): String? {
    val path = resourceId.removePrefix("sync/")
    if (path == resourceId) return null
    val id = path.substringBefore('/')
    if (!validSetId(id)) return null
    return when (path.substringAfter('/', "")) {
        "files", "manifest", "entries" -> id
        else -> null
    }
}

internal fun syncBundleIdentities(id: String, resources: List<JSONObject>, appId: String = CenteralClient.APP_ID): Map<String, SyncResourceIdentity> {
    require(validSetId(id))
    val expected = syncResourceKinds(id)
    val found = linkedMapOf<String, SyncResourceIdentity>()
    for (resource in resources) {
        val key = resource.getJSONObject("key")
        if (key.getString("app_id") != appId) continue
        val resourceId = key.getString("resource_id")
        val kind = expected[resourceId] ?: continue
        check(resource.getString("kind") == kind &&
            resource.getJSONObject("metadata").getString("centeralsync.set_id") == id) {
            "The sync resource bundle changed. Refresh its access before continuing."
        }
        val publicKey = resource.get("public_key")
        require(publicKey is String && Regex("[0-9a-f]{64}").matches(publicKey)) { "Invalid sync resource identity" }
        check(found.put(resourceId, SyncResourceIdentity(resourceId, publicKey, kind)) == null) {
            "Duplicate sync resource identity"
        }
    }
    return found
}

internal fun checkSyncAccess(mode: SyncMode, identity: SyncResourceIdentity, access: SyncResourceAccess) {
    check(access.identity == identity) { "The sync resource identity changed. Refresh and retry." }
    check(access.canRead) { "This sync space is no longer readable. Your local files are kept." }
    check(!mode.publishes || access.canWrite) {
        "This sync space is read-only for this account. Choose Receive only to download updates; local changes are kept."
    }
}

/** No write probe: preflight every existing resource before any explicitly intended creation. */
internal fun ensureSyncBundle(set: SyncSet, gateway: SyncBundleGateway, checkActive: () -> Unit = {}): List<SyncResourceIdentity> {
    val kinds = syncResourceKinds(set.id)
    checkActive()
    var identities = syncBundleIdentities(set.id, gateway.resources(), gateway.appId)
    identities.values.forEach { checkActive(); checkSyncAccess(set.mode, it, gateway.access(it)) }
    val missing = kinds.keys - identities.keys
    if (missing.isNotEmpty()) {
        check(gateway.allowsCreation && set.mode.publishes && set.resourceCreationPending) {
            "This sync space's resource bundle is unavailable. Restore access to its known resources before retrying. " +
                "If this was a new space that never finished creation, remove this folder's configuration from this device, " +
                "then choose Create new sync space and select the retained local folder. " +
                "Removing the configuration keeps your local files. Retry alone cannot create missing legacy resources."
        }
        val metadata = JSONObject().put("centeralsync.set_id", set.id)
            .put("centeralsync.name", set.name).put("centeralsync.alpha", "true")
        for (id in missing) {
            checkActive()
            gateway.register(id, "${set.name} ${id.substringAfterLast('/')}", kinds.getValue(id), metadata)
        }
        checkActive()
        val refreshed = syncBundleIdentities(set.id, gateway.resources(), gateway.appId)
        check(identities.all { (id, expected) -> refreshed[id] == expected }) {
            "The sync resource identity changed while creating the remaining bundle. Refresh and retry."
        }
        identities = refreshed
        check(identities.keys == kinds.keys) { "The sync resource bundle is incomplete" }
        identities.values.forEach { checkActive(); checkSyncAccess(set.mode, it, gateway.access(it)) }
    }
    checkActive()
    return kinds.keys.map(identities::getValue)
}

internal fun CenteralClient.syncBundleGateway(): SyncBundleGateway = object : SyncBundleGateway {
    override val appId: String = this@syncBundleGateway.appId
    override val allowsCreation: Boolean = !existingOnly
    override fun resources() = listResources().let { array -> (0 until array.length()).map(array::getJSONObject) }
    override fun access(expected: SyncResourceIdentity): SyncResourceAccess {
        val response = request(JSONObject().put("operation", "get_resource_access")
            .put("resource_id", expected.id).put("expected_public_key", expected.publicKey))
        check(response.getString("result") == "resource_access") { "Unexpected resource access response" }
        val data = response.getJSONObject("data")
        val key = data.getJSONObject("key")
        check(key.getString("app_id") == appId && key.getString("resource_id") == expected.id &&
            data.getString("public_key") == expected.publicKey) { "The sync resource identity changed" }
        val read = data.get("can_read")
        val write = data.get("can_write")
        require(read is Boolean && write is Boolean) { "Invalid sync resource access response" }
        return SyncResourceAccess(expected, read, write)
    }
    override fun register(id: String, name: String, kind: String, metadata: JSONObject) =
        registerResource(id, name, kind, metadata)
}
