package com.smallthingz.centeralsync

import android.content.Context
import android.content.ContextWrapper
import android.content.SharedPreferences
import android.database.sqlite.SQLiteDatabase
import android.database.sqlite.SQLiteException
import org.json.JSONArray
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.io.File
import java.io.RandomAccessFile
import java.nio.file.Files

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class BackupCatalogTest {
    private lateinit var directory: File
    private lateinit var context: Context
    private lateinit var prefs: SharedPreferences
    private val tree = "content://test.documents/tree/root"

    @Before fun prepare() {
        directory = Files.createTempDirectory("centeralsync-backup-catalog-").toFile()
        context = object : ContextWrapper(RuntimeEnvironment.getApplication()) {
            override fun getDatabasePath(name: String) = File(directory, name)
        }
        prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.edit().clear().commit())
    }

    @After fun cleanup() { assertTrue(directory.deleteRecursively()) }

    private fun record(index: Int, root: String = tree) = JSONObject()
        .put("tree", root).put("id", "id-${index.toString().padStart(4, '0')}")
        .put("name", ".centeralsync-backup-${index.toString().padStart(4, '0')}")
        .put("path", "file-${index.toString().padStart(4, '0')}.txt")

    private fun clearLegacy(keys: List<String>) {
        val editor = prefs.edit()
        keys.forEach(editor::remove)
        assertTrue(editor.commit())
    }
    private fun catalog() = BackupCatalog.open(context, prefs, ::clearLegacy)
    private fun snapshot() = checkNotNull(BackupCatalog.snapshot(context, prefs))
    private fun <T> inspect(block: (SQLiteDatabase) -> T): T = SQLiteDatabase.openDatabase(
        context.getDatabasePath(RetryProgressStore.DATABASE_NAME).absolutePath, null,
        SQLiteDatabase.OPEN_READWRITE or SQLiteDatabase.NO_LOCALIZED_COLLATORS).use(block)
    private fun scalar(sql: String) = inspect { db -> db.rawQuery(sql, null).use {
        assertTrue(it.moveToFirst()); it.getLong(0)
    } }

    @Test fun readOnlyStartupNeverCreatesOrUpgradesDatabase() {
        assertNull(BackupCatalog.readNotice(context, prefs))
        assertNull(BackupCatalog.snapshot(context, prefs))
        assertFalse(context.getDatabasePath(RetryProgressStore.DATABASE_NAME).exists())
        // A historical database remains untouched by startup/UI reads.
        SQLiteDatabase.openOrCreateDatabase(context.getDatabasePath(RetryProgressStore.DATABASE_NAME), null).use {
            it.execSQL("CREATE TABLE historical_marker (value TEXT)")
            it.execSQL("INSERT INTO historical_marker VALUES('kept')")
            it.version = 1
        }
        val bytes = context.getDatabasePath(RetryProgressStore.DATABASE_NAME).readBytes()
        assertNull(BackupCatalog.readNotice(context, prefs))
        assertNull(BackupCatalog.owns(context, prefs, "test.documents", "root"))
        assertArrayEquals(bytes, context.getDatabasePath(RetryProgressStore.DATABASE_NAME).readBytes())
        assertEquals(1L, scalar("PRAGMA user_version"))
    }

    @Test fun migrationUnionsBothListsAndCompatibleNestedMetadataWithoutLosingOpaqueRoots() {
        val first = record(1).put("extra", JSONObject().put("labels", JSONArray().put("kept")))
        val complete = JSONObject(first.toString()).put("directory", true).put("reason", "replace")
        val opaque = record(2, "legacy-root-without-a-tree-uri")
        assertTrue(prefs.edit().putString("retained_backups", JSONArray().put(first).toString())
            .putString("directory_backups", JSONArray().put(complete).put(opaque).toString()).commit())
        catalog().close()
        assertFalse(prefs.contains("retained_backups"))
        assertFalse(prefs.contains("directory_backups"))
        val saved = snapshot()
        assertEquals(2, saved.notice.count)
        assertTrue(saved.notice.visible)
        assertEquals("kept", JSONObject(saved.records[0]).getJSONObject("extra").getJSONArray("labels").getString(0))
        assertTrue(JSONObject(saved.records[0]).getBoolean("directory"))
        assertEquals(opaque.toString(), saved.records[1])
        assertEquals(true, BackupCatalog.owns(context, prefs, "test.documents", "unrelated"))
        assertEquals(2, SyncRepository(context).lastInfoNotice()!!.backupCount)
    }

    @Test fun failedMigrationCleanupIsReadableAndRetryableButChangedInputsFailClosed() {
        val raw = JSONArray().put(record(1)).toString()
        assertTrue(prefs.edit().putString("retained_backups", raw).commit())
        assertThrows(IllegalStateException::class.java) {
            BackupCatalog.open(context, prefs) { error("Injected preference cleanup failure") }
        }
        assertEquals(raw, prefs.getString("retained_backups", null))
        assertEquals(1, snapshot().notice.count)
        val conflicting = JSONArray().put(record(2)).toString()
        assertTrue(prefs.edit().putString("retained_backups", conflicting).commit())
        assertThrows(IllegalStateException::class.java) { BackupCatalog.readNotice(context, prefs) }
        assertThrows(IllegalStateException::class.java) { catalog() }
        assertTrue(SyncRepository(context).lastInfoNotice()!!.text.contains("changed during recovery"))
        assertEquals(1L, scalar("SELECT count(*) FROM backup_records"))
        assertTrue(prefs.edit().putString("retained_backups", raw).commit())
        catalog().close()
        assertEquals(1, snapshot().notice.count)
        assertFalse(prefs.contains("retained_backups"))
        assertEquals(0L, scalar("SELECT count(*) FROM backup_migration"))
    }

    @Test fun completedPreferenceDeletionStillRequiresCheckedBarrierAfterExceptionalCommit() {
        val raw = JSONArray().put(record(1)).toString()
        assertTrue(prefs.edit().putString("retained_backups", raw).commit())
        assertThrows(IllegalStateException::class.java) {
            BackupCatalog.open(context, prefs) { keys ->
                // Simulate the observable cache state after a commit changed memory, then threw.
                val editor = prefs.edit(); keys.forEach(editor::remove); editor.apply()
                error("Injected interruption after in-memory deletion")
            }
        }
        assertFalse(prefs.contains("retained_backups"))
        assertEquals(1, snapshot().notice.count)
        var attempted = false
        assertThrows(IllegalStateException::class.java) {
            BackupCatalog.open(context, prefs) { keys ->
                attempted = true
                assertEquals(setOf("retained_backups", "directory_backups", "last_info"), keys.toSet())
                assertTrue(keys.none(prefs::contains))
                error("Deletion has not passed a successful checked barrier")
            }
        }
        assertTrue(attempted)
        assertEquals(1L, scalar("SELECT migration_pending FROM backup_catalog"))
        var checked = false
        BackupCatalog.open(context, prefs) { keys -> clearLegacy(keys); checked = true }.close()
        assertTrue(checked)
        assertEquals(1, snapshot().notice.count)
        assertEquals(0L, scalar("SELECT migration_pending FROM backup_catalog"))
    }

    @Test fun idleReadUnionsLegacyListsWithoutInfoOrDatabaseAndPreservesWarnings() {
        val current = JSONArray().put(record(1)).toString()
        val legacy = JSONArray().put(record(2)).toString()
        assertTrue(prefs.edit().putString("retained_backups", current).putString("directory_backups", legacy).commit())
        val repository = SyncRepository(context)
        val canonical = "1 sync backup(s) retained.\nfile-0001.txt -> .centeralsync-backup-0001"
        for (text in listOf(null, canonical, "Original restored at old.txt.\n$canonical", "Preserved recovery warning")) {
            val editor = prefs.edit()
            if (text == null) editor.remove("last_info") else editor.putString("last_info", text)
            assertTrue(editor.commit())
            val before = prefs.all.toMap()
            val notice = repository.lastInfoNotice()!!
            assertTrue(notice.text.contains("Retained backup name: .centeralsync-backup-0001"))
            assertTrue(notice.text.contains("Retained backup name: .centeralsync-backup-0002"))
            assertEquals(2, repository.retainedBackupRecords().length())
            if (text == null || text == canonical) assertEquals(2, notice.backupCount)
            else { assertNull(notice.backupCount); assertTrue(notice.text.startsWith(text.substringBefore('\n'))) }
            assertEquals(before, prefs.all)
            assertFalse(context.getDatabasePath(RetryProgressStore.DATABASE_NAME).exists())
        }
        val opaque = JSONArray().put(record(2, "legacy-root-without-a-tree-uri")).toString()
        assertTrue(prefs.edit().putString("directory_backups", opaque).remove("last_info").commit())
        val beforeOpaqueRead = prefs.all.toMap()
        val opaqueNotice = repository.lastInfoNotice()!!
        assertEquals(2, opaqueNotice.backupCount)
        assertTrue(opaqueNotice.text.contains("Folder: legacy-root-without-a-tree-uri"))
        assertTrue(opaqueNotice.text.contains("Retained backup name: .centeralsync-backup-0002"))
        assertEquals(beforeOpaqueRead, prefs.all)
        assertFalse(context.getDatabasePath(RetryProgressStore.DATABASE_NAME).exists())
    }

    @Test fun conflictingLegacyRecordsKeepBothInputsAndDoNotPartiallyImport() {
        val first = JSONArray().put(record(1)).toString()
        val conflict = JSONArray().put(record(1).put("path", "different.txt")).toString()
        assertTrue(prefs.edit().putString("retained_backups", first).putString("directory_backups", conflict).commit())
        assertThrows(IllegalStateException::class.java) { catalog() }
        assertEquals(first, prefs.getString("retained_backups", null))
        assertEquals(conflict, prefs.getString("directory_backups", null))
        assertEquals(0L, scalar("SELECT count(*) FROM backup_records"))
        assertNull(BackupCatalog.readNotice(context, prefs))
    }

    @Test fun unexpectedLegacyRecordsAfterMigrationAreVisibleAsAnErrorAndNeverHidden() {
        catalog().use { it.retain(record(1).toString()) }
        val late = JSONArray().put(record(2)).toString()
        assertTrue(prefs.edit().putString("directory_backups", late).commit())
        assertThrows(IllegalStateException::class.java) { BackupCatalog.snapshot(context, prefs) }
        assertThrows(IllegalStateException::class.java) { catalog() }
        assertTrue(SyncRepository(context).lastInfoNotice()!!.text.contains("Additional saved backup records"))
        assertEquals(late, prefs.getString("directory_backups", null))
        assertEquals(1L, scalar("SELECT count(*) FROM backup_records"))
    }

    @Test fun exactRestoreRemovalPreservesOtherBackupsAndReleasesOnlyResolvedOwnership() {
        val opaque = record(1, "legacy-root-without-a-tree-uri")
        catalog().use {
            it.retain(opaque.toString())
            it.retain(record(2).toString())
            it.retain(record(2).toString())
        }
        assertEquals(2, snapshot().notice.count)
        assertEquals(true, BackupCatalog.owns(context, prefs, "elsewhere", "unrelated"))
        catalog().use { it.forget(opaque.getString("tree"), opaque.getString("id"), "Original restored at file-0001.txt.\n") }
        val after = snapshot()
        assertEquals(1, after.notice.count)
        assertEquals(record(2).toString(), after.records.single())
        assertEquals("Original restored at file-0001.txt.\n", after.notice.restored)
        assertEquals(false, BackupCatalog.owns(context, prefs, "elsewhere", "unrelated"))
        assertEquals(true, BackupCatalog.owns(context, prefs, "test.documents", "root"))
        val restoredWithoutRow = "Original restored at unrecorded.txt.\n"
        catalog().use { it.forget(tree, "missing", restoredWithoutRow) }
        val absent = snapshot()
        assertEquals(1, absent.notice.count)
        assertEquals(after.records, absent.records)
        assertEquals(restoredWithoutRow, absent.notice.restored)
        assertTrue(absent.notice.revision > after.notice.revision)
        catalog().use { it.forget(tree, "missing", restoredWithoutRow) }
        assertEquals(absent, snapshot())
    }

    @Test fun retryFinishAndFolderRemovalCannotRetireBackupCatalog() {
        catalog().use { it.retain(record(1).toString()) }
        val bytes = "remote content".toByteArray()
        val hash = sha256(bytes)
        val entry = Entry(hash, bytes.size.toLong(), 1, false, "b".repeat(32), 1, "$hash-$CHUNK_SIZE")
        val identity = RetryProgressIdentity("a".repeat(32), "test.documents", "root")
        val raw = manifestJson(emptyMap()).toString()
        val target = manifestJson(mapOf("file.txt" to entry)).toString()
        RetryProgressStore.open(context, identity, raw).use {
            it.recordApplied(RetryAppliedReceipt(".centeralsync-stage-00000000-0000-0000-0000-000000000001", "file.txt", null, entry), null)
            it.beginFinish(target)
            it.retireAfterManifestCommit(target)
        }
        RetryProgressStore.clearRemoved(context, identity.setId, emptySet())
        assertEquals(0L, scalar("SELECT count(*) FROM retry_sets"))
        assertEquals(1, snapshot().notice.count)
        assertEquals(record(1).toString(), snapshot().records.single())
        assertEquals(true, BackupCatalog.owns(context, prefs, "test.documents", "root"))
    }

    @Test fun failedCatalogTransactionPoisonsSessionAndPreservesPreviouslyCommittedRows() {
        catalog().use { session ->
            session.retain(record(1).toString())
            val prior = snapshot()
            inspect { it.execSQL("CREATE TRIGGER reject_backup BEFORE INSERT ON backup_records BEGIN SELECT RAISE(ABORT, 'injected catalog failure'); END") }
            assertThrows(SQLiteException::class.java) { session.retain(record(2).toString()) }
            assertEquals(prior, snapshot())
            inspect { it.execSQL("DROP TRIGGER reject_backup") }
            assertThrows(IllegalStateException::class.java) { session.retain(record(2).toString()) }
        }
        catalog().use { it.retain(record(2).toString()) }
        assertEquals(2, snapshot().notice.count)
    }

    @Test fun damagedCatalogFailsClosedWithoutDeletingRecoveryEvidence() {
        catalog().use { it.retain(record(1).toString()) }
        catalog().use {
            it.retain(record(2).toString())
            it.forget(tree, record(2).getString("id"), "Original restored at file-0002.txt.\n")
        }
        inspect { it.execSQL("UPDATE backup_records SET record_json='invalid-json'") }
        assertTrue(SyncRepository(context).lastInfoNotice()!!.text.contains("unavailable"))
        inspect { it.execSQL("UPDATE backup_records SET record_json=?", arrayOf(record(1).toString())) }
        val file = context.getDatabasePath(RetryProgressStore.DATABASE_NAME)
        RandomAccessFile(file, "rw").use { it.seek(0); it.write(ByteArray(16) { 0x58.toByte() }) }
        val damaged = file.readBytes()
        assertThrows(SQLiteException::class.java) { BackupCatalog.readNotice(context, prefs) }
        assertArrayEquals(damaged, file.readBytes())
        assertThrows(SQLiteException::class.java) { catalog() }
        assertArrayEquals(damaged, file.readBytes())
        assertTrue(SyncRepository(context).lastInfoNotice()!!.text.contains("unavailable"))
    }

    @Test fun backupPayloadGrowsWithNewRowsAndNotWithTheRetainedHistory() {
        catalog().use { session ->
            inspect {
                it.execSQL("CREATE TABLE backup_payload (units INTEGER NOT NULL)")
                it.execSQL("CREATE TRIGGER backup_payload_insert AFTER INSERT ON backup_records BEGIN INSERT INTO backup_payload VALUES(length(NEW.record_json)); END")
                it.execSQL("CREATE TRIGGER backup_payload_update AFTER UPDATE OF record_json ON backup_records BEGIN INSERT INTO backup_payload VALUES(length(NEW.record_json)); END")
            }
            var first8 = 0L
            for (index in 1..32) {
                session.retain(record(index).toString())
                assertEquals(index, BackupCatalog.readNotice(context, prefs)!!.count)
                if (index == 8) first8 = scalar("SELECT sum(units) FROM backup_payload")
            }
            assertEquals(32L, scalar("SELECT count(*) FROM backup_payload"))
            assertEquals(4 * first8, scalar("SELECT sum(units) FROM backup_payload"))
            assertFalse(prefs.contains("retained_backups"))
            assertFalse(prefs.contains("directory_backups"))
            assertFalse(prefs.contains("last_info"))
            // Application-submitted catalog text only; no claim about physical database writes.
        }
        assertEquals(32, snapshot().notice.count)
    }
}
