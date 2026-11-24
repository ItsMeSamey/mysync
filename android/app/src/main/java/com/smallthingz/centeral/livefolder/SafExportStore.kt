package com.smallthingz.centeral.livefolder

import android.content.Context
import android.database.sqlite.SQLiteDatabase
import android.net.Uri
import android.provider.DocumentsContract
import android.system.Os
import android.system.OsConstants
import java.io.File
import java.io.FileOutputStream
import java.nio.channels.FileLock
import java.nio.channels.OverlappingFileLockException
import java.nio.file.Files
import java.nio.file.LinkOption
import java.util.Collections
import org.json.JSONObject

/** Distinct local export ledger. Never stores or edits native/app Sync configuration.
 * Mutation is only through the installed backend's operationMutex/folderGrantLock transaction. */
internal class SafExportStore private constructor(private val app: Context, private val root: File,
    private val database: SQLiteDatabase, private val owner: Owner) {
    internal var afterCommitForTest: (() -> Unit)? = null
    private var uncertainty: Throwable? = null

    @Synchronized fun snapshot(): List<SafExportRecord> {
        requireCurrentOwner()
        val rows = mutableListOf<SafExportRecord>()
        database.rawQuery("SELECT export_id, body FROM exports ORDER BY export_id", null).use { cursor ->
            while (cursor.moveToNext()) {
                check(rows.size < 16) { "Retained export count exceeds the bounded registry" }
                val row = SafExportRecord.parse(JSONObject(cursor.getString(1)))
                check(row.id == cursor.getString(0))
                rows += row
            }
        }
        check(rows.map { it.reservationId }.distinct().size == rows.size)
        check(rows.map { Uri.parse(it.tree) }.distinct().size == rows.size)
        return Collections.unmodifiableList(rows)
    }
    @Synchronized fun reserve(row: SafExportRecord) {
        require(row.revision == 1L && row.phase == SafExportPhase.Reserved && row.providerInstance == null)
        transaction {
            val old = snapshot()
            check(old.size < 16 && old.none { it.id == row.id || it.tree == row.tree ||
                it.owner == row.owner && it.resource == row.resource })
            database.execSQL("INSERT INTO exports(export_id, body) VALUES(?, ?)", arrayOf(row.id, row.json().toString()))
        }
    }
    @Synchronized fun update(expected: SafExportRecord, next: SafExportRecord) {
        require(expected.sameExport(next) && expected.revision < Long.MAX_VALUE && next.revision == expected.revision + 1)
        require(expected.providerInstance == null || next.providerInstance == expected.providerInstance)
        require(expected.phase == SafExportPhase.Reserved && next.phase in setOf(SafExportPhase.Active, SafExportPhase.Stopping) ||
            expected.phase == SafExportPhase.Active && next.phase == SafExportPhase.Stopping)
        transaction {
            check(snapshot().singleOrNull { it.id == expected.id } == expected)
            database.execSQL("UPDATE exports SET body=? WHERE export_id=?", arrayOf(next.json().toString(), next.id))
        }
    }
    /** Backend admits this only with an opaque original-owner settlement created after real joins. */
    @Synchronized fun removeStopped(expected: SafExportRecord) {
        require(expected.phase == SafExportPhase.Stopping)
        transaction {
            check(snapshot().singleOrNull { it.id == expected.id } == expected)
            database.execSQL("DELETE FROM exports WHERE export_id=?", arrayOf(expected.id))
        }
    }
    @Synchronized fun requireCurrentOwner() {
        check(uncertainty == null) { "Export write outcome is uncertain; all root ownership is retained" }
        check(owner.lock.isValid && database.isOpen)
        directory(root)
        database.rawQuery("SELECT package_name, schema_version FROM owner", null).use { cursor ->
            check(cursor.moveToFirst() && cursor.getString(0) == app.packageName && cursor.getInt(1) == 1 && !cursor.moveToNext())
        }
    }
    private fun transaction(block: () -> Unit) {
        requireCurrentOwner()
        try {
            database.beginTransaction()
            try { block(); database.setTransactionSuccessful() } finally { database.endTransaction() }
            afterCommitForTest?.invoke()
        } catch (failure: Throwable) {
            uncertainty = failure
            throw failure
        }
    }

    companion object {
        private const val DIRECTORY = "centeral-live-folder-exports-v1"
        private val monitor = Any()
        private val owners = mutableMapOf<String, Owner>()
        private val stores = mutableMapOf<String, SafExportStore>()

        fun open(context: Context): SafExportStore = synchronized(monitor) {
            val app = checkNotNull(context.applicationContext)
            // This is the main app's internal feature, not an exported app-ID constructor.
            require(app.packageName in setOf("com.smallthingz.centeral", "com.smallthingz.centeral.qa"))
            val parent = app.noBackupFilesDir
            directory(parent)
            val root = File(parent, DIRECTORY)
            val key = root.canonicalPath + "|" + app.packageName
            stores[key]?.let { it.requireCurrentOwner(); return@synchronized it }
            val lockFile = File(parent, "$DIRECTORY.lock")
            regularOrAbsent(lockFile)
            val owner = owners.getOrPut(key) {
                val output = FileOutputStream(lockFile, true)
                try {
                    val lock = try { output.channel.tryLock() } catch (_: OverlappingFileLockException) { null }
                    Owner(output, checkNotNull(lock) { "Live folder export storage is owned by another process" })
                } catch (failure: Throwable) {
                    try { output.close() } catch (close: Throwable) { failure.addSuppressed(close) }
                    throw failure
                }
            }
            check(owner.lock.isValid)
            if (!Files.exists(root.toPath(), LinkOption.NOFOLLOW_LINKS)) {
                check(root.mkdir()) { "Cannot create live folder export storage" }
                syncDirectory(parent)
            }
            directory(root)
            val file = File(root, "exports.sqlite")
            regularOrAbsent(file)
            val fresh = !file.exists()
            if (fresh) check(checkNotNull(root.list()).isEmpty()) { "Unmarked live folder export storage was retained" }
            val database = SQLiteDatabase.openDatabase(file.path, null,
                SQLiteDatabase.OPEN_READWRITE or SQLiteDatabase.CREATE_IF_NECESSARY)
            try {
                database.execSQL("PRAGMA synchronous=FULL")
                if (fresh) {
                    database.beginTransaction()
                    try {
                        database.execSQL("CREATE TABLE owner(package_name TEXT NOT NULL, schema_version INTEGER NOT NULL)")
                        database.execSQL("CREATE TABLE exports(export_id TEXT PRIMARY KEY NOT NULL, body TEXT NOT NULL)")
                        database.execSQL("INSERT INTO owner VALUES(?, 1)", arrayOf(app.packageName))
                        database.setTransactionSuccessful()
                    } finally { database.endTransaction() }
                    syncDirectory(root)
                }
                SafExportStore(app, root, database, owner).also {
                    it.snapshot()
                    stores[key] = it
                }
            } catch (failure: Throwable) {
                try { database.close() } catch (close: Throwable) { failure.addSuppressed(close) }
                throw failure
            }
        }

        private fun directory(file: File) = check(OsConstants.S_ISDIR(Os.lstat(file.path).st_mode)) { "Storage is not a plain directory" }
        private fun regularOrAbsent(file: File) {
            if (Files.exists(file.toPath(), LinkOption.NOFOLLOW_LINKS)) {
                check(OsConstants.S_ISREG(Os.lstat(file.path).st_mode)) { "Storage is not a plain file" }
            }
        }
        private fun syncDirectory(file: File) {
            val fd = Os.open(file.path, OsConstants.O_RDONLY, 0)
            try { check(OsConstants.S_ISDIR(Os.fstat(fd).st_mode)); Os.fsync(fd) } finally { Os.close(fd) }
        }
    }
    private class Owner(val output: FileOutputStream, val lock: FileLock)
}
