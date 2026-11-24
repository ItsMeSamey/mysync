package com.smallthingz.centeralsync

import android.content.Context
import android.content.ContextWrapper
import java.io.File
import java.nio.file.Files
import java.security.MessageDigest
import java.util.UUID
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.After
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

/** Existing real private preferences/SQLite, no document Provider or data transport. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], shadows = [SyncDirectoryShadowLinux::class, SyncDirectoryShadowBlockGuardOs::class])
class ManagedPreservedCopiesTest {
    @After fun verifyDirectoryClosure() { assertEquals(0, SyncDirectoryShadowLinux.openChannelCount()) }

    @Test fun absentEngineStoreIsUnavailableWithoutCreatingFilesOrPreferences() = runBlocking {
        val f = Fixture()
        val before = f.files()
        val review = ManagedFolderEngine.preservedCopies(f.context, f.binding)
        assertFalse(review.existingStore)
        assertNull(review.lastConflictCount)
        assertTrue(review.copies.isEmpty())
        assertEquals(before, f.files())
        assertTrue(f.context.getSharedPreferences("centeral_managed_engine_v1_${f.binding.attachmentId}", Context.MODE_PRIVATE).all.isEmpty())
    }

    @Test fun legacyRecordsAndConflictHistoryAreReadWithoutMigrationOrRecovery() = runBlocking {
        val f = Fixture()
        val store = f.initialize()
        val prefs = store.context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val legacy = f.record().also { it.remove("directory") }
        assertTrue(prefs.edit().putString("retained_backups", JSONArray().put(legacy).toString())
            .putString("replacement", "owned pending recovery is not executed by review").commit())
        val files = f.files(); val values = prefs.all.toMap()
        val review = ManagedFolderEngine.preservedCopies(f.context, f.binding)
        assertTrue(review.existingStore)
        assertEquals(2, review.lastConflictCount)
        assertEquals(1234L, review.lastConflictMs)
        assertTrue(review.recoveryPending)
        assertEquals(".centeralsync-backup-owned", review.copies.single().savedName)
        assertEquals("notes.txt", review.copies.single().originalPath)
        assertNull(review.copies.single().directory)
        assertEquals(files, f.files())
        assertEquals(values, prefs.all)
        assertFalse(store.context.getDatabasePath(RetryProgressStore.DATABASE_NAME).exists())
    }

    @Test fun actualSqlCatalogReadKeepsDatabaseAndRecordsUnchanged() = runBlocking {
        val f = Fixture()
        val store = f.initialize()
        val prefs = store.context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        BackupCatalog.open(store.context, prefs) { keys ->
            val editor = prefs.edit(); keys.forEach(editor::remove); check(editor.commit())
        }.use { it.retain(f.record().toString()) }
        val files = f.files(); val values = prefs.all.toMap()
        val review = ManagedFolderEngine.preservedCopies(f.context, f.binding)
        assertEquals(1, review.copies.size)
        assertEquals(files, f.files())
        assertEquals(values, prefs.all)
        assertEquals(1, BackupCatalog.snapshot(store.context, prefs)!!.records.size)
    }

    @Test fun wrongAccountAndChangedSavedModeRefuseWithoutRepairingMetadata() = runBlocking {
        val f = Fixture(); val store = f.initialize()
        val files = f.files(); val prefs = store.context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val values = prefs.all.toMap()
        assertThrows(IllegalStateException::class.java) { runBlocking {
            ManagedFolderEngine.preservedCopies(f.context, f.binding.copy(account = "9".repeat(64)))
        } }
        assertThrows(IllegalStateException::class.java) { runBlocking {
            ManagedFolderEngine.preservedCopies(f.context, f.binding.copy(mode = SyncMode.SendOnly))
        } }
        assertEquals(files, f.files()); assertEquals(values, prefs.all)
    }

    @Test fun foreignRootRecordRefusesWholeSnapshotInsteadOfSilentlyClaimingNoCopies() = runBlocking {
        val f = Fixture(); val store = f.initialize()
        val prefs = store.context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.edit().putString("retained_backups", JSONArray().put(f.record().put("tree", "content://owned.fixture/tree/other")).toString()).commit())
        val files = f.files(); val values = prefs.all.toMap()
        assertThrows(IllegalStateException::class.java) { runBlocking { ManagedFolderEngine.preservedCopies(f.context, f.binding) } }
        assertEquals(files, f.files()); assertEquals(values, prefs.all)
    }

    @Test fun preferenceBackupIsNotRestoredOrDeletedByInspection() = runBlocking {
        val f = Fixture(); f.initialize()
        val primary = f.preferenceFile()
        val backup = File(primary.path + ".bak")
        check(primary.isFile && !backup.exists())
        val original = primary.readBytes()
        backup.writeText("saved recovery evidence must not replace the primary")
        val retained = backup.readBytes()
        try {
            assertThrows(IllegalStateException::class.java) { runBlocking { ManagedFolderEngine.preservedCopies(f.context, f.binding) } }
            assertArrayEquals(original, primary.readBytes())
            assertArrayEquals(retained, backup.readBytes())
        } finally { check(backup.delete()) }
    }

    @Test fun absentPrimaryPreferencesAreNotCreatedForAnExistingMarker() = runBlocking {
        val f = Fixture(); f.initialize()
        val primary = f.preferenceFile(); val held = File(primary.path + ".test-held")
        check(!held.exists() && primary.renameTo(held))
        val retained = held.readBytes()
        try {
            assertThrows(IllegalStateException::class.java) { runBlocking { ManagedFolderEngine.preservedCopies(f.context, f.binding) } }
            assertFalse(primary.exists())
            assertArrayEquals(retained, held.readBytes())
        } finally { check(held.renameTo(primary)) }
    }

    private class Fixture {
        val directory = Files.createTempDirectory("managed-copy-review-").toFile()
        val context = object : ContextWrapper(RuntimeEnvironment.getApplication()) {
            override fun getApplicationContext(): Context = this
            override fun getPackageName() = "com.smallthingz.centeral.qa"
            override fun getNoBackupFilesDir(): File = directory
        }
        val binding = ManagedFolderEngineBinding(UUID.randomUUID().toString().replace("-", ""),
            "example.extension", "a".repeat(64), "b".repeat(32), 1, "c".repeat(32),
            "content://owned.fixture/tree/root", "User local name", SyncMode.ReceiveOnly)
        fun initialize(): ManagedSyncEngineStore {
            val store = ManagedSyncEngineStore.open(context, binding.attachmentId, binding.appId, binding.account,
                binding.operationNamespace, binding.operationSequence)
            val set = JSONObject().put("id", binding.setId).put("name", binding.localName).put("tree_uri", binding.treeUri)
                .put("account_id", binding.account).put("group_ids", JSONArray()).put("mode", binding.mode.wireName)
                .put("last_conflict_count", 2).put("last_conflict_ms", 1234).put("resource_creation_pending", false)
            check(store.context.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().putString("sets", JSONArray().put(set).toString()).commit())
            return store
        }
        fun record() = JSONObject().put("tree", binding.treeUri).put("id", "saved-document-id")
            .put("name", ".centeralsync-backup-owned").put("path", "notes.txt").put("directory", false).put("reason", "replace")
        fun preferenceFile() = File(context.dataDir, "shared_prefs/centeral_managed_engine_v1_${binding.attachmentId}.xml")
        fun files() = directory.walkTopDown().filter { it.isFile }.associate {
            it.relativeTo(directory).path to MessageDigest.getInstance("SHA-256").digest(it.readBytes()).joinToString("") { byte -> "%02x".format(byte) }
        }
        // The production store's actual process-lifetime lock is deliberately not force-released by tests.
    }
}
