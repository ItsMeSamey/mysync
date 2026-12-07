package com.smallthingz.centeral.managedsync

import com.smallthingz.centeralsync.SyncOwnerChangedException
import com.smallthingz.centeralsync.SyncProviderTransport
import org.json.JSONArray
import org.json.JSONObject

/** Adapts the existing folder engine to a real typed native cycle, never to nativeRequest. */
internal class ManagedCycleTransport(
    private val native: NativeManagedSync,
    private val record: ManagedSyncRequestRecord,
    private val receipt: ManagedCycleReceipt,
) : SyncProviderTransport {
    init {
        check(record.intent.expectedAccount == native.binding.account && receipt.account == native.binding.account &&
            receipt.providerInstance == native.providerInstance() && receipt.appId == record.appId &&
            receipt.operationId == record.operationId && receipt.approvalRevision == record.revision &&
            receipt.attachmentId == record.attachmentId && receipt.selectedMode == record.selectedMode &&
            record.status == ManagedSyncStatus.Approved)
    }
    override val providerGeneration get() = native.binding.providerGeneration
    override fun forAccount(accountId: String, expectedHostGeneration: Long?, expectedProviderGeneration: String?): SyncProviderTransport {
        if (accountId != receipt.account || expectedHostGeneration?.let { it != native.binding.accountGeneration } == true ||
            expectedProviderGeneration?.let { it != providerGeneration } == true) {
            throw SyncOwnerChangedException("Application folder owner changed")
        }
        return this
    }
    override fun request(requestJson: String, expectedAccount: String?): String {
        val request = JSONObject(requestJson)
        val operation = request.text("operation")
        check(expectedAccount == receipt.account || (operation == "get_identity" && expectedAccount == null))
        fun resource(suffix: String) {
            check(request.text("resource_id") == "sync/${record.intent.descriptor.setId}/$suffix") {
                "The folder engine requested a different resource"
            }
        }
        fun nativeReply(op: ManagedDataOperation, kind: String): JSONObject = native.execute(receipt, op).also {
            check(it.text("kind") == kind) { "Unexpected managed data reply" }
        }
        fun response(result: String, data: Any) = JSONObject().put("result", result).put("data", data).toString()
        return when (operation) {
            "get_identity" -> {
                request.fields("operation")
                bundle()
                response("identity", JSONObject().put("public_key", receipt.account))
            }
            "list_resources" -> {
                request.fields("operation")
                response("resources", bundle().getJSONArray("resources"))
            }
            "get_resource_access" -> {
                request.fields("operation", "resource_id", "expected_public_key")
                val requested = record.intent.expectedBundle.singleOrNull { it.key.resourceId == request.text("resource_id") }
                    ?: error("Unknown managed folder resource")
                check(request.text("expected_public_key") == requested.publicKey)
                val access = bundle().getJSONArray("access")
                val matches = (0 until access.length()).map(access::getJSONObject).filter {
                    val key = it.getJSONObject("key")
                    key.text("app_id") == record.appId && key.text("resource_id") == requested.key.resourceId
                }
                val row = matches.single()
                check(row.text("public_key") == requested.publicKey && row.get("can_read") is Boolean && row.get("can_write") is Boolean)
                response("resource_access", row)
            }
            "kv_get_snapshot_range" -> {
                request.fields(setOf("operation", "resource_id", "key", "offset", "length"), setOf("expected_hash"))
                resource("manifest"); check(request.text("key") == "manifest")
                val reply = nativeReply(ManagedDataOperation.ManifestGetRange(request.number("offset"), request.rangeLength(),
                    if (request.has("expected_hash")) request.text("expected_hash") else null), "value_range")
                response("value_range", JSONObject().put("value", reply.get("value"))
                    .put("content_hash", reply.get("content_hash")).put("total_size", reply.get("total_size")))
            }
            "log_read" -> {
                request.fields("operation", "resource_id", "start", "limit"); resource("entries")
                val limit = request.number("limit").also { require(it in 1..64) }.toInt()
                response("blocks", nativeReply(ManagedDataOperation.EntriesRead(request.number("start"), limit), "blocks").getJSONArray("blocks"))
            }
            "file_get_range" -> {
                request.fields("operation", "resource_id", "path", "offset", "length"); resource("files")
                response("value", nativeReply(ManagedDataOperation.FileGetRange(request.text("path"), request.number("offset"),
                    request.rangeLength()), "value").get("value"))
            }
            "file_put" -> {
                request.fields("operation", "resource_id", "path", "bytes"); resource("files")
                nativeReply(ManagedDataOperation.FilePut(request.text("path"), request.getJSONArray("bytes").bytes()), "applied")
                response("ok", JSONObject.NULL)
            }
            "log_append" -> {
                request.fields("operation", "resource_id", "block"); resource("entries")
                nativeReply(ManagedDataOperation.EntriesAppend(request.getJSONArray("block").bytes()), "applied")
                response("ok", JSONObject.NULL)
            }
            else -> error("This operation is not available to an application folder worker")
        }
    }
    private fun bundle(): JSONObject {
        val value = native.execute(receipt, ManagedDataOperation.Bundle)
        check(value.text("kind") == "bundle" && value.text("provider_instance") == receipt.providerInstance)
        check(ManagedSyncRequestRecord.fromJson(value.getJSONObject("approval")) == record)
        val resources = value.getJSONArray("resources")
        val parsed = (0 until resources.length()).map { ManagedResourceRecord.fromJson(resources.getJSONObject(it)) }
        check(parsed.size == 3 && parsed.toSet() == record.intent.expectedBundle.toSet()) { "The approved resource bundle changed" }
        return value
    }
}
private fun JSONObject.text(key: String): String = get(key).let { require(it is String); it }
private fun JSONObject.number(key: String): Long = get(key).let {
    require(it is Long || it is Int); (it as Number).toLong().also { value -> require(value >= 0) }
}
private fun JSONObject.rangeLength() = number("length").also { require(it in 1..32768) }.toInt()
private fun JSONObject.fields(vararg names: String) = fields(names.toSet(), emptySet())
private fun JSONObject.fields(required: Set<String>, optional: Set<String>) {
    val keys = keys().asSequence().toSet()
    require(keys.containsAll(required) && keys.all { it in required || it in optional })
}
private fun JSONArray.bytes(): ByteArray {
    require(length() <= 32768)
    return ByteArray(length()) { index -> get(index).let { require(it is Int && it in 0..255); it.toByte() } }
}
