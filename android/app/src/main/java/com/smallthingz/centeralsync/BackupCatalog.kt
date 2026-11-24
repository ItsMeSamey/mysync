package com.smallthingz.centeralsync

import android.content.ContentValues
import android.content.Context
import android.content.SharedPreferences
import android.database.sqlite.SQLiteDatabase
import android.net.Uri
import android.provider.DocumentsContract
import org.json.JSONArray
import org.json.JSONObject
import java.io.Closeable

internal data class BackupCatalogNotice(
    val count: Int, val revision: Long, val visible: Boolean,
    val restored: String?, val warning: String?,
)
internal data class BackupCatalogSnapshot(val notice: BackupCatalogNotice, val records: List<String>)

/** Independent of retry sets: finishing a retry or detaching a folder never discards backups. */
internal class BackupCatalog private constructor(private val db: SQLiteDatabase) : Closeable {
    companion object {
        internal const val RECORDS = "backup_records"
        private const val META = "backup_catalog"
        private const val MIGRATION = "backup_migration"
        private val legacyKeys = listOf("retained_backups", "directory_backups", "last_info")

        internal fun createSchema(db: SQLiteDatabase) {
            db.execSQL("CREATE TABLE $RECORDS (record_order INTEGER PRIMARY KEY AUTOINCREMENT, tree TEXT NOT NULL, document_id TEXT NOT NULL, authority TEXT, tree_id TEXT, record_json TEXT NOT NULL, UNIQUE(tree,document_id))")
            db.execSQL("CREATE INDEX backup_tree_owner ON $RECORDS(authority,tree_id)")
            db.execSQL("CREATE TABLE $META (id INTEGER PRIMARY KEY CHECK(id=1), entry_count INTEGER NOT NULL CHECK(entry_count>=0), unresolved_count INTEGER NOT NULL CHECK(unresolved_count>=0), revision INTEGER NOT NULL CHECK(revision>=0), visible INTEGER NOT NULL, restored TEXT, warning TEXT, migration_pending INTEGER NOT NULL)")
            db.execSQL("CREATE TABLE $MIGRATION (id INTEGER PRIMARY KEY CHECK(id=1), retained_backups TEXT, directory_backups TEXT, last_info TEXT)")
        }

        fun open(context: Context, prefs: SharedPreferences, clearLegacy: (List<String>) -> Unit): BackupCatalog {
            val catalog = BackupCatalog(RetryProgressStore.openBackupCatalog(context))
            try {
                catalog.migrate(prefs, clearLegacy)
                return catalog
            } catch (failure: Throwable) {
                catalog.close()
                throw failure
            }
        }

        private fun notice(db: SQLiteDatabase): BackupCatalogNotice? = db.rawQuery(
            "SELECT entry_count,revision,visible,restored,warning FROM $META WHERE id=1", null,
        ).use { cursor ->
            if (!cursor.moveToFirst()) null else BackupCatalogNotice(cursor.getInt(0), cursor.getLong(1),
                cursor.getInt(2) != 0, if (cursor.isNull(3)) null else cursor.getString(3),
                if (cursor.isNull(4)) null else cursor.getString(4))
        }

        // These readers never create a database, upgrade its schema, or complete a migration.
        fun readNotice(context: Context, prefs: SharedPreferences): BackupCatalogNotice? =
            RetryProgressStore.readBackupCatalog(context) { db ->
                db?.let { validateLegacyState(it, prefs); notice(it) }
            }

        fun snapshot(context: Context, prefs: SharedPreferences): BackupCatalogSnapshot? =
            RetryProgressStore.readBackupCatalog(context) { db ->
                if (db == null) return@readBackupCatalog null
                validateLegacyState(db, prefs)
                val info = notice(db) ?: return@readBackupCatalog null
                val rows = db.rawQuery("SELECT record_json FROM $RECORDS ORDER BY record_order", null).use {
                    buildList { while (it.moveToNext()) add(it.getString(0)) }
                }
                check(rows.size == info.count) { "Saved backup listing is inconsistent; recovery data has been kept" }
                BackupCatalogSnapshot(info, rows)
            }

        fun owns(context: Context, prefs: SharedPreferences, authority: String, treeId: String): Boolean? =
            RetryProgressStore.readBackupCatalog(context) { db ->
                if (db == null) return@readBackupCatalog null
                validateLegacyState(db, prefs)
                if (notice(db) == null) return@readBackupCatalog null
                val found = db.rawQuery("SELECT 1 FROM $RECORDS WHERE authority=? AND tree_id=? LIMIT 1",
                    arrayOf(authority, treeId)).use { it.moveToFirst() }
                if (found) return@readBackupCatalog true
                // An opaque historical root may own this grant. Unknown is never permission to release it.
                db.rawQuery("SELECT unresolved_count FROM $META WHERE id=1", null).use {
                    check(it.moveToFirst()); it.getInt(0) > 0
                }
            }

        private fun validateLegacyState(db: SQLiteDatabase, prefs: SharedPreferences) {
            val pending = db.rawQuery("SELECT migration_pending FROM $META WHERE id=1", null).use {
                if (!it.moveToFirst()) return
                it.getInt(0) != 0
            }
            if (pending) {
                val pinned = db.rawQuery("SELECT retained_backups,directory_backups,last_info FROM $MIGRATION WHERE id=1", null).use {
                    check(it.moveToFirst()) { "Saved backup migration is incomplete; recovery data has been kept" }
                    legacyKeys.indices.map { index -> if (it.isNull(index)) null else it.getString(index) }
                }
                legacyKeys.forEachIndexed { index, key ->
                    val actual = prefs.getString(key, null)
                    check(actual == null || actual == pinned[index]) {
                        "Saved backup records changed during recovery; all recovery data has been kept"
                    }
                }
            } else {
                check(!prefs.contains("retained_backups") && !prefs.contains("directory_backups")) {
                    "Additional saved backup records need recovery; all recovery data has been kept"
                }
            }
        }

        private fun normalizedTree(tree: String): Pair<String, String>? = try {
            val uri = Uri.parse(tree)
            if (uri.scheme != "content" || uri.authority.isNullOrBlank() || !DocumentsContract.isTreeUri(uri)) null
            else DocumentsContract.getTreeDocumentId(uri).takeIf { it.isNotEmpty() }?.let { uri.authority!! to it }
        } catch (_: Exception) { null }

        private fun checkedRecord(raw: String): JSONObject = JSONObject(raw).also { record ->
            listOf("tree", "id", "name", "path").forEach { key ->
                check(record.get(key) is String && record.getString(key).isNotEmpty()) { "Invalid saved backup record: $key" }
            }
            if (record.has("directory")) check(record.get("directory") is Boolean) { "Invalid saved backup kind" }
            if (record.has("reason")) check(record.get("reason") is String) { "Invalid saved backup reason" }
        }

        private fun merge(first: JSONObject, next: JSONObject): JSONObject {
            val merged = JSONObject(first.toString())
            next.keys().forEach { key ->
                if (!merged.has(key)) merged.put(key, next.get(key))
                else check(sameValue(merged.get(key), next.get(key))) { "Conflicting saved backup records; all recovery data has been kept" }
            }
            return merged
        }

        private fun sameValue(first: Any, next: Any): Boolean = when {
            first is JSONObject && next is JSONObject -> {
                val keys = first.keys().asSequence().toSet()
                keys == next.keys().asSequence().toSet() && keys.all { sameValue(first.get(it), next.get(it)) }
            }
            first is JSONArray && next is JSONArray -> first.length() == next.length() &&
                (0 until first.length()).all { sameValue(first.get(it), next.get(it)) }
            else -> first == next
        }

        internal fun legacyRecords(prefs: SharedPreferences): JSONArray =
            JSONArray(parseLegacy(legacyKeys.take(2).map { prefs.getString(it, null) }).values.toList())

        private fun parseLegacy(raw: List<String?>): LinkedHashMap<Pair<String, String>, JSONObject> {
            val records = linkedMapOf<Pair<String, String>, JSONObject>()
            raw.filterNotNull().forEach { source ->
                val array = JSONArray(source)
                for (index in 0 until array.length()) {
                    val record = checkedRecord(array.getJSONObject(index).toString())
                    val key = record.getString("tree") to record.getString("id")
                    records[key] = records[key]?.let { merge(it, record) } ?: record
                }
            }
            return records
        }

        private fun canonical(records: Collection<JSONObject>): String = "${records.size} sync backup(s) retained.\n" +
            records.joinToString("\n") { "${it.getString("path")} -> ${it.getString("name")}" }

        private fun ContentValues.putNullable(key: String, value: String?) {
            if (value == null) putNull(key) else put(key, value)
        }
    }

