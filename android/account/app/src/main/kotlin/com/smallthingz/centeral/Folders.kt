package com.smallthingz.centeral
import smallthingz.ui.components.sharpControls

import android.app.Activity
import android.content.*
import android.net.Uri
import android.os.*
import android.provider.DocumentsContract
import org.json.JSONObject
import java.io.*
import android.view.View
import smallthingz.ui.components.*
import smallthingz.ui.icons.MaterialRoundedIcon
import smallthingz.ui.icons.MaterialRoundedIconDrawable
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit.SECONDS

internal fun Context.folderAccount(): String =
    launch("passwords", "--identity").reply(byteArrayOf(), 6, 65)
        .also { require(it.matches(Regex("[a-f0-9]{64}"))) }

private val partitionHandle = Regex("[0-9a-f]{64}_[0-9a-f]{64}\\.[a-zA-Z0-9_-]{1,128}")

internal fun partitionRequest(request: JSONObject, account: String): String {
    require(request.length() == 2 && request.getString("op") in setOf("mount", "unmount"))
    val id = request.getString("id")
    require(partitionHandle.matches(id) && id.startsWith(account + "_"))
    return id.substringBefore('.')
}

internal fun checkPartitionReply(peer: String, reply: JSONObject) {
    require(reply.length() == 2)
    when (reply.get("ok")) {
        true -> {
            val id = reply.getString("id")
            require(partitionHandle.matches(id) && id.substringBefore('.') == peer)
        }
        false -> require(reply.getString("error").let { it.length in 1..512 && it.none(Char::isISOControl) })
        else -> error("Invalid partition reply")
    }
}

class Folders : ContentProvider() {
    private val requests = Semaphore(4)
    override fun onCreate() = true

    override fun dump(fd: FileDescriptor, out: PrintWriter, args: Array<out String>) {
        val cmd = args.singleOrNull() ?: return
        if (cmd != "check-start" && cmd != "check-finish") return
        val app = requireNotNull(context)
        out.println(Shares(app, app.folderAccount()).diagnostic(cmd.removePrefix("check-")))
    }

    private inline fun <T> authorized(manage: Boolean, block: (Context, FolderClient, String) -> T): T {
        val app = requireNotNull(context)
        val name = callingPackage
        val uid = Binder.getCallingUid()
        val caller = Binder.clearCallingIdentity()
        try {
            val client = app.folderClient(name, uid)
            val account = FolderGrants(app).authorizedAccount(client, manage)
            return block(app, client, account)
        } finally { Binder.restoreCallingIdentity(caller) }
    }

    override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
        require(method in setOf("identity", "local", "remove"))
        return authorized(method != "identity") { app, _, account ->
            val reply = Bundle().apply { putString("account", account) }
            val shares = Shares(app, account)
            if (method == "identity") shares.defaults() else {
                if (method == "remove") {
                    require(extras?.getString("account") == account)
                    shares.remove(requireNotNull(arg))
                }
                reply.putString("items", shares.local().toString())
            }
            reply
        }
    }

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor = authorized(false) { app, client, account ->
        if (mode != "rw" || uri.toString() != "content://" + app.packageName + ".folders/request")
            throw FileNotFoundException()
        if (!requests.tryAcquire()) throw FileNotFoundException("Busy")
        val pair = try { ParcelFileDescriptor.createSocketPair() }
            catch (e: Exception) { requests.release(); throw e }
        Thread {
            try {
                pair[1].use { socket ->
                    val fd = socket.fileDescriptor
                    val timeout = deadlines.schedule({
                        runCatching { android.system.Os.shutdown(fd, android.system.OsConstants.SHUT_RDWR) }
                    }, 30, SECONDS)
                    try {
                        val input = DataInputStream(FileInputStream(fd))
                        val size = input.readInt()
                        require(size in 1 until 600000)
                        val bytes = ByteArray(size).also { input.readFully(it) }
                        val request = JSONObject(bytes.decodeToString())
                        val op = request.getString("op")
                        val partition = if (op == "mount" || op == "unmount") partitionRequest(request, account) else null
                        require(partition != null || op in setOf("roots", "stat", "list", "read", "create", "rename", "delete", "write", "truncate", "trash", "restore", "thumbnail"))
                        // A socket can outlive a revocation or account change. The native helper
                        // validates each device ID against the active account and linked peers.
                        require(op == "roots" || request.getString("id").startsWith(account + "_"))
                        val grants = FolderGrants(app)
                        grants.checkAccess(client, account)
                        val child = app.launch("folders")
                        val kill = deadlines.schedule({ child.destroyForcibly() }, 25, SECONDS)
                        try {
                            child.outputStream.bufferedWriter().use { it.appendLine(request.toString()) }
                            val limit = when (op) {
                                "read" -> request.getInt("length").also { require(it in 1..262144) }
                                "thumbnail" -> 96*1024
                                else -> 800000
                            }
                            val result = child.inputStream.use { it.readNBytes(limit + 1) }
                            check(result.size <= limit && child.waitFor(2, SECONDS) && child.exitValue() == 0)
                            if (partition != null) checkPartitionReply(partition, JSONObject(result.decodeToString()))
                            if (op == "roots") {
                                val roots = org.json.JSONArray(result.decodeToString())
                                for (i in 0 until roots.length())
                                    require(roots.getJSONObject(i).getString("id").startsWith(account + "_"))
                            }
                            grants.checkAccess(client, account)
                            val out = DataOutputStream(FileOutputStream(fd))
                            out.writeInt(result.size)
                            out.write(result)
                        } finally {
                            kill.cancel(false)
                            if (child.isAlive) child.destroyForcibly()
                        }
                    } finally { timeout.cancel(false) }
                }
            } catch (_: Exception) {
                // A short frame reports a rejected or interrupted request.
            } finally { requests.release() }
        }.start()
        pair[0]
    }

    override fun getType(uri: Uri) = null
    override fun query(uri: Uri, p: Array<out String>?, where: String?, a: Array<out String>?, order: String?) = null
    override fun insert(uri: Uri, values: ContentValues?) = null
    override fun update(uri: Uri, values: ContentValues?, where: String?, args: Array<out String>?) = 0
    override fun delete(uri: Uri, where: String?, args: Array<out String>?) = 0
}

