package com.smallthingz.centeral.livefolder

import android.net.Uri
import android.provider.DocumentsContract
import org.json.JSONObject

internal data class SafExportOwner(val account: String, val accountGeneration: Long,
    val device: String, val app: String, val providerGeneration: String, val nonce: String) {
    init {
        require(listOf(account, device, providerGeneration).all { it.matches(Regex("[0-9a-f]{64}")) })
        require(accountGeneration >= 0 && nonce.matches(Regex("[0-9a-f]{32}")))
        require(app.isNotBlank() && app.toByteArray(Charsets.UTF_8).size <= 128 && app.none(Char::isISOControl))
    }
    fun json() = JSONObject().put("account", account).put("account_generation", accountGeneration)
        .put("device", device).put("app", app).put("provider_generation", providerGeneration).put("nonce", nonce)
    companion object {
        fun parse(j: JSONObject): SafExportOwner {
            j.exact("account", "account_generation", "device", "app", "provider_generation", "nonce")
            return SafExportOwner(j.text("account"), j.integer("account_generation"), j.text("device"),
                j.text("app"), j.text("provider_generation"), j.text("nonce"))
        }
    }
}
internal data class SafExportResource(val appId: String, val resourceId: String, val publicKey: String) {
    init {
        require(listOf(appId, resourceId).all { it.isNotBlank() && it.toByteArray(Charsets.UTF_8).size <= 128 && it.none(Char::isISOControl) })
        require(publicKey.matches(Regex("[0-9a-f]{64}")))
    }
    fun json() = JSONObject().put("app_id", appId).put("resource_id", resourceId).put("public_key", publicKey)
    companion object {
        fun parse(j: JSONObject): SafExportResource {
            j.exact("app_id", "resource_id", "public_key")
            return SafExportResource(j.text("app_id"), j.text("resource_id"), j.text("public_key"))
        }
    }
}
internal enum class SafExportPhase { Reserved, Active, Stopping }

/** Separate durable export intention, not a native/app Sync configuration or permission grant.
 * Every row, including Reserved/Stopping, protects its exact root until proven settlement. */
internal data class SafExportRecord(val id: String, val revision: Long, val owner: SafExportOwner,
    val resource: SafExportResource, val tree: String, val label: String, val rootIdentity: String,
    val exportRevision: Long, val phase: SafExportPhase, val providerInstance: String?) {
    val reservationId: String get() = "live-folder:$id"
    init {
        require(id.matches(Regex("[0-9a-f]{32}")) && rootIdentity.matches(Regex("[0-9a-f]{32}")))
        require(revision > 0 && exportRevision > 0 && resource.appId == owner.app)
        require(label.isNotBlank() && label.toByteArray(Charsets.UTF_8).size <= 255 && label.none(Char::isISOControl))
        val uri = Uri.parse(tree)
        require(uri.scheme == "content" && !uri.authority.isNullOrBlank() && '@' !in uri.authority!! && uri.port == -1 && uri.query == null && uri.fragment == null)
        require(uri.pathSegments.size == 2 && uri.pathSegments[0] == "tree" && DocumentsContract.getTreeDocumentId(uri).isNotEmpty())
        require(providerInstance == null || providerInstance.isNotBlank() && providerInstance.length <= 256)
        require(phase != SafExportPhase.Active || providerInstance != null)
    }
    fun sameExport(other: SafExportRecord) = id == other.id && owner == other.owner && resource == other.resource &&
        tree == other.tree && label == other.label && rootIdentity == other.rootIdentity && exportRevision == other.exportRevision
    fun json() = JSONObject().put("id", id).put("revision", revision).put("owner", owner.json())
        .put("resource", resource.json()).put("tree", tree).put("label", label).put("root_identity", rootIdentity)
        .put("export_revision", exportRevision).put("phase", phase.name).put("provider_instance", providerInstance ?: JSONObject.NULL)
    fun identityJson() = JSONObject().put("id", id).put("revision", exportRevision).put("account", owner.account)
        .put("device", owner.device).put("app", owner.app).put("resource", JSONObject().put("app_id", resource.appId).put("resource_id", resource.resourceId))
        .put("public_key", resource.publicKey).put("root_identity", rootIdentity)
    companion object {
        fun parse(j: JSONObject): SafExportRecord {
            j.exact("id", "revision", "owner", "resource", "tree", "label", "root_identity", "export_revision", "phase", "provider_instance")
            return SafExportRecord(j.text("id"), j.integer("revision"), SafExportOwner.parse(j.getJSONObject("owner")),
                SafExportResource.parse(j.getJSONObject("resource")), j.text("tree"), j.text("label"), j.text("root_identity"),
                j.integer("export_revision"), SafExportPhase.entries.single { it.name == j.text("phase") },
                if (j.isNull("provider_instance")) null else j.text("provider_instance"))
        }
    }
}
internal fun JSONObject.exact(vararg expected: String) { require(keys().asSequence().toSet() == expected.toSet()) }
internal fun JSONObject.text(key: String): String = get(key).also { require(it is String) } as String
internal fun JSONObject.integer(key: String): Long = get(key).let { require(it is Long || it is Int); (it as Number).toLong() }
