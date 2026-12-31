package com.smallthingz.centeral

import android.content.Context
import app.smallthingz.trash.SharedTrash
import app.smallthingz.trash.TrashItem
import android.database.sqlite.SQLiteDatabase
import android.database.sqlite.SQLiteOpenHelper
import android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION
import android.content.Intent.FLAG_GRANT_WRITE_URI_PERMISSION
import android.net.Uri
import android.os.ParcelFileDescriptor
import java.io.File
import android.system.Os
import java.io.FileOutputStream
import android.provider.DocumentsContract as Docs
import android.provider.DocumentsContract.Document as Doc
import android.util.Base64
import org.json.JSONArray
import org.json.JSONObject
import java.io.FileInputStream
import java.security.MessageDigest
import java.util.UUID
import java.util.concurrent.TimeUnit.SECONDS

private const val DIGEST_LIMIT = 256L * 1024 * 1024
private val digestHex = Regex("[a-f0-9]{64}")

private fun digestSize(json: JSONObject): Long {
    val value = json.opt("size")
    require(value is Int || value is Long)
    return (value as Number).toLong().also { require(it in 0L..DIGEST_LIMIT) }
}

internal fun digestRequestSize(request: JSONObject): Long {
    require(request.length()==4 && request.opt("op")=="digest" &&
        (request.opt("id") as? String)?.isNotEmpty()==true &&
        (request.opt("version") as? String)?.matches(digestHex)==true)
    return digestSize(request)
}
internal fun checkedDigestReceipt(request: JSONObject, receipt: JSONObject): JSONObject {
    val size = digestRequestSize(request)
    check(receipt.length()==4 && receipt.opt("id")==request.opt("id") &&
        digestSize(receipt)==size && receipt.opt("version")==request.opt("version") &&
        (receipt.opt("sha256") as? String)?.matches(digestHex)==true)
    return receipt
}

private val columns = arrayOf(Doc.COLUMN_DOCUMENT_ID, Doc.COLUMN_DISPLAY_NAME, Doc.COLUMN_MIME_TYPE, Doc.COLUMN_SIZE, Doc.COLUMN_FLAGS, Doc.COLUMN_LAST_MODIFIED)

// Android document grants may outlive the provider process. Keep the mapping
// private, scoped to the random share ID and erase it when the grant is removed.
private class Documents(app: Context) : SQLiteOpenHelper(app, "folder-ids.db", null, 3) {
    override fun onCreate(db: SQLiteDatabase) {
        db.execSQL("""
            CREATE TABLE ids (root TEXT NOT NULL, suffix TEXT NOT NULL, doc TEXT NOT NULL, parent TEXT,
                PRIMARY KEY(root,suffix)) WITHOUT ROWID
        """)
    }
    override fun onUpgrade(db: SQLiteDatabase, old: Int, new: Int) {
        if (old < 2) db.execSQL("ALTER TABLE ids ADD COLUMN parent TEXT")
        db.execSQL("ALTER TABLE ids RENAME TO old_ids")
        onCreate(db)
        // A mismatched prefix yields NULL and rolls back the entire SQLiteOpenHelper upgrade.
        db.execSQL("""
            INSERT INTO ids(root,suffix,doc,parent)
            SELECT root, CASE WHEN substr(handle,1,length(root)+1) = root || '_'
                THEN substr(handle,length(root)+2) END, doc, parent FROM old_ids
        """)
        db.execSQL("DROP TABLE old_ids")
    }
}

private fun suffix(root: String, id: String): String {
    require(id.startsWith(root) && id.getOrNull(root.length) == '_')
    return id.substring(root.length + 1)
}

private fun SQLiteDatabase.forget(root: String, id: String) =
    delete("ids", "root=? AND suffix=?", arrayOf(root, suffix(root, id)))

