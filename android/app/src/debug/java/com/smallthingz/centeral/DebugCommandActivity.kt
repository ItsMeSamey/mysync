package com.smallthingz.centeral

import android.app.Activity
import android.os.Bundle
import android.util.Log
import android.util.Base64
import java.io.File

/** Debug-build-only command surface for deterministic ADB integration tests. */
class DebugCommandActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        RustBridge.initialize(this)
        runCatching { CenteralBackgroundService.start(this) }
        File(filesDir, RESULT_FILE).delete()
        Thread {
            val result = runCatching {
                RustBridge.nativeBootstrap(filesDir.absolutePath)
                when (val command = intent.getStringExtra("command") ?: "snapshot") {
                    "bootstrap" -> RustBridge.nativeBootstrap(filesDir.absolutePath)
                    "create-account" -> RustBridge.nativeCreateAccount()
                    "restore-account" -> RustBridge.nativeRestoreAccount(payload("seed"))
                    "join-device" -> RustBridge.nativeJoinDeviceInvite(
                        payload("invite"),
                        intent.getStringExtra("device_name").orEmpty().ifBlank { android.os.Build.MODEL },
                        intent.getStringExtra("platform").orEmpty().ifBlank { "Android" },
                    )
                    "snapshot" -> RustBridge.nativeSnapshot()
                    "request" -> RustBridge.nativeRequest(
                        intent.getStringExtra("app_id").orEmpty().ifBlank {
                            "com.smallthingz.centeral.debug"
                        },
                        payload("request"),
                    )
                    "export-secret" -> RustBridge.nativeExportSecret()
                    "logout" -> RustBridge.nativeLogout()
                    else -> error("unknown debug command: $command")
                }
            }.fold(
                onSuccess = { "{\"ok\":true,\"value\":${org.json.JSONObject.quote(it)}}" },
                onFailure = { "{\"ok\":false,\"error\":${org.json.JSONObject.quote(it.message)}}" },
            )
            File(filesDir, RESULT_FILE).writeText(result)
            Log.i(TAG, "command finished; read with: adb shell run-as $packageName cat files/$RESULT_FILE")
            runOnUiThread { finish() }
        }.start()
    }

    private fun required(name: String): String =
        intent.getStringExtra(name)?.takeIf { it.isNotBlank() }
            ?: error("missing --es $name VALUE")

    private fun payload(name: String): String =
        intent.getStringExtra("${name}_base64")?.takeIf { it.isNotBlank() }?.let {
            String(Base64.decode(it, Base64.DEFAULT), Charsets.UTF_8)
        } ?: required(name)

    companion object {
        private const val TAG = "CenteralDebug"
        private const val RESULT_FILE = "debug-command-result.json"
    }
}
