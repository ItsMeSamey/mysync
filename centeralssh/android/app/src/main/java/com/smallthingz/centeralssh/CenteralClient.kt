package com.smallthingz.centeralssh

import android.content.ContentResolver
import android.net.Uri
import android.os.Bundle
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

data class HostRecord(
    val serviceId: String,
    val name: String,
    val accountId: String,
    val deviceId: String,
    val deviceName: String,
    val tunnelId: String,
)

data class LocalForward(val id: String, val host: String, val port: Int)

data class PublishedService(
    val id: String = UUID.randomUUID().toString().replace("-", ""),
    val name: String,
    val host: String,
    val port: Int,
)

class CenteralClient(private val resolver: ContentResolver) {
    private val uri = Uri.parse("content://com.smallthingz.centeral.ipc")

    fun discover(): List<HostRecord> {
        register()
        data(request(JSONObject().put("operation", "get_identity"))).getString("public_key")
        val devices = dataArray(request(JSONObject().put("operation", "list_devices")))
        val current = (0 until devices.length()).map { devices.getJSONObject(it) }.firstOrNull { it.optBoolean("current") }?.getString("id")
        val resources = dataArray(request(JSONObject().put("operation", "list_resources")))
        return (0 until resources.length()).mapNotNull { index ->
            val resource = resources.getJSONObject(index)
            val key = resource.getJSONObject("key")
            if (key.getString("app_id") != APP_ID || resource.getString("kind") != "key_value") return@mapNotNull null
            val response = request(JSONObject().put("operation", "kv_get").put("resource_id", key.getString("resource_id")).put("key", "service"))
            val bytes = response.optJSONArray("data") ?: return@mapNotNull null
            parseHostRecord(bytes, current)
        }.distinctBy { Triple(it.accountId, it.deviceId, it.serviceId) }.sortedBy { it.name.lowercase() }
    }

    fun open(host: HostRecord): LocalForward {
        register()
        val local = data(request(JSONObject().put("operation", "get_identity"))).getString("public_key")
        val target = if (host.accountId == local) {
            JSONObject().put("type", "device").put("device_id", host.deviceId)
        } else {
            JSONObject().put("type", "account").put("public_key", host.accountId)
        }
        val value = data(request(JSONObject().put("operation", "open_local_tcp_forward").put("target", target).put("tunnel_id", host.tunnelId)))
        return LocalForward(value.getString("id"), value.getString("host"), value.getInt("port"))
    }

    fun publish(service: PublishedService) {
        require(service.host.isNotBlank() && service.port in 1..65535) { "Invalid shell endpoint" }
        register()
        request(
            JSONObject()
                .put("operation", "register_tunnel")
                .put("id", service.id)
                .put("display_name", service.name)
                .put("transport", "tcp")
                .put("host", service.host)
                .put("port", service.port),
        )
        val identity = data(request(JSONObject().put("operation", "get_identity")))
        val devices = dataArray(request(JSONObject().put("operation", "list_devices")))
        val device = (0 until devices.length())
            .map { devices.getJSONObject(it) }
            .firstOrNull { it.optBoolean("current") }
            ?: error("Centeral has no current device")
        val resourceId = "hosts/${device.getString("id")}/${service.id}"
        request(
            JSONObject()
                .put("operation", "register_resource")
                .put("id", resourceId)
                .put("display_name", service.name)
                .put("kind", "key_value")
                .put(
                    "metadata",
                    JSONObject()
                        .put("centeralssh.kind", "host")
                        .put("centeralssh.device_id", device.getString("id")),
                ),
        )
        val record = JSONObject()
            .put("service_id", service.id)
            .put("name", service.name)
            .put("account_id", identity.getString("public_key"))
            .put("device_id", device.getString("id"))
            .put("device_name", device.getString("name"))
            .put("tunnel_id", service.id)
            .put("active", true)
            .put("updated_at", System.currentTimeMillis())
            .put("group_ids", JSONArray())
        val bytes = JSONArray().apply {
            record.toString().encodeToByteArray().forEach { put(it.toInt() and 0xff) }
        }
        request(
            JSONObject()
                .put("operation", "kv_put")
                .put("resource_id", resourceId)
                .put("key", "service")
                .put("value", bytes),
        )
    }

    fun close(id: String) { request(JSONObject().put("operation", "close_local_forward").put("forward_id", id), allowMissing = true) }

    fun unpublish(id: String) {
        register()
        val devices = dataArray(request(JSONObject().put("operation", "list_devices")))
        val current = (0 until devices.length()).map { devices.getJSONObject(it) }
            .firstOrNull { it.optBoolean("current") } ?: error("Centeral has no current device")
        val resourceId = "hosts/${current.getString("id")}/$id"
        val resources = dataArray(request(JSONObject().put("operation", "list_resources")))
        val present = (0 until resources.length()).any {
            val key = resources.getJSONObject(it).getJSONObject("key")
            key.getString("app_id") == APP_ID && key.getString("resource_id") == resourceId
        }
        if (present) {
            val bytes = request(JSONObject().put("operation", "kv_get").put("resource_id", resourceId).put("key", "service")).optJSONArray("data")
            if (bytes != null) {
                val record = JSONObject(ByteArray(bytes.length()) { bytes.getInt(it).toByte() }.decodeToString())
                    .put("active", false).put("updated_at", System.currentTimeMillis())
                val value = JSONArray().apply { record.toString().encodeToByteArray().forEach { put(it.toInt() and 0xff) } }
                request(JSONObject().put("operation", "kv_put").put("resource_id", resourceId).put("key", "service").put("value", value))
            }
        }
        val tunnels = dataArray(request(JSONObject().put("operation", "list_tunnels")))
        if ((0 until tunnels.length()).any { tunnels.getJSONObject(it).getString("id") == id }) {
            request(JSONObject().put("operation", "remove_tunnel").put("tunnel_id", id))
        }
    }

    private fun register() { request(JSONObject().put("operation", "register_app").put("display_name", "CenteralSSH").put("protocols", JSONArray())) }

    private fun request(value: JSONObject, allowMissing: Boolean = false): JSONObject {
        val extras = Bundle().apply { putString("app_id", APP_ID); putString("request", value.toString()) }
        val result = resolver.call(uri, "request", null, extras)?.getString("response")
            ?: error("Centeral did not return a response")
        val response = JSONObject(result)
        if (response.getString("result") == "error") {
            val failure = response.optJSONObject("data")
            if (!allowMissing || failure?.optString("code") != "not_found") {
                error(failure?.optString("message") ?: "Centeral rejected the request")
            }
        }
        return response
    }

    private fun data(response: JSONObject): JSONObject = response.getJSONObject("data")
    private fun dataArray(response: JSONObject): JSONArray = response.getJSONArray("data")

    companion object {
        const val APP_ID = "com.smallthingz.centeralssh"

        internal fun parseHostRecord(bytes: JSONArray, currentDevice: String?): HostRecord? = try {
            val value = JSONObject(ByteArray(bytes.length()) { bytes.getInt(it).toByte() }.decodeToString())
            if (!value.optBoolean("active") || value.getString("device_id") == currentDevice) null
            else HostRecord(
                value.getString("service_id"), value.getString("name"), value.getString("account_id"),
                value.getString("device_id"), value.getString("device_name"), value.getString("tunnel_id"),
            )
        } catch (_: org.json.JSONException) { null }
    }
}
