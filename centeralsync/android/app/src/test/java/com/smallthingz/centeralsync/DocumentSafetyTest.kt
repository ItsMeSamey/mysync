package com.smallthingz.centeralsync

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.ContextWrapper
import android.content.SharedPreferences
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Bundle
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.json.JSONObject
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver
import java.io.File
import java.io.IOException

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class DocumentSafetyTest {
    private lateinit var context: Context
    private lateinit var provider: FakeDocumentsProvider
    private lateinit var repository: SyncRepository
    private val tree = DocumentsContract.buildTreeDocumentUri("test.documents", "root")
    private val original = "original bytes".toByteArray()
    private val incoming = "replacement bytes".toByteArray()
    private val origin = "0123456789abcdef0123456789abcdef"

    @Before fun prepareProvider() {
        context = RuntimeEnvironment.getApplication()
        context.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().clear().commit()
        provider = FakeDocumentsProvider(File(context.cacheDir, "fake-documents").apply { mkdirs() })
        provider.attachInfo(context, ProviderInfo().apply {
            authority = "test.documents"
            exported = true
            grantUriPermissions = true
        })
        ShadowContentResolver.registerProviderInternal("test.documents", provider)
        repository = SyncRepository(context)
        provider.add("original.txt", original)
    }

    private fun entry(bytes: ByteArray) = Entry(sha256(bytes), bytes.size.toLong(), 123, false, origin,
        chunkCount(bytes.size.toLong(), CHUNK_SIZE), "${sha256(bytes)}-$CHUNK_SIZE")

    private fun replace(expected: Entry? = entry(original)) {
        val snapshot = File.createTempFile("incoming-", ".snapshot", context.cacheDir)
        try {
            snapshot.writeBytes(incoming)
            repository.writeDocument(tree, "original.txt", snapshot, entry(incoming), expected)
        } finally {
            snapshot.delete()
        }
    }

    @Test fun nullEnumerationFailsInsteadOfProducingAuthoritativeEmptyState() {
        provider.nullEnumeration = true
        assertThrows(IllegalStateException::class.java) { runBlocking { repository.scanTree(tree) } }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(0, provider.deleteCalls)
    }

    @Test fun truncatedStagingLeavesOriginalBytesUntouched() {
        provider.discardStageWrites = true
        assertThrows(IllegalStateException::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-") })
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun failedPublishRestoresOriginalAndClearsRecoveryJournal() {
        provider.failPublish = true
        assertThrows(Exception::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-") })
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun failedRollbackRetainsOriginalBackupAndCanRecoverOnNextAttempt() {
        provider.failPublish = true
        provider.failRecovery = true
        assertThrows(IllegalStateException::class.java) { replace() }
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(original, provider.bytes(backup))
        assertNotNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
        provider.failRecovery = false
        repository.recoverReplacement()
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-") })
    }

    @Test fun successfulReplacementPublishesVerifiedBytesAndRetainsOriginalBackup() {
        replace()
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(original, provider.bytes(backup))
        assertTrue(repository.lastInfo()!!.contains(backup))
        assertNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun concurrentLocalEditIsPreservedWhenDownloadWasBasedOnOlderScan() {
        provider.bytesFile("original.txt").writeBytes("new local edit".toByteArray())
        assertThrows(IllegalStateException::class.java) { replace() }
        assertArrayEquals("new local edit".toByteArray(), provider.bytes("original.txt"))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-") })
    }

    @Test fun committedDestinationChangedBytesCannotDiscardOriginalBackup() {
        leaveCommittedJournal()
        provider.bytesFile("original.txt").writeBytes("changed after publication".toByteArray())
        val deleteCalls = provider.deleteCalls
        assertThrows(IllegalStateException::class.java) { repository.recoverReplacement() }
        assertEquals(deleteCalls, provider.deleteCalls)
        assertArrayEquals(original, provider.bytes(provider.names().single { it.startsWith(".centeralsync-backup-") }))
    }

    @Test fun committedDestinationMissingCannotDiscardOriginalBackup() {
        leaveCommittedJournal()
        provider.remove("original.txt")
        assertThrows(IllegalStateException::class.java) { repository.recoverReplacement() }
        assertArrayEquals(original, provider.bytes(provider.names().single { it.startsWith(".centeralsync-backup-") }))
    }

    @Test fun committedDestinationWithReusedNameButDifferentIdentityKeepsBackup() {
        leaveCommittedJournal()
        provider.remove("original.txt")
        provider.add("original.txt", incoming)
        assertThrows(IllegalStateException::class.java) { repository.recoverReplacement() }
        assertArrayEquals(original, provider.bytes(provider.names().single { it.startsWith(".centeralsync-backup-") }))
    }

    @Test fun reusedStagingIdentityCannotTruncateOriginal() {
        provider.reuseOriginalForStage = true
        assertThrows(Exception::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(0, provider.stageWriteCalls)
    }

    @Test fun providerChangingStagingNameFailsBeforeOpeningForTruncation() {
        provider.changeStageName = true
        assertThrows(Exception::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(0, provider.stageWriteCalls)
    }

    @Test fun failedPreferenceCommitRestoresPreviousValueAndType() {
        val actual = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        actual.edit().putInt("typed", 42).commit()
        val failing = FailingPreferences(actual)
        val repositoryWithFailure = SyncRepository(object : ContextWrapper(context) {
            override fun getSharedPreferences(name: String, mode: Int) = failing
        })
        failing.failNext = true
        assertThrows(IllegalStateException::class.java) {
            repositoryWithFailure.commitChecked(failing.edit().putString("typed", "changed"), listOf("typed"), "Injected disk failure")
        }
        assertEquals(42, actual.getInt("typed", 0))
        failing.failNext = true
        assertThrows(IllegalStateException::class.java) {
            repositoryWithFailure.commitChecked(failing.edit().putString("replacement", "new journal"), listOf("replacement"), "Injected disk failure")
        }
        assertFalse(actual.contains("replacement"))
    }

    @Test fun failedCommittedJournalWriteRollsBackInsteadOfDiscardingOriginal() {
        val actual = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        val failing = FailingPreferences(actual)
        repository = SyncRepository(object : ContextWrapper(context) {
            override fun getSharedPreferences(name: String, mode: Int) = failing
        })
        failing.failCommitted = true
        assertThrows(Exception::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertFalse(provider.names().any { it.startsWith(".centeralsync-backup-") })
        assertArrayEquals(incoming, provider.bytes(provider.names().single { it.startsWith(".centeralsync-recovery-") }))
        assertNull(actual.getString("replacement", null))
    }

    @Test fun providerChangingIdsOnRenameKeepsExactVerifiedJournalIdentities() {
        provider.changeIdentityOnRename = true
        replace()
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        assertArrayEquals(original, provider.bytes(provider.names().single { it.startsWith(".centeralsync-backup-") }))
    }

    @Test fun directoryToFileRetainsDirectoryBackupAndReportsItsPath() {
        provider.remove("original.txt")
        provider.addDirectory("original.txt")
        replace(expected = null)
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertTrue(provider.isDirectory(backup))
        assertTrue(repository.lastInfo()!!.contains(backup))
        assertEquals(0, provider.directoryDeleteCalls)
    }

    @Test fun lateExternalChildrenInRenamedDirectoryBackupAreNeverDeleted() {
        provider.remove("original.txt")
        provider.addDirectory("original.txt")
        provider.addLateChildToDirectoryBackup = true
        replace(expected = null)
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        assertArrayEquals("late external edit".toByteArray(), provider.bytes("late.txt"))
        assertEquals(0, provider.directoryDeleteCalls)
    }

    @Test fun nonemptyDirectoryCannotBeReplacedByAFile() {
        provider.remove("original.txt")
        val folder = provider.addDirectory("original.txt")
        provider.add("child.txt", original, folder)
        assertThrows(IllegalStateException::class.java) { replace(expected = null) }
        assertTrue(provider.isDirectory("original.txt"))
        assertArrayEquals(original, provider.bytes("child.txt"))
        assertEquals(0, provider.directoryDeleteCalls)
    }

    private fun repositoryWithPreferences(prefs: SharedPreferences): SyncRepository = SyncRepository(object : ContextWrapper(context) {
        override fun getSharedPreferences(name: String, mode: Int) = prefs
    })

    private fun leaveCommittedJournal() {
        val failing = FailingPreferences(context.getSharedPreferences("sync", Context.MODE_PRIVATE))
        repository = repositoryWithPreferences(failing)
        failing.failClearCount = 2
        assertThrows(Exception::class.java) { replace() }
        assertNotNull(context.getSharedPreferences("sync", Context.MODE_PRIVATE).getString("replacement", null))
    }

    @Test fun openEditorLateWriteAfterReplacementRemainsInRetainedOriginal() {
        val file = provider.bytesFile("original.txt")
        val editor = java.io.FileOutputStream(file, true)
        editor.use {
            replace()
            it.write(" late editor write".toByteArray())
            it.flush()
        }
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals(("original bytes late editor write").toByteArray(), provider.bytes(backup))
        assertArrayEquals(incoming, provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun openEditorLateWriteAfterTombstoneClaimRemainsInRetainedOriginal() {
        java.io.FileOutputStream(provider.bytesFile("original.txt"), true).use { editor ->
            repository.deleteDocument(tree, "original.txt", entry(original))
            editor.write(" late editor write".toByteArray())
            editor.flush()
        }
        assertFalse(provider.names().contains("original.txt"))
        val backup = provider.names().single { it.startsWith(".centeralsync-backup-") }
        assertArrayEquals("original bytes late editor write".toByteArray(), provider.bytes(backup))
        assertTrue(repository.lastInfo()!!.contains(backup))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun openEditorWriteDuringReplacementClaimRestoresLatestOriginalBytes() {
        java.io.FileOutputStream(provider.bytesFile("original.txt"), true).use { editor ->
            provider.afterOriginalClaim = { editor.write(" late claim write".toByteArray()); editor.flush() }
            assertThrows(IllegalStateException::class.java) { replace() }
        }
        assertArrayEquals("original bytes late claim write".toByteArray(), provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun openEditorWriteDuringTombstoneClaimRestoresLatestOriginalBytes() {
        java.io.FileOutputStream(provider.bytesFile("original.txt"), true).use { editor ->
            provider.afterOriginalClaim = { editor.write(" late claim write".toByteArray()); editor.flush() }
            assertThrows(IllegalStateException::class.java) { repository.deleteDocument(tree, "original.txt", entry(original)) }
        }
        assertArrayEquals("original bytes late claim write".toByteArray(), provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun editedBytesAfterReplacementClaimAreRestoredWithoutDeletingOriginal() {
        provider.editOriginalAfterClaim = true
        assertThrows(IllegalStateException::class.java) { replace() }
        assertArrayEquals("changed while claimed".toByteArray(), provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun editedBytesAfterTombstoneClaimAreRestoredWithoutDeletingOriginal() {
        provider.editOriginalAfterClaim = true
        assertThrows(IllegalStateException::class.java) { repository.deleteDocument(tree, "original.txt", entry(original)) }
        assertArrayEquals("changed while claimed".toByteArray(), provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun failedReplacementBackupBookkeepingRestoresAccessibleOriginal() {
        val failing = FailingPreferences(context.getSharedPreferences("sync", Context.MODE_PRIVATE))
        repository = repositoryWithPreferences(failing)
        provider.changeIdentityOnRename = true
        failing.failRetained = true
        assertThrows(IllegalStateException::class.java) { replace() }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    @Test fun failedTombstoneBackupBookkeepingRestoresAccessibleOriginal() {
        val failing = FailingPreferences(context.getSharedPreferences("sync", Context.MODE_PRIVATE))
        repository = repositoryWithPreferences(failing)
        provider.changeIdentityOnRename = true
        failing.failRetained = true
        assertThrows(IllegalStateException::class.java) { repository.deleteDocument(tree, "original.txt", entry(original)) }
        assertArrayEquals(original, provider.bytes("original.txt"))
        assertEquals(0, provider.originalDeleteCalls)
    }

    private class FailingPreferences(private val actual: SharedPreferences) : SharedPreferences by actual {
        var failNext = false
        var failCommitted = false
        var failRetained = false
        var failClearCount = 0
        override fun edit(): SharedPreferences.Editor {
            val editor = actual.edit()
            var committedJournal = false
            var retainedRecord = false
            var clearingJournal = false
            return object : SharedPreferences.Editor by editor {
                override fun putString(key: String, value: String?): SharedPreferences.Editor {
                    if (failCommitted && key == "replacement" && value != null) committedJournal = JSONObject(value).optBoolean("committed")
                    if (key == "retained_backups") retainedRecord = true
                    editor.putString(key, value); return this
                }
                override fun remove(key: String): SharedPreferences.Editor {
                    if (key == "replacement") clearingJournal = true
                    editor.remove(key); return this
                }
                override fun commit(): Boolean {
                    if (!failNext && !(failCommitted && committedJournal) && !(failRetained && retainedRecord) &&
                        !(failClearCount > 0 && clearingJournal)) return editor.commit()
                    failNext = false
                    failCommitted = false
                    failRetained = false
                    if (clearingJournal && failClearCount > 0) failClearCount--
                    editor.apply() // Simulate Android updating cache before disk write reports failure.
                    return false
                }
            }
        }
    }

    private class FakeDocumentsProvider(private val storageDirectory: File) : ContentProvider() {
        private companion object {
            // DocumentsContract's public create/rename/delete methods use this wire key.
            // Its EXTRA_URI constant is hidden from the SDK, so keep the key in this fixture.
            const val EXTRA_DOCUMENT_URI = "uri"
        }

        private data class Node(val id: String, var name: String, val file: File, val parent: String, val directory: Boolean)
        private val nodes = linkedMapOf<String, Node>()
        private var nextId = 0
        var nullEnumeration = false
        var discardStageWrites = false
        var failPublish = false
        var failRecovery = false
        var failBackupDelete = false
        var reuseOriginalForStage = false
        var changeStageName = false
        var changeIdentityOnRename = false
        var stageWriteCalls = 0
        var addLateChildToDirectoryBackup = false
        var directoryDeleteCalls = 0
        var deleteCalls = 0
        var originalDeleteCalls = 0
        var editOriginalAfterClaim = false
        var afterOriginalClaim: (() -> Unit)? = null

        fun add(name: String, bytes: ByteArray, parent: String = "root", directory: Boolean = false): String {
            val id = (++nextId).toString()
            val file = File.createTempFile("node-", ".bytes", storageDirectory)
            file.writeBytes(bytes)
            nodes[id] = Node(id, name, file, parent, directory)
            return id
        }
        fun names() = nodes.values.map { it.name }
        fun bytesFile(name: String) = nodes.values.single { it.name == name }.file
        fun bytes(name: String) = bytesFile(name).readBytes()
        fun addDirectory(name: String, parent: String = "root") = add(name, ByteArray(0), parent, true)
        fun isDirectory(name: String) = nodes.values.single { it.name == name }.directory
        fun remove(name: String) { nodes.values.single { it.name == name }.let { nodes.remove(it.id); it.file.delete() } }
        override fun onCreate() = true
        override fun getType(uri: Uri) = "application/octet-stream"
        override fun insert(uri: Uri, values: ContentValues?): Uri? = throw UnsupportedOperationException()
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0

        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor? {
            if (nullEnumeration) return null
            val columns = projection ?: arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME, DocumentsContract.Document.COLUMN_MIME_TYPE)
            val cursor = MatrixCursor(columns)
            val documents = if (uri.lastPathSegment == "children") nodes.values.filter { it.parent == DocumentsContract.getDocumentId(uri) }
                else listOfNotNull(nodes[DocumentsContract.getDocumentId(uri)])
            documents.forEach { node ->
                cursor.addRow(columns.map { column -> when (column) {
                    DocumentsContract.Document.COLUMN_DOCUMENT_ID -> node.id
                    DocumentsContract.Document.COLUMN_DISPLAY_NAME -> node.name
                    DocumentsContract.Document.COLUMN_MIME_TYPE -> if (node.directory) DocumentsContract.Document.MIME_TYPE_DIR else "application/octet-stream"
                    DocumentsContract.Document.COLUMN_LAST_MODIFIED -> 123L
                    DocumentsContract.Document.COLUMN_SIZE -> node.file.length()
                    else -> null
                } })
            }
            return cursor
        }

        override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
            val node = nodes.getValue(DocumentsContract.getDocumentId(uri))
            if ('w' in mode && node.name.startsWith(".centeralsync-stage-")) stageWriteCalls++
            val file = if (discardStageWrites && 'w' in mode && node.name.startsWith(".centeralsync-stage-"))
                File.createTempFile("discarded-", ".bytes", storageDirectory) else node.file
            return ParcelFileDescriptor.open(file, ParcelFileDescriptor.parseMode(mode))
        }

        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            val request = extras ?: error("Missing document request")
            val uri = request.getParcelable<Uri>(EXTRA_DOCUMENT_URI) ?: error("Missing document URI")
            val id = DocumentsContract.getDocumentId(uri)
            return when (method) {
                "android:createDocument" -> {
                    val name = request.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME)!!
                    val created = if (reuseOriginalForStage && name.startsWith(".centeralsync-stage-"))
                        nodes.values.single { it.name == "original.txt" }.id else
                        add(if (changeStageName && name.startsWith(".centeralsync-stage-")) "$name.renamed" else name,
                            ByteArray(0), id, request.getString(DocumentsContract.Document.COLUMN_MIME_TYPE) == DocumentsContract.Document.MIME_TYPE_DIR)
                    Bundle().apply { putParcelable(EXTRA_DOCUMENT_URI,
                        DocumentsContract.buildDocumentUriUsingTree(treeUri(), created)) }
                }
                "android:renameDocument" -> {
                    val node = nodes.getValue(id)
                    val name = request.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME)!!
                    if (failPublish && node.name.startsWith(".centeralsync-stage-") && name == "original.txt")
                        throw IOException("Injected publication failure")
                    if (failRecovery && node.name.startsWith(".centeralsync-backup-") && name == "original.txt")
                        throw IOException("Injected recovery failure")
                    val renamedId = if (changeIdentityOnRename) {
                        nodes.remove(id)
                        val newId = (++nextId).toString()
                        nodes[newId] = Node(newId, name, node.file, node.parent, node.directory)
                        newId
                    } else { node.name = name; id }
                    if (addLateChildToDirectoryBackup && node.directory && name.startsWith(".centeralsync-backup-"))
                        add("late.txt", "late external edit".toByteArray(), renamedId)
                    if (editOriginalAfterClaim && !node.directory && name.startsWith(".centeralsync-backup-"))
                        node.file.writeBytes("changed while claimed".toByteArray())
                    if (!node.directory && name.startsWith(".centeralsync-backup-")) afterOriginalClaim?.invoke()
                    Bundle().apply { putParcelable(EXTRA_DOCUMENT_URI,
                        DocumentsContract.buildDocumentUriUsingTree(treeUri(), renamedId)) }
                }
                "android:deleteDocument" -> {
                    deleteCalls++
                    if (nodes[id]?.name?.startsWith(".centeralsync-backup-") == true) originalDeleteCalls++
                    if (nodes[id]?.directory == true) directoryDeleteCalls++
                    if (failBackupDelete && nodes[id]?.name?.startsWith(".centeralsync-backup-") == true)
                        throw IOException("Injected backup cleanup failure")
                    nodes.remove(id)?.file?.delete()
                    Bundle()
                }
                else -> throw UnsupportedOperationException(method)
            }
        }
        private fun treeUri() = DocumentsContract.buildTreeDocumentUri("test.documents", "root")
    }
}