private fun SQLiteDatabase.remember(root: String, suffix: String, doc: String, parent: String? = null) {
    execSQL("""
        INSERT INTO ids(root,suffix,doc,parent) VALUES(?,?,?,?)
        ON CONFLICT(root,suffix) DO UPDATE SET doc=excluded.doc, parent=excluded.parent
        WHERE doc IS NOT excluded.doc OR parent IS NOT excluded.parent
    """, arrayOf(root, suffix, doc, parent))
}

internal class Shares(app: Context, private val account: String) {
    private val context = app.applicationContext
    private val resolver = app.contentResolver
    private val prefix = account + ":"
    private val prefs = app.getSharedPreferences("shared-trees", Context.MODE_PRIVATE)
    private companion object {
        val lock = Any()
        var database: Documents? = null
        var checkFile: TransferCheck? = null
    }
    private val documents = synchronized(lock) {
        database ?: Documents(app.applicationContext).also { database = it }
    }

    private fun saved() = prefs.all.filterKeys { it.startsWith(prefix) }
        .mapKeys { it.key.removePrefix(prefix) }.mapValues { JSONObject(it.value as String) }

    private fun blocked(key: String) = "blocked:$prefix${key.lowercase()}"

    private fun externalVolume(tree: Uri): String? {
        if (tree.authority != "com.android.externalstorage.documents") return null
        return "volume:" + Docs.getTreeDocumentId(tree).substringBefore(':')
    }

    fun defaults() {
        if (!publicStorageEnabled() || !FolderGrants(context).active(account)) return
        runCatching {
            context.myFmRoot()
            defaultVolume("root:android","Android (Root)") {
                JSONObject(context.myFmRoot(JSONObject().put("approve",true))).getString("binding")
            }
        }
        val volumes = runCatching { context.shareableVolumes(true) }.getOrNull() ?: return
        for (volume in volumes) runCatching {
            val key = requireNotNull(volume.sharedKey())
            defaultVolume(key, volume.getDescription(context)) {
                JSONObject(context.publicVolume(key, true, JSONObject().put("approve", true), whole = true))
                    .getString("binding")
            }
        }
    }

    internal fun defaultVolume(key: String, name: String, bind: () -> String) = synchronized(lock) {
        if (prefs.contains(blocked(key))) return@synchronized
        val current = saved()
        // A read-only tree must not acquire a second writable path through a volume.
        if (current.size >= 64 || current.values.any {
            val tree = it.getString("tree")
            tree.equals(key, true) || !it.has("binding") && !it.optBoolean("writable") &&
                externalVolume(Uri.parse(tree)).equals(key, ignoreCase = true)
        }) return@synchronized
        val record = JSONObject().put("tree", key).put("name", name).put("binding", bind())
            .put("writable", true).put("whole", true)
        check(prefs.edit().putString(prefix + UUID.randomUUID(), record.toString()).commit())
    }

    fun automatic() = saved().filterValues { it.optBoolean("whole") }
        .mapValues { it.value.getString("name") }

    fun local(): JSONArray {
        defaults()
        return JSONArray(saved().map { (id, record) ->
            JSONObject().put("id", id).put("name", record.getString("name"))
                .put("writable", record.optBoolean("writable")).put("whole", record.optBoolean("whole"))
        })
    }

    fun add(tree: Uri, writable: Boolean = false) {
        val root = Docs.getTreeDocumentId(tree)
        val name = resolver.query(Docs.buildDocumentUriUsingTree(tree, root), columns, null, null, null)!!.use {
            require(it.moveToFirst() && it.getString(0) == root && it.getString(2) == Doc.MIME_TYPE_DIR)
            it.getString(1).take(255)
        }
        synchronized(lock) {
            val current = saved()
            if (!writable) externalVolume(tree)?.let { key ->
                current.entries.firstOrNull { it.value.optBoolean("whole") &&
                    it.value.getString("tree").equals(key, ignoreCase = true) }?.let { remove(it.key) }
            }
            val previous = current.entries.find { it.value.getString("tree") == tree.toString() }
            if (previous == null) require(current.size < 64)
            val flags = FLAG_GRANT_READ_URI_PERMISSION or (if (writable) FLAG_GRANT_WRITE_URI_PERMISSION else 0)
            resolver.takePersistableUriPermission(tree, flags)
            val changed = previous != null && previous.value.optBoolean("writable") != writable
            val id = if (previous == null || changed) UUID.randomUUID().toString() else previous.key
            val record = JSONObject().put("tree", tree.toString()).put("name", name).put("writable", writable)
            val editor = prefs.edit().putString(prefix + id, record.toString())
            if (changed) editor.remove(prefix + previous.key)
            check(editor.commit())
            if (changed) {
                documents.writableDatabase.delete("ids", "root=?", arrayOf(previous.key))
                releaseUnused(tree)
            }
        }
    }

