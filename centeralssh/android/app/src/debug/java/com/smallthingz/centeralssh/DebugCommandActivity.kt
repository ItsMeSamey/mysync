package com.smallthingz.centeralssh

import android.app.Activity
import android.os.Bundle
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.net.Socket

/** Debug-build-only ADB surface for physical-device tunnel verification. */
class DebugCommandActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        File(filesDir, RESULT_FILE).delete()
        Thread {
            val result = runCatching {
                val client = CenteralClient(contentResolver)
                when (intent.getStringExtra("command") ?: "discover") {
                    "discover" -> JSONArray(client.discover().map(::hostJson)).toString()
                    "publish" -> {
                        client.publish(
                            PublishedService(
                                id = required("id"),
                                name = required("name"),
                                host = intent.getStringExtra("host").orEmpty().ifBlank { "127.0.0.1" },
                                port = required("port").toInt(),
                            ),
                        )
                        "published"
                    }
                    "start-shell-server" -> LocalShellServer.start().toString()
                    "exec" -> execute(client)
                    else -> error("unknown command")
                }
            }.fold(
                onSuccess = { JSONObject().put("ok", true).put("value", it).toString() },
                onFailure = {
                    Log.e(TAG, "command failed", it)
                    JSONObject()
                        .put("ok", false)
                        .put("error", it.message ?: it.javaClass.name)
                        .toString()
                },
            )
            File(filesDir, RESULT_FILE).writeText(result)
            Log.i(TAG, "command finished")
            runOnUiThread { finish() }
        }.apply { name = "centeralssh-debug-command"; start() }
    }

    private fun execute(client: CenteralClient): String {
        val host = client.discover().firstOrNull {
            intent.getStringExtra("service_id")?.let { id -> it.serviceId == id } ?: true
        } ?: error("remote shell service not found")
        val forward = client.open(host)
        try {
            Socket(forward.host, forward.port).use { socket ->
                socket.soTimeout = 20_000
                socket.getOutputStream().apply {
                    write((required("remote_command") + "\nexit\n").encodeToByteArray())
                    flush()
                }
                return socket.getInputStream().readBytes().decodeToString()
            }
        } finally {
            runCatching { client.close(forward.id) }
        }
    }

    private fun required(name: String): String =
        intent.getStringExtra(name)?.takeIf { it.isNotBlank() } ?: error("missing $name")

    private fun hostJson(host: HostRecord) = JSONObject()
        .put("service_id", host.serviceId)
        .put("name", host.name)
        .put("account_id", host.accountId)
        .put("device_id", host.deviceId)
        .put("device_name", host.deviceName)
        .put("tunnel_id", host.tunnelId)

    companion object {
        private const val TAG = "CenteralSshDebug"
        private const val RESULT_FILE = "debug-command-result.json"
    }
}
