package com.smallthingz.centeralsync

import android.content.ContentValues
import android.content.Context
import android.database.DatabaseErrorHandler
import android.database.sqlite.SQLiteDatabase
import android.database.sqlite.SQLiteDatabaseCorruptException
import org.json.JSONException
import org.json.JSONObject
import org.json.JSONTokener
import java.io.Closeable
import java.io.File
import java.util.Collections
import java.util.Locale
import java.util.UUID

internal data class RetryRevision(val before: Entry?, val entry: Entry)
internal data class RetryProgressIdentity(val setId: String, val authority: String, val treeId: String)
internal data class RetryAppliedReceipt(val transaction: String, val path: String, val before: Entry?, val applied: Entry)

/** One operation-owned session. SharedPreferences remains authoritative for configuration and manifests. */
internal class RetryProgressStore private constructor(
    private val context: Context,
    private val identity: RetryProgressIdentity,
    private var rawManifest: String?,
) : Closeable {
    companion object {
        internal const val DATABASE_NAME = "sync-retry-progress.db"
        internal const val SETS_TABLE = "retry_sets"
        internal const val REVISIONS_TABLE = "retry_revisions"
        internal const val RECEIPTS_TABLE = "retry_receipts"

        fun open(context: Context, identity: RetryProgressIdentity, actualRawManifest: String?): RetryProgressStore {
            require(validSetId(identity.setId) && identity.authority.isNotBlank() && identity.treeId.isNotEmpty()) {
                "Invalid sync retry identity"
            }
            val store = RetryProgressStore(context, identity, actualRawManifest)
            try {
                if (store.databaseFile.exists()) store.load()
                return store
            } catch (failure: Throwable) {
                store.close()
                throw failure
            }
        }

        /** Call under the repository owner after removal, or before admitting a new absent set ID. */
        fun clearRemoved(context: Context, setId: String, configuredIds: Set<String>) {
            require(validSetId(setId) && setId !in configuredIds) { "Cannot retire progress for a configured sync folder" }
            val file = context.getDatabasePath(DATABASE_NAME)
            if (!file.exists()) return
            connect(file, false).use { db ->
                transaction(db) { db.delete(SETS_TABLE, "set_id = ?", arrayOf(setId)) }
            }
        }

        // Schema opens, writes and read-only catalog snapshots share one ordering lock.
        // Readers never acquire repository/grant locks or call observers inside this lock.
        private val recoveryDatabaseLock = Any()

        internal fun openBackupCatalog(context: Context): SQLiteDatabase =
            connect(context.getDatabasePath(DATABASE_NAME), true)

        internal fun <T> readBackupCatalog(context: Context, read: (SQLiteDatabase?) -> T): T =
            synchronized(recoveryDatabaseLock) {
                val file = context.getDatabasePath(DATABASE_NAME)
                if (!file.exists()) return@synchronized read(null)
                check(file.isFile) { "Sync recovery database is unavailable" }
                SQLiteDatabase.openDatabase(file.absolutePath, null,
                    SQLiteDatabase.OPEN_READONLY or SQLiteDatabase.NO_LOCALIZED_COLLATORS,
                    DatabaseErrorHandler {
                        throw SQLiteDatabaseCorruptException("Sync recovery data is damaged. It has been kept, and sync has stopped to protect your files.")
                    }).use { db ->
                    check(db.version in 0..2) { "Unsupported sync retry database version" }
                    read(db.takeIf { it.version == 2 })
                }
            }

        private fun connect(file: File, create: Boolean): SQLiteDatabase = synchronized(recoveryDatabaseLock) {
            connectOwned(file, create)
        }

        private fun connectOwned(file: File, create: Boolean): SQLiteDatabase {
            if (create) check(file.parentFile?.let { it.isDirectory || it.mkdirs() } == true) {
                "Cannot create sync retry database directory"
            }
            check(create || file.isFile) { "Sync retry database disappeared" }
            val flags = SQLiteDatabase.OPEN_READWRITE or SQLiteDatabase.NO_LOCALIZED_COLLATORS or
                (if (create) SQLiteDatabase.CREATE_IF_NECESSARY else 0)
            // Retry evidence must never be reset by Android's default corruption handler.
            // Throwing also prevents openDatabase from retrying with a fresh database.
            val db = SQLiteDatabase.openDatabase(file.absolutePath, null, flags, DatabaseErrorHandler {
                throw SQLiteDatabaseCorruptException("Sync recovery data is damaged. It has been kept, and sync has stopped to protect your files.")
            })
            try {
                // A single rollback-journal connection gives every successful commit a durable boundary.
                db.disableWriteAheadLogging()
                val mode = db.rawQuery("PRAGMA journal_mode=DELETE", null).use {
                    check(it.moveToFirst()); it.getString(0)
                }
                check(mode.equals("delete", ignoreCase = true)) { "Cannot enable durable sync retry journaling" }
                db.execSQL("PRAGMA synchronous=FULL")
                val synchronous = db.rawQuery("PRAGMA synchronous", null).use {
                    check(it.moveToFirst()); it.getInt(0)
                }
                check(synchronous == 2 && !db.isWriteAheadLoggingEnabled) { "Sync retry database is not fully synchronous" }
                db.setForeignKeyConstraintsEnabled(true)
                when (db.version) {
                    0 -> transaction(db) {
                        val existing = db.rawQuery("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'", null).use {
                            buildSet { while (it.moveToNext()) add(it.getString(0)) }
                        }
                        check(existing.all { it == "android_metadata" }) { "Unexpected sync retry database schema" }
                        db.execSQL("CREATE TABLE $SETS_TABLE (set_id TEXT PRIMARY KEY, authority TEXT NOT NULL, tree_id TEXT NOT NULL, finishing_before TEXT, finishing_target TEXT)")
                        db.execSQL("CREATE TABLE $REVISIONS_TABLE (set_id TEXT NOT NULL REFERENCES $SETS_TABLE(set_id) ON DELETE CASCADE, kind TEXT NOT NULL CHECK(kind IN ('applied','observed')), path TEXT NOT NULL, before_json TEXT, entry_json TEXT NOT NULL, PRIMARY KEY(set_id,kind,path))")
                        db.execSQL("CREATE TABLE $RECEIPTS_TABLE (set_id TEXT PRIMARY KEY REFERENCES $SETS_TABLE(set_id) ON DELETE CASCADE, transaction_id TEXT NOT NULL, path TEXT NOT NULL, before_json TEXT, applied_json TEXT NOT NULL)")
                        BackupCatalog.createSchema(db)
                        db.version = 2
                    }
                    1 -> transaction(db) {
                        BackupCatalog.createSchema(db)
                        db.version = 2
                    }
                    2 -> Unit
                    else -> error("Unsupported sync retry database version")
                }
                return db
            } catch (failure: Throwable) {
                db.close()
                throw failure
            }
        }

        internal fun <T> transaction(db: SQLiteDatabase, action: () -> T): T = synchronized(recoveryDatabaseLock) {
            db.beginTransaction()
            try {
                val result = action()
                db.setTransactionSuccessful()
                result
            } finally {
                db.endTransaction()
            }
        }

        private fun encoded(path: String, entry: Entry?) = entry?.let { manifestText(mapOf(path to it)) }
        private fun decoded(path: String, raw: String?): Entry? = raw?.let {
            val snapshot = decodedSnapshot(path, it)
            if (snapshot != null) return@let snapshot
            val entries = parseManifest(it)
            check(entries.keys == setOf(path)) { "Invalid sync retry entry path" }
            entries.getValue(path)
        }

        // Admit the local writer's singleton layout without a DOM or Reader buffer.
        // A miss leaves the exact stored String to the legacy decoder above.
        private fun decodedSnapshot(path: String, raw: String): Entry? {
            val entry = try {
                val json = JSONTokener(raw)
                if (json.nextClean() != '{' || !json.snapshotName("entries") || json.nextClean() != '{') return null
                if (json.snapshotString() != path || json.nextClean() != ':' || json.nextClean() != '{') return null
                if (!json.snapshotName("content_hash")) return null
                val hash = json.snapshotString() ?: return null
                if (json.nextClean() != ',' || !json.snapshotName("size")) return null
                val size = (json.snapshotInteger() ?: return null).toLong()
                if (json.nextClean() != ',' || !json.snapshotName("modified_ms")) return null
                val modifiedMs = (json.snapshotInteger() ?: return null).toLong()
                if (json.nextClean() != ',' || !json.snapshotName("deleted")) return null
                val deleted = json.snapshotScalar() as? Boolean ?: return null
                if (json.nextClean() != ',' || !json.snapshotName("origin")) return null
                val origin = json.snapshotString() ?: return null
                if (json.nextClean() != ',' || !json.snapshotName("chunks")) return null
                val chunks = (json.snapshotInteger() ?: return null).toLong()
                if (chunks !in 0..Int.MAX_VALUE.toLong()) return null
                val objectKey: String?
                when (json.nextClean()) {
                    ',' -> {
                        if (!json.snapshotName("object_key")) return null
                        val value = json.snapshotScalar()
                        objectKey = when {
                            value is String -> value
                            value === JSONObject.NULL -> null
                            else -> return null
                        }
                        if (json.nextClean() != '}') return null
                    }
                    '}' -> objectKey = null
                    else -> return null
                }
                if (json.nextClean() != '}' || json.nextClean() != '}') return null
                // nextClean's NUL sentinel cannot distinguish exhaustion from an actual NUL.
                while (json.more()) if (json.next() !in " \t\r\n") return null
                Entry(hash, size, modifiedMs, deleted, origin, chunks.toInt(), objectKey)
            } catch (failure: JSONException) {
                return null
            }
            // Keep legacy validation order, including singleton Unicode/hierarchy checks.
            // Errors (notably class initialization failures) must never trigger a second parse.
            validatePath(path)
            validateEntry(entry)
            validateManifest(Collections.singletonMap(path, entry))
            return entry
        }

        private fun JSONTokener.snapshotName(expected: String): Boolean =
            nextClean() == '"' && nextString('"') == expected && nextClean() == ':'

        private fun JSONTokener.snapshotString(): String? =
            if (nextClean() == '"') nextString('"') else null

        private fun JSONTokener.snapshotScalar(): Any? {
            // nextValue would recursively allocate objects/arrays if allowed these prefixes.
            when (nextClean()) {
                '{', '[', '\u0000' -> return null
            }
            back()
            return nextValue()
        }

        private fun JSONTokener.snapshotInteger(): Number? {
            val value = snapshotScalar()
            return if (value is Int || value is Long) value as Number else null
        }

        private fun ContentValues.putNullable(name: String, value: String?) {
            if (value == null) putNull(name) else put(name, value)
        }
        private fun validateReceipt(receipt: RetryAppliedReceipt) {
            validatePath(receipt.path)
            receipt.before?.let(::validateEntry)
            validateEntry(receipt.applied)
            val prefix = ".centeralsync-stage-"
            require(receipt.transaction.startsWith(prefix)) { "Invalid sync retry transaction" }
            val suffix = receipt.transaction.removePrefix(prefix)
            require(UUID.fromString(suffix).toString() == suffix.lowercase(Locale.ROOT)) { "Invalid sync retry transaction" }
        }
    }

    private val databaseFile get() = context.getDatabasePath(DATABASE_NAME)
    private var database: SQLiteDatabase? = null
    private var closed = false
    private var failed = false
    private var present = false
    private var finishingTarget: String? = null
    private var finishingBefore: String? = null
    private var receipt: RetryAppliedReceipt? = null
    private val appliedRows = linkedMapOf<String, RetryRevision>()
    private val observedRows = linkedMapOf<String, RetryRevision>()
    val applied: Map<String, RetryRevision> get() = appliedRows
    val observed: Map<String, RetryRevision> get() = observedRows
    val hasState: Boolean get() = present

    private fun usable() { check(!closed && !failed) { "Sync retry session must be reopened" } }
    private fun db(): SQLiteDatabase {
        usable()
        return database ?: connect(databaseFile, true).also { database = it }
    }
    private fun <T> write(action: (SQLiteDatabase) -> T): T {
        usable()
        try {
            val db = db()
            return transaction(db) { action(db) }
        } catch (failure: Throwable) {
            // A failed/uncertain transaction is never followed using stale operation-local maps.
            failed = true
            throw failure
        }
    }
    private fun ensureSet(db: SQLiteDatabase) {
        if (present) return
        val values = ContentValues().apply {
            put("set_id", identity.setId); put("authority", identity.authority); put("tree_id", identity.treeId)
        }
        db.insertOrThrow(SETS_TABLE, null, values)
    }
    private fun mutable() { usable(); check(finishingTarget == null) { "Sync retry checkpoint is still finishing" } }

    private fun load() {
        database = connect(databaseFile, false)
        val db = checkNotNull(database)
        val finishing = db.rawQuery(
            "SELECT authority,tree_id,finishing_target IS NOT NULL FROM $SETS_TABLE WHERE set_id=?",
            arrayOf(identity.setId),
        ).use {
            if (!it.moveToFirst()) return
            check(it.getString(0) == identity.authority && it.getString(1) == identity.treeId) {
                "Sync retry state belongs to a different folder"
            }
            present = true
            it.getInt(2) != 0
        }
        if (finishing) {
            // Both manifests can fit in SQLite yet exceed one CursorWindow row.
            // Compare the exact stored text in SQLite, giving the committed target precedence.
            val raw = rawManifest
            val retired = write { writable ->
                if (raw != null && writable.delete(SETS_TABLE, "set_id=? AND finishing_target=?",
                        arrayOf(identity.setId, raw)) == 1) return@write true

                val resumed = writable.compileStatement(
                    "UPDATE $SETS_TABLE SET finishing_before=NULL, finishing_target=NULL " +
                        "WHERE set_id=? AND finishing_target IS NOT NULL AND finishing_before IS ?"
                ).use { statement ->
                    statement.bindString(1, identity.setId)
                    if (raw == null) statement.bindNull(2) else statement.bindString(2, raw)
                    statement.executeUpdateDelete()
                }
                check(resumed == 1) { "Sync manifest changed during retry checkpoint recovery" }
                false
            }
            if (retired) {
                present = false
                return
            }
        }
        db.rawQuery("SELECT kind,path,before_json,entry_json FROM $REVISIONS_TABLE WHERE set_id=? ORDER BY kind,path", arrayOf(identity.setId)).use {
            while (it.moveToNext()) {
                val path = it.getString(1); validatePath(path)
                val revision = RetryRevision(decoded(path, if (it.isNull(2)) null else it.getString(2)), checkNotNull(decoded(path, it.getString(3))))
                when (it.getString(0)) {
                    "applied" -> appliedRows[path] = revision
                    "observed" -> observedRows[path] = revision
                    else -> error("Invalid sync retry revision kind")
                }
            }
        }
        db.rawQuery("SELECT transaction_id,path,before_json,applied_json FROM $RECEIPTS_TABLE WHERE set_id=?", arrayOf(identity.setId)).use {
            if (it.moveToFirst()) {
                val path = it.getString(1)
                receipt = RetryAppliedReceipt(it.getString(0), path, decoded(path, if (it.isNull(2)) null else it.getString(2)), checkNotNull(decoded(path, it.getString(3))))
                validateReceipt(checkNotNull(receipt))
            }
        }
    }

    fun saveObserved(next: Map<String, RetryRevision>) {
        mutable()
        next.forEach { (path, value) -> validatePath(path); value.before?.let(::validateEntry); validateEntry(value.entry) }
        val removed = observedRows.keys - next.keys
        val changed = next.filter { (path, value) -> observedRows[path] != value }
        if (removed.isEmpty() && changed.isEmpty()) return
        val retireEmpty = next.isEmpty() && appliedRows.isEmpty() && receipt == null
        write { db ->
            if (retireEmpty) db.delete(SETS_TABLE, "set_id=?", arrayOf(identity.setId))
            else {
                ensureSet(db)
                removed.forEach { db.delete(REVISIONS_TABLE, "set_id=? AND kind='observed' AND path=?", arrayOf(identity.setId, it)) }
                changed.forEach { (path, value) -> putRevision(db, "observed", path, value) }
            }
        }
        observedRows.clear(); observedRows.putAll(next); present = !retireEmpty
    }

    fun hasReceipt(expected: RetryAppliedReceipt): Boolean {
        usable(); validateReceipt(expected)
        val saved = receipt ?: return false
        if (saved.transaction != expected.transaction) return false
        check(saved == expected) { "Sync retry transaction identity changed" }
        return true
    }

    fun recordApplied(next: RetryAppliedReceipt, storedBaseEntry: Entry?) {
        mutable(); validateReceipt(next); storedBaseEntry?.let(::validateEntry)
        if (hasReceipt(next)) return
        val previous = appliedRows[next.path]
        val effective = previous?.entry ?: storedBaseEntry
        check(effective == next.before || effective == next.applied) { "Sync retry baseline changed during replacement recovery" }
        val revision = if (storedBaseEntry == next.applied) null else RetryRevision(if (previous != null) previous.before else next.before, next.applied)
        write { db ->
            ensureSet(db)
            if (revision == null) db.delete(REVISIONS_TABLE, "set_id=? AND kind='applied' AND path=?", arrayOf(identity.setId, next.path))
            else putRevision(db, "applied", next.path, revision)
            db.delete(REVISIONS_TABLE, "set_id=? AND kind='observed' AND path=?", arrayOf(identity.setId, next.path))
            val values = ContentValues().apply {
                put("set_id", identity.setId); put("transaction_id", next.transaction); put("path", next.path)
                putNullable("before_json", encoded(next.path, next.before)); put("applied_json", encoded(next.path, next.applied))
            }
            check(db.insertWithOnConflict(RECEIPTS_TABLE, null, values, SQLiteDatabase.CONFLICT_REPLACE) >= 0)
        }
        if (revision == null) appliedRows.remove(next.path) else appliedRows[next.path] = revision
        observedRows.remove(next.path); receipt = next; present = true
    }

    private fun putRevision(db: SQLiteDatabase, kind: String, path: String, value: RetryRevision) {
        val values = ContentValues().apply {
            put("set_id", identity.setId); put("kind", kind); put("path", path)
            putNullable("before_json", encoded(path, value.before)); put("entry_json", encoded(path, value.entry))
        }
        check(db.insertWithOnConflict(REVISIONS_TABLE, null, values, SQLiteDatabase.CONFLICT_REPLACE) >= 0)
    }

    fun beginFinish(targetRawManifest: String) {
        usable()
        if (!present) return
        check(finishingTarget == null || (finishingTarget == targetRawManifest && finishingBefore == rawManifest)) {
            "Sync retry checkpoint target changed"
        }
        if (finishingTarget != null) return
        write {
            val values = ContentValues().apply {
                putNullable("finishing_before", rawManifest); put("finishing_target", targetRawManifest)
            }
            check(it.update(SETS_TABLE, values, "set_id=?", arrayOf(identity.setId)) == 1)
        }
        finishingBefore = rawManifest; finishingTarget = targetRawManifest
    }

    fun retireAfterManifestCommit(targetRawManifest: String) {
        usable()
        if (present) {
            check(finishingTarget == targetRawManifest) { "Sync retry checkpoint was not prepared" }
            write { it.delete(SETS_TABLE, "set_id=?", arrayOf(identity.setId)) }
        }
        present = false; finishingBefore = null; finishingTarget = null; receipt = null
        appliedRows.clear(); observedRows.clear(); rawManifest = targetRawManifest
    }

    override fun close() {
        if (!closed) { closed = true; database?.close(); database = null }
    }
}
