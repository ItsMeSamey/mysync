package com.smallthingz.centeralsync

import android.content.ContentResolver
import android.net.Uri
import android.os.Bundle
import org.json.JSONArray
import org.json.JSONObject

internal data class ValueRange(val bytes: ByteArray?, val contentHash: String?, val totalSize: Long)

class CenteralClient(private val resolver: ContentResolver) {
    fun request(operation: JSONObject): JSONObject {
        val requestJson = operation.toString()
        require(requestJson.length <= 192 * 1024) { "Sync request exceeds Android's transfer limit" }
        val extras = Bundle().apply {
            putString("app_id", APP_ID)
            putString("request", requestJson)
        }
        val response = resolver.call(URI, "request", null, extras)
            ?.getString("response")
            ?: error("Centeral is not installed, open, or signed in")
        val json = JSONObject(response)
        if (json.optString("response") == "error" || json.optString("result") == "error") {
            val data = json.optJSONObject("data")
            error(data?.optString("message") ?: "Centeral rejected the request")
        }
        return json
    }

    fun registerApp() {
        request(JSONObject().apply {
            put("operation", "register_app")
            put("display_name", "CenteralSync")
            put("protocols", JSONArray())
        })
    }

    fun registerResource(id: String, name: String, kind: String, metadata: JSONObject) {
        request(JSONObject().apply {
            put("operation", "register_resource")
            put("id", id)
            put("display_name", name)
            put("kind", kind)
            put("metadata", metadata)
        })
    }

    fun listResources(): JSONArray = request(JSONObject().put("operation", "list_resources"))
        .getJSONArray("data")

    fun groups(): JSONArray = request(JSONObject().put("operation", "list_groups"))
        .getJSONArray("data")

    fun share(groupId: String, resourceId: String, enabled: Boolean) {
        request(JSONObject().apply {
            put("operation", if (enabled) "share_resource" else "unshare_resource")
            put("group_id", groupId)
            put("resource_id", resourceId)
        })
    }

    internal fun kvGetSnapshotRange(resourceId: String, key: String, offset: Long, expectedHash: String?): ValueRange {
        require(offset >= 0) { "Invalid manifest read offset" }
        val data = request(JSONObject().apply {
            put("operation", "kv_get_snapshot_range")
            put("resource_id", resourceId)
            put("key", key)
            put("offset", offset)
            put("length", CHUNK_SIZE)
            expectedHash?.let { put("expected_hash", it) }
        }).getJSONObject("data")
        val value = data.get("value")
        val bytes = if (value == JSONObject.NULL) null else (value as JSONArray).bytes()
        val hashValue = data.get("content_hash")
        val hash = if (hashValue == JSONObject.NULL) null else hashValue.let {
            require(it is String && Regex("[0-9a-f]{64}").matches(it)) { "Invalid manifest snapshot hash" }; it
        }
        val sizeValue = data.get("total_size")
        require(sizeValue is Int || sizeValue is Long) { "Invalid manifest snapshot size" }
        val size = (sizeValue as Number).toLong()
        require(size >= 0 && (bytes != null || (hash == null && size == 0L))) { "Invalid missing manifest snapshot" }
        require(bytes == null || (hash != null && bytes.size <= CHUNK_SIZE)) { "Invalid manifest snapshot range" }
        return ValueRange(bytes, hash, size)
    }

    fun kvPut(resourceId: String, key: String, bytes: ByteArray) {
        request(JSONObject().apply {
            put("operation", "kv_put")
            put("resource_id", resourceId)
            put("key", key)
            put("value", bytes.json())
        })
    }

    fun logRead(resourceId: String, start: Long): List<ByteArray> {
        val blocks = request(JSONObject().apply {
            put("operation", "log_read")
            put("resource_id", resourceId)
            put("start", start)
            put("limit", 1)
        }).getJSONArray("data")
        check(blocks.length() <= 1) { "Centeral returned too many log records" }
        return (0 until blocks.length()).map { blocks.getJSONArray(it).bytes() }
    }

    fun logAppend(resourceId: String, record: ByteArray) {
        require(record.size <= 16 * 1024) { "Sync entry exceeds Android's transfer limit" }
        request(JSONObject().apply {
            put("operation", "log_append")
            put("resource_id", resourceId)
            put("block", record.json())
        })
    }

    fun fileGetRange(resourceId: String, path: String, offset: Int, length: Int): ByteArray? {
        require(offset >= 0 && length in 1..CHUNK_SIZE) { "Invalid file read range" }
        val data = request(JSONObject().apply {
            put("operation", "file_get_range")
            put("resource_id", resourceId)
            put("path", path)
            put("offset", offset)
            put("length", length)
        }).get("data")
        return if (data == JSONObject.NULL) null else (data as JSONArray).bytes()
    }

    fun filePut(resourceId: String, path: String, bytes: ByteArray) {
        request(JSONObject().apply {
            put("operation", "file_put")
            put("resource_id", resourceId)
            put("path", path)
            put("bytes", bytes.json())
        })
    }

    fun fileDelete(resourceId: String, path: String) {
        request(JSONObject().apply {
            put("operation", "file_delete")
            put("resource_id", resourceId)
            put("path", path)
        })
    }

    companion object {
        const val APP_ID = "com.smallthingz.centeralsync"
        private val URI = Uri.parse("content://com.smallthingz.centeral.ipc")
    }
}

fun ByteArray.json() = JSONArray().also { array -> forEach { array.put(it.toInt() and 0xff) } }
fun JSONArray.bytes() = ByteArray(length()) { index ->
    val value = get(index)
    require(value is Int && value in 0..255) { "Centeral returned an invalid byte" }
    value.toByte()
}

