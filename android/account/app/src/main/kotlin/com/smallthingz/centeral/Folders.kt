package com.smallthingz.centeral

import android.app.Activity
import android.content.*
import android.net.Uri
import android.os.*
import android.provider.DocumentsContract
import org.json.JSONObject
import java.io.DataOutputStream
import java.io.FileNotFoundException
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit.SECONDS

internal fun Context.folderAccount(): String =
    launch("passwords", "--identity").reply(byteArrayOf(), 6, 65)
        .also { require(it.matches(Regex("[a-f0-9]{64}"))) }

class Folders : ContentProvider() {
    private val requests = Semaphore(4)
    override fun onCreate() = true

    private fun authorized(): Context {
        val app = requireNotNull(context)
        app.enforceCallingPermission(app.packageName + ".permission.FOLDERS", "MySync only")
        if (callingPackage != BuildConfig.MYSYNC_CLIENT) throw SecurityException("MySync only")
        return app
    }

    override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
        val app = authorized()
        require(method == "local" || method == "remove")
        val caller = Binder.clearCallingIdentity()
        try {
            val account = app.folderAccount()
            val shares = Shares(app, account)
            if (method == "remove") {
                require(extras?.getString("account") == account)
                shares.remove(requireNotNull(arg))
            }
            return Bundle().apply {
                putString("account", account)
                putString("items", shares.local().toString())
            }
        } finally {
            Binder.restoreCallingIdentity(caller)
        }
    }

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        val app = authorized()
        val path = uri.pathSegments
        if (mode != "r" || uri.authority != app.packageName + ".folders" || path.isEmpty())
            throw FileNotFoundException()
        val request = JSONObject().put("op", path[0])
        when (path[0]) {
            "roots" -> require(path.size == 1)
            "stat", "list" -> require(path.size == 2)
            "read" -> {
                require(path.size == 4)
                request.put("offset", path[2].toLong().also { require(it >= 0) })
                request.put("length", path[3].toInt().also { require(it in 1..262144) })
            }
            else -> throw FileNotFoundException()
        }
        if (path.size > 1) request.put("id", path[1].also { require(it.length in 1..258) })
        if (!requests.tryAcquire()) throw FileNotFoundException("Busy")
        val pair = try { ParcelFileDescriptor.createPipe() }
            catch (e: Exception) { requests.release(); throw e }
        Thread {
            try {
                DataOutputStream(ParcelFileDescriptor.AutoCloseOutputStream(pair[1])).use { out ->
                    val child = app.launch("folders")
                    val timeout = deadlines.schedule({ child.destroyForcibly() }, 25, SECONDS)
                    try {
                        child.outputStream.bufferedWriter().use { it.appendLine(request.toString()) }
                        val limit = if (path[0] == "read") request.getInt("length") else 800000
                        val bytes = child.inputStream.use { it.readNBytes(limit + 1) }
                        check(bytes.size <= limit && child.waitFor(2, SECONDS) && child.exitValue() == 0)
                        out.writeInt(bytes.size)
                        out.write(bytes)
                    } finally {
                        timeout.cancel(false)
                        if (child.isAlive) child.destroyForcibly()
                    }
                }
            } catch (_: Exception) {
                // A short frame tells the reader that the request failed.
            } finally {
                requests.release()
            }
        }.start()
        return pair[0]
    }

    override fun getType(uri: Uri) = null
    override fun query(uri: Uri, p: Array<out String>?, where: String?, a: Array<out String>?, order: String?) = null
    override fun insert(uri: Uri, values: ContentValues?) = null
    override fun update(uri: Uri, values: ContentValues?, where: String?, args: Array<out String>?) = 0
    override fun delete(uri: Uri, where: String?, args: Array<out String>?) = 0
}

class ChooseFolder : Activity() {
    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        if (callingPackage != BuildConfig.MYSYNC_CLIENT) { finish(); return }
        if (state == null) startActivityForResult(Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).apply {
            putExtra(Intent.EXTRA_LOCAL_ONLY, true)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION)
        }, 1)
    }

    override fun onActivityResult(code: Int, result: Int, data: Intent?) {
        super.onActivityResult(code, result, data)
        val tree = data?.data
        if (result != RESULT_OK || code != 1 || tree == null) { finish(); return }
        Thread {
            val saved = runCatching {
                val account = folderAccount()
                require(intent.getStringExtra("account") == account)
                require(DocumentsContract.isTreeUri(tree) && tree.scheme == "content" &&
                    tree.authority != BuildConfig.MYSYNC_CLIENT + ".documents")
                Shares(applicationContext, account).add(tree)
            }.isSuccess
            runOnUiThread {
                setResult(if (saved) RESULT_OK else RESULT_FIRST_USER)
                finish()
            }
        }.start()
    }
}