    private var failed = false
    private var closed = false
    private fun <T> write(block: () -> T): T {
        check(!failed && !closed) { "Backup recovery must be reopened before continuing" }
        try { return RetryProgressStore.transaction(db, block) }
        catch (failure: Throwable) { failed = true; throw failure }
    }

    private fun insert(record: JSONObject) {
        val tree = record.getString("tree")
        val normalized = normalizedTree(tree)
        val values = ContentValues().apply {
            put("tree", tree); put("document_id", record.getString("id"))
            putNullable("authority", normalized?.first); putNullable("tree_id", normalized?.second)
            put("record_json", record.toString())
        }
        db.insertOrThrow(RECORDS, null, values)
        db.execSQL("UPDATE $META SET entry_count=entry_count+1, unresolved_count=unresolved_count+?, revision=revision+1 WHERE id=1",
            arrayOf(if (normalized == null) 1 else 0))
    }

    private fun migrate(prefs: SharedPreferences, clearLegacy: (List<String>) -> Unit) {
        write {
            if (notice(db) == null) {
                val raw = legacyKeys.map { prefs.getString(it, null) }
                val records = parseLegacy(raw.take(2))
                val original = raw[2]
                val originalRecords = JSONArray(raw[0] ?: raw[1] ?: "[]")
                val originalCanonical = canonical((0 until originalRecords.length()).map { originalRecords.getJSONObject(it) })
                val restored = original?.takeIf { it.startsWith("Original restored at ") && it.endsWith("\n$originalCanonical") }
                    ?.removeSuffix(originalCanonical)
                val warning = original?.takeUnless { it == originalCanonical || restored != null }
                db.insertOrThrow(META, null, ContentValues().apply {
                    put("id", 1); put("entry_count", 0); put("unresolved_count", 0); put("revision", 0L)
                    put("visible", if (records.isNotEmpty() || original != null) 1 else 0)
                    putNullable("restored", restored); putNullable("warning", warning); put("migration_pending", 1)
                })
                records.values.forEach(::insert)
                db.insertOrThrow(MIGRATION, null, ContentValues().apply {
                    put("id", 1); legacyKeys.forEachIndexed { index, key -> putNullable(key, raw[index]) }
                })
            }
            validateLegacyState(db, prefs)
        }
        val pending = db.rawQuery("SELECT migration_pending FROM $META WHERE id=1", null).use {
            check(it.moveToFirst()); it.getInt(0) != 0
        }
        if (pending) {
            // SQL owns the exact imported inputs before preference deletion. A failed deletion is retryable.
            validateLegacyState(db, prefs)
            // Absence in memory does not prove deletion reached disk after a thrown commit.
            // Always require a successful checked deletion barrier before retiring the SQL marker.
            clearLegacy(legacyKeys)
            write {
                check(legacyKeys.none { prefs.contains(it) }) { "Cannot finish saved backup migration" }
                db.execSQL("UPDATE $META SET migration_pending=0 WHERE id=1")
                db.delete(MIGRATION, "id=1", null)
            }
        }
    }

