package com.smallthingz.centeral.managedsync

import java.util.Collections
import java.util.TreeMap
import org.json.JSONArray
import org.json.JSONObject

/** Status/metadata are not authority to approve or execute a folder job. */
internal enum class ManagedSyncStatus(val wire: String) {
    Pending("pending"), Approved("approved"), Declined("declined"), Cancelled("cancelled"),
    Paused("paused"), Pausing("pausing"), Stopping("stopping"), Stopped("stopped"), NeedsReview("needs_review");
    companion object { fun parse(value: String) = entries.singleOrNull { it.wire == value }
        ?: error("Unknown managed sync status") }
}

internal enum class ManagedSyncMode(val wire: String) {
    SendReceive("send_receive"), SendOnly("send_only"), ReceiveOnly("receive_only");
    companion object { fun parse(value: String) = entries.singleOrNull { it.wire == value }
        ?: error("Unknown managed sync direction") }
}

internal data class ManagedSyncOperationId(val namespace: String, val sequence: Long) {
    init { require(lowerHex(namespace, 32) && sequence > 0) }
    fun toJson() = JSONObject().put("namespace", namespace).put("sequence", sequence)
    companion object {
        fun fromJson(value: JSONObject): ManagedSyncOperationId {
            value.only("namespace", "sequence")
            return ManagedSyncOperationId(value.string("namespace"), value.unsignedLong("sequence", positive = true))
        }
    }
}

internal data class ManagedResourceKey(val appId: String, val resourceId: String) {
    init { require(validOpaque(appId) && validOpaque(resourceId)) }
    fun toJson() = JSONObject().put("app_id", appId).put("resource_id", resourceId)
    companion object {
        fun fromJson(value: JSONObject): ManagedResourceKey {
            value.only("app_id", "resource_id")
            return ManagedResourceKey(value.string("app_id"), value.string("resource_id"))
        }
    }
}

/** Complete resource records are preserved; metadata is never normalized or rewritten. */
internal class ManagedResourceRecord private constructor(
    val key: ManagedResourceKey,
    val displayName: String,
    val kind: String,
    val publicKey: String,
    val metadata: Map<String, String>,
) {
    fun toJson() = JSONObject().put("key", key.toJson()).put("display_name", displayName)
        .put("kind", kind).put("public_key", publicKey)
        .put("metadata", JSONObject().apply { metadata.forEach { (key, value) -> put(key, value) } })
    override fun equals(other: Any?) = other is ManagedResourceRecord && key == other.key &&
        displayName == other.displayName && kind == other.kind && publicKey == other.publicKey && metadata == other.metadata
    override fun hashCode() = listOf(key, displayName, kind, publicKey, metadata).hashCode()
    companion object {
        fun fromJson(value: JSONObject): ManagedResourceRecord {
            value.only("key", "display_name", "kind", "public_key", "metadata")
            val key = ManagedResourceKey.fromJson(value.getJSONObject("key"))
            val publicKey = value.string("public_key")
            require(lowerHex(publicKey, 64)) { "Invalid managed resource identity" }
            val metadata = value.getJSONObject("metadata")
            val copied = TreeMap<String, String>()
            metadata.keys().forEach { key -> copied[key] = metadata.string(key) }
            return ManagedResourceRecord(key, value.string("display_name"), value.string("kind"), publicKey,
                Collections.unmodifiableMap(copied))
        }
    }
}

internal class ManagedSyncPoint private constructor(
    val id: String,
    val displayName: String,
    val resources: List<ManagedResourceKey>,
) {
    fun toJson() = JSONObject().put("id", id).put("display_name", displayName).put("kind", "folder")
        .put("schema_version", 1).put("resources", JSONArray().apply { resources.forEach { put(it.toJson()) } })
    override fun equals(other: Any?) = other is ManagedSyncPoint && id == other.id &&
        displayName == other.displayName && resources == other.resources
    override fun hashCode() = listOf(id, displayName, resources).hashCode()
    companion object {
        fun fromJson(value: JSONObject): ManagedSyncPoint {
            value.only("id", "display_name", "kind", "schema_version", "resources")
            val id = value.string("id")
            val name = value.string("display_name")
            require(lowerHex(id, 32) && validName(name)) { "Invalid managed folder descriptor" }
            require(value.string("kind") == "folder" && value.unsignedLong("schema_version") == 1L) {
                "Only version-one folder sync points can be managed as folders"
            }
            val rows = value.getJSONArray("resources")
            require(rows.length() == 3) { "A managed folder needs its exact three resources" }
            val resources = (0 until rows.length()).map { ManagedResourceKey.fromJson(rows.getJSONObject(it)) }
            require(resources.distinct().size == resources.size) { "Duplicate folder resource" }
            return ManagedSyncPoint(id, name, Collections.unmodifiableList(resources))
        }
    }
}

