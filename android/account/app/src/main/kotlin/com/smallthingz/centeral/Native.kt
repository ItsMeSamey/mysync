package com.smallthingz.centeral

import android.app.*
import android.content.*
import org.json.JSONObject
import java.io.File
import java.util.concurrent.ScheduledThreadPoolExecutor
import java.util.concurrent.TimeUnit.SECONDS

internal val deadlines = ScheduledThreadPoolExecutor(1).apply { removeOnCancelPolicy = true }

internal fun Context.launch(tool: String, vararg args: String): Process {
    val home = filesDir
    val command = File(applicationInfo.nativeLibraryDir, "libcenteral-$tool.so")
    return ProcessBuilder(command.absolutePath, *args).apply {
        directory(home)
        redirectError(ProcessBuilder.Redirect.to(File("/dev/null")))
        environment().apply {
            put("HOME", home.absolutePath)
            put("XDG_CONFIG_HOME", File(home,"config").absolutePath)
            put("XDG_DATA_HOME", File(home,"data").absolutePath)
            put("XDG_RUNTIME_DIR", File(home,"run").absolutePath)
            put("TMPDIR", cacheDir.absolutePath)
        }
    }.start()
}

internal fun Process.reply(input: ByteArray, seconds: Long, limit: Int): String {
    val timeout = deadlines.schedule({ destroyForcibly() }, seconds, SECONDS)
    try {
        outputStream.use { it.write(input) }
        val bytes = inputStream.use { it.readNBytes(limit+1) }
        check(bytes.size <= limit && waitFor(2, SECONDS) && exitValue() == 0)
        return String(bytes, Charsets.UTF_8).trim()
    } finally {
        timeout.cancel(false)
        if (isAlive) destroyForcibly()
    }
}

internal fun Context.account(request: JSONObject): JSONObject {
    val seconds = if (request.getString("op") == "join") 640L else 45L
    return JSONObject(launch("account").reply(request.toString().toByteArray(), seconds, 1 shl 20))
}

class PeerService : Service() {
    private var child: Process? = null
    override fun onBind(intent: Intent?) = null
    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (child?.isAlive == true) return START_NOT_STICKY
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(NotificationChannel("peer", "Device sync", NotificationManager.IMPORTANCE_LOW))
        val open = PendingIntent.getActivity(this, 0, Intent().setClassName(this, "$packageName.MainActivity"), PendingIntent.FLAG_IMMUTABLE)
        startForeground(1, Notification.Builder(this, "peer")
            .setContentTitle("Centeral").setContentText("Device sync is running")
            .setSmallIcon(R.drawable.centeral_mark).setContentIntent(open).setOngoing(true).build())
        val service = runCatching { launch("provider") }.getOrNull()
        if (service == null) stopSelf(startId) else {
            child = service
            service.outputStream.close()
            Thread { service.waitFor(); stopSelf(startId) }.start()
        }
        return START_NOT_STICKY
    }
    override fun onTimeout(startId: Int, fgsType: Int) { stopSelf() }
    override fun onDestroy() {
        child?.destroy()
        super.onDestroy()
    }
}
