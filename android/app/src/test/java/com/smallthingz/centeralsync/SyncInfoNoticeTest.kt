package com.smallthingz.centeralsync

import android.content.Context
import android.content.SharedPreferences
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SyncInfoNoticeTest {
    private lateinit var prefs: SharedPreferences
    private lateinit var repository: SyncRepository
    private val one = "1 sync backup(s) retained.\nnotes/report.txt -> .centeralsync-backup-first"
    private val two = "2 sync backup(s) retained.\nnotes/report.txt -> .centeralsync-backup-first\nphoto.jpg -> .centeralsync-backup-second"
    private val rootedOne = "1 sync backup(s) retained.\nSync space: No longer attached\nFolder: root (test.documents)\n" +
        "Original location: notes/report.txt\nRetained backup name: .centeralsync-backup-first"
    private val rootedTwo = "2 sync backup(s) retained.\nSync space: No longer attached\nFolder: root (test.documents)\n" +
        "Original location: notes/report.txt\nRetained backup name: .centeralsync-backup-first\n\n" +
        "Sync space: No longer attached\nFolder: root (test.documents)\nOriginal location: photo.jpg\nRetained backup name: .centeralsync-backup-second"

    @Before fun prepare() {
        val context = RuntimeEnvironment.getApplication()
        prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.edit().clear().commit())
        repository = SyncRepository(context)
    }

    private fun backups(second: Boolean = false): JSONArray = JSONArray().put(
        JSONObject().put("path", "notes/report.txt").put("name", ".centeralsync-backup-first")
            .put("tree", "content://test.documents/tree/root").put("id", "first"),
    ).apply {
        if (second) put(JSONObject().put("path", "photo.jpg").put("name", ".centeralsync-backup-second")
            .put("tree", "content://test.documents/tree/root").put("id", "second"))
    }

    @Test fun exactRecoveryNoticeKeepsPathsAndDoesNotChangeRecoveryOrErrors() {
        assertTrue(prefs.edit().putString("retained_backups", backups().toString())
            .putString("last_info", one).putString("last_error", "Cannot publish replacement").commit())
        val before = prefs.all.toMap()
        val notice = repository.lastInfoNotice()!!
        assertEquals(1, notice.backupCount)
        assertEquals(rootedOne, notice.text)
        assertEquals(one, repository.lastInfo())
        assertEquals("Cannot publish replacement", repository.lastError())
        assertEquals(before, prefs.all)
    }

    @Test fun changedRetainedRecordsKeepPriorWarningAndExposeTheCurrentListing() {
        assertTrue(prefs.edit().putString("retained_backups", backups().toString()).putString("last_info", one).commit())
        assertEquals(1, repository.lastInfoNotice()!!.backupCount)
        assertTrue(prefs.edit().putString("retained_backups", backups(second = true).toString()).commit())
        assertNull(repository.lastInfoNotice()!!.backupCount)
        assertEquals("$one\n$rootedTwo", repository.lastInfoNotice()!!.text)
        assertTrue(prefs.edit().putString("last_info", two).commit())
        assertEquals(2, repository.lastInfoNotice()!!.backupCount)
        assertEquals(rootedTwo, repository.lastInfoNotice()!!.text)
    }

    @Test fun restorationWarningsAndUnrelatedNoticesStayFullyVisible() {
        assertTrue(prefs.edit().putString("retained_backups", backups().toString()).commit())
        val warning = "Original restored at notes/report.txt.\n"
        assertTrue(prefs.edit().putString("last_info", warning + one).commit())
        assertEquals(SyncInfoNotice(warning + rootedOne), repository.lastInfoNotice())
        for (text in listOf("$one\nA folder needs attention.", warning + two, warning + one + "\nA folder needs attention.",
            "Unrelated warning.\n$one", "Cannot preserve original notes/report.txt", "Folder access restored.")) {
            assertTrue(prefs.edit().putString("last_info", text).commit())
            assertEquals(SyncInfoNotice("$text\n$rootedOne"), repository.lastInfoNotice())
        }
    }

    @Test fun legacyDirectoryBackupRecordsCanStillExposeExactRecoveryDetails() {
        assertTrue(prefs.edit().putString("directory_backups", backups().toString()).putString("last_info", one).commit())
        assertEquals(SyncInfoNotice(rootedOne, 1), repository.lastInfoNotice())
    }

    private fun attachedSet(id: String, name: String, tree: String) = JSONObject()
        .put("id", id).put("name", name).put("tree_uri", tree).put("group_ids", JSONArray())

    @Test fun duplicateSyncNamesAndRelativePathsStillIdentifyEachOwningFolder() {
        val firstTree = "content://com.android.externalstorage.documents/tree/primary%3AProjects%2FOne"
        val secondTree = "content://com.android.externalstorage.documents/tree/primary%3AProjects%2FTwo"
        val records = backups(second = true)
        records.getJSONObject(0).put("tree", firstTree)
        records.getJSONObject(1).put("tree", secondTree).put("path", "notes/report.txt")
        val original = "2 sync backup(s) retained.\nnotes/report.txt -> .centeralsync-backup-first\n" +
            "notes/report.txt -> .centeralsync-backup-second"
        val sets = JSONArray()
            .put(attachedSet("1".repeat(32), "Work", firstTree))
            .put(attachedSet("2".repeat(32), "Work", secondTree))
        assertTrue(prefs.edit().putString("sets", sets.toString()).putString("retained_backups", records.toString())
            .putString("last_info", original).commit())
        val before = prefs.all.toMap()
        val notice = repository.lastInfoNotice()!!
        assertEquals(2, notice.backupCount)
        assertEquals(2, notice.text.lineSequence().count { it == "Sync space: Work" })
        assertTrue(notice.text.contains("Folder: Internal storage / Projects/One\nOriginal location: notes/report.txt\n" +
            "Retained backup name: .centeralsync-backup-first"))
        assertTrue(notice.text.contains("Folder: Internal storage / Projects/Two\nOriginal location: notes/report.txt\n" +
            "Retained backup name: .centeralsync-backup-second"))
        assertEquals(before, prefs.all)
        assertEquals(original, repository.lastInfo())
    }

    @Test fun restorationWarningKeepsRemainingBackupOwnersVisibleWithoutChangingPreferences() {
        val firstTree = "content://com.android.externalstorage.documents/tree/primary%3AProjects%2FOne"
        val secondTree = "content://com.android.externalstorage.documents/tree/primary%3AProjects%2FTwo"
        val records = backups(second = true)
        records.getJSONObject(0).put("tree", firstTree)
        records.getJSONObject(1).put("tree", secondTree).put("path", "notes/report.txt")
        val canonical = "2 sync backup(s) retained.\nnotes/report.txt -> .centeralsync-backup-first\n" +
            "notes/report.txt -> .centeralsync-backup-second"
        val warning = "Original restored at recovered/original.txt.\n"
        val original = warning + canonical
        val sets = JSONArray()
            .put(attachedSet("1".repeat(32), "Work", firstTree))
            .put(attachedSet("2".repeat(32), "Work", secondTree))
        assertTrue(prefs.edit().putString("sets", sets.toString()).putString("retained_backups", records.toString())
            .putString("last_info", original).putString("last_error", "Could not publish replacement").commit())
        val before = prefs.all.toMap()
        val notice = repository.lastInfoNotice()!!
        assertNull(notice.backupCount)
        assertTrue(notice.text.startsWith(warning + "2 sync backup(s) retained.\n"))
        assertEquals(2, notice.text.lineSequence().count { it == "Sync space: Work" })
        assertTrue(notice.text.contains("Folder: Internal storage / Projects/One\nOriginal location: notes/report.txt\n" +
            "Retained backup name: .centeralsync-backup-first"))
        assertTrue(notice.text.contains("Folder: Internal storage / Projects/Two\nOriginal location: notes/report.txt\n" +
            "Retained backup name: .centeralsync-backup-second"))
        assertEquals(before, prefs.all)
        assertEquals(original, repository.lastInfo())
        assertEquals("Could not publish replacement", repository.lastError())
    }

    @Test fun removingASyncSpaceKeepsItsLegacyBackupRootAndRelativeLocation() {
        val tree = "content://com.android.externalstorage.documents/tree/1234-5678%3ADocuments"
        val records = backups().apply { getJSONObject(0).put("tree", tree) }
        val sets = JSONArray().put(attachedSet("1".repeat(32), "Work", tree))
        assertTrue(prefs.edit().putString("sets", sets.toString()).putString("directory_backups", records.toString())
            .putString("last_info", one).commit())
        assertTrue(repository.lastInfoNotice()!!.text.contains("Sync space: Work\nFolder: Storage 1234-5678 / Documents"))
        assertTrue(prefs.edit().putString("sets", "[]").commit())
        val before = prefs.all.toMap()
        val notice = repository.lastInfoNotice()!!
        assertEquals(1, notice.backupCount)
        assertTrue(notice.text.contains("Sync space: No longer attached\nFolder: Storage 1234-5678 / Documents"))
        assertTrue(notice.text.contains("Retained backup name: .centeralsync-backup-first"))
        assertEquals(before, prefs.all)
        assertEquals(one, repository.lastInfo())
    }

    @Test fun opaqueRootsFromDifferentProvidersRemainDistinctWithoutAnAttachedSet() {
        val records = backups(second = true)
        records.getJSONObject(0).put("tree", "content://first.documents/tree/root")
        records.getJSONObject(1).put("tree", "content://second.documents/tree/root")
        assertTrue(prefs.edit().putString("retained_backups", records.toString()).putString("last_info", two).commit())
        val notice = repository.lastInfoNotice()!!
        assertEquals(2, notice.backupCount)
        assertTrue(notice.text.contains("Folder: root (first.documents)"))
        assertTrue(notice.text.contains("Folder: root (second.documents)"))
    }

    @Test fun historicalOpaqueBackupRootsRemainReadableAndMissingIdentityShowsRecoveryError() {
        for (tree in listOf<String?>(null, "file:///Documents", "content://test.documents/document/root")) {
            val records = backups()
            if (tree == null) records.getJSONObject(0).remove("tree")
            else records.getJSONObject(0).put("tree", tree)
            for (text in listOf(one, "Original restored at notes/report.txt.\n$one")) {
                assertTrue(prefs.edit().putString("retained_backups", records.toString()).putString("last_info", text).commit())
                val before = prefs.all.toMap()
                val notice = repository.lastInfoNotice()!!
                if (tree == null) {
                    assertTrue(notice.text.startsWith(text + "\n"))
                    assertTrue(notice.text.contains("Saved backup information is unavailable. Recovery data has been kept."))
                    assertNull(notice.backupCount)
                } else {
                    assertTrue(notice.text.contains("Folder: $tree"))
                    assertTrue(notice.text.contains("Retained backup name: .centeralsync-backup-first"))
                    if (text.startsWith("Original restored at ")) {
                        assertTrue(notice.text.startsWith("Original restored at notes/report.txt.\n"))
                        assertNull(notice.backupCount)
                    } else assertEquals(1, notice.backupCount)
                }
                assertEquals(before, prefs.all)
                assertEquals(text, repository.lastInfo())
            }
        }
    }

    @Test fun malformedOrIncompleteRecoveryRecordsKeepTheOriginalNoticeVisible() {
        for (records in listOf("invalid json", "[{\"name\":\"missing-path\"}]")) {
            assertTrue(prefs.edit().putString("retained_backups", records).putString("last_info", one).commit())
            val notice = repository.lastInfoNotice()!!
            assertTrue(notice.text.startsWith(one + "\n"))
            assertTrue(notice.text.contains("Saved backup information is unavailable. Recovery data has been kept."))
            assertNull(notice.backupCount)
            assertEquals(records, prefs.getString("retained_backups", null))
        }
    }

    @Test fun zeroBackupsAndAbsentInfoDoNotOfferEmptyRecoveryDetails() {
        val empty = "0 sync backup(s) retained.\n"
        assertTrue(prefs.edit().putString("retained_backups", "[]").putString("last_info", empty).commit())
        assertEquals(SyncInfoNotice(empty), repository.lastInfoNotice())
        assertTrue(prefs.edit().remove("last_info").commit())
        assertNull(repository.lastInfoNotice())
    }
}