class ChooseFolder : Activity() {
    private val approval = Approval(this)
    private val appearance = NativeUiAppearance.Default.sharpControls()
    private val colors by lazy { appearance.resolveColorScheme(this, NativeThemeMode.SYSTEM.isDark(resources.configuration)) }
    private var picking = false
    private lateinit var client: FolderClient
    private val writable get() = intent.getBooleanExtra("writable", false)
    private val title get() = if (writable) "Share with edit and delete access" else "Share read-only"

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        client = runCatching {
            folderClient(callingPackage).also {
                FolderGrants(this).checkAccess(it, intent.getStringExtra("account"), true)
            }
        }.getOrElse { finish(); return }
        setNativeContentView(View(this), colors, appearance)
        picking = state?.getBoolean("picking") == true
        if (!picking) choose()
    }

    override fun onDestroy() {
        approval.close()
        super.onDestroy()
    }

    private fun choose() {
        val volumes = shareableVolumes(writable)
        val group = appearance.groupSurfaces.settingsGroup
        val choices = group.create(this)
        group.bindImmediately(choices, colors)
        volumes.forEachIndexed { index, volume ->
            val name = volume.getDescription(this)
            val folder = MaterialRoundedIconDrawable(MaterialRoundedIcon.Folder, resources.displayMetrics.density, colors.onSurface)
            val row = NativeSettingsRow(this, colors.pageControls).apply {
                filterTouchesWhenObscured = true
                bind(name, "Public folders", icon = folder) { confirm(requireNotNull(volume.sharedKey()), name) }
            }
            choices.addRow(row, NativeGroupLayout.LayoutParams(-1,-2).apply { dividerTop = index > 0 })
        }
        approval.show("Centeral", title, "Choose folder", choices.takeIf { volumes.isNotEmpty() }, ::finish) {
            val picker = Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).putExtra(Intent.EXTRA_LOCAL_ONLY, true)
            picker.flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION or
                (if (writable) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0)
            launchPicker(picker, 1)
        }
    }

    private fun confirm(key: String, name: String) {
        val enabled = publicStorageEnabled()
        val access = if (writable) "read, change and delete" else "read"
        val note = if (enabled) "" else "\n\nEnable All files access for Centeral, then select the volume again."
        approval.show("Share public folders on $name?",
            "Linked devices can $access files in Documents, Download, DCIM and public media folders.$note",
            if (enabled) "Share" else "Open settings", cancel = ::finish) {
            if (enabled) save { it.addVolume(key, name, writable) }
            else launchPicker(Intent(android.provider.Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                Uri.parse("package:$packageName")), 2)
        }
    }

    private fun launchPicker(picker: Intent, code: Int) {
        picking = true
        runCatching { startActivityForResult(picker, code) }.onFailure { setResult(RESULT_FIRST_USER); finish() }
    }

    override fun onSaveInstanceState(state: Bundle) {
        super.onSaveInstanceState(state)
        state.putBoolean("picking", picking)
    }

    override fun onActivityResult(code: Int, result: Int, data: Intent?) {
        super.onActivityResult(code, result, data)
        picking = false
        if (code == 2) { if (publicStorageEnabled()) choose() else finish(); return }
        val tree = data?.data
        if (result != RESULT_OK || code != 1 || tree == null) { finish(); return }
        save {
            require(DocumentsContract.isTreeUri(tree) && tree.scheme == "content" &&
                tree.authority != "$packageName.folders" &&
                packageManager.resolveContentProvider(requireNotNull(tree.authority), 0)?.packageName != client.name)
            require(!writable || data.flags and Intent.FLAG_GRANT_WRITE_URI_PERMISSION != 0)
            it.add(tree, writable)
        }
    }

    private fun save(add: (Shares) -> Unit) {
        Thread {
            val saved = runCatching {
                val account = folderAccount()
                require(intent.getStringExtra("account") == account)
                FolderGrants(applicationContext).checkAccess(client, account, true)
                add(Shares(applicationContext, account))
            }.isSuccess
            runOnUiThread {
                setResult(if (saved) RESULT_OK else RESULT_FIRST_USER)
                finish()
            }
        }.start()
    }
}