internal sealed interface ManagedFolderDescriptor {
    val setId: String
    val name: String
    fun toJson(): JSONObject

    data class CenteralSyncV1(override val setId: String, override val name: String) : ManagedFolderDescriptor {
        init { require(lowerHex(setId, 32) && validName(name)) }
        override fun toJson() = JSONObject().put("kind", "centeral_sync_v1")
            .put("descriptor", JSONObject().put("set_id", setId).put("name", name))
    }
    data class SyncPointV1(val point: ManagedSyncPoint) : ManagedFolderDescriptor {
        override val setId get() = point.id
        override val name get() = point.displayName
        override fun toJson() = JSONObject().put("kind", "sync_point_v1").put("descriptor", point.toJson())
    }
    companion object {
        fun fromJson(value: JSONObject): ManagedFolderDescriptor {
            value.only("kind", "descriptor")
            val descriptor = value.getJSONObject("descriptor")
            return when (value.string("kind")) {
                "centeral_sync_v1" -> {
                    descriptor.only("set_id", "name")
                    CenteralSyncV1(descriptor.string("set_id"), descriptor.string("name"))
                }
                "sync_point_v1" -> SyncPointV1(ManagedSyncPoint.fromJson(descriptor))
                else -> error("Unknown managed folder format")
            }
        }
    }
}

internal class ManagedSyncIntent private constructor(
    val expectedAccount: String,
    val descriptor: ManagedFolderDescriptor,
    val expectedBundle: List<ManagedResourceRecord>,
    val suggestedName: String,
) {
    fun validateFor(appId: String) {
        require(validOpaque(appId) && lowerHex(expectedAccount, 64)) { "Invalid managed account or application identity" }
        require(validName(suggestedName)) { "Invalid folder name" }
        val id = descriptor.setId
        val expected = mapOf("sync/$id/files" to "hyperdrive", "sync/$id/manifest" to "key_value",
            "sync/$id/entries" to "append_only_log")
        require(expectedBundle.size == 3 && expectedBundle.map { it.key.resourceId }.toSet() == expected.keys) {
            "A managed folder requires its exact complete resource bundle"
        }
        expectedBundle.forEach { resource ->
            require(resource.key.appId == appId && resource.kind == expected[resource.key.resourceId]) {
                "Managed folder resources belong to a different application or format"
            }
            require(resource.metadata["centeralsync.set_id"] == id && resource.metadata["centeralsync.alpha"] == "true") {
                "Managed folder metadata does not match the existing bundle"
            }
            require(resource.metadata["centeralsync.name"]?.let { it == descriptor.name } != false) {
                "Managed folder name metadata changed"
            }
        }
        (descriptor as? ManagedFolderDescriptor.SyncPointV1)?.let { typed ->
            require(typed.point.resources.all { it.appId == appId } &&
                typed.point.resources.toSet() == expectedBundle.map { it.key }.toSet()) {
                "The advertised folder descriptor does not match the bundle"
            }
            expectedBundle.forEach { resource ->
                val encoded = checkNotNull(resource.metadata[SYNC_POINT_METADATA]) { "Folder descriptor is not advertised" }
                require(encoded.toByteArray(Charsets.UTF_8).size <= 4096) { "Advertised folder descriptor exceeds its format limit" }
                require(ManagedSyncPoint.fromJson(JSONObject(encoded)) == typed.point) {
                    "A resource advertises a different folder descriptor"
                }
            }
        }
    }
    fun toJson() = JSONObject().put("expected_account", expectedAccount).put("descriptor", descriptor.toJson())
        .put("expected_bundle", JSONArray().apply { expectedBundle.forEach { put(it.toJson()) } })
        .put("suggested_name", suggestedName)
    override fun equals(other: Any?) = other is ManagedSyncIntent && expectedAccount == other.expectedAccount &&
        descriptor == other.descriptor && expectedBundle == other.expectedBundle && suggestedName == other.suggestedName
    override fun hashCode() = listOf(expectedAccount, descriptor, expectedBundle, suggestedName).hashCode()
    companion object {
        const val SYNC_POINT_METADATA = "centeral.sync_point.v1"
        fun fromJson(appId: String, value: JSONObject): ManagedSyncIntent {
            value.only("expected_account", "descriptor", "expected_bundle", "suggested_name")
            val rows = value.getJSONArray("expected_bundle")
            require(rows.length() == 3) { "A managed folder needs exactly three resource records" }
            return ManagedSyncIntent(value.string("expected_account"), ManagedFolderDescriptor.fromJson(value.getJSONObject("descriptor")),
                Collections.unmodifiableList((0 until rows.length()).map { ManagedResourceRecord.fromJson(rows.getJSONObject(it)) }),
                value.string("suggested_name")).also { it.validateFor(appId) }
        }
    }
}

