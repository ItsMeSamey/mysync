package com.smallthingz.centeral

import android.app.Activity
import android.os.Bundle
import android.util.Log
import android.util.Base64
import android.util.AtomicFile
import android.system.Os
import android.system.OsConstants
import java.io.File
import java.io.FileInputStream
import java.nio.ByteBuffer
import java.nio.charset.CodingErrorAction
import org.json.JSONObject

/** Debug-build-only command surface for deterministic ADB integration tests. */
class DebugCommandActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        RustBridge.initialize(this)
        runCatching { CenteralBackgroundService.start(this) }
        File(filesDir, RESULT_FILE).delete()
        Thread {
            val requestId = intent.getStringExtra("request_id")
            val result = runCatching {
                require(requestId == null || requestId.matches(Regex("[0-9a-fA-F]{32}"))) {
                    "request_id must contain 32 hexadecimal characters"
                }
                require(!intent.hasExtra("request_file") || intent.getStringExtra("command") == "request") {
                    "request_file is supported only for provider requests"
                }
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
                        requestPayload(),
                    )
                    "export-secret" -> RustBridge.nativeExportSecret()
                    "logout" -> RustBridge.nativeLogout()
                    else -> error("unknown debug command: $command")
                }
            }.fold(
                onSuccess = { JSONObject().put("ok", true).put("value", it) },
                onFailure = { JSONObject().put("ok", false).put("error", it.message ?: "Command failed") },
            )
            requestId?.let { result.put("request_id", it) }
            val resultFile = AtomicFile(File(filesDir, RESULT_FILE))
            val output = resultFile.startWrite()
            try {
                output.write(result.toString().toByteArray(Charsets.UTF_8))
                resultFile.finishWrite(output)
            } catch (failure: Exception) {
                resultFile.failWrite(output)
                throw failure
            }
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

    private fun requestPayload(): String {
        val name = intent.getStringExtra("request_file") ?: return payload("request")
        require(name == REQUEST_FILE) { "request_file must be $REQUEST_FILE" }
        // Open once without following symlinks, then bound reads on that descriptor.
        val descriptor = Os.open(
            File(filesDir, name).path,
            OsConstants.O_RDONLY or OPEN_CLOEXEC or OsConstants.O_NOFOLLOW or OsConstants.O_NONBLOCK,
            0,
        )
        return FileInputStream(descriptor).use { input ->
            val stat = Os.fstat(descriptor)
            require(OsConstants.S_ISREG(stat.st_mode)) { "request_file must be a regular file" }
            require(stat.st_size in 1..MAX_REQUEST_BYTES.toLong()) { "request_file exceeds the 32 MiB limit or is empty" }
            val bytes = ByteArray(stat.st_size.toInt())
            var offset = 0
            while (offset < bytes.size) {
                val count = input.read(bytes, offset, bytes.size - offset)
                check(count > 0) { "request_file changed while being read" }
                offset += count
            }
            check(input.read() == -1) { "request_file changed while being read" }
            Charsets.UTF_8.newDecoder()
                .onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT)
                .decode(ByteBuffer.wrap(bytes))
                .toString()
        }
    }

    companion object {
        private const val TAG = "CenteralDebug"
        private const val RESULT_FILE = "debug-command-result.json"
        private const val REQUEST_FILE = "quality-request.json"
        private const val MAX_REQUEST_BYTES = 32 * 1024 * 1024
        // Android 8.0 already supports this atomic Linux open flag, but its
        // OsConstants field becomes public only in API 27. Bionic uses 02000000.
        private const val OPEN_CLOEXEC = 0x80000
    }
}