    fun retain(raw: String) = write {
        val record = checkedRecord(raw)
        val existing = db.rawQuery("SELECT record_json FROM $RECORDS WHERE tree=? AND document_id=?",
            arrayOf(record.getString("tree"), record.getString("id"))).use { if (it.moveToFirst()) it.getString(0) else null }
        if (existing == null) insert(record)
        else {
            val merged = merge(checkedRecord(existing), record).toString()
            if (merged != existing) db.update(RECORDS, ContentValues().apply { put("record_json", merged) },
                "tree=? AND document_id=?", arrayOf(record.getString("tree"), record.getString("id")))
        }
        db.execSQL("UPDATE $META SET visible=1, restored=NULL, warning=NULL, revision=revision+1 WHERE id=1")
    }

    fun forget(tree: String, documentId: String, restored: String) = write {
        val unresolved = db.rawQuery("SELECT authority IS NULL FROM $RECORDS WHERE tree=? AND document_id=?",
            arrayOf(tree, documentId)).use { if (it.moveToFirst()) it.getInt(0) else null }
        if (unresolved != null) {
            check(db.delete(RECORDS, "tree=? AND document_id=?", arrayOf(tree, documentId)) == 1)
            db.execSQL("UPDATE $META SET entry_count=entry_count-1, unresolved_count=unresolved_count-? WHERE id=1",
                arrayOf(unresolved))
        }
        val current = checkNotNull(notice(db))
        // A verified original can be restored before its backup row was ever committed.
        // Publish that outcome once, without subtracting or removing an unrelated record.
        if (unresolved != null || !current.visible || current.restored != restored || current.warning != null) {
            db.execSQL("UPDATE $META SET revision=revision+1, visible=1, restored=?, warning=NULL WHERE id=1",
                arrayOf(restored))
        }
    }

    override fun close() {
        if (!closed) { closed = true; db.close() }
    }
}