internal data class ManagedSyncRequestRecord private constructor(
    val appId: String,
    val operationId: ManagedSyncOperationId,
    val intent: ManagedSyncIntent,
    val revision: Long,
    val status: ManagedSyncStatus,
    val attachmentId: String?,
    val selectedMode: ManagedSyncMode?,
) {
    init {
        require(revision >= 0) { "Invalid unsigned managed revision" }
        intent.validateFor(appId)
    }
    /** Revisions above Long.MAX_VALUE are explicitly unsupported, never wrapped/coerced. */
    fun toJson() = JSONObject().put("app_id", appId).put("operation_id", operationId.toJson()).put("intent", intent.toJson())
        .put("revision", revision).put("status", status.wire).put("attachment_id", attachmentId ?: JSONObject.NULL)
        .put("selected_mode", selectedMode?.wire ?: JSONObject.NULL)
    companion object {
        fun fromJson(value: JSONObject): ManagedSyncRequestRecord {
            value.only(setOf("app_id", "operation_id", "intent", "revision", "status"), setOf("attachment_id", "selected_mode"))
            val appId = value.string("app_id")
            val attachment = value.optionalString("attachment_id")
            return ManagedSyncRequestRecord(appId, ManagedSyncOperationId.fromJson(value.getJSONObject("operation_id")),
                ManagedSyncIntent.fromJson(appId, value.getJSONObject("intent")), value.unsignedLong("revision"),
                ManagedSyncStatus.parse(value.string("status")), attachment,
                value.optionalString("selected_mode")?.let(ManagedSyncMode::parse))
        }
    }
}

private fun lowerHex(value: String, length: Int) = value.length == length && value.all { it in '0'..'9' || it in 'a'..'f' }
private fun validOpaque(value: String) = value.isNotEmpty() && value.toByteArray(Charsets.UTF_8).size <= 1024
private fun validName(value: String) = value.isNotBlank() && value.toByteArray(Charsets.UTF_8).size <= 256 && value.none(Char::isISOControl)
private fun JSONObject.string(key: String): String = get(key).let { require(it is String) { "Invalid string field: $key" }; it }
private fun JSONObject.optionalString(key: String): String? = if (!has(key) || isNull(key)) null else string(key)
private fun JSONObject.unsignedLong(key: String, positive: Boolean = false): Long {
    val value = get(key)
    require(value is Int || value is Long) { "Managed integer field $key is not exactly representable on Android" }
    val number = (value as Number).toLong()
    require(number >= if (positive) 1L else 0L) { "Invalid unsigned managed integer: $key" }
    return number
}
private fun JSONObject.only(vararg keys: String) = only(keys.toSet(), emptySet())
private fun JSONObject.only(required: Set<String>, optional: Set<String>) {
    val actual = keys().asSequence().toSet()
    require(actual.containsAll(required) && actual.all { it in required || it in optional }) { "Unexpected managed sync fields" }
}
