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
    companion object {
        @Volatile private var session: UnlockedSession? = null
        internal fun unlockedNonce() = session?.copyNonce()
    }
    @Volatile private var child: Process? = null
    private val folders = FolderServer()
    @Volatile private var watcher: Process? = null

    private fun receive(service: Process, open: PendingIntent) {
        var backoff = 1L
        while (service.isAlive && child === service) {
            val stream = runCatching { launch("passwords", "--watch") }.getOrNull()
            watcher = stream
            if (stream != null) try {
                if (service !== child || !service.isAlive) break
                stream.outputStream.close()
                stream.inputStream.bufferedReader().useLines { lines ->
                    for (topic in lines) {
                        if (service !== child || !service.isAlive) break
                        backoff = 1
                        runCatching { dispatch(topic, open) }
                    }
                }
            } catch (_: java.io.IOException) {
                // Provider startup or shutdown. Never restart the provider.
            } finally {
                if (stream.isAlive) stream.destroyForcibly()
            }
            if (child !== service || !service.isAlive) break
            SECONDS.sleep(backoff)
            backoff = minOf(backoff * 2, 15)
        }
    }

    private fun dispatch(topic: String, open: PendingIntent) {
        when (topic) {
            "passwords", "password-probe" -> {
                val client = BuildConfig.MYPASS_CLIENT
                if (packageManager.checkSignatures(packageName, client) !=
                    android.content.pm.PackageManager.SIGNATURE_MATCH) return
                val action = if (topic == "password-probe") "PASSWORDS_PROBE" else "PASSWORDS_CHANGED"
                val event = Intent("$packageName.$action")
                    .setClassName(client, "dev.mypass.PasswordsChanged")
                val options = BroadcastOptions.makeBasic().setShareIdentityEnabled(true)
                sendBroadcast(event, "$packageName.permission.SYNC", options.toBundle())
            }
            "sync" -> {
                // Only local, signed subscriptions. Peer messages carry no intents or paths.
                val action = Intent("$packageName.SYNC_REQUESTED")
                val permission = "$packageName.permission.SYNC"
                val options = BroadcastOptions.makeBasic().setShareIdentityEnabled(true)
                val pm = packageManager
                val flags = android.content.pm.PackageManager.ResolveInfoFlags.of(0)
                for (receiver in pm.queryBroadcastReceivers(action, flags)) {
                    val info = receiver.activityInfo ?: continue
                    if (!info.exported || info.permission != permission ||
                        pm.checkSignatures(packageName, info.packageName) !=
                        android.content.pm.PackageManager.SIGNATURE_MATCH) continue
                    runCatching {
                        sendBroadcast(Intent(action).setClassName(info.packageName, info.name),
                            permission, options.toBundle())
                    }
                }
                if (checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) !=
                    android.content.pm.PackageManager.PERMISSION_GRANTED) return
                val manager = getSystemService(NotificationManager::class.java)
                manager.createNotificationChannel(NotificationChannel("updates", "Linked devices",
                    NotificationManager.IMPORTANCE_DEFAULT))
                manager.notify(2, Notification.Builder(this, "updates")
                    .setContentTitle("Centeral").setContentText("A linked device sent a notification.")
                    .setSmallIcon(R.drawable.centeral_mark).setContentIntent(open)
                    .setOnlyAlertOnce(true).setAutoCancel(true).build())
            }
        }
    }
    override fun onBind(intent: Intent?) = null
    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (!syncAllowed()) {
            session?.close()
            session = null
            stopSelf(startId)
            return START_NOT_STICKY
        }
        if (child?.isAlive == true) return START_STICKY
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(NotificationChannel("peer", "Device sync", NotificationManager.IMPORTANCE_LOW))
        val open = PendingIntent.getActivity(this, 0, Intent().setClassName(this, "$packageName.MainActivity"), PendingIntent.FLAG_IMMUTABLE)
        startForeground(1, Notification.Builder(this, "peer")
            .setContentTitle("Centeral").setContentText("Device sync is running")
            .setSmallIcon(R.drawable.centeral_mark).setContentIntent(open).setOngoing(true).build())
        val service = runCatching { launch("provider") }.getOrNull()
        if (service == null) stopSelf(startId) else {
            child = service
            session?.close()
            val current = UnlockedSession(this) { child === service && service.isAlive }
            session = current
            service.outputStream.close()
            folders.start(applicationContext, service)
            Thread { receive(service, open) }.start()
            Thread { KeyboardEvents.listen(applicationContext, service) }.start()
            Thread {
                service.waitFor()
                current.invalidate()
                mainExecutor.execute { if (child === service) stopSelf() }
            }.start()
        }
        return START_STICKY
    }
    override fun onTimeout(startId: Int, fgsType: Int) { stopSelf() }
    override fun onDestroy() {
        session?.close()
        session = null
        val provider = child
        child = null
        folders.stop()
        watcher?.destroyForcibly()
        provider?.destroy()
        super.onDestroy()
    }
}
