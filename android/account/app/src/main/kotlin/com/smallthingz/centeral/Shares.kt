package com.smallthingz.centeral

import android.content.Context
import android.database.sqlite.SQLiteDatabase
import android.database.sqlite.SQLiteOpenHelper
import android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION
import android.net.Uri
import android.provider.DocumentsContract as Docs
import android.provider.DocumentsContract.Document as Doc
import android.util.Base64
import org.json.JSONArray
import org.json.JSONObject
import java.io.FileInputStream
import java.security.MessageDigest
import java.util.UUID
import java.util.concurrent.TimeUnit.SECONDS

private val columns = arrayOf(Doc.COLUMN_DOCUMENT_ID, Doc.COLUMN_DISPLAY_NAME, Doc.COLUMN_MIME_TYPE, Doc.COLUMN_SIZE)

// Android document grants may outlive the provider process. Keep the mapping
// private, scoped to the random share ID and erase it when the grant is removed.
private class Documents(app: Context) : SQLiteOpenHelper(app, "folder-ids.db", null, 1) {
    override fun onCreate(db: SQLiteDatabase) {
        db.execSQL("CREATE TABLE ids (root TEXT, handle TEXT PRIMARY KEY, doc TEXT NOT NULL)")
    }
    override fun onUpgrade(db: SQLiteDatabase, old: Int, new: Int) = error("Unsupported schema")
}

internal class Shares(app: Context, account: String) {
    private val resolver = app.contentResolver
    private val prefix = account + ":"
    private val prefs = app.getSharedPreferences("shared-trees", Context.MODE_PRIVATE)
    private companion object {
        val lock = Any()
        var database: Documents? = null
    }
    private val documents = synchronized(lock) {
        database ?: Documents(app.applicationContext).also { database = it }
    }

    private fun saved() = prefs.all.filterKeys { it.startsWith(prefix) }
        .mapKeys { it.key.removePrefix(prefix) }.mapValues { JSONObject(it.value as String) }

    fun local() = JSONArray(saved().map { (id, record) ->
        JSONObject().put("id", id).put("name", record.getString("name"))
    })

    fun add(tree: Uri) {
        val root = Docs.getTreeDocumentId(tree)
        val name = resolver.query(Docs.buildDocumentUriUsingTree(tree, root), columns, null, null, null)!!.use {
            require(it.moveToFirst() && it.getString(0) == root && it.getString(2) == Doc.MIME_TYPE_DIR)
            it.getString(1).take(255)
        }
        synchronized(lock) {
            val current = saved()
            val id = current.entries.find { it.value.getString("tree") == tree.toString() }?.key
                ?: UUID.randomUUID().toString().also { require(current.size < 64) }
            val record = JSONObject().put("tree", tree.toString()).put("name", name)
            resolver.takePersistableUriPermission(tree, FLAG_GRANT_READ_URI_PERMISSION)
            check(prefs.edit().putString(prefix + id, record.toString()).commit())
        }
    }

    fun remove(id: String) = synchronized(lock) {
        val record = requireNotNull(saved()[id])
        val uri = record.getString("tree")
        documents.writableDatabase.delete("ids", "root=?", arrayOf(id))
        check(prefs.edit().remove(prefix + id).commit())
        if (prefs.all.values.none { JSONObject(it as String).getString("tree") == uri })
            runCatching { resolver.releasePersistableUriPermission(Uri.parse(uri), FLAG_GRANT_READ_URI_PERMISSION) }
        Unit
    }

    // Only IDs returned by the selected tree's provider enter the lookup table.
    private fun handle(root: String, doc: String): String {
        val hash = MessageDigest.getInstance("SHA-256").digest(doc.toByteArray())
        return root + "_" + Base64.encodeToString(hash, Base64.URL_SAFE or Base64.NO_PADDING or Base64.NO_WRAP)
    }