    private fun releaseUnused(tree: Uri) {
        val remaining = prefs.all.values.filterIsInstance<String>().map { JSONObject(it) }.filter { it.getString("tree") == tree.toString() }
        if (remaining.none { it.optBoolean("writable") })
            runCatching { resolver.releasePersistableUriPermission(tree, FLAG_GRANT_WRITE_URI_PERMISSION) }
        if (remaining.isEmpty())
            runCatching { resolver.releasePersistableUriPermission(tree, FLAG_GRANT_READ_URI_PERMISSION) }
    }

    fun remove(id: String) = synchronized(lock) {
        val record = requireNotNull(saved()[id])
        val uri = record.getString("tree")
        documents.writableDatabase.delete("ids", "root=?", arrayOf(id))
        val editor = prefs.edit().remove(prefix + id)
        // Keep a per-account opt-out even after reboot, reconnect or app updates.
        val key = if (record.has("binding")) uri else externalVolume(Uri.parse(uri))
        if (key != null) editor.putBoolean(blocked(key), true)
        check(editor.commit())
        if (!record.has("binding")) releaseUnused(Uri.parse(uri))
        Unit
    }

    // Only IDs returned by the selected tree's provider enter the lookup table.
    private fun digestId(doc: String): String {
        val hash = MessageDigest.getInstance("SHA-256").digest(doc.toByteArray())
        return Base64.encodeToString(hash, Base64.URL_SAFE or Base64.NO_PADDING or Base64.NO_WRAP)
    }

    private fun query(tree: Uri, root: String, doc: String, list: Boolean): JSONArray {
        val uri = if (list) Docs.buildChildDocumentsUriUsingTree(tree, doc)
            else Docs.buildDocumentUriUsingTree(tree, doc)
        val grant = requireNotNull(prefs.getString(prefix + root, null))
        val editable = JSONObject(grant).optBoolean("writable")
        val result = JSONArray()
        val discovered = mutableMapOf<String, String>()
        val treeRoot = Docs.getTreeDocumentId(tree)
        resolver.query(uri, columns, null, null, null)!!.use { rows ->
            check(!rows.extras.getBoolean(Docs.EXTRA_LOADING))
            val modified=rows.getColumnIndex(Doc.COLUMN_LAST_MODIFIED)
            while (rows.moveToNext()) {
                check(result.length() < 1024)
                val child = rows.getString(0)
                require(list || child == doc)
                val id = if (child == treeRoot) root else {
                    val suffix = digestId(child)
                    if (list) discovered[suffix] = child
                    "${root}_$suffix"
                }
                val item = JSONObject().put("id", id).put("name", rows.getString(1))
                    .put("mime", rows.getString(2) ?: "application/octet-stream")
                val flags = rows.getInt(4)
                val directory = item.getString("mime") == Doc.MIME_TYPE_DIR
                val writeFlag = if (directory) Doc.FLAG_DIR_SUPPORTS_CREATE else Doc.FLAG_SUPPORTS_WRITE
                val childEditable = editable && id != root
                item.put("writable", editable && flags and writeFlag != 0)
                    .put("rename", childEditable && flags and Doc.FLAG_SUPPORTS_RENAME != 0)
                    .put("delete", childEditable && flags and Doc.FLAG_SUPPORTS_DELETE != 0)
                    .put("move", childEditable && flags and Doc.FLAG_SUPPORTS_MOVE != 0)
                if (!rows.isNull(3) && rows.getLong(3) >= 0) item.put("size", rows.getLong(3))
                if(!directory && flags and Doc.FLAG_SUPPORTS_THUMBNAIL != 0 &&
                    !rows.isNull(3) && rows.getLong(3)>=0 && modified>=0 && !rows.isNull(modified) && rows.getLong(modified)>0)
                    item.put("thumbnailVersion",thumbVersion(id,rows.getLong(3),rows.getLong(modified)))
                result.put(item)
            }
        }
        if (discovered.isNotEmpty()) synchronized(lock) {
            require(prefs.contains(prefix + root))
            val db = documents.writableDatabase
            db.beginTransaction()
            try {
                discovered.forEach { (suffix, child) ->
                    db.remember(root, suffix, child, doc)
                }
                db.setTransactionSuccessful()
            } finally { db.endTransaction() }
        }
        return result
    }

    private fun write(descriptor: ParcelFileDescriptor, request: JSONObject): JSONObject {
        descriptor.use { pfd ->
            if (request.getString("op") == "truncate") {
                val size = request.getLong("size")
                require(size >= 0)
                Os.ftruncate(pfd.fileDescriptor, size)
                return JSONObject().put("ok", true)
            }
            val offset = request.getLong("offset")
            val hex = request.getString("hex")
            require(hex.length in 2..524288 && hex.length % 2 == 0)
            val bytes = hex.hexToByteArray()
            require(offset >= 0 && offset <= Long.MAX_VALUE - bytes.size)
            FileOutputStream(pfd.fileDescriptor).use { out ->
                out.channel.position(offset)
                out.write(bytes)
                out.flush()
            }
            return JSONObject().put("written", bytes.size)
        }
    }

    private fun read(descriptor: ParcelFileDescriptor, request: JSONObject): JSONObject {
        val bytes = descriptor.use { pfd ->
            val offset = request.getLong("offset")
            val length = request.getInt("length")
            require(offset >= 0 && length in 1..262144)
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

    private fun resolve(root: String, id: String, tree: Uri): Pair<String, String?> {
        if (id == root) return Docs.getTreeDocumentId(tree) to null
        return documents.readableDatabase.rawQuery("SELECT doc,parent FROM ids WHERE root=? AND suffix=?", arrayOf(root, suffix(root, id)))
            .use { require(it.moveToFirst()); it.getString(0) to it.getString(1) }
    }

    private fun name(request: JSONObject) = request.getString("name").also {
        require(it.isNotBlank() && it.toByteArray().size <= 255 && it != "." && it != ".." &&
            it.none { c -> c == '/' || c == '\\' || c.isISOControl() })
    }

    private fun change(tree: Uri, root: String, id: String, request: JSONObject): JSONObject {
        val (doc, sourceParent) = resolve(root, id, tree)
        val op = request.getString("op")
        require(id != root || op == "create")
        val uri = Docs.buildDocumentUriUsingTree(tree, doc)
        val item = query(tree, root, doc, false).getJSONObject(0)
        val dir = item.getString("mime") == Doc.MIME_TYPE_DIR
        val db = documents.writableDatabase
        var parent = sourceParent
        val updated = when (op) {
            "create" -> {
                require(dir && item.getBoolean("writable"))
                parent = doc
                val mime = request.getString("mime")
                require(mime.length in 1..255 && mime.contains('/') && mime.none { it.isISOControl() })
                Docs.createDocument(resolver, uri, mime, name(request))
            }
            "rename" -> {
                val next = name(request)
                if (request.has("parent")) {
                    require(item.getBoolean("move") && next == item.getString("name"))
                    val target = request.getString("parent")
                    parent = resolve(root, target, tree).first
                    val destination = query(tree, root, parent, false).getJSONObject(0)
                    require(destination.getString("mime") == Doc.MIME_TYPE_DIR && destination.getBoolean("writable"))
                    Docs.moveDocument(resolver, uri, Docs.buildDocumentUriUsingTree(tree, requireNotNull(sourceParent)),
                        Docs.buildDocumentUriUsingTree(tree, parent))
                } else {
                    require(item.getBoolean("rename"))
                    Docs.renameDocument(resolver, uri, next)
                }
            }
            "delete" -> {
                require(item.getBoolean("delete"))
                check(Docs.deleteDocument(resolver, uri))
                db.forget(root, id)
                return JSONObject().put("ok", true)
            }
            "truncate", "write" -> {
                require(!dir && item.getBoolean("writable"))
                return write(resolver.openFileDescriptor(uri, "rw")!!, request)
            }
            else -> error("Unsupported change")
        }
        require(updated != null && updated.authority == tree.authority)
        val next = Docs.getDocumentId(updated)
        require(next != Docs.getTreeDocumentId(tree))
        val suffix = digestId(next)
        if (op != "create" && "${root}_$suffix" != id) db.forget(root, id)
        db.remember(root, suffix, next, parent)
        return query(tree, root, next, false).getJSONObject(0)
    }

    fun addVolume(key: String, name: String, edit: Boolean) = synchronized(lock) {
        val binding = JSONObject(context.publicVolume(key, edit, JSONObject().put("approve", true))).getString("binding")
        val current = saved()
        val old = current.entries.find { it.value.getString("tree") == key }
        require(old != null || current.size < 64)
        val record = JSONObject().put("tree", key).put("name", name).put("binding", binding).put("writable", edit)
        val editor = prefs.edit().putString(prefix + UUID.randomUUID(), record.toString())
        if (old != null) editor.remove(prefix + old.key)
        check(editor.commit())
        if (old != null) documents.writableDatabase.delete("ids", "root=?", arrayOf(old.key))
        Unit
    }

    private fun volume(root: String, grant: JSONObject, request: JSONObject): Any = synchronized(lock) {
        require(prefs.getString(prefix + root, null) == grant.toString())
        val binding = grant.getString("binding")
        val db = documents.writableDatabase
        fun node(id: String): String {
            if (id == root) return "$binding/"
            return db.rawQuery("SELECT doc FROM ids WHERE root=? AND suffix=?", arrayOf(root, suffix(root, id)))
                .use { require(it.moveToFirst()); it.getString(0) }
        }
        val id = request.getString("id")
        val command = JSONObject().put("binding", binding).put("node", node(id)).put("request", request)
        if (request.has("parent")) command.put("destination", node(request.getString("parent")))
        val whole = grant.optBoolean("whole")
        if (whole) check(!prefs.contains(blocked(grant.getString("tree"))) && FolderGrants(context).active(account))
        val canTrash = whole && grant.getBoolean("writable") && grant.getString("tree").startsWith("volume:")
        if (request.getString("op") == "trash") {
            require(canTrash && id != root)
            val key = grant.getString("tree")
            // The native helper rechecks binding, path, inode and link restrictions.
            command.put("request", JSONObject().put("op", "stat").put("id", id))
            val checked = JSONObject(context.publicVolume(key, true, command, true))
            val path = checked.getString("node")
            require(checked.getBoolean("delete") && path == node(id))
            val base = requireNotNull(context.shareableVolumes(true).single { it.sharedKey() == key }.directory)
            val file = base.resolve(path.substringAfter('/'))
            val stat = android.system.Os.lstat(file.path)
            check("${stat.st_dev}:${stat.st_ino}" == path.substringBefore('/'))
            SharedTrash.trash(context, file)
            db.forget(root, id)
            return@synchronized JSONObject().put("ok", true)
        }
        if(request.getString("op")=="digest") {
            require(id!=root && grant.getString("tree").startsWith("volume:"))
            digestRequestSize(request)
            val key=grant.getString("tree")
            // Public native volumes only. The helper opens the pinned inode,
            // revalidates its version and live mount after hashing, and runs
            // in the existing bounded publicVolume subprocess.
            val receipt=checkedDigestReceipt(request,JSONObject(context.publicVolume(key,false,command,whole)))
            val current=context.shareableVolumes(false).singleOrNull { it.sharedKey()==key }?.directory
            check(prefs.getString(prefix+root,null)==grant.toString() && publicStorageEnabled() &&
                current!=null && current.absoluteFile==current.canonicalFile &&
                current.absolutePath==command.getString("base"))
            check(!whole || !prefs.contains(blocked(key)) && FolderGrants(context).active(account))
            return@synchronized receipt
        }
        if(request.getString("op")=="thumbnail") {
            require(id!=root && grant.getString("tree").startsWith("volume:"))
            thumbnailRequest(request)
            // The local native helper checks the version and opens a pinned FD.
            val filename=node(id).substringAfterLast('/')
            val mime=android.webkit.MimeTypeMap.getSingleton().getMimeTypeFromExtension(filename.substringAfterLast('.',"").lowercase()) ?: error("Unsupported thumbnail")
            val png=decodeThumbnail { signal -> signal.throwIfCanceled()
                context.publicVolumeThumbnail(grant.getString("tree"),command,whole,mime) }
            thumbnailStage(ThumbnailStage.Version) {
                check(prefs.getString(prefix+root,null)==grant.toString() && publicStorageEnabled() && context.shareableVolumes(false).any { it.sharedKey()==grant.getString("tree") })
                check(!whole || !prefs.contains(blocked(grant.getString("tree"))) && FolderGrants(context).active(account))
            }
            return@synchronized thumbnailReply(request,png)
        }
        val wire = if (whole && grant.getString("tree") == "root:android") context.myFmRoot(command)
            else context.publicVolume(grant.getString("tree"), grant.getBoolean("writable"), command, whole)
        fun export(item: JSONObject): JSONObject {
            val path = item.remove("node") as String
            if (path == "$binding/") return item.apply { remove("digestVersion") }.put("id", root).put("name", grant.getString("name"))
            val extension=item.getString("name").substringAfterLast('.',"").lowercase()
            val thumbMime=android.webkit.MimeTypeMap.getSingleton().getMimeTypeFromExtension(extension)
            if (!grant.getString("tree").startsWith("volume:") ||
                !java.io.File(context.applicationInfo.nativeLibraryDir,"libcenteral-folders.so").canExecute() ||
                thumbMime==null || !(thumbMime.startsWith("image/") || thumbMime.startsWith("video/") || thumbMime=="application/pdf"))
                item.remove("thumbnailVersion")
            // The elevated root-provider path is not qualified for this
            // receipt; SAF document rows never advertise it either.
            if (request.getString("op")!="stat" || !grant.getString("tree").startsWith("volume:") ||
                !java.io.File(context.applicationInfo.nativeLibraryDir,"libcenteral-folders.so").canExecute())
                item.remove("digestVersion")
            if (canTrash && item.optBoolean("delete")) item.put("trash", true)
            val child = digestId(path)
            db.remember(root, child, path)
            if (item.getString("mime") != Doc.MIME_TYPE_DIR) {
                val ext = item.getString("name").substringAfterLast('.', "").lowercase()
                android.webkit.MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)?.let { item.put("mime", it) }
            }
            return item.put("id", "${root}_$child")
        }
        val op = request.getString("op")
        if (op == "list") {
            val entries = JSONArray(wire)
            db.beginTransaction()
            try {
                for (i in 0 until entries.length()) export(entries.getJSONObject(i))
                db.setTransactionSuccessful()
            } finally { db.endTransaction() }
            entries
        } else {
            val item = JSONObject(wire)
            if (op == "delete" || op == "rename") db.forget(root, id)
            if (item.has("node")) export(item) else item
        }
    }

    // One private, bounded file for a system dumpsys round trip. No user grants.
    private class TransferCheck(val owner: String, val file: File) {
        val root = UUID.randomUUID().toString()
        val child = root + "_file"
        val expires = android.os.SystemClock.elapsedRealtime() + 180_000
        fun entry(id: String) = JSONObject().put("id", id).put("writable", id == child)
            .put("name", if (id == root) "Transfer check" else "roundtrip.txt")
            .put("mime", if (id == root) Doc.MIME_TYPE_DIR else "text/plain")
            .put("size", file.length()).put("delete", false).put("rename", false)
    }

    fun diagnostic(command: String) = synchronized(lock) {
        when (command) {
            "start" -> {
                val file = File(context.cacheDir, "mysync-roundtrip.tmp")
                file.writeText("CM-read-check")
                val test = TransferCheck(prefix, file)
                checkFile = test
                android.os.Handler(context.mainLooper).postDelayed({
                    synchronized(lock) {
                        if (checkFile === test) { checkFile = null; file.delete() }
                    }
                }, 180_000)
                "ready"
            }
            "finish" -> {
                val test = requireNotNull(checkFile)
                require(prefix == test.owner)
                checkFile = null
                val ok = test.file.readText() == "DC-write-test"
                test.file.delete()
                if (ok) "verified" else "incomplete"
            }
            else -> error("unsupported")
        }
    }

    private fun transfer(test: TransferCheck, request: JSONObject): Any {
        val id = request.getString("id")
        require(id == test.root || id == test.child)
        val op = request.getString("op")
        if (op == "stat") return test.entry(id)
        if (id == test.root && op == "list") return JSONArray().put(test.entry(test.child))
        require(id == test.child)
        if (op == "read") return read(ParcelFileDescriptor.open(test.file, ParcelFileDescriptor.MODE_READ_ONLY), request)
        if (op == "truncate") require(request.getLong("size") in 0L..4096L)
        else require(op == "write" && request.getLong("offset") in 0L..4096L &&
            request.getLong("offset") + request.getString("hex").length / 2 <= 4096)
        return write(ParcelFileDescriptor.open(test.file, ParcelFileDescriptor.MODE_READ_WRITE), request)
    }

    private fun trashRoot() = JSONObject().put("id","trash").put("name","Trash")
        .put("mime",Doc.MIME_TYPE_DIR).put("writable",false)

    private fun trashEntries(): Map<String, TrashItem> {
        if (!publicStorageEnabled() || !FolderGrants(context).active(account)) return emptyMap()
        val entries = linkedMapOf<String, TrashItem>()
        val volumes = context.shareableVolumes(true)
        for ((root, grant) in saved()) {
            val key = grant.getString("tree")
            if (!grant.optBoolean("whole") || !grant.optBoolean("writable") || prefs.contains(blocked(key))) continue
            val base = volumes.singleOrNull { it.sharedKey() == key }?.directory ?: continue
            val items = SharedTrash.items(base)
            for (batch in items.chunked(48)) {
                val paths = JSONArray(batch.map { it.original.relativeTo(base).invariantSeparatorsPath })
                val check = JSONObject().put("binding",grant.getString("binding")).put("trashPaths",paths)
                val allowed = runCatching { JSONArray(context.publicVolume(key,true,check,true)) }.getOrNull() ?: continue
                batch.forEachIndexed { index, item ->
                    if (allowed.optBoolean(index)) entries["trash_${digestId(root + item.id)}"] = item
                }
            }
        }
        return entries
    }

    private fun trashEntry(id: String, item: TrashItem): JSONObject {
        val dir = item.file.isDirectory
        return JSONObject().put("id",id).put("name",item.originalName).put("originalName",item.originalName)
            .put("trashed",true).put("trashedAt",item.trashedAt).put("size",if (dir) 0L else item.file.length())
            .put("mime",if (dir) Doc.MIME_TYPE_DIR else "application/octet-stream")
            .put("writable",true).put("delete",true).put("rename",false).put("move",false)
    }

    private fun trashOperation(op: String, id: String): Any = synchronized(lock) {
        if (id == "trash" && op == "stat") return@synchronized trashRoot()
        val entries = trashEntries()
        if (id == "trash" && op == "list")
            return@synchronized JSONArray(entries.map { (key, item) -> trashEntry(key,item) })
        val item = requireNotNull(entries[id])
        when (op) {
            "stat" -> return@synchronized trashEntry(id,item)
            "restore" -> SharedTrash.restore(item)
            "delete" -> SharedTrash.delete(item)
            else -> error("Unsupported trash operation")
        }
        JSONObject().put("ok",true)
    }

    fun answer(request: JSONObject): Any = try {
        dispatch(request)
    } catch (e: Exception) {
        if (request.optString("op") !in setOf("trash","restore")) throw e
        JSONObject().put("ok",false).put("error", if (e is java.nio.file.FileAlreadyExistsException)
            "A file already exists at the original location" else "Trash operation unavailable")
    }

    private fun dispatch(request: JSONObject): Any {
        val op = request.getString("op")
        val probe = synchronized(lock) {
            checkFile?.takeIf { it.owner == prefix && android.os.SystemClock.elapsedRealtime() < it.expires }?.let {
                if (request.optString("id").substringBefore('_') == it.root) return transfer(it, request)
                it.entry(it.root)
            }
        }
        if (op == "roots") defaults()
        if (op == "roots") return JSONArray(saved().mapNotNull { (root, entry) ->
            if (entry.has("binding")) return@mapNotNull runCatching {
                volume(root, entry, JSONObject().put("op", "stat").put("id", root)) as JSONObject
            }.getOrNull()
            val tree = Uri.parse(entry.getString("tree"))
            runCatching { query(tree, root, Docs.getTreeDocumentId(tree), false).getJSONObject(0) }
                .getOrNull()?.takeIf { prefs.contains(prefix + root) }
        }).apply { if (probe != null) put(probe); put(trashRoot()) }
        val id = request.getString("id")
        val root = id.substringBefore('_')
        if (root == "trash") return trashOperation(op,id)
        require(op != "restore")
        val entry = requireNotNull(prefs.getString(prefix + root, null))
        val grant = JSONObject(entry)
        if (grant.has("binding")) return volume(root, grant, request)
        require(op!="digest") // SAF has no exact pinned native volume version.
        val tree = Uri.parse(grant.getString("tree"))
        if (op !in setOf("list", "stat", "read", "thumbnail")) return synchronized(lock) {
            require(prefs.getString(prefix + root, null) == entry && JSONObject(entry).optBoolean("writable"))
            change(tree, root, id, request)
        }
        val doc = resolve(root, id, tree).first
        val result = when (op) {
            "list" -> query(tree, root, doc, true)
            "stat" -> query(tree, root, doc, false).getJSONObject(0)
            "read" -> read(resolver.openFileDescriptor(Docs.buildDocumentUriUsingTree(tree, doc), "r")!!, request)
            "thumbnail" -> {
                val version=thumbnailRequest(request)
                thumbnailStage(ThumbnailStage.Version) {
                    require(id!=root && query(tree,root,doc,false).getJSONObject(0).optString("thumbnailVersion")==version)
                }
                val uri=Docs.buildDocumentUriUsingTree(tree,doc)
                val png=decodeThumbnail { signal -> thumbnailFromProvider(resolver,uri,signal) }
                thumbnailStage(ThumbnailStage.Version) {
                    check(query(tree,root,doc,false).getJSONObject(0).optString("thumbnailVersion")==version)
                }
                thumbnailReply(request,png)
            }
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
                            val parsed=runCatching { JSONObject(request) }.getOrNull()
                            val response = runCatching {
                                shares.answer(requireNotNull(parsed)).toString().also {
                                    require(it.toByteArray().size < 600000)
                                }
                            }.getOrElse { error ->
                                if(parsed?.optString("op")=="thumbnail") thumbnailError(error).toString()
                                else "null"
                            }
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