    private fun query(tree: Uri, root: String, doc: String, list: Boolean): JSONArray {
        val uri = if (list) Docs.buildChildDocumentsUriUsingTree(tree, doc)
            else Docs.buildDocumentUriUsingTree(tree, doc)
        val result = JSONArray()
        val discovered = mutableMapOf<String, String>()
        resolver.query(uri, columns, null, null, null)!!.use { rows ->
            check(!rows.extras.getBoolean(Docs.EXTRA_LOADING))
            while (rows.moveToNext()) {
                check(result.length() < 1024)
                val child = rows.getString(0)
                require(list || child == doc)
                val id = if (child == Docs.getTreeDocumentId(tree)) root else handle(root, child)
                if (list && id != root) discovered[id] = child
                val item = JSONObject().put("id", id).put("name", rows.getString(1))
                    .put("mime", rows.getString(2) ?: "application/octet-stream")
                if (!rows.isNull(3) && rows.getLong(3) >= 0) item.put("size", rows.getLong(3))
                result.put(item)
            }
        }
        if (discovered.isNotEmpty()) synchronized(lock) {
            require(prefs.contains(prefix + root))
            val db = documents.writableDatabase
            db.beginTransaction()
            try {
                discovered.forEach { (id, child) ->
                    db.execSQL("INSERT OR IGNORE INTO ids VALUES(?,?,?)", arrayOf(root, id, child))
                }
                db.setTransactionSuccessful()
            } finally { db.endTransaction() }
        }
        return result
    }

    private fun read(uri: Uri, request: JSONObject): JSONObject {
        val offset = request.getLong("offset")
        val length = request.getInt("length")
        require(offset >= 0 && length in 1..262144)
        val bytes = resolver.openFileDescriptor(uri, "r")!!.use { pfd ->
            FileInputStream(pfd.fileDescriptor).use { stream ->
                if (offset != 0L) stream.channel.position(offset)
                stream.readNBytes(length)
            }
        }
        val hex = "0123456789abcdef"
        return JSONObject().put("hex", buildString(bytes.size * 2) {
            for (b in bytes) {
                append(hex[(b.toInt() and 255) shr 4])
                append(hex[b.toInt() and 15])
            }
        })
    }

    fun answer(request: JSONObject): Any {
        val op = request.getString("op")
        if (op == "roots") return JSONArray(saved().mapNotNull { (root, entry) ->
            val tree = Uri.parse(entry.getString("tree"))
            runCatching { query(tree, root, Docs.getTreeDocumentId(tree), false).getJSONObject(0) }
                .getOrNull()?.takeIf { prefs.contains(prefix + root) }
        })
        val id = request.getString("id")
        val root = id.substringBefore('_')
        val entry = requireNotNull(prefs.getString(prefix + root, null))
        val tree = Uri.parse(JSONObject(entry).getString("tree"))
        val doc = if (id == root) Docs.getTreeDocumentId(tree) else
            documents.readableDatabase.rawQuery("SELECT doc FROM ids WHERE root=? AND handle=?", arrayOf(root, id))
                .use { require(it.moveToFirst()); it.getString(0) }
        val result = when (op) {
            "list" -> query(tree, root, doc, true)
            "stat" -> query(tree, root, doc, false).getJSONObject(0)
            "read" -> read(Docs.buildDocumentUriUsingTree(tree, doc), request)
            else -> error("Unknown operation")
        }
        check(prefs.getString(prefix + root, null) == entry)
        return result
    }
}

internal class FolderServer {
    @Volatile private var active: Process? = null
    private var server: Process? = null

    @Synchronized fun stop() {
        active = null
        server?.destroyForcibly()
    }

    @Synchronized fun start(app: Context, provider: Process) {
        stop()
        active = provider
        Thread {
            var delay = 1L
            while (active === provider && provider.isAlive) {
                runCatching {
                    val account = app.folderAccount()
                    val shares = Shares(app, account)
                    val child = app.launch("folders", "--serve", account)
                    try {
                        synchronized(this) {
                            if (active !== provider || !provider.isAlive) return@Thread
                            server = child
                        }
                        val input = child.inputStream.bufferedReader()
                        val output = child.outputStream.bufferedWriter()
                        while (active === provider && provider.isAlive) {
                            val request = input.readLine() ?: break
                            if (active !== provider || !provider.isAlive) break
                            delay = 1L
                            val response = runCatching {
                                shares.answer(JSONObject(request)).toString().also {
                                    require(it.toByteArray().size < 600000)
                                }
                            }.getOrDefault("null")
                            if (active !== provider || !provider.isAlive) break
                            output.appendLine(response)
                            output.flush()
                        }
                    } finally {
                        if (child.isAlive) child.destroyForcibly()
                        synchronized(this) { if (server === child) server = null }
                    }
                }
                if (active !== provider || !provider.isAlive) break
                SECONDS.sleep(delay)
                delay = minOf(15L, delay * 2)
            }
        }.start()
    }
}
